use std::collections::BTreeSet;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::domain::{
    BindAction, BindEvent, ExpectKey, InteractiveConfig, KeyBinding, MatchTrace, QueryPlan,
    ScoreScheme, SearchConfig, Term, TermMatch, TiebreakCriterion, WalkedBatch,
};
use crate::ingest::{CorpusArena, CorpusSnapshot, ItemChunk};
use crate::matcher::{FzfQueryCompiler, FzfV2Evaluator};
use crate::pipeline::pool::CancelEpoch;
use crate::ports::{
    ActionExecutor, KeyCode, LineBatch, MatcherScratch, PlanEvaluator, QueryCompiler, ScreenMode,
    TermEvent, TermSize, TerminalBackend,
};
use crate::ranker::TopKRanker;
use crate::sys_poll::{
    poll_tty_or_wake_readable, poll_tty_readable, read_fd, PollOutcome, TtyPollOutcome, WakePipe,
};
use crate::tui::key_decode::{decode_pending_bytes, decode_pending_nonblocking};

use super::super::cache::CACHED_TOPK_MAX_ITEMS;
use super::super::search::SearchCore;
use super::super::{InteractiveController, InteractiveOutcome};
use super::{make_batch, make_controller, RecordingExecutor};

/// Unix-socket + `WakePipe` backend exercising the exact production `AsyncSearchEngine`,
/// `Ingestor`, `poll_tty_or_wake_readable`, and input-coalescing code paths without a PTY.
struct AsyncMockBackend {
    term_size: TermSize,
    read_sock: UnixStream,
    pending_bytes: Vec<u8>,
    wake_pipe: Option<WakePipe>,
    frames: Arc<Mutex<Vec<Vec<u8>>>>,
    raw_mode_active: bool,
    enter_raw_calls: usize,
    leave_raw_calls: usize,
    waker_attached: bool,
}

impl AsyncMockBackend {
    fn new(cols: u16, rows: u16) -> (Self, UnixStream, Arc<Mutex<Vec<Vec<u8>>>>) {
        let (read_sock, write_sock) = UnixStream::pair().expect("unix socket pair");
        read_sock
            .set_nonblocking(true)
            .expect("nonblocking mock tty");
        let frames = Arc::new(Mutex::new(Vec::new()));
        let backend = Self {
            term_size: TermSize { cols, rows },
            read_sock,
            pending_bytes: Vec::with_capacity(1024),
            wake_pipe: None,
            frames: Arc::clone(&frames),
            raw_mode_active: false,
            enter_raw_calls: 0,
            leave_raw_calls: 0,
            waker_attached: false,
        };
        (backend, write_sock, frames)
    }

    fn decode_next_key(&mut self) -> Option<KeyCode> {
        decode_pending_bytes(&mut self.pending_bytes, |_| {})
    }
}

impl TerminalBackend for AsyncMockBackend {
    fn set_screen_mode(&mut self, _mode: ScreenMode) {}

    fn enter_raw_mode(&mut self) -> io::Result<()> {
        self.enter_raw_calls += 1;
        self.raw_mode_active = true;
        Ok(())
    }

    fn leave_raw_mode(&mut self) -> io::Result<()> {
        self.leave_raw_calls += 1;
        self.raw_mode_active = false;
        Ok(())
    }

    fn size(&self) -> TermSize {
        self.term_size
    }

