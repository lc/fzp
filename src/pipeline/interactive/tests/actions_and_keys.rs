use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::domain::{
    BindAction, BindEvent, ExpectKey, InteractiveConfig, KeyBinding, LayoutMode, PreviewSpec,
    PreviewWindowSpec, SearchConfig,
};
use crate::ingest::CorpusArena;
use crate::matcher::{FzfQueryCompiler, FzfV2Evaluator};
use crate::ports::{ActionExecutor, KeyCode, PreviewSnapshot, QueryCompiler, TermEvent, TermSize};
use crate::ranker::BucketRanker;

use super::super::query::{
    clamp_viewport, ensure_viewport_ranked, handle_query_edit_key, index_static_corpus,
    recompute_matches,
};
use super::super::state::{InitialInput, SessionCtx, SessionState};
use super::super::InteractiveOutcome;
use super::{make_controller, RecordingExecutor, RecordingPreviewRunner, ScriptedBackend};

#[test]
fn multi_selection_preserved_when_matches_empty_on_enter_accept_and_accept_non_empty() {
    let corpus_bytes = b"alpha\nbeta\ngamma\n".to_vec();

    let ui_multi = InteractiveConfig {
        multi: true,
        layout: LayoutMode::Reverse,
        ..Default::default()
    };
    let mut ctrl = make_controller();
    let mut tty = ScriptedBackend::from_events(
        80,
        24,
        [
            TermEvent::Key(KeyCode::Tab),
            TermEvent::Key(KeyCode::Char('z')),
            TermEvent::Key(KeyCode::Char('z')),
            TermEvent::Key(KeyCode::Char('z')),
            TermEvent::Key(KeyCode::Enter),
        ],
    );
    let out = ctrl
        .run_static(
            &mut tty,
            CorpusArena::from_bytes(corpus_bytes.clone()),
            &SearchConfig::default(),
            &ui_multi,
        )
        .unwrap();
    assert_eq!(out, InteractiveOutcome::Selected(vec![b"alpha".to_vec()]));

    for action in [BindAction::Accept, BindAction::AcceptNonEmpty] {
        let mut ui = ui_multi.clone();
        ui.bindings.push(KeyBinding {
            event: BindEvent::Key(KeyCode::CtrlO),
            actions: vec![action],
        });
        let mut tty_bind = ScriptedBackend::from_events(
            80,
            24,
            [
                TermEvent::Key(KeyCode::Tab),
                TermEvent::Key(KeyCode::Char('z')),
                TermEvent::Key(KeyCode::Char('z')),
                TermEvent::Key(KeyCode::CtrlO),
            ],
        );
        let out_bind = ctrl
            .run_static(
                &mut tty_bind,
                CorpusArena::from_bytes(corpus_bytes.clone()),
                &SearchConfig::default(),
                &ui,
            )
            .unwrap();
        assert_eq!(
            out_bind,
            InteractiveOutcome::Selected(vec![b"alpha".to_vec()])
        );
    }

    // Without selection on 0 matches, AcceptNonEmpty stays open while Accept returns NoMatch.
    let mut ui_no_sel = ui_multi.clone();
    ui_no_sel.bindings.push(KeyBinding {
        event: BindEvent::Key(KeyCode::CtrlO),
        actions: vec![BindAction::AcceptNonEmpty],
    });
    ui_no_sel.bindings.push(KeyBinding {
        event: BindEvent::Key(KeyCode::CtrlY),
        actions: vec![BindAction::Accept],
    });
    let mut tty_empty = ScriptedBackend::from_events(
        80,
        24,
        [
            TermEvent::Key(KeyCode::Char('z')),
            TermEvent::Key(KeyCode::Char('z')),
            TermEvent::Key(KeyCode::CtrlO),
            TermEvent::Key(KeyCode::CtrlY),
        ],
    );
    let out_empty = ctrl
        .run_static(
            &mut tty_empty,
            CorpusArena::from_bytes(corpus_bytes),
            &SearchConfig::default(),
            &ui_no_sel,
        )
        .unwrap();
    assert_eq!(out_empty, InteractiveOutcome::NoMatch);
}

