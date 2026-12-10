use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::domain::{
    BindAction, BindEvent, BorderStyle, HeightSpec, InteractiveConfig, KeyBinding, PreviewPosition,
    PreviewSpec, PreviewWindowSpec, SearchConfig,
};
use crate::ingest::CorpusArena;
use crate::matcher::{FzfQueryCompiler, FzfV2Evaluator};
use crate::ports::{
    ActionExecutor, KeyCode, PreviewSnapshot, QueryCompiler, ScreenMode, TermEvent, TermSize,
    TerminalBackend,
};

use super::super::preview_sync::{preview_max_scroll, preview_template_deps, PreviewDeps};
use super::super::query::{index_static_corpus, recompute_matches};
use super::super::state::{
    compute_frame_geometry, resolve_screen_mode, update_adaptive_height, InitialInput, SessionCtx,
    SessionState,
};
use super::{make_controller, RecordingExecutor, RecordingPreviewRunner, ScriptedBackend};

#[test]
fn preview_scroll_monotonic_overflow_safe_hidden_guard_and_follow_override() {
    let search_cfg = SearchConfig::default();
    let ui_cfg = InteractiveConfig {
        preview: Some(PreviewSpec {
            command: "cat {}".to_string(),
            window: PreviewWindowSpec {
                position: PreviewPosition::Right,
                size_percent: 50,
                follow: true,
                ..Default::default()
            },
        }),
        ..Default::default()
    };
    let ctx = SessionCtx::new(&search_cfg, &ui_cfg);
    let (runner, shared_preview) = RecordingPreviewRunner::new([
        PreviewSnapshot {
            generation: 1,
            lines: (0..30).map(|i| format!("line {i}").into_bytes()).collect(),
            running: true,
        },
        PreviewSnapshot {
            generation: 1,
            lines: (0..40).map(|i| format!("line {i}").into_bytes()).collect(),
            running: true,
        },
        PreviewSnapshot {
            generation: 1,
            lines: (0..50).map(|i| format!("line {i}").into_bytes()).collect(),
            running: false,
        },
    ]);
    let mut ctrl = make_controller().with_preview_runner(Box::new(runner));
    let corpus = CorpusArena::from_bytes(b"alpha\n".to_vec());
    let (all_spans, header_lines) = index_static_corpus(&corpus, &search_cfg);
    let mut state = SessionState::new(
        InitialInput {
            arena: corpus,
            all_spans,
            header_lines,
            rx: None,
            stream_done: true,
            cancel: Arc::new(AtomicBool::new(false)),
        },
        FzfQueryCompiler.compile("", &search_cfg),
        TermSize { cols: 80, rows: 12 },
        &ui_cfg,
    );
    let mut hits = 0usize;
    recompute_matches(
        &mut state,
        &FzfQueryCompiler,
        &FzfV2Evaluator,
        &ctx,
        &mut hits,
    );

    let preview_rows = 10usize;
    assert_eq!(preview_max_scroll(30, preview_rows), 20);

    let rest: Vec<PreviewSnapshot> = {
        let mut g = shared_preview.lock().unwrap();
        let first = g.snapshots.pop_front().unwrap();
        let tail: Vec<_> = g.snapshots.drain(..).collect();
        g.snapshots.push_back(first);
        tail
    };
    ctrl.sync_preview(&mut state, &ctx, preview_rows);
    assert_eq!(state.preview_scroll, 20);
    assert!(!state.preview_user_scrolled);

    // Manual scroll up pauses follow mode.
    ctrl.apply_preview_action(&BindAction::PreviewUp(3), &mut state, &ctx, preview_rows);
    assert_eq!(state.preview_scroll, 17);
    assert!(state.preview_user_scrolled);

    // Delivering snapshot 2 (40 lines) preserves manual scroll offset 17.
    shared_preview
        .lock()
        .unwrap()
        .snapshots
        .push_back(rest[0].clone());
    ctrl.sync_preview(&mut state, &ctx, preview_rows);
    assert_eq!(state.preview_scroll, 17);

    // Monotonic downward scrolling stops at max_scroll (30) without jumping back.
    let mut prev_scroll = state.preview_scroll;
    for action in [
        BindAction::PreviewDown(1),
        BindAction::PreviewHalfPageDown,
        BindAction::PreviewPageDown,
        BindAction::PreviewDown(10),
        BindAction::PreviewPageDown,
        BindAction::PreviewBottom,
        BindAction::PreviewDown(1),
    ] {
        ctrl.apply_preview_action(&action, &mut state, &ctx, preview_rows);
        assert!(state.preview_scroll >= prev_scroll);
        assert!(state.preview_scroll <= 30);
        prev_scroll = state.preview_scroll;
    }
    assert_eq!(state.preview_scroll, 30);
    assert!(!state.preview_user_scrolled);

    // Delivering snapshot 3 (50 lines) resumes follow mode to 40.
    shared_preview
        .lock()
        .unwrap()
        .snapshots
        .push_back(rest[1].clone());
    ctrl.sync_preview(&mut state, &ctx, preview_rows);
    assert_eq!(state.preview_scroll, 40);

    // Overflow safety on usize::MAX scroll offset.
    state.preview_scroll = usize::MAX;
    ctrl.apply_preview_action(&BindAction::PreviewDown(1), &mut state, &ctx, preview_rows);
    assert_eq!(state.preview_scroll, 40);

    // Hidden preview ignores scroll actions without mutating scroll or dirty flag.
    state.preview_hidden = true;
    state.preview_scroll = 12;
    state.dirty = false;
    ctrl.apply_preview_action(&BindAction::PreviewDown(5), &mut state, &ctx, preview_rows);
    ctrl.apply_preview_action(&BindAction::PreviewBottom, &mut state, &ctx, preview_rows);
    assert_eq!(state.preview_scroll, 12);
    assert!(!state.dirty);
}