    fn poll_event(&mut self, timeout_ms: i32) -> io::Result<Option<TermEvent>> {
        if let Some(key) = self.decode_next_key() {
            return Ok(Some(TermEvent::Key(key)));
        }
        let tty_fd = self.read_sock.as_raw_fd();
        let wake_fd = self.wake_pipe.as_ref().map(WakePipe::read_raw_fd);
        match poll_tty_or_wake_readable(tty_fd, wake_fd, timeout_ms)? {
            TtyPollOutcome::Interrupted | TtyPollOutcome::Timeout => Ok(None),
            TtyPollOutcome::Closed => Err(io::Error::new(io::ErrorKind::BrokenPipe, "mock closed")),
            TtyPollOutcome::Ready { tty, wake } => {
                if wake {
                    if let Some(ref wp) = self.wake_pipe {
                        wp.drain();
                    }
                }
                if !tty {
                    return Ok(None);
                }
                let mut buf = [0u8; 1024];
                match read_fd(tty_fd, &mut buf) {
                    Ok(0) => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "mock eof")),
                    Ok(n) => {
                        self.pending_bytes.extend_from_slice(&buf[..n]);
                        Ok(self.decode_next_key().map(TermEvent::Key))
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
                    Err(e) => Err(e),
                }
            }
        }
    }

    fn try_poll_buffered_event(&mut self) -> io::Result<Option<TermEvent>> {
        if let Some(key) = decode_pending_nonblocking(&mut self.pending_bytes) {
            return Ok(Some(TermEvent::Key(key)));
        }
        if !self.pending_bytes.is_empty() {
            return Ok(None);
        }
        let tty_fd = self.read_sock.as_raw_fd();
        if matches!(poll_tty_readable(tty_fd, 0), Ok(PollOutcome::Ready)) {
            let mut buf = [0u8; 1024];
            if let Ok(n) = read_fd(tty_fd, &mut buf) {
                if n > 0 {
                    self.pending_bytes.extend_from_slice(&buf[..n]);
                    return Ok(
                        decode_pending_nonblocking(&mut self.pending_bytes).map(TermEvent::Key)
                    );
                }
            }
        }
        Ok(None)
    }

    fn attach_waker(&mut self, waker: Option<WakePipe>) -> bool {
        self.waker_attached = waker.is_some();
        self.wake_pipe = waker;
        true
    }

    fn write_frame(&mut self, frame: &[u8]) -> io::Result<()> {
        self.frames.lock().unwrap().push(frame.to_vec());
        Ok(())
    }
}

/// Configurable `PlanEvaluator` wrapper that records evaluated query strings and optionally
/// sleeps per batch, triggers a `CancelEpoch` mid-scan, or panics on a sentinel pattern.
struct InstrumentedEvaluator {
    inner: FzfV2Evaluator,
    seen_queries: Mutex<Vec<String>>,
    batch_delay: Duration,
    cancel_on_query: Option<(String, Arc<CancelEpoch>, usize)>,
    seen_items: AtomicUsize,
    panic_on_query: Option<String>,
}

impl InstrumentedEvaluator {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: FzfV2Evaluator,
            seen_queries: Mutex::new(Vec::new()),
            batch_delay: Duration::ZERO,
            cancel_on_query: None,
            seen_items: AtomicUsize::new(0),
            panic_on_query: None,
        })
    }

    fn with_delay(delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            inner: FzfV2Evaluator,
            seen_queries: Mutex::new(Vec::new()),
            batch_delay: delay,
            cancel_on_query: None,
            seen_items: AtomicUsize::new(0),
            panic_on_query: None,
        })
    }

    fn with_cancel_trigger(query: &str, epoch: Arc<CancelEpoch>, after_items: usize) -> Arc<Self> {
        Arc::new(Self {
            inner: FzfV2Evaluator,
            seen_queries: Mutex::new(Vec::new()),
            batch_delay: Duration::ZERO,
            cancel_on_query: Some((query.to_string(), epoch, after_items)),
            seen_items: AtomicUsize::new(0),
            panic_on_query: None,
        })
    }

    fn with_panic_on(query: &str) -> Arc<Self> {
        Arc::new(Self {
            inner: FzfV2Evaluator,
            seen_queries: Mutex::new(Vec::new()),
            batch_delay: Duration::ZERO,
            cancel_on_query: None,
            seen_items: AtomicUsize::new(0),
            panic_on_query: Some(query.to_string()),
        })
    }

    fn plan_label(plan: &QueryPlan) -> String {
        plan.clauses
            .iter()
            .flat_map(|c| c.terms.iter())
            .map(|t| String::from_utf8_lossy(&t.raw_pattern).into_owned())
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn hook(&self, plan: &QueryPlan, item_count: usize) {
        let label = Self::plan_label(plan);
        if let Some(ref target) = self.panic_on_query {
            if label == *target {
                panic!("simulated evaluator panic for {target}");
            }
        }
        if !label.is_empty() {
            let mut seen = self.seen_queries.lock().unwrap();
            if seen.last().map(String::as_str) != Some(label.as_str()) {
                seen.push(label.clone());
            }
        }
        if !self.batch_delay.is_zero() && !label.is_empty() {
            thread::sleep(self.batch_delay);
        }
        if let Some((ref target, ref epoch, after)) = self.cancel_on_query {
            if label == *target {
                let prev = self.seen_items.fetch_add(item_count, Ordering::SeqCst);
                if prev + item_count >= after {
                    let _ = epoch.cancel();
                }
            }
        }
    }

    fn distinct_queries(&self) -> Vec<String> {
        let mut unique: Vec<String> = Vec::new();
        for q in self.seen_queries.lock().unwrap().iter() {
            if !unique.contains(q) {
                unique.push(q.clone());
            }
        }
        unique
    }
}