#[test]
fn select_all_and_toggle_all_rank_entire_match_list_under_tac_beyond_viewport() {
    let mut raw = Vec::new();
    for i in 0..30usize {
        raw.extend_from_slice(format!("item_{i:02}\n").as_bytes());
    }
    let search_cfg = SearchConfig {
        tac: true,
        ..Default::default()
    };
    let ui_cfg = InteractiveConfig {
        multi: true,
        layout: LayoutMode::Reverse,
        bindings: vec![
            KeyBinding {
                event: BindEvent::Key(KeyCode::CtrlA),
                actions: vec![BindAction::SelectAll],
            },
            KeyBinding {
                event: BindEvent::Key(KeyCode::CtrlT),
                actions: vec![BindAction::ToggleAll],
            },
        ],
        ..Default::default()
    };

    // 6-row terminal gives list_rows = 4, so 30 items exceeds 2 * list_rows.
    let mut ctrl = make_controller();
    let mut tty = ScriptedBackend::from_events(
        80,
        6,
        [
            TermEvent::Key(KeyCode::Char('i')),
            TermEvent::Key(KeyCode::CtrlA),
            TermEvent::Key(KeyCode::Enter),
        ],
    );
    let out = ctrl
        .run_static(
            &mut tty,
            CorpusArena::from_bytes(raw.clone()),
            &search_cfg,
            &ui_cfg,
        )
        .unwrap();
    let expected: Vec<Vec<u8>> = (0..30usize)
        .rev()
        .map(|i| format!("item_{i:02}").into_bytes())
        .collect();
    assert_eq!(out, InteractiveOutcome::Selected(expected.clone()));

    let mut tty_toggle = ScriptedBackend::from_events(
        80,
        6,
        [
            TermEvent::Key(KeyCode::Char('i')),
            TermEvent::Key(KeyCode::Tab),
            TermEvent::Key(KeyCode::CtrlT),
            TermEvent::Key(KeyCode::Enter),
        ],
    );
    let out_toggle = ctrl
        .run_static(
            &mut tty_toggle,
            CorpusArena::from_bytes(raw),
            &search_cfg,
            &ui_cfg,
        )
        .unwrap();
    assert_eq!(
        out_toggle,
        InteractiveOutcome::Selected(expected[1..].to_vec())
    );
}

#[test]
fn focus_event_ranks_cursor_and_reactive_hook_recomputes_geometry() {
    let mut raw = Vec::new();
    for i in 0..30usize {
        raw.extend_from_slice(format!("entry_{i:02}\n").as_bytes());
    }
    let exec = RecordingExecutor::new();
    let mut ctrl =
        make_controller().with_action_executor(Arc::clone(&exec) as Arc<dyn ActionExecutor>);
    let search_cfg = SearchConfig {
        tac: true,
        ..Default::default()
    };
    let ui_cfg = InteractiveConfig {
        bindings: vec![
            KeyBinding {
                event: BindEvent::Result,
                actions: vec![BindAction::Bottom],
            },
            KeyBinding {
                event: BindEvent::Focus,
                actions: vec![BindAction::ExecuteSilent("focus:{}".to_string())],
            },
        ],
        ..Default::default()
    };

    let mut tty = ScriptedBackend::from_events(80, 6, [TermEvent::Key(KeyCode::Esc)]);
    let out = ctrl
        .run_static(&mut tty, CorpusArena::from_bytes(raw), &search_cfg, &ui_cfg)
        .unwrap();
    assert_eq!(out, InteractiveOutcome::Aborted);
    assert_eq!(exec.recorded(), vec!["silent:focus:'entry_00'"]);

    // A Result hook toggling preview off must recompute frame geometry before rendering tick 1.
    let (pv_runner, pv_shared) = RecordingPreviewRunner::new([PreviewSnapshot {
        generation: 1,
        lines: vec![b"PV_HIDDEN_BY_RESULT".to_vec()],
        running: false,
    }]);
    let mut ctrl_pv = make_controller().with_preview_runner(Box::new(pv_runner));
    let ui_toggle = InteractiveConfig {
        preview: Some(PreviewSpec {
            command: "cat {}".to_string(),
            window: PreviewWindowSpec::default(),
        }),
        bindings: vec![KeyBinding {
            event: BindEvent::Result,
            actions: vec![BindAction::TogglePreview],
        }],
        ..Default::default()
    };
    let mut tty_pv = ScriptedBackend::from_events(80, 12, [TermEvent::Key(KeyCode::Esc)]);
    ctrl_pv
        .run_static(
            &mut tty_pv,
            CorpusArena::from_bytes(b"alpha\nbeta\n".to_vec()),
            &SearchConfig::default(),
            &ui_toggle,
        )
        .unwrap();
    assert!(pv_shared.lock().unwrap().submitted.is_empty());
    assert!(!tty_pv.frames.is_empty());
    let first_frame = String::from_utf8_lossy(&tty_pv.frames[0]);
    assert!(!first_frame.contains("PV_HIDDEN_BY_RESULT"));

    // Verify ensure_viewport_ranked marks state.dirty when ranking advances into the viewport.
    let corpus = CorpusArena::from_bytes(b"a\nb\nc\nd\ne\nf\n".to_vec());
    let default_ui = InteractiveConfig::default();
    let ctx = SessionCtx::new(&search_cfg, &default_ui);
    let (all_spans, header_lines) = index_static_corpus(&corpus, &search_cfg);
    let input = InitialInput {
        arena: corpus,
        all_spans,
        header_lines,
        rx: None,
        stream_done: true,
        cancel: Arc::new(AtomicBool::new(false)),
    };
    let mut state = SessionState::new(
        input,
        FzfQueryCompiler.compile("", &search_cfg),
        TermSize { cols: 80, rows: 6 },
        &InteractiveConfig::default(),
    );
    let mut hits = 0usize;
    recompute_matches(
        &mut state,
        &FzfQueryCompiler,
        &FzfV2Evaluator,
        &ctx,
        &mut hits,
    );
    state.dirty = false;
    state.ranked_prefix = 0;
    ensure_viewport_ranked(&mut state, 4, &BucketRanker, &ctx);
    assert!(state.dirty);
    assert!(state.ranked_prefix >= 4);
}

