//! Shared headless test harness and submodule declarations for interactive controller tests.

mod actions_and_keys;
mod cache_and_search;
#[cfg(unix)]
mod concurrency;
mod lifecycle;
mod preview_and_layout;

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use crate::domain::WalkedBatch;
use crate::matcher::{FzfQueryCompiler, FzfV2Evaluator};
use crate::ports::{
    ActionExecutor, PreviewRequest, PreviewRunner, PreviewSnapshot, ScreenMode, TermEvent,
    TermSize, TerminalBackend,
};
use crate::ranker::TopKRanker;

use super::InteractiveController;

type PollHook = Box<dyn FnMut(usize)>;

struct ScriptedBackend {
    term_size: TermSize,
    steps: VecDeque<io::Result<Option<TermEvent>>>,
    frames: Vec<Vec<u8>>,
    raw_mode_active: bool,
    enter_raw_calls: usize,
    leave_raw_calls: usize,
    suspend_calls: usize,
    resume_calls: usize,
    screen_mode: ScreenMode,
    allocated_rows: u16,
    adaptive_row_calls: Vec<u16>,
    poll_count: usize,
    on_poll: Option<PollHook>,
}

impl ScriptedBackend {
    fn from_events(cols: u16, rows: u16, events: impl IntoIterator<Item = TermEvent>) -> Self {
        Self::from_steps(cols, rows, events.into_iter().map(|e| Ok(Some(e))))
    }

    fn from_steps(
        cols: u16,
        rows: u16,
        steps: impl IntoIterator<Item = io::Result<Option<TermEvent>>>,
    ) -> Self {
        Self {
            term_size: TermSize { cols, rows },
            steps: steps.into_iter().collect(),
            frames: Vec::new(),
            raw_mode_active: false,
            enter_raw_calls: 0,
            leave_raw_calls: 0,
            suspend_calls: 0,
            resume_calls: 0,
            screen_mode: ScreenMode::Alternate,
            allocated_rows: rows,
            adaptive_row_calls: Vec::new(),
            poll_count: 0,
            on_poll: None,
        }
    }

    fn with_poll_hook(mut self, hook: impl FnMut(usize) + 'static) -> Self {
        self.on_poll = Some(Box::new(hook));
        self
    }

    fn sync_rows(&mut self) {
        let cap = self.term_size.rows.max(1);
        match self.screen_mode {
            ScreenMode::Alternate => self.allocated_rows = self.term_size.rows,
            ScreenMode::Inline { min_rows, .. } => {
                let upper = self.screen_mode.resolved_max_rows(cap).min(cap).max(1);
                let lower = min_rows.min(upper).max(1);
                self.allocated_rows = if self.screen_mode.is_adaptive() && self.allocated_rows > 0 {
                    self.allocated_rows.clamp(lower, upper)
                } else {
                    upper
                };
            }
        }
    }
}

impl TerminalBackend for ScriptedBackend {
    fn set_screen_mode(&mut self, mode: ScreenMode) {
        self.screen_mode = mode;
        let cap = self.term_size.rows.max(1);
        self.allocated_rows = mode.resolved_max_rows(cap).min(cap).max(1);
    }

    fn effective_rows(&self) -> u16 {
        match self.screen_mode {
            ScreenMode::Alternate => self.term_size.rows,
            ScreenMode::Inline { .. } => self.allocated_rows.min(self.term_size.rows.max(1)).max(1),
        }
    }

    fn set_adaptive_rows(&mut self, rows: u16) -> io::Result<()> {
        self.adaptive_row_calls.push(rows);
        if let ScreenMode::Inline { min_rows, .. } = self.screen_mode {
            if self.screen_mode.is_adaptive() {
                let cap = self.term_size.rows.max(1);
                let upper = self.screen_mode.resolved_max_rows(cap).min(cap).max(1);
                let lower = min_rows.min(upper).max(1);
                self.allocated_rows = rows.clamp(lower, upper);
            }
        }
        Ok(())
    }

    fn enter_raw_mode(&mut self) -> io::Result<()> {
        self.enter_raw_calls += 1;
        self.raw_mode_active = true;
        self.sync_rows();
        Ok(())
    }

    fn leave_raw_mode(&mut self) -> io::Result<()> {
        self.leave_raw_calls += 1;
        self.raw_mode_active = false;
        Ok(())
    }

    fn suspend_for_command(&mut self) -> io::Result<()> {
        self.suspend_calls += 1;
        self.leave_raw_mode()
    }

    fn resume_after_command(&mut self) -> io::Result<()> {
        self.resume_calls += 1;
        self.enter_raw_mode()
    }

    fn size(&self) -> TermSize {
        self.term_size
    }

    fn poll_event(&mut self, _timeout_ms: i32) -> io::Result<Option<TermEvent>> {
        self.poll_count += 1;
        if let Some(ref mut hook) = self.on_poll {
            hook(self.poll_count);
        }
        match self.steps.pop_front() {
            Some(Ok(Some(TermEvent::Resize(sz)))) => {
                self.term_size = sz;
                self.sync_rows();
                Ok(Some(TermEvent::Resize(sz)))
            }
            Some(step) => step,
            None => Ok(None),
        }
    }

    fn write_frame(&mut self, frame: &[u8]) -> io::Result<()> {
        self.frames.push(frame.to_vec());
        Ok(())
    }
}