impl PlanEvaluator for InstrumentedEvaluator {
    fn match_term(
        &self,
        term: &Term,
        text: &[u8],
        scheme: ScoreScheme,
        literal: bool,
        scratch: &mut MatcherScratch,
    ) -> Option<TermMatch> {
        self.inner.match_term(term, text, scheme, literal, scratch)
    }

    fn eval_plan(
        &self,
        plan: &QueryPlan,
        text: &[u8],
        scheme: ScoreScheme,
        scratch: &mut MatcherScratch,
    ) -> Option<TermMatch> {
        self.hook(plan, 1);
        self.inner.eval_plan(plan, text, scheme, scratch)
    }

    fn eval_plan_hint(
        &self,
        plan: &QueryPlan,
        text: &[u8],
        scheme: ScoreScheme,
        is_ascii_hint: bool,
        needs_span: bool,
        scratch: &mut MatcherScratch,
    ) -> Option<TermMatch> {
        self.hook(plan, 1);
        self.inner
            .eval_plan_hint(plan, text, scheme, is_ascii_hint, needs_span, scratch)
    }

    fn eval_lines_batch(
        &self,
        plan: &QueryPlan,
        batch: LineBatch<'_>,
        scheme: ScoreScheme,
        needs_span: bool,
        scratch: &mut MatcherScratch,
        out: &mut Vec<(usize, TermMatch)>,
    ) {
        self.hook(plan, batch.lines.len());
        self.inner
            .eval_lines_batch(plan, batch, scheme, needs_span, scratch, out);
    }

    fn eval_plan_trace(
        &self,
        plan: &QueryPlan,
        text: &[u8],
        scheme: ScoreScheme,
        scratch: &mut MatcherScratch,
    ) -> Option<MatchTrace> {
        self.inner.eval_plan_trace(plan, text, scheme, scratch)
    }
}

fn make_controller_with(eval: Arc<dyn PlanEvaluator>) -> InteractiveController {
    InteractiveController::new(Arc::new(FzfQueryCompiler), eval, Arc::new(TopKRanker))
}

fn wait_for_frame_containing(frames: &Arc<Mutex<Vec<Vec<u8>>>>, needle: &[u8], timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if frames
            .lock()
            .unwrap()
            .iter()
            .any(|f| f.windows(needle.len()).any(|w| w == needle))
        {
            return;
        }
        thread::sleep(Duration::from_millis(2));
    }
    panic!(
        "timed out waiting for frame containing {:?}",
        String::from_utf8_lossy(needle)
    );
}

