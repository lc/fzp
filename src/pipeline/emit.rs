use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use crate::domain::{ScoredItem, SearchConfig};
use crate::ports::{CorpusStore, ResultSink};
use crate::text::ansi::strip_ansi_into;

/// Minimum match count before parallel wave gathering pays off over direct writes.
const EMIT_PARALLEL_THRESHOLD: usize = 32_768;
const EMIT_MAX_WORKERS: usize = 8;

/// Double-buffered wave bounds overlap DRAM gather with stdout writes while
/// keeping peak memory bounded and allowing prompt `BrokenPipe` shutdown.
const EMIT_MAX_WAVE_ITEMS: usize = 48_000;
const EMIT_MAX_WAVE_BYTES: usize = 6 * 1024 * 1024;

/// Software prefetch hint for random-access corpus gather on AArch64.
#[inline(always)]
fn prefetch_read(slice: &[u8]) {
    if slice.is_empty() {
        return;
    }
    #[cfg(target_arch = "aarch64")]
    {
        let ptr = slice.as_ptr();
        // SAFETY: `slice` is non-empty so `ptr` is valid for reading at least 1 byte; `prfm
        // pldl1keep` is a non-faulting read-only cache hint that touches neither stack nor flags.
        unsafe {
            std::arch::asm!(
                "prfm pldl1keep, [{p}]",
                p = in(reg) ptr,
                options(nostack, readonly, preserves_flags)
            );
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = slice;
    }
}

type WaveJob = (usize, usize, usize, Vec<u8>);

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
        let workers = threads.clamp(1, EMIT_MAX_WORKERS);
        let chunk_sz = ranked.len().div_ceil(workers);
        let bufs: Vec<Vec<u8>> = std::thread::scope(|s| {
            let mut hs = Vec::with_capacity(workers);
            for chunk in ranked.chunks(chunk_sz) {
                let gb = &get_bytes;
                let gl = &get_len;
                hs.push(s.spawn(move || {
                    let mut buf = Vec::new();
                    gather_into_buf(chunk, gb, gl, out_delim, &mut buf);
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
    let workers = threads.clamp(1, EMIT_MAX_WORKERS);
    let cancel = AtomicBool::new(false);
    let mut write_res: io::Result<()> = Ok(());

    std::thread::scope(|s| {
        let mut to_workers: Vec<mpsc::SyncSender<WaveJob>> = Vec::with_capacity(workers);
        let mut from_workers: Vec<mpsc::Receiver<(usize, Vec<u8>)>> = Vec::with_capacity(workers);

        for _ in 0..workers {
            let (tx_in, rx_in) = mpsc::sync_channel::<WaveJob>(2);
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
                        gather_into_buf(&ranked[st..en], gb, gl, out_delim, &mut buf);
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
                             to_w: &[mpsc::SyncSender<WaveJob>]| {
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
                match from_workers[w].recv() {
                    Ok((b, buf)) => {
                        debug_assert_eq!(b, cur_bank);
                        if write_res.is_ok() && !buf.is_empty() {
                            if let Err(e) = sink.write_raw(&buf) {
                                cancel.store(true, Ordering::Relaxed);
                                write_res = Err(e);
                            }
                        }
                        banks[cur_bank][w] = buf;
                    }
                    Err(_) => {
                        cancel.store(true, Ordering::Relaxed);
                        if write_res.is_ok() {
                            write_res = Err(io::Error::new(
                                io::ErrorKind::BrokenPipe,
                                "emit worker disconnected before completing wave",
                            ));
                        }
                        break;
                    }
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

/// Emits ranked `ScoredItem`s, stripping ANSI escape sequences when `--ansi` is enabled
/// (matching `fzf`) and using parallel wave gather otherwise.
pub(super) fn emit_scored_results(
    corpus: &dyn CorpusStore,
    ranked: &[ScoredItem],
    config: &SearchConfig,
    threads: usize,
    sink: &mut dyn ResultSink,
) -> io::Result<()> {
    if config.ansi {
        let mut ansi_scratch = Vec::with_capacity(256);
        for it in ranked {
            let raw = corpus.get_bytes(it.span());
            let clean = strip_ansi_into(raw, &mut ansi_scratch);
            sink.write_item(clean, config.output_delimiter)?;
        }
        sink.flush()
    } else {
        emit_ranked_slices(
            ranked,
            |it| corpus.get_bytes(it.span()),
            |it| it.item_len as usize,
            config.output_delimiter,
            threads,
            sink,
        )
    }
}

#[inline]
fn prepare_gather_buf(buf: &mut Vec<u8>, needed: usize) {
    buf.clear();
    if buf.capacity() < needed {
        buf.reserve(needed);
    }
}

#[inline]
fn gather_into_buf<'a, T, FBytes, FLen>(
    slice: &[T],
    get_bytes: &FBytes,
    get_len: &FLen,
    out_delim: u8,
    buf: &mut Vec<u8>,
) where
    FBytes: Fn(&T) -> &'a [u8],
    FLen: Fn(&T) -> usize,
{
    let needed: usize = slice.iter().map(|it| get_len(it) + 1).sum();
    prepare_gather_buf(buf, needed);
    gather_slice_with_prefetch(slice, get_bytes, out_delim, buf);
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
            prefetch_read(get_bytes(&chunk[i + PREFETCH_DIST]));
        }
        buf.extend_from_slice(get_bytes(&chunk[i]));
        buf.push(out_delim);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::VecSink;

    #[test]
    fn prepare_gather_buf_reserves_full_needed_capacity_after_clear() {
        let mut buf = Vec::with_capacity(64);
        buf.extend_from_slice(&[b'a'; 64]);
        let initial_cap = buf.capacity();
        assert_eq!(initial_cap, 64);

        // Request strictly between `initial_cap` and `2 * initial_cap`:
        // `buf.reserve(needed - cap)` after `clear()` would be a no-op because `0 + 36 <= 64`.
        prepare_gather_buf(&mut buf, 100);
        assert_eq!(buf.len(), 0);
        assert!(
            buf.capacity() >= 100,
            "expected capacity >= 100 after clear+reserve, got {}",
            buf.capacity()
        );

        let items: Vec<&[u8]> = vec![b"012345678"; 10];
        let ptr_before = buf.as_ptr();
        gather_slice_with_prefetch(&items, &|s: &&[u8]| *s, b'\n', &mut buf);
        assert_eq!(
            buf.as_ptr(),
            ptr_before,
            "unexpected reallocation during gather"
        );
        assert_eq!(buf.len(), 100);
    }

    #[test]
    fn emit_ranked_slices_multi_wave_grows_reused_bank_buffers_without_gaps() {
        // Build 3 waves: waves 0..2 use short entries; wave 2 uses much longer entries so
        // bank 0 buffers are cleared and grown past their initial capacity on reuse.
        let short = b"short_line";
        let long = b"much_longer_payload_that_forces_bank_buffer_growth_on_reuse_wave";
        let total = EMIT_MAX_WAVE_ITEMS * 2 + 2000;
        let items: Vec<bool> = (0..total).map(|i| i >= EMIT_MAX_WAVE_ITEMS * 2).collect();

        let mut sink = VecSink::new();
        emit_ranked_slices(
            &items,
            |&is_long| {
                if is_long {
                    long.as_slice()
                } else {
                    short.as_slice()
                }
            },
            |&is_long| if is_long { long.len() } else { short.len() },
            b'\n',
            4,
            &mut sink,
        )
        .unwrap();

        let expected_bytes = EMIT_MAX_WAVE_ITEMS * 2 * (short.len() + 1) + 2000 * (long.len() + 1);
        assert_eq!(sink.as_bytes().len(), expected_bytes);
        assert!(sink.as_bytes().starts_with(b"short_line\n"));
        assert!(sink
            .as_bytes()
            .ends_with(b"much_longer_payload_that_forces_bank_buffer_growth_on_reuse_wave\n"));
    }
}