struct SharedPreviewState {
    submitted: Vec<PreviewRequest>,
    cancel_count: usize,
    snapshots: VecDeque<PreviewSnapshot>,
}

struct RecordingPreviewRunner {
    shared: Arc<Mutex<SharedPreviewState>>,
}

impl RecordingPreviewRunner {
    fn new(
        snapshots: impl IntoIterator<Item = PreviewSnapshot>,
    ) -> (Self, Arc<Mutex<SharedPreviewState>>) {
        let shared = Arc::new(Mutex::new(SharedPreviewState {
            submitted: Vec::new(),
            cancel_count: 0,
            snapshots: snapshots.into_iter().collect(),
        }));
        (
            Self {
                shared: Arc::clone(&shared),
            },
            shared,
        )
    }
}

impl PreviewRunner for RecordingPreviewRunner {
    fn submit(&mut self, req: PreviewRequest) {
        self.shared.lock().unwrap().submitted.push(req);
    }

    fn cancel(&mut self) {
        self.shared.lock().unwrap().cancel_count += 1;
    }

    fn poll_update(&mut self) -> Option<PreviewSnapshot> {
        self.shared.lock().unwrap().snapshots.pop_front()
    }
}

type BecomeCheck = Box<dyn Fn(&str) + Send + Sync>;

struct RecordingExecutor {
    events: Mutex<Vec<String>>,
    reload_batches: Mutex<VecDeque<Vec<WalkedBatch>>>,
    cancel_reloads_calls: AtomicUsize,
    on_become: Mutex<Option<BecomeCheck>>,
}

impl RecordingExecutor {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(Vec::new()),
            reload_batches: Mutex::new(VecDeque::new()),
            cancel_reloads_calls: AtomicUsize::new(0),
            on_become: Mutex::new(None),
        })
    }

    fn push_reload(&self, batches: Vec<WalkedBatch>) {
        self.reload_batches.lock().unwrap().push_back(batches);
    }

    fn recorded(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }

    fn cancel_reloads_count(&self) -> usize {
        self.cancel_reloads_calls.load(Ordering::SeqCst)
    }

    fn set_on_become(&self, f: impl Fn(&str) + Send + Sync + 'static) {
        *self.on_become.lock().unwrap() = Some(Box::new(f));
    }
}

impl ActionExecutor for RecordingExecutor {
    fn execute_foreground(&self, cmd: &str) -> io::Result<i32> {
        self.events.lock().unwrap().push(format!("fg:{cmd}"));
        Ok(0)
    }

    fn execute_silent(&self, cmd: &str) -> io::Result<i32> {
        self.events.lock().unwrap().push(format!("silent:{cmd}"));
        Ok(0)
    }

    fn exec_become(&self, cmd: &str) -> io::Result<()> {
        if let Some(ref f) = *self.on_become.lock().unwrap() {
            f(cmd);
        }
        self.events.lock().unwrap().push(format!("become:{cmd}"));
        Ok(())
    }

    fn spawn_reload(
        &self,
        cmd: &str,
        _delimiter: u8,
        cancel: Arc<AtomicBool>,
    ) -> io::Result<mpsc::Receiver<WalkedBatch>> {
        self.events.lock().unwrap().push(format!("reload:{cmd}"));
        let (tx, rx) = mpsc::channel();
        if let Some(batches) = self.reload_batches.lock().unwrap().pop_front() {
            for batch in batches {
                if cancel.load(Ordering::Acquire) || tx.send(batch).is_err() {
                    break;
                }
            }
        }
        Ok(rx)
    }

    fn cancel_reloads(&self) {
        self.cancel_reloads_calls.fetch_add(1, Ordering::SeqCst);
    }
}

fn make_controller() -> InteractiveController {
    InteractiveController::new(
        Arc::new(FzfQueryCompiler),
        Arc::new(FzfV2Evaluator),
        Arc::new(TopKRanker),
    )
}

fn make_batch(lines: &[&str]) -> WalkedBatch {
    let mut batch = WalkedBatch::with_capacity(64, lines.len());
    for line in lines {
        let off = batch.slab.len() as u32;
        batch.slab.extend_from_slice(line.as_bytes());
        batch.spans.push((off, line.len() as u32));
    }
    batch
}

fn make_static_state(
    bytes: Vec<u8>,
    query: &str,
    term_size: TermSize,
    search_cfg: &crate::domain::SearchConfig,
    ui_cfg: &crate::domain::InteractiveConfig,
) -> super::state::SessionState {
    use crate::ports::QueryCompiler;
    let (snapshot, header_lines) = crate::ingest::CorpusArena::from_bytes(bytes).into_snapshot(
        search_cfg.delimiter,
        search_cfg.header_lines,
        0,
    );
    let tiebreaks = search_cfg.effective_tiebreaks(ui_cfg.explicit_tiebreak);
    let search = super::search::SearchCore::new(
        Arc::new(FzfQueryCompiler),
        Arc::new(FzfV2Evaluator),
        Arc::new(TopKRanker),
        search_cfg.clone(),
        tiebreaks,
        1,
    );
    let plan = FzfQueryCompiler.compile(query, search_cfg);
    let mut state = super::state::SessionState::new(
        super::state::InitialInput {
            snapshot,
            header_lines,
            rx: None,
            cancel: Arc::new(AtomicBool::new(false)),
        },
        search,
        plan,
        term_size,
        ui_cfg,
    );
    state.query = query.to_string();
    state.cursor_byte = state.query.len();
    state
}