#[test]
fn async_burst_paste_coalesces_to_single_eval_and_accepts_exact_match() {
    let eval = InstrumentedEvaluator::new();
    let mut ctrl = make_controller_with(Arc::clone(&eval) as Arc<dyn PlanEvaluator>);
    let (mut backend, mut writer, _frames) = AsyncMockBackend::new(80, 24);

    let mut raw = Vec::new();
    for i in 0..200 {
        raw.extend_from_slice(format!("aaa_noise_{i:03}\n").as_bytes());
    }
    raw.extend_from_slice(b"lib/bin/py_tool.rs\n");

    writer.write_all(b"libbinpy\r").unwrap();

    let out = ctrl
        .run_static(
            &mut backend,
            CorpusArena::from_bytes(raw),
            &SearchConfig::default(),
            &InteractiveConfig::default(),
        )
        .unwrap();

    assert_eq!(
        out,
        InteractiveOutcome::Selected(vec![b"lib/bin/py_tool.rs".to_vec()])
    );
    assert_eq!(ctrl.last_query, "libbinpy");
    assert_eq!(eval.distinct_queries(), vec!["libbinpy".to_string()]);
}

#[test]
fn async_mid_search_barriers_wait_for_fresh_results_across_navigation_selection_and_accept() {
    let mut raw = Vec::new();
    for i in 0..600 {
        raw.extend_from_slice(format!("grp_a_item_{i:04}\n").as_bytes());
    }
    for i in 0..20 {
        raw.extend_from_slice(format!("grp_b_item_{i:04}\n").as_bytes());
    }
    raw.extend_from_slice(b"exact_target_row\n");

    // 1. Slow search + immediate Enter accepts the exact new match, not stale item 0.
    let eval1 = InstrumentedEvaluator::with_delay(Duration::from_millis(3));
    let mut ctrl1 = make_controller_with(eval1);
    let (mut tty1, mut w1, _) = AsyncMockBackend::new(80, 24);
    w1.write_all(b"exact_target_row\r").unwrap();
    let out1 = ctrl1
        .run_static(
            &mut tty1,
            CorpusArena::from_bytes(raw.clone()),
            &SearchConfig::default(),
            &InteractiveConfig::default(),
        )
        .unwrap();
    assert_eq!(
        out1,
        InteractiveOutcome::Selected(vec![b"exact_target_row".to_vec()])
    );

    // 2. Slow search + immediate Up + Enter lands on rank 1 of the narrowed query (default bottom-up layout).
    let eval2 = InstrumentedEvaluator::with_delay(Duration::from_millis(2));
    let mut ctrl2 = make_controller_with(eval2);
    let (mut tty2, mut w2, _) = AsyncMockBackend::new(80, 24);
    w2.write_all(b"grp_b\x1b[A\r").unwrap();
    let out2 = ctrl2
        .run_static(
            &mut tty2,
            CorpusArena::from_bytes(raw.clone()),
            &SearchConfig::default(),
            &InteractiveConfig::default(),
        )
        .unwrap();
    assert_eq!(
        out2,
        InteractiveOutcome::Selected(vec![b"grp_b_item_0001".to_vec()])
    );

    // 3. Slow search + immediate Bottom (bound to CtrlG) forces FreshFull across all 600 items.
    let eval3 = InstrumentedEvaluator::with_delay(Duration::from_millis(2));
    let mut ctrl3 = make_controller_with(eval3);
    let (mut tty3, mut w3, _) = AsyncMockBackend::new(80, 24);
    let ui_bottom = InteractiveConfig {
        bindings: vec![KeyBinding {
            event: BindEvent::Key(KeyCode::CtrlG),
            actions: vec![BindAction::Bottom],
        }],
        ..Default::default()
    };
    w3.write_all(b"grp_a\x07\r").unwrap();
    let out3 = ctrl3
        .run_static(
            &mut tty3,
            CorpusArena::from_bytes(raw.clone()),
            &SearchConfig::default(),
            &ui_bottom,
        )
        .unwrap();
    assert_eq!(
        out3,
        InteractiveOutcome::Selected(vec![b"grp_a_item_0599".to_vec()])
    );

    // 4. Multi-select: SelectAll then narrow to grp_a and DeselectAll via coordinator RPC.
    let eval4 = InstrumentedEvaluator::with_delay(Duration::from_millis(1));
    let mut ctrl4 = make_controller_with(eval4);
    let (mut tty4, mut w4, _) = AsyncMockBackend::new(80, 24);
    let ui_multi = InteractiveConfig {
        multi: true,
        bindings: vec![
            KeyBinding {
                event: BindEvent::Key(KeyCode::CtrlS),
                actions: vec![BindAction::SelectAll],
            },
            KeyBinding {
                event: BindEvent::Key(KeyCode::CtrlX),
                actions: vec![BindAction::DeselectAll],
            },
        ],
        ..Default::default()
    };
    // Select all 621 items, narrow to grp_a, deselect all matching grp_a, accept remaining 21.
    w4.write_all(b"\x13grp_a\x18\r").unwrap();
    let out4 = ctrl4
        .run_static(
            &mut tty4,
            CorpusArena::from_bytes(raw),
            &SearchConfig::default(),
            &ui_multi,
        )
        .unwrap();
    match out4 {
        InteractiveOutcome::Selected(items) => {
            assert_eq!(items.len(), 21);
            assert!(items.iter().all(|item| !item.starts_with(b"grp_a")));
            assert!(items.contains(&b"exact_target_row".to_vec()));
        }
        other => panic!("expected 21 remaining selected items, got {other:?}"),
    }
}