#[test]
fn preview_sync_avoids_respawn_without_query_placeholder_and_runs_on_zero_matches_with_query() {
    assert_eq!(
        preview_template_deps("cat {}"),
        PreviewDeps {
            uses_query: false,
            uses_selected: false,
        }
    );
    assert_eq!(
        preview_template_deps("rg {q} {}"),
        PreviewDeps {
            uses_query: true,
            uses_selected: false,
        }
    );
    assert_eq!(
        preview_template_deps("echo {+f} \\{q}"),
        PreviewDeps {
            uses_query: false,
            uses_selected: true,
        }
    );

    // Without {q}, typing while item 0 remains focused does not respawn preview.
    let (runner1, shared1) = RecordingPreviewRunner::new([PreviewSnapshot {
        generation: 1,
        lines: (0..20).map(|i| format!("pv {i}").into_bytes()).collect(),
        running: false,
    }]);
    let mut ctrl1 = make_controller().with_preview_runner(Box::new(runner1));
    let ui_no_q = InteractiveConfig {
        preview: Some(PreviewSpec {
            command: "cat {}".to_string(),
            window: PreviewWindowSpec::default(),
        }),
        ..Default::default()
    };
    let mut tty1 = ScriptedBackend::from_events(
        80,
        14,
        [
            TermEvent::Key(KeyCode::ShiftDown),
            TermEvent::Key(KeyCode::Char('a')),
            TermEvent::Key(KeyCode::Char('l')),
            TermEvent::Key(KeyCode::Esc),
        ],
    );
    ctrl1
        .run_static(
            &mut tty1,
            CorpusArena::from_bytes(b"alpha\nbeta\n".to_vec()),
            &SearchConfig::default(),
            &ui_no_q,
        )
        .unwrap();
    assert_eq!(shared1.lock().unwrap().submitted.len(), 1);
    assert_eq!(shared1.lock().unwrap().submitted[0].command, "cat 'alpha'");

    // With {q}, preview runs even when matches become empty.
    let (runner2, shared2) = RecordingPreviewRunner::new([]);
    let mut ctrl2 = make_controller().with_preview_runner(Box::new(runner2));
    let ui_with_q = InteractiveConfig {
        preview: Some(PreviewSpec {
            command: "echo {q}".to_string(),
            window: PreviewWindowSpec::default(),
        }),
        ..Default::default()
    };
    let mut tty2 = ScriptedBackend::from_events(
        80,
        14,
        [
            TermEvent::Key(KeyCode::Char('z')),
            TermEvent::Key(KeyCode::Char('z')),
            TermEvent::Key(KeyCode::Esc),
        ],
    );
    ctrl2
        .run_static(
            &mut tty2,
            CorpusArena::from_bytes(b"alpha\n".to_vec()),
            &SearchConfig::default(),
            &ui_with_q,
        )
        .unwrap();
    let cmds: Vec<String> = shared2
        .lock()
        .unwrap()
        .submitted
        .iter()
        .map(|r| r.command.clone())
        .collect();
    assert_eq!(cmds, vec!["echo ''", "echo 'z'", "echo 'zz'"]);

    // With {+} and --multi, preview runs on 0 matches while selections exist, then blanks once cleared.
    let (runner3, shared3) = RecordingPreviewRunner::new([]);
    let mut ctrl3 = make_controller().with_preview_runner(Box::new(runner3));
    let ui_multi_pv = InteractiveConfig {
        multi: true,
        preview: Some(PreviewSpec {
            command: "echo {+}".to_string(),
            window: PreviewWindowSpec::default(),
        }),
        bindings: vec![KeyBinding {
            event: BindEvent::Key(KeyCode::CtrlX),
            actions: vec![BindAction::ClearSelection],
        }],
        ..Default::default()
    };
    let mut tty3 = ScriptedBackend::from_events(
        80,
        14,
        [
            TermEvent::Key(KeyCode::Tab),
            TermEvent::Key(KeyCode::Char('z')),
            TermEvent::Key(KeyCode::Char('z')),
            TermEvent::Key(KeyCode::CtrlX),
            TermEvent::Key(KeyCode::Esc),
        ],
    );
    ctrl3
        .run_static(
            &mut tty3,
            CorpusArena::from_bytes(b"alpha\n".to_vec()),
            &SearchConfig::default(),
            &ui_multi_pv,
        )
        .unwrap();
    let cmds3: Vec<String> = shared3
        .lock()
        .unwrap()
        .submitted
        .iter()
        .map(|r| r.command.clone())
        .collect();
    assert_eq!(cmds3, vec!["echo 'alpha'", "echo 'alpha'", "echo 'alpha'"]);
    assert_eq!(shared3.lock().unwrap().cancel_count, 2);
}