#[test]
fn key_editing_ctrl_d_alt_backspace_unicode_cancel_ctrl_q_and_viewport_clamp() {
    let corpus = b"alpha\nbeta\n".to_vec();
    let mut ctrl = make_controller();

    let mut tty_empty_d = ScriptedBackend::from_events(80, 24, [TermEvent::Key(KeyCode::CtrlD)]);
    assert_eq!(
        ctrl.run_static(
            &mut tty_empty_d,
            CorpusArena::from_bytes(corpus.clone()),
            &SearchConfig::default(),
            &InteractiveConfig::default(),
        )
        .unwrap(),
        InteractiveOutcome::Aborted
    );

    let mut tty_del_d = ScriptedBackend::from_events(
        80,
        24,
        [
            TermEvent::Key(KeyCode::Char('a')),
            TermEvent::Key(KeyCode::Char('x')),
            TermEvent::Key(KeyCode::Char('l')),
            TermEvent::Key(KeyCode::Left),
            TermEvent::Key(KeyCode::Left),
            TermEvent::Key(KeyCode::CtrlD),
            TermEvent::Key(KeyCode::End),
            TermEvent::Key(KeyCode::CtrlD),
            TermEvent::Key(KeyCode::Enter),
        ],
    );
    let out_d = ctrl
        .run_static(
            &mut tty_del_d,
            CorpusArena::from_bytes(corpus.clone()),
            &SearchConfig::default(),
            &InteractiveConfig::default(),
        )
        .unwrap();
    assert_eq!(ctrl.last_query, "al");
    assert_eq!(out_d, InteractiveOutcome::Selected(vec![b"alpha".to_vec()]));

    let mut tty_q = ScriptedBackend::from_events(80, 24, [TermEvent::Key(KeyCode::CtrlQ)]);
    assert_eq!(
        ctrl.run_static(
            &mut tty_q,
            CorpusArena::from_bytes(corpus.clone()),
            &SearchConfig::default(),
            &InteractiveConfig::default(),
        )
        .unwrap(),
        InteractiveOutcome::Aborted
    );

    let ui_cancel = InteractiveConfig {
        bindings: vec![KeyBinding {
            event: BindEvent::Key(KeyCode::Esc),
            actions: vec![BindAction::Cancel],
        }],
        ..Default::default()
    };
    let mut tty_cancel = ScriptedBackend::from_events(
        80,
        24,
        [
            TermEvent::Key(KeyCode::Char('b')),
            TermEvent::Key(KeyCode::Esc),
            TermEvent::Key(KeyCode::Enter),
        ],
    );
    let out_c1 = ctrl
        .run_static(
            &mut tty_cancel,
            CorpusArena::from_bytes(corpus.clone()),
            &SearchConfig::default(),
            &ui_cancel,
        )
        .unwrap();
    assert_eq!(ctrl.last_query, "");
    assert_eq!(
        out_c1,
        InteractiveOutcome::Selected(vec![b"alpha".to_vec()])
    );

    let mut tty_cancel2 = ScriptedBackend::from_events(
        80,
        24,
        [
            TermEvent::Key(KeyCode::Char('b')),
            TermEvent::Key(KeyCode::Esc),
            TermEvent::Key(KeyCode::Esc),
        ],
    );
    assert_eq!(
        ctrl.run_static(
            &mut tty_cancel2,
            CorpusArena::from_bytes(corpus),
            &SearchConfig::default(),
            &ui_cancel,
        )
        .unwrap(),
        InteractiveOutcome::Aborted
    );

    // AltBackspace and CtrlW delete previous word including Unicode whitespace and multibyte chars.
    let search_cfg = SearchConfig::default();
    let ui_cfg = InteractiveConfig::default();
    let mut state = SessionState::new(
        InitialInput {
            arena: CorpusArena::empty(),
            all_spans: Vec::new(),
            header_lines: Vec::new(),
            rx: None,
            stream_done: true,
            cancel: Arc::new(AtomicBool::new(false)),
        },
        FzfQueryCompiler.compile("", &search_cfg),
        TermSize { cols: 80, rows: 24 },
        &ui_cfg,
    );
    state.query = "caf\u{00e9}\u{3000}bar\u{3000}".to_string();
    state.cursor_byte = state.query.len();
    assert!(handle_query_edit_key(KeyCode::AltBackspace, &mut state));
    assert_eq!(state.query, "caf\u{00e9}\u{3000}");
    assert!(state.query.is_char_boundary(state.cursor_byte));
    assert!(handle_query_edit_key(KeyCode::CtrlW, &mut state));
    assert_eq!(state.query, "");
    assert_eq!(state.cursor_byte, 0);

    // clamp_viewport removes trailing blank rows when terminal grows.
    let big_corpus = CorpusArena::from_bytes(
        (0..10)
            .map(|i| format!("line{i}\n"))
            .collect::<String>()
            .into_bytes(),
    );
    let (all_spans, header_lines) = index_static_corpus(&big_corpus, &search_cfg);
    let mut vstate = SessionState::new(
        InitialInput {
            arena: big_corpus,
            all_spans,
            header_lines,
            rx: None,
            stream_done: true,
            cancel: Arc::new(AtomicBool::new(false)),
        },
        FzfQueryCompiler.compile("", &search_cfg),
        TermSize { cols: 80, rows: 10 },
        &ui_cfg,
    );
    let ctx = SessionCtx::new(&search_cfg, &ui_cfg);
    let mut hits = 0usize;
    recompute_matches(
        &mut vstate,
        &FzfQueryCompiler,
        &FzfV2Evaluator,
        &ctx,
        &mut hits,
    );
    vstate.cursor_pos = 8;
    vstate.scroll_offset = 6;
    clamp_viewport(&mut vstate, 8);
    assert_eq!(vstate.scroll_offset, 2);
    clamp_viewport(&mut vstate, 12);
    assert_eq!(vstate.scroll_offset, 0);
}