#[test]
fn partial_cancel_on_split_4kb_chunk_never_commits_partial_cache_entry() {
    // 64 x 4 KiB lines = 256 KiB single chunk, split across multiple workers under threads=4.
    let mut batch = WalkedBatch::with_capacity(64 * 4096, 64);
    for i in 0..64 {
        let mut line = format!("needle_a_{i:02}_").into_bytes();
        line.resize(4096, b'x');
        let off = batch.slab.len() as u32;
        batch.slab.extend_from_slice(&line);
        batch.spans.push((off, line.len() as u32));
    }
    let chunks = ItemChunk::from_walked_batch(batch);
    assert_eq!(chunks.len(), 1);
    let mut snap = CorpusSnapshot::empty(0, true);
    snap.push_sealed_chunk(Arc::new(chunks.into_iter().next().unwrap()));

    let cancel = Arc::new(CancelEpoch::new());
    let eval = InstrumentedEvaluator::with_cancel_trigger("needle_a", Arc::clone(&cancel), 16);
    let compiler = Arc::new(FzfQueryCompiler);
    let search_cfg = SearchConfig::default();
    let plan = compiler.compile("needle_a", &search_cfg);
    let mut core = SearchCore::new(
        compiler,
        eval,
        Arc::new(TopKRanker),
        search_cfg,
        vec![TiebreakCriterion::Length],
        4,
    );

    let epoch1 = cancel.current();
    let cancelled_res = core.evaluate(&snap, &plan, CACHED_TOPK_MAX_ITEMS, &cancel, epoch1);
    assert!(cancelled_res.is_none());

    // Re-evaluating with a fresh non-cancelled epoch must return all 64 lines, never a partial entry.
    let fresh_cancel = Arc::new(CancelEpoch::new());
    let epoch2 = fresh_cancel.current();
    let full_res = core
        .evaluate(&snap, &plan, CACHED_TOPK_MAX_ITEMS, &fresh_cancel, epoch2)
        .expect("complete search result");
    assert_eq!(full_res.len(), 64);
}

#[test]
fn async_backspace_then_ctrl_d_on_empty_query_does_not_coalesce_and_aborts() {
    let mut ctrl = make_controller();
    let (mut tty, mut writer, _) = AsyncMockBackend::new(80, 24);
    let ui_cfg = InteractiveConfig {
        initial_query: "a".to_string(),
        ..Default::default()
    };

    // Backspace empties query to "", so the trailing CtrlD must abort rather than coalesce as Delete.
    writer.write_all(b"\x7f\x04").unwrap();
    let out = ctrl
        .run_static(
            &mut tty,
            CorpusArena::from_bytes(b"alpha\nbeta\n".to_vec()),
            &SearchConfig::default(),
            &ui_cfg,
        )
        .unwrap();
    assert_eq!(out, InteractiveOutcome::Aborted);
    assert_eq!(ctrl.last_query, "");

    // On non-empty query "ab", Home + CtrlD coalesces as forward Delete, leaving "b".
    let (mut tty2, mut writer2, _) = AsyncMockBackend::new(80, 24);
    let ui_cfg2 = InteractiveConfig {
        initial_query: "ab".to_string(),
        ..Default::default()
    };
    writer2.write_all(b"\x01\x04\r").unwrap();
    let out2 = ctrl
        .run_static(
            &mut tty2,
            CorpusArena::from_bytes(b"alpha\nbeta\n".to_vec()),
            &SearchConfig::default(),
            &ui_cfg2,
        )
        .unwrap();
    assert_eq!(out2, InteractiveOutcome::Selected(vec![b"beta".to_vec()]));
    assert_eq!(ctrl.last_query, "b");
}

