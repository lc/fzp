use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use crate::ports::ResultSink;

/// Minimum match count before parallel wave gathering pays off over direct writes.
const EMIT_PARALLEL_THRESHOLD: usize = 32_768;
const EMIT_MAX_WORKERS: usize = 8;

/// Double-buffered wave bounds overlap DRAM gather with stdout writes while
/// keeping peak memory bounded and allowing prompt `BrokenPipe` shutdown.
const EMIT_MAX_WAVE_ITEMS: usize = 48_000;
const EMIT_MAX_WAVE_BYTES: usize = 6 * 1024 * 1024;

/// Software prefetch hint for random-access corpus gather on AArch64.
#[inline(always)]
fn prefetch_read(ptr: *const u8) {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        std::arch::asm!(
            "prfm pldl1keep, [{p}]",
            p = in(reg) ptr,
            options(nostack, readonly, preserves_flags)
        );
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = ptr;
    }
}

/// Gather ranked items in bounded waves and write them to `sink`, stopping
/// promptly on `BrokenPipe` without deadlocking worker channels.
pub(super) fn emit_ranked_slices<'a, T, FBytes, FLen>(
    ranked: &[T],
    get_bytes: FBytes,
    get_len: FLen,
    out_delim: u8,
    threads: usize,
    sink: &mut dyn ResultSink,
) -> io::Result<()>
where
    T: Sync,
    FBytes: Fn(&T) -> &'a [u8] + Sync,
    FLen: Fn(&T) -> usize + Sync,
{
    if ranked.len() <= EMIT_PARALLEL_THRESHOLD || threads <= 1 {
        for item in ranked {
            sink.write_item(get_bytes(item), out_delim)?;
        }
        sink.flush()?;
        return Ok(());
    }

    // Always include at least one item per wave so single lines larger than
    // EMIT_MAX_WAVE_BYTES still make progress.
    let mut waves: Vec<(usize, usize)> = Vec::new();
    let mut pos = 0usize;
    while pos < ranked.len() {
        let wave_start = pos;
        let mut bytes_acc = 0usize;
        let mut items_acc = 0usize;
        while pos < ranked.len() {
            let ilen = get_len(&ranked[pos]) + 1;
            if items_acc > 0
                && (items_acc >= EMIT_MAX_WAVE_ITEMS || bytes_acc + ilen > EMIT_MAX_WAVE_BYTES)
            {
                break;
            }
            bytes_acc += ilen;
            items_acc += 1;
            pos += 1;
        }
        waves.push((wave_start, pos));
    }

    if waves.len() == 1 {
        let workers = threads.min(EMIT_MAX_WORKERS).max(1);
        let chunk_sz = ranked.len().div_ceil(workers);
        let bufs: Vec<Vec<u8>> = std::thread::scope(|s| {
            let mut hs = Vec::with_capacity(workers);
            for chunk in ranked.chunks(chunk_sz) {
                let gb = &get_bytes;
                let gl = &get_len;
                hs.push(s.spawn(move || {
                    let cap: usize = chunk.iter().map(|it| gl(it) + 1).sum();
                    let mut buf = Vec::with_capacity(cap);
                    gather_slice_with_prefetch(chunk, gb, out_delim, &mut buf);
                    buf
                }));
            }
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for buf in bufs {
            sink.write_raw(&buf)?;
        }
        sink.flush()?;
        return Ok(());
    }

    // Double-buffered multi-wave gather: overlap wave w+1 DRAM gather with wave w writes.
    let workers = threads.min(EMIT_MAX_WORKERS).max(1);
    let cancel = AtomicBool::new(false);
    let mut write_res: io::Result<()> = Ok(());

    std::thread::scope(|s| {
        let mut to_workers: Vec<mpsc::SyncSender<(usize, usize, usize, Vec<u8>)>> =
            Vec::with_capacity(workers);
        let mut from_workers: Vec<mpsc::Receiver<(usize, Vec<u8>)>> = Vec::with_capacity(workers);

        for _ in 0..workers {
            let (tx_in, rx_in) = mpsc::sync_channel::<(usize, usize, usize, Vec<u8>)>(2);
            let (tx_out, rx_out) = mpsc::sync_channel::<(usize, Vec<u8>)>(2);
            to_workers.push(tx_in);
            from_workers.push(rx_out);

            let gb = &get_bytes;
            let gl = &get_len;
            let cancel_ref = &cancel;
            s.spawn(move || {
                while let Ok((bank, st, en, mut buf)) = rx_in.recv() {
                    buf.clear();
                    if !cancel_ref.load(Ordering::Relaxed) && st < en {
                        let slice = &ranked[st..en];
                        let needed: usize = slice.iter().map(|it| gl(it) + 1).sum();
                        if buf.capacity() < needed {
                            buf.reserve(needed - buf.capacity());
                        }
                        gather_slice_with_prefetch(slice, gb, out_delim, &mut buf);
                    }
                    if tx_out.send((bank, buf)).is_err() {
                        break;
                    }
                }
            });
        }

        let mut banks: [Vec<Vec<u8>>; 2] = [
            (0..workers).map(|_| Vec::new()).collect(),
            (0..workers).map(|_| Vec::new()).collect(),
        ];

        let dispatch_wave = |wave_idx: usize,
                             bank: usize,
                             banks: &mut [Vec<Vec<u8>>; 2],
                             to_w: &[mpsc::SyncSender<(usize, usize, usize, Vec<u8>)>]| {
            let (ws, we) = waves[wave_idx];
            let len = we - ws;
            let per = len.div_ceil(workers);
            for w in 0..workers {
                let st = (ws + w * per).min(we);
                let en = (st + per).min(we);
                let buf = std::mem::take(&mut banks[bank][w]);
                let _ = to_w[w].send((bank, st, en, buf));
            }
        };

        dispatch_wave(0, 0, &mut banks, &to_workers);

        let mut has_in_flight = true;
        for w_idx in 0..waves.len() {
            let cur_bank = w_idx & 1;
            let next_bank = cur_bank ^ 1;

            // Dispatch wave w_idx + 1 into the alternate bank before collecting and writing wave w_idx.
            let has_next = w_idx + 1 < waves.len() && write_res.is_ok();
            if has_next {
                dispatch_wave(w_idx + 1, next_bank, &mut banks, &to_workers);
            }

            for w in 0..workers {
                if let Ok((b, buf)) = from_workers[w].recv() {
                    debug_assert_eq!(b, cur_bank);
                    if write_res.is_ok() && !buf.is_empty() {
                        if let Err(e) = sink.write_raw(&buf) {
                            cancel.store(true, Ordering::Relaxed);
                            write_res = Err(e);
                        }
                    }
                    banks[cur_bank][w] = buf;
                }
            }

            has_in_flight = has_next;
            if write_res.is_err() {
                break;
            }
        }

        // Drop senders before draining at most one in-flight bank so workers exit cleanly on BrokenPipe.
        drop(to_workers);
        if has_in_flight {
            for rx in &from_workers {
                let _ = rx.recv();
            }
        }
    });

    write_res?;
    sink.flush()
}

#[inline]
fn gather_slice_with_prefetch<'a, T, FBytes>(
    chunk: &[T],
    get_bytes: &FBytes,
    out_delim: u8,
    buf: &mut Vec<u8>,
) where
    FBytes: Fn(&T) -> &'a [u8],
{
    const PREFETCH_DIST: usize = 12;
    let n = chunk.len();
    for i in 0..n {
        if i + PREFETCH_DIST < n {
            let pf_slice = get_bytes(&chunk[i + PREFETCH_DIST]);
            if !pf_slice.is_empty() {
                prefetch_read(pf_slice.as_ptr());
            }
        }
        buf.extend_from_slice(get_bytes(&chunk[i]));
        buf.push(out_delim);
    }
}
