use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use crate::domain::{
    BindAction, BindEvent, InteractiveConfig, KeyBinding, PreviewSpec, PreviewWindowSpec,
    SearchConfig,
};
use crate::ingest::CorpusArena;
use crate::matcher::{FzfQueryCompiler, FzfV2Evaluator};
use crate::ports::{ActionExecutor, KeyCode, QueryCompiler, TermEvent, TermSize};

use super::super::query::{index_static_corpus, recompute_matches};
use super::super::state::{InitialInput, SessionCtx, SessionState};
use super::super::InteractiveOutcome;
use super::{
    make_batch, make_controller, RecordingExecutor, RecordingPreviewRunner, ScriptedBackend,
};

#[test]
fn select_1_and_exit_0_fire_once_before_raw_mode_and_never_mid_typing() {
    let ui_both = InteractiveConfig {
        select_1: true,
        exit_0: true,
        ..Default::default()
    };

    // Single item exits before entering raw mode.
    let mut ctrl = make_controller();
    let mut tty = ScriptedBackend::from_events(80, 24, []);
    let out = ctrl
        .run_static(
            &mut tty,
            CorpusArena::from_bytes(b"only_item\n".to_vec()),
            &SearchConfig::default(),
            &ui_both,
        )
        .unwrap();
    assert_eq!(
        out,
        InteractiveOutcome::Selected(vec![b"only_item".to_vec()])
    );
    assert_eq!(tty.enter_raw_calls, 0);

    // Empty corpus exits with NoMatch before entering raw mode.
    let mut tty0 = ScriptedBackend::from_events(80, 24, []);
    let out0 = ctrl
        .run_static(
            &mut tty0,
            CorpusArena::from_bytes(Vec::new()),
            &SearchConfig::default(),
            &ui_both,
        )
        .unwrap();
    assert_eq!(out0, InteractiveOutcome::NoMatch);
    assert_eq!(tty0.enter_raw_calls, 0);

    // Multiple items enter interactive mode and never auto-exit while narrowing to 1 or 0 matches.
    let mut tty_multi = ScriptedBackend::from_events(
        80,
        24,
        [
            TermEvent::Key(KeyCode::Char('b')),
            TermEvent::Key(KeyCode::Char('z')),
            TermEvent::Key(KeyCode::Backspace),
            TermEvent::Key(KeyCode::Enter),
        ],
    );
    let out_multi = ctrl
        .run_static(
            &mut tty_multi,
            CorpusArena::from_bytes(b"alpha\nbeta\ngamma\n".to_vec()),
            &SearchConfig::default(),
            &ui_both,
        )
        .unwrap();
    assert_eq!(tty_multi.enter_raw_calls, 1);
    assert_eq!(
        out_multi,
        InteractiveOutcome::Selected(vec![b"beta".to_vec()])
    );

    // A start binding disables pre-raw-mode auto-exit.
    let mut ui_with_start = ui_both.clone();
    ui_with_start.bindings.push(KeyBinding {
        event: BindEvent::Start,
        actions: vec![BindAction::ChangePrompt("started> ".to_string())],
    });
    let mut tty_start = ScriptedBackend::from_events(80, 24, [TermEvent::Key(KeyCode::Esc)]);
    let out_start = ctrl
        .run_static(
            &mut tty_start,
            CorpusArena::from_bytes(b"only_item\n".to_vec()),
            &SearchConfig::default(),
            &ui_with_start,
        )
        .unwrap();
    assert_eq!(tty_start.enter_raw_calls, 1);
    assert_eq!(out_start, InteractiveOutcome::Aborted);

    // Reloading down to 1 item after entering raw mode does not trigger auto-exit.
    let exec = RecordingExecutor::new();
    exec.push_reload(vec![make_batch(&["single_reloaded"])]);
    let mut ctrl_reload =
        make_controller().with_action_executor(Arc::clone(&exec) as Arc<dyn ActionExecutor>);
    let ui_reload = InteractiveConfig {
        select_1: true,
        exit_0: true,
        bindings: vec![KeyBinding {
            event: BindEvent::Key(KeyCode::CtrlR),
            actions: vec![BindAction::Reload("gen".to_string())],
        }],
        ..Default::default()
    };
    let mut tty_reload = ScriptedBackend::from_events(
        80,
        24,
        [TermEvent::Key(KeyCode::CtrlR), TermEvent::Key(KeyCode::Esc)],
    );
    let out_reload = ctrl_reload
        .run_static(
            &mut tty_reload,
            CorpusArena::from_bytes(b"one\ntwo\n".to_vec()),
            &SearchConfig::default(),
            &ui_reload,
        )
        .unwrap();
    assert_eq!(out_reload, InteractiveOutcome::Aborted);
}