#[test]
fn async_change_binding_and_expect_keys_act_as_coalescing_barriers() {
    // 1. BindEvent::Change disables edit coalescing so every keystroke fires Change in order.
    let exec = RecordingExecutor::new();
    let mut ctrl =
        make_controller().with_action_executor(Arc::clone(&exec) as Arc<dyn ActionExecutor>);
    let ui_change = InteractiveConfig {
        bindings: vec![KeyBinding {
            event: BindEvent::Change,
            actions: vec![BindAction::ExecuteSilent("chg:{q}".to_string())],
        }],
        ..Default::default()
    };
    let (mut tty, mut writer, _) = AsyncMockBackend::new(80, 24);
    writer.write_all(b"abc\r").unwrap();
    let out = ctrl
        .run_static(
            &mut tty,
            CorpusArena::from_bytes(b"abcdef\nxyz\n".to_vec()),
            &SearchConfig::default(),
            &ui_change,
        )
        .unwrap();
    assert_eq!(out, InteractiveOutcome::Selected(vec![b"abcdef".to_vec()]));
    assert_eq!(
        exec.recorded(),
        vec!["silent:chg:'a'", "silent:chg:'ab'", "silent:chg:'abc'",]
    );

    // 2. --expect=x acts as a coalescing barrier and exits immediately with query "ab".
    let mut ctrl_exp = make_controller();
    let ui_exp = InteractiveConfig {
        expect: vec![ExpectKey::new(KeyCode::Char('x'), "x")],
        ..Default::default()
    };
    let (mut tty_exp, mut writer_exp, _) = AsyncMockBackend::new(80, 24);
    writer_exp.write_all(b"abxc").unwrap();
    let out_exp = ctrl_exp
        .run_static(
            &mut tty_exp,
            CorpusArena::from_bytes(b"ab_match\nother\n".to_vec()),
            &SearchConfig::default(),
            &ui_exp,
        )
        .unwrap();
    assert_eq!(
        out_exp,
        InteractiveOutcome::Selected(vec![b"ab_match".to_vec()])
    );
    assert_eq!(ctrl_exp.last_expect_key.as_deref(), Some("x"));
    assert_eq!(ctrl_exp.last_query, "ab");
}

#[test]
fn async_reload_fences_stale_epoch_and_fires_load_for_reloaded_stream() {
    let exec = RecordingExecutor::new();
    exec.push_reload(vec![make_batch(&["reloaded_alpha", "reloaded_beta"])]);
    let mut ctrl =
        make_controller().with_action_executor(Arc::clone(&exec) as Arc<dyn ActionExecutor>);
    let ui_cfg = InteractiveConfig {
        bindings: vec![
            KeyBinding {
                event: BindEvent::Key(KeyCode::CtrlR),
                actions: vec![BindAction::Reload("gen".to_string())],
            },
            KeyBinding {
                event: BindEvent::Load,
                actions: vec![
                    BindAction::ExecuteSilent("loaded".to_string()),
                    BindAction::Accept,
                ],
            },
        ],
        ..Default::default()
    };

    let (tx0, rx0) = mpsc::channel();
    tx0.send(make_batch(&["stale_epoch0_a"])).unwrap();
    let (mut tty, mut writer, frames) = AsyncMockBackend::new(80, 24);

    let (done_tx, done_rx) = mpsc::channel::<()>();
    let driver = thread::spawn(move || {
        wait_for_frame_containing(&frames, b"stale_epoch0_a", Duration::from_secs(2));
        writer.write_all(b"\x12").unwrap();
        // Send a late batch on epoch 0 after Reload; epoch fencing must drop it.
        let _ = tx0.send(make_batch(&["stale_epoch0_late"]));
        drop(tx0);
        // Keep the mock TTY writer open until the session accepts on BindEvent::Load.
        let _ = done_rx.recv();
    });

    let out = ctrl
        .run_streaming(
            &mut tty,
            rx0,
            Arc::new(AtomicBool::new(false)),
            &SearchConfig::default(),
            &ui_cfg,
        )
        .unwrap();
    drop(done_tx);
    driver.join().unwrap();

    assert_eq!(
        out,
        InteractiveOutcome::Selected(vec![b"reloaded_alpha".to_vec()])
    );
    assert_eq!(exec.recorded(), vec!["reload:gen", "silent:loaded"]);
}