#[test]
fn adaptive_height_vertical_preview_math_and_resize_or_execute_resync() {
    let search_cfg = SearchConfig::default();
    let corpus_bytes = b"one\ntwo\n".to_vec();

    let ui_pct = InteractiveConfig {
        height: HeightSpec::AdaptiveFixed(20),
        preview: Some(PreviewSpec {
            command: "cat {}".to_string(),
            window: PreviewWindowSpec {
                position: PreviewPosition::Down,
                size_percent: 50,
                size_fixed: None,
                border: BorderStyle::Rounded,
                ..Default::default()
            },
        }),
        ..Default::default()
    };
    assert_eq!(
        resolve_screen_mode(30, &ui_pct),
        ScreenMode::Inline {
            height: HeightSpec::AdaptiveFixed(20),
            min_height: 10,
            min_rows: 2,
        }
    );

    let mut tty_pct = ScriptedBackend::from_events(80, 30, []);
    tty_pct.set_screen_mode(resolve_screen_mode(30, &ui_pct));
    let corpus = CorpusArena::from_bytes(corpus_bytes.clone());
    let (all_spans, header_lines) = index_static_corpus(&corpus, &search_cfg);
    let mut state = SessionState::new(
        InitialInput {
            arena: corpus,
            all_spans,
            header_lines,
            rx: None,
            stream_done: true,
            cancel: Arc::new(AtomicBool::new(false)),
        },
        FzfQueryCompiler.compile("", &search_cfg),
        TermSize { cols: 80, rows: 30 },
        &ui_pct,
    );
    let ctx = SessionCtx::new(&search_cfg, &ui_pct);
    let mut hits = 0usize;
    recompute_matches(
        &mut state,
        &FzfQueryCompiler,
        &FzfV2Evaluator,
        &ctx,
        &mut hits,
    );
    update_adaptive_height(&mut state, &mut tty_pct, &ui_pct).unwrap();
    assert_eq!(tty_pct.adaptive_row_calls, vec![8]);
    let geom = compute_frame_geometry(&state, &tty_pct, &ui_pct);
    assert_eq!(geom.list_rows, 2);

    // Fixed down preview with size_fixed = Some(1) and border does not add extra border rows.
    let ui_fixed1 = InteractiveConfig {
        height: HeightSpec::AdaptiveFixed(20),
        preview: Some(PreviewSpec {
            command: "cat {}".to_string(),
            window: PreviewWindowSpec {
                position: PreviewPosition::Down,
                size_fixed: Some(1),
                border: BorderStyle::Rounded,
                ..Default::default()
            },
        }),
        ..Default::default()
    };
    state.last_adaptive_rows = 0;
    tty_pct.adaptive_row_calls.clear();
    update_adaptive_height(&mut state, &mut tty_pct, &ui_fixed1).unwrap();
    assert_eq!(tty_pct.adaptive_row_calls, vec![5]);

    // Fixed down preview with size_fixed = Some(0) adds zero rows.
    let ui_fixed0 = InteractiveConfig {
        height: HeightSpec::AdaptiveFixed(20),
        preview: Some(PreviewSpec {
            command: "cat {}".to_string(),
            window: PreviewWindowSpec {
                position: PreviewPosition::Down,
                size_fixed: Some(0),
                border: BorderStyle::Rounded,
                ..Default::default()
            },
        }),
        ..Default::default()
    };
    state.last_adaptive_rows = 0;
    tty_pct.adaptive_row_calls.clear();
    update_adaptive_height(&mut state, &mut tty_pct, &ui_fixed0).unwrap();
    assert_eq!(tty_pct.adaptive_row_calls, vec![4]);

    // Resize and foreground execute both reset last_adaptive_rows and resync adaptive height.
    let exec = RecordingExecutor::new();
    let mut ctrl =
        make_controller().with_action_executor(Arc::clone(&exec) as Arc<dyn ActionExecutor>);
    let ui_resync = InteractiveConfig {
        height: HeightSpec::AdaptivePercent(50),
        min_height: 2,
        bindings: vec![KeyBinding {
            event: BindEvent::Key(KeyCode::CtrlE),
            actions: vec![BindAction::Execute("echo {}".to_string())],
        }],
        ..Default::default()
    };
    let mut tty_resync = ScriptedBackend::from_events(
        80,
        20,
        [
            TermEvent::Key(KeyCode::CtrlE),
            TermEvent::Resize(TermSize { cols: 80, rows: 6 }),
            TermEvent::Key(KeyCode::Esc),
        ],
    );
    ctrl.run_static(
        &mut tty_resync,
        CorpusArena::from_bytes(corpus_bytes),
        &search_cfg,
        &ui_resync,
    )
    .unwrap();
    assert_eq!(tty_resync.adaptive_row_calls, vec![4, 4, 3]);
    assert_eq!(tty_resync.suspend_calls, 1);
    assert_eq!(tty_resync.resume_calls, 1);
}