#[test]
fn expect_preserves_user_spelling_and_returns_no_match_on_empty() {
    let mut ctrl = make_controller();
    let ui_cfg = InteractiveConfig {
        expect: vec![ExpectKey::new(KeyCode::CtrlV, "CTRL-V")],
        ..Default::default()
    };

    let mut tty_hit = ScriptedBackend::from_events(80, 24, [TermEvent::Key(KeyCode::CtrlV)]);
    let out_hit = ctrl
        .run_static(
            &mut tty_hit,
            CorpusArena::from_bytes(b"alpha\n".to_vec()),
            &SearchConfig::default(),
            &ui_cfg,
        )
        .unwrap();
    assert_eq!(
        out_hit,
        InteractiveOutcome::Selected(vec![b"alpha".to_vec()])
    );
    assert_eq!(ctrl.last_expect_key.as_deref(), Some("CTRL-V"));

    let mut tty_miss = ScriptedBackend::from_events(
        80,
        24,
        [
            TermEvent::Key(KeyCode::Char('z')),
            TermEvent::Key(KeyCode::CtrlV),
        ],
    );
    let out_miss = ctrl
        .run_static(
            &mut tty_miss,
            CorpusArena::from_bytes(b"alpha\n".to_vec()),
            &SearchConfig::default(),
            &ui_cfg,
        )
        .unwrap();
    assert_eq!(out_miss, InteractiveOutcome::NoMatch);
    assert_eq!(ctrl.last_expect_key.as_deref(), Some("CTRL-V"));

    let ui_multi = InteractiveConfig {
        multi: true,
        expect: vec![ExpectKey::new(KeyCode::CtrlV, "CTRL-V")],
        ..Default::default()
    };
    let mut tty_multi = ScriptedBackend::from_events(
        80,
        24,
        [
            TermEvent::Key(KeyCode::Tab),
            TermEvent::Key(KeyCode::Char('z')),
            TermEvent::Key(KeyCode::CtrlV),
        ],
    );
    let out_multi = ctrl
        .run_static(
            &mut tty_multi,
            CorpusArena::from_bytes(b"alpha\n".to_vec()),
            &SearchConfig::default(),
            &ui_multi,
        )
        .unwrap();
    assert_eq!(
        out_multi,
        InteractiveOutcome::Selected(vec![b"alpha".to_vec()])
    );
    assert_eq!(ctrl.last_expect_key.as_deref(), Some("CTRL-V"));
}