#[test]
fn async_trickle_stream_tail_builder_visible_immediately_and_seals_without_duplicates() {
    let mut ctrl = make_controller();
    let ui_cfg = InteractiveConfig {
        multi: true,
        bindings: vec![KeyBinding {
            event: BindEvent::Key(KeyCode::CtrlS),
            actions: vec![BindAction::SelectAll, BindAction::Accept],
        }],
        ..Default::default()
    };

    let (tx, rx) = mpsc::channel();
    let (mut tty, mut writer, frames) = AsyncMockBackend::new(80, 24);

    let producer = thread::spawn(move || {
        // Send 3 single-line trickle batches (< 256 lines): must appear immediately via TailBuilder.
        for i in 0..3 {
            let line = format!("trickle_{i:03}");
            tx.send(make_batch(&[&line])).unwrap();
        }
        wait_for_frame_containing(&frames, b"trickle_002", Duration::from_secs(2));

        // Cross TAIL_SEAL_MAX_LINES (256) with single-line trickle batches, then EOF.
        for i in 3..263 {
            let line = format!("trickle_{i:03}");
            tx.send(make_batch(&[&line])).unwrap();
        }
        drop(tx);

        // Wait until stream finishes and full 263/263 count is rendered, then SelectAll + Accept.
        wait_for_frame_containing(&frames, b"263/263", Duration::from_secs(2));
        writer.write_all(b"\x13").unwrap();
    });

    let out = ctrl
        .run_streaming(
            &mut tty,
            rx,
            Arc::new(AtomicBool::new(false)),
            &SearchConfig::default(),
            &ui_cfg,
        )
        .unwrap();
    producer.join().unwrap();

    match out {
        InteractiveOutcome::Selected(items) => {
            assert_eq!(items.len(), 263);
            let unique: BTreeSet<Vec<u8>> = items.iter().cloned().collect();
            assert_eq!(unique.len(), 263);
            assert_eq!(items[0], b"trickle_000");
            assert_eq!(items[262], b"trickle_262");
        }
        other => panic!("expected 263 unique trickle items, got {other:?}"),
    }
}

#[test]
fn async_coordinator_panic_returns_error_and_restores_raw_mode_and_waker() {
    let eval = InstrumentedEvaluator::with_panic_on("boom");
    let mut ctrl = make_controller_with(eval);
    let (mut tty, mut writer, _) = AsyncMockBackend::new(80, 24);
    writer.write_all(b"boom\r").unwrap();

    let err = ctrl
        .run_static(
            &mut tty,
            CorpusArena::from_bytes(b"alpha\nboom_item\n".to_vec()),
            &SearchConfig::default(),
            &InteractiveConfig::default(),
        )
        .unwrap_err();

    assert!(
        err.to_string().contains("panicked"),
        "unexpected error: {err}"
    );
    assert_eq!(tty.enter_raw_calls, 1);
    assert_eq!(tty.leave_raw_calls, 1);
    assert!(!tty.raw_mode_active);
    assert!(!tty.waker_attached);
}