#[test]
fn run_streaming_lazy_skips_backend_open_on_auto_exit_and_opens_early_on_multiple_matches() {
    let exec = RecordingExecutor::new();
    let mut ctrl =
        make_controller().with_action_executor(Arc::clone(&exec) as Arc<dyn ActionExecutor>);

    // Single matching item under -1 and initial query settles without calling open_backend.
    let (tx, rx) = mpsc::channel();
    tx.send(make_batch(&["alpha", "beta", "gamma"])).unwrap();
    drop(tx);
    let cancel = Arc::new(AtomicBool::new(false));
    let opened = Arc::new(AtomicBool::new(false));
    let opened_ref = Arc::clone(&opened);
    let ui_s1 = InteractiveConfig {
        select_1: true,
        initial_query: "beta".to_string(),
        ..Default::default()
    };
    let out = ctrl
        .run_streaming_lazy(
            || {
                opened_ref.store(true, Ordering::SeqCst);
                Ok(Box::new(ScriptedBackend::from_events(80, 24, [])))
            },
            rx,
            Arc::clone(&cancel),
            &SearchConfig::default(),
            &ui_s1,
        )
        .unwrap();
    assert_eq!(out, InteractiveOutcome::Selected(vec![b"beta".to_vec()]));
    assert!(!opened.load(Ordering::SeqCst));
    assert!(cancel.load(Ordering::Relaxed));
    assert_eq!(ctrl.last_query, "beta");
    assert_eq!(exec.cancel_reloads_count(), 1);

    // Zero items under -0 settles with NoMatch without calling open_backend.
    let (tx0, rx0) = mpsc::channel();
    drop(tx0);
    let opened0 = Arc::new(AtomicBool::new(false));
    let opened0_ref = Arc::clone(&opened0);
    let ui_e0 = InteractiveConfig {
        exit_0: true,
        ..Default::default()
    };
    let out0 = ctrl
        .run_streaming_lazy(
            || {
                opened0_ref.store(true, Ordering::SeqCst);
                Ok(Box::new(ScriptedBackend::from_events(80, 24, [])))
            },
            rx0,
            Arc::new(AtomicBool::new(false)),
            &SearchConfig::default(),
            &ui_e0,
        )
        .unwrap();
    assert_eq!(out0, InteractiveOutcome::NoMatch);
    assert!(!opened0.load(Ordering::SeqCst));

    // When > 1 match arrives while stream stays open, pre-drain stops immediately and opens backend.
    let (tx2, rx2) = mpsc::channel();
    tx2.send(make_batch(&["first", "second"])).unwrap();
    let opened2 = Arc::new(AtomicBool::new(false));
    let opened2_ref = Arc::clone(&opened2);
    let ui_both = InteractiveConfig {
        select_1: true,
        exit_0: true,
        ..Default::default()
    };
    let out2 = ctrl
        .run_streaming_lazy(
            || {
                opened2_ref.store(true, Ordering::SeqCst);
                Ok(Box::new(ScriptedBackend::from_events(
                    80,
                    24,
                    [TermEvent::Key(KeyCode::Enter)],
                )))
            },
            rx2,
            Arc::new(AtomicBool::new(false)),
            &SearchConfig::default(),
            &ui_both,
        )
        .unwrap();
    drop(tx2);
    assert!(opened2.load(Ordering::SeqCst));
    assert_eq!(out2, InteractiveOutcome::Selected(vec![b"first".to_vec()]));

    // Error from open_backend cancels stream and reloads.
    let (tx3, rx3) = mpsc::channel();
    tx3.send(make_batch(&["a", "b"])).unwrap();
    drop(tx3);
    let cancel3 = Arc::new(AtomicBool::new(false));
    let prev_cancels = exec.cancel_reloads_count();
    let err = ctrl
        .run_streaming_lazy(
            || Err(io::Error::other("no tty")),
            rx3,
            Arc::clone(&cancel3),
            &SearchConfig::default(),
            &ui_both,
        )
        .unwrap_err();
    assert_eq!(err.to_string(), "no tty");
    assert!(cancel3.load(Ordering::Relaxed));
    assert_eq!(exec.cancel_reloads_count(), prev_cancels + 1);
}

#[test]
fn reactive_events_respect_stream_readiness_and_fire_result_unconditionally() {
    let exec = RecordingExecutor::new();
    let mut ctrl =
        make_controller().with_action_executor(Arc::clone(&exec) as Arc<dyn ActionExecutor>);

    let ui_cfg = InteractiveConfig {
        bindings: vec![
            KeyBinding {
                event: BindEvent::Result,
                actions: vec![BindAction::ExecuteSilent("result:{q}".to_string())],
            },
            KeyBinding {
                event: BindEvent::Zero,
                actions: vec![BindAction::ExecuteSilent("zero:{q}".to_string())],
            },
            KeyBinding {
                event: BindEvent::One,
                actions: vec![BindAction::ExecuteSilent("one:{q}".to_string())],
            },
        ],
        ..Default::default()
    };

    let (tx, rx) = mpsc::channel();
    let tx_slot = Arc::new(Mutex::new(Some(tx)));
    let tx_hook = Arc::clone(&tx_slot);

    let mut tty = ScriptedBackend::from_steps(
        80,
        24,
        [
            Ok(None),
            Ok(None),
            Ok(Some(TermEvent::Key(KeyCode::Char('z')))),
            Ok(Some(TermEvent::Key(KeyCode::Char('z')))),
            Ok(Some(TermEvent::Key(KeyCode::Esc))),
        ],
    )
    .with_poll_hook(move |poll_n| {
        if poll_n == 1 {
            if let Some(ref sender) = *tx_hook.lock().unwrap() {
                sender.send(make_batch(&["alpha"])).unwrap();
            }
        } else if poll_n == 2 {
            tx_hook.lock().unwrap().take();
        }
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
    assert_eq!(out, InteractiveOutcome::Aborted);

    assert_eq!(
        exec.recorded(),
        vec![
            "silent:result:''",
            "silent:result:''",
            "silent:one:''",
            "silent:result:'z'",
            "silent:zero:'z'",
            "silent:result:'zz'",
            "silent:zero:'zz'",
        ]
    );
}

#[test]
fn equivalent_refinement_rescores_when_plan_differs_and_skips_when_plan_identical() {
    let corpus = CorpusArena::from_bytes(b"ab\na_b\n".to_vec());
    let search_cfg = SearchConfig::default();
    let ui_cfg = InteractiveConfig::default();
    let ctx = SessionCtx::new(&search_cfg, &ui_cfg);
    let compiler = FzfQueryCompiler;
    let evaluator = FzfV2Evaluator;

    let (all_spans, header_lines) = index_static_corpus(&corpus, &search_cfg);
    let input = InitialInput {
        arena: corpus,
        all_spans,
        header_lines,
        rx: None,
        stream_done: true,
        cancel: Arc::new(AtomicBool::new(false)),
    };
    let initial_plan = compiler.compile("a", &search_cfg);
    let mut state = SessionState::new(
        input,
        initial_plan,
        TermSize { cols: 80, rows: 24 },
        &ui_cfg,
    );
    let mut cache_hits = 0usize;
    recompute_matches(&mut state, &compiler, &evaluator, &ctx, &mut cache_hits);
    let score_single = state.matches[0].score;
    assert!(score_single > 0);

    // Transition "a" -> "a a": equivalent match sets, distinct plans with doubled scores.
    state.prev_match_spans = state.matches.iter().map(|m| m.span()).collect();
    let plan_double = compiler.compile("a a", &search_cfg);
    let old_plan = std::mem::replace(&mut state.current_plan, plan_double);
    state.prev_plan = Some(old_plan);
    recompute_matches(&mut state, &compiler, &evaluator, &ctx, &mut cache_hits);
    assert_eq!(cache_hits, 1);
    assert_eq!(state.matches[0].score, score_single * 2);

    // Transition "a a" -> "a a ": identical compiled plans skip rescoring as a cache hit.
    state.prev_match_spans = state.matches.iter().map(|m| m.span()).collect();
    let plan_same = compiler.compile("a a ", &search_cfg);
    let old_plan2 = std::mem::replace(&mut state.current_plan, plan_same);
    state.prev_plan = Some(old_plan2);
    recompute_matches(&mut state, &compiler, &evaluator, &ctx, &mut cache_hits);
    assert_eq!(cache_hits, 2);
    assert_eq!(state.matches[0].score, score_single * 2);
}

#[test]
fn raii_cleanup_runs_on_poll_error_and_become_unlinks_temp_files_first() {
    let exec = RecordingExecutor::new();
    let (runner, shared_pv) = RecordingPreviewRunner::new([]);
    let mut ctrl = make_controller()
        .with_preview_runner(Box::new(runner))
        .with_action_executor(Arc::clone(&exec) as Arc<dyn ActionExecutor>);
    let ui_cfg = InteractiveConfig {
        preview: Some(PreviewSpec {
            command: "cat {}".to_string(),
            window: PreviewWindowSpec::default(),
        }),
        ..Default::default()
    };
    let (_tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let mut tty_err = ScriptedBackend::from_steps(80, 20, [Err(io::Error::other("poll failure"))]);
    let err = ctrl
        .run_streaming(
            &mut tty_err,
            rx,
            Arc::clone(&cancel),
            &SearchConfig::default(),
            &ui_cfg,
        )
        .unwrap_err();
    assert_eq!(err.to_string(), "poll failure");
    assert_eq!(tty_err.enter_raw_calls, 1);
    assert_eq!(tty_err.leave_raw_calls, 1);
    assert!(!tty_err.raw_mode_active);
    assert!(cancel.load(Ordering::Relaxed));
    assert!(shared_pv.lock().unwrap().cancel_count >= 1);
    assert_eq!(exec.cancel_reloads_count(), 1);

    // Become cancels preview + reloads, leaves raw mode, and unlinks preview temp files before exec.
    let exec_b = RecordingExecutor::new();
    let (runner_b, shared_pv_b) = RecordingPreviewRunner::new([]);
    let shared_pv_check = Arc::clone(&shared_pv_b);
    let exec_b_check = Arc::clone(&exec_b);
    let temp_existed_before_become = Arc::new(AtomicBool::new(false));
    let temp_gone_at_become = Arc::new(AtomicBool::new(false));
    let temp_gone_flag = Arc::clone(&temp_gone_at_become);

    exec_b.set_on_become(move |_cmd| {
        assert!(shared_pv_check.lock().unwrap().cancel_count >= 1);
        assert!(exec_b_check.cancel_reloads_count() >= 1);
        let pv_cmd = shared_pv_check.lock().unwrap().submitted[0].command.clone();
        let path_str = pv_cmd
            .strip_prefix("cat '")
            .and_then(|s| s.strip_suffix('\''))
            .expect("quoted temp file path");
        temp_gone_flag.store(!PathBuf::from(path_str).exists(), Ordering::SeqCst);
    });

    let mut ctrl_b = make_controller()
        .with_preview_runner(Box::new(runner_b))
        .with_action_executor(Arc::clone(&exec_b) as Arc<dyn ActionExecutor>);
    let ui_become = InteractiveConfig {
        preview: Some(PreviewSpec {
            command: "cat {f}".to_string(),
            window: PreviewWindowSpec::default(),
        }),
        bindings: vec![KeyBinding {
            event: BindEvent::Key(KeyCode::CtrlB),
            actions: vec![BindAction::Become("echo {}".to_string())],
        }],
        ..Default::default()
    };

    let pv_for_hook = Arc::clone(&shared_pv_b);
    let existed_flag = Arc::clone(&temp_existed_before_become);
    let mut tty_b = ScriptedBackend::from_events(80, 20, [TermEvent::Key(KeyCode::CtrlB)])
        .with_poll_hook(move |poll_n| {
            if poll_n == 1 {
                let pv_cmd = pv_for_hook.lock().unwrap().submitted[0].command.clone();
                if let Some(path_str) = pv_cmd
                    .strip_prefix("cat '")
                    .and_then(|s| s.strip_suffix('\''))
                {
                    existed_flag.store(PathBuf::from(path_str).exists(), Ordering::SeqCst);
                }
            }
        });

    let out_b = ctrl_b
        .run_static(
            &mut tty_b,
            CorpusArena::from_bytes(b"alpha\n".to_vec()),
            &SearchConfig::default(),
            &ui_become,
        )
        .unwrap();
    assert_eq!(out_b, InteractiveOutcome::Aborted);
    assert!(temp_existed_before_become.load(Ordering::SeqCst));
    assert!(temp_gone_at_become.load(Ordering::SeqCst));
    assert_eq!(tty_b.leave_raw_calls, 1);
    assert!(!tty_b.raw_mode_active);
}
