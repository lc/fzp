use super::bind_parse::*;
use crate::domain::{
    BindAction, BindEvent, BorderStyle, ExpectKey, HeightSpec, KeyBinding, KeyCode,
    PreviewPosition, PreviewWindowSpec,
};

#[test]
fn key_name_parsing_covers_named_ctrl_alt_fn_and_single_chars() {
    assert_eq!(parse_key_name("enter").unwrap(), KeyCode::Enter);
    assert_eq!(parse_key_name("return").unwrap(), KeyCode::Enter);
    assert_eq!(parse_key_name("alt-enter").unwrap(), KeyCode::AltEnter);
    assert_eq!(parse_key_name("btab").unwrap(), KeyCode::BackTab);
    assert_eq!(parse_key_name("shift-tab").unwrap(), KeyCode::BackTab);
    assert_eq!(parse_key_name("bspace").unwrap(), KeyCode::Backspace);
    assert_eq!(parse_key_name("bs").unwrap(), KeyCode::Backspace);
    assert_eq!(parse_key_name("alt-bspace").unwrap(), KeyCode::AltBackspace);
    assert_eq!(parse_key_name("alt-bs").unwrap(), KeyCode::AltBackspace);
    assert_eq!(
        parse_key_name("alt-backspace").unwrap(),
        KeyCode::AltBackspace
    );
    assert_eq!(parse_key_name("del").unwrap(), KeyCode::Delete);
    assert_eq!(parse_key_name("space").unwrap(), KeyCode::Char(' '));
    assert_eq!(parse_key_name(" ").unwrap(), KeyCode::Char(' '));
    assert_eq!(parse_key_name("alt-space").unwrap(), KeyCode::AltChar(' '));
    assert_eq!(parse_key_name("alt- ").unwrap(), KeyCode::AltChar(' '));
    assert_eq!(parse_key_name("pgup").unwrap(), KeyCode::PageUp);
    assert_eq!(parse_key_name("page-down").unwrap(), KeyCode::PageDown);
    assert_eq!(parse_key_name("f1").unwrap(), KeyCode::F(1));
    assert_eq!(parse_key_name("f12").unwrap(), KeyCode::F(12));
    assert_eq!(parse_key_name("ctrl-y").unwrap(), KeyCode::CtrlY);
    assert_eq!(parse_key_name("alt-c").unwrap(), KeyCode::AltChar('c'));
    assert_eq!(parse_key_name("?").unwrap(), KeyCode::Char('?'));
    assert_eq!(parse_key_name("A").unwrap(), KeyCode::Char('A'));
    assert!(parse_key_name("f13").is_err());
    assert!(parse_key_name("ctrl-unknown").is_err());
}

#[test]
fn bind_spec_parses_chained_actions_nested_parens_and_alt_delims() {
    let rules = parse_bind_spec(
        "ctrl-y:execute-silent(echo -n {+} | pbcopy)+abort,\
         enter:become(vim {1} +{2}),\
         ctrl-r:reload[rg --files $(pwd)]+change-prompt(Files> ),\
         ctrl-k:preview-up(3)+preview-down,\
         start:toggle-preview",
    )
    .unwrap();

    assert_eq!(rules.len(), 5);
    assert_eq!(
        rules[0],
        KeyBinding {
            event: BindEvent::Key(KeyCode::CtrlY),
            actions: vec![
                BindAction::ExecuteSilent("echo -n {+} | pbcopy".to_string()),
                BindAction::Abort,
            ],
        }
    );
    assert_eq!(
        rules[1],
        KeyBinding {
            event: BindEvent::Key(KeyCode::Enter),
            actions: vec![BindAction::Become("vim {1} +{2}".to_string())],
        }
    );
    assert_eq!(
        rules[2],
        KeyBinding {
            event: BindEvent::Key(KeyCode::CtrlR),
            actions: vec![
                BindAction::Reload("rg --files $(pwd)".to_string()),
                BindAction::ChangePrompt("Files> ".to_string()),
            ],
        }
    );
    assert_eq!(
        rules[3],
        KeyBinding {
            event: BindEvent::Key(KeyCode::CtrlK),
            actions: vec![BindAction::PreviewUp(3), BindAction::PreviewDown(1)],
        }
    );
    assert_eq!(
        rules[4],
        KeyBinding {
            event: BindEvent::Start,
            actions: vec![BindAction::TogglePreview],
        }
    );

    let colon = parse_bind_spec("change:reload:rg --line-number {q} || true").unwrap();
    assert_eq!(
        colon,
        vec![KeyBinding {
            event: BindEvent::Change,
            actions: vec![BindAction::Reload(
                "rg --line-number {q} || true".to_string()
            )],
        }]
    );

    assert!(parse_bind_spec("ctrl-a:execute(unclosed").is_err());
    assert!(parse_bind_spec("ctrl-a:unknown-action").is_err());
    assert!(parse_bind_spec("missing-colon").is_err());
}

#[test]
fn bind_spec_supports_special_keys_delimiters_cancel_clear_multi_and_multiline() {
    // Literal `:`, literal space, `alt- `, and `alt-:`.
    let special = parse_bind_spec("::abort, :accept,alt- :cancel,alt-::clear-multi").unwrap();
    assert_eq!(
        special,
        vec![
            KeyBinding {
                event: BindEvent::Key(KeyCode::Char(':')),
                actions: vec![BindAction::Abort],
            },
            KeyBinding {
                event: BindEvent::Key(KeyCode::Char(' ')),
                actions: vec![BindAction::Accept],
            },
            KeyBinding {
                event: BindEvent::Key(KeyCode::AltChar(' ')),
                actions: vec![BindAction::Cancel],
            },
            KeyBinding {
                event: BindEvent::Key(KeyCode::AltChar(':')),
                actions: vec![BindAction::ClearSelection],
            },
        ]
    );

    // Apostrophe and trailing backslash inside paired delimiters must not swallow `)`.
    let prompt_rules =
        parse_bind_spec(r"ctrl-a:change-prompt(Don't> ),ctrl-b:change-prompt(C:\)").unwrap();
    assert_eq!(
        prompt_rules[0].actions,
        vec![BindAction::ChangePrompt("Don't> ".to_string())]
    );
    assert_eq!(
        prompt_rules[1].actions,
        vec![BindAction::ChangePrompt(r"C:\".to_string())]
    );

    // All symmetric alternative delimiters (`!@#$%^&*;/|~`).
    for delim in ['!', '@', '#', '$', '%', '^', '&', '*', ';', '/', '|', '~'] {
        let spec = format!("ctrl-x:execute{delim}echo hi{delim}+abort");
        let parsed = parse_bind_spec(&spec).unwrap();
        assert_eq!(
            parsed,
            vec![KeyBinding {
                event: BindEvent::Key(KeyCode::CtrlX),
                actions: vec![
                    BindAction::Execute("echo hi".to_string()),
                    BindAction::Abort
                ],
            }],
            "failed for symmetric delimiter {delim:?}"
        );
    }

    // Multi-line `--bind` with `\n` and `\r\n` whitespace between actions and bindings.
    let multiline = parse_bind_spec("ctrl-a:up\r\n  +down\n,\n  ctrl-b:\n  cancel\n").unwrap();
    assert_eq!(
        multiline,
        vec![
            KeyBinding {
                event: BindEvent::Key(KeyCode::CtrlA),
                actions: vec![BindAction::Up, BindAction::Down],
            },
            KeyBinding {
                event: BindEvent::Key(KeyCode::CtrlB),
                actions: vec![BindAction::Cancel],
            },
        ]
    );
}

#[test]
fn height_border_expect_and_preview_window_parsers() {
    assert_eq!(parse_height_spec("40%").unwrap(), HeightSpec::Percent(40));
    assert_eq!(
        parse_height_spec("~40%").unwrap(),
        HeightSpec::AdaptivePercent(40)
    );
    assert_eq!(parse_height_spec("20").unwrap(), HeightSpec::Fixed(20));
    assert_eq!(
        parse_height_spec("~20").unwrap(),
        HeightSpec::AdaptiveFixed(20)
    );
    assert_eq!(parse_height_spec("100%").unwrap(), HeightSpec::Percent(100));
    assert!(parse_height_spec("0%").is_err());
    assert!(parse_height_spec("101%").is_err());
    assert!(parse_height_spec("0").is_err());

    assert_eq!(parse_border_style("rounded").unwrap(), BorderStyle::Rounded);
    assert_eq!(parse_border_style("sharp").unwrap(), BorderStyle::Sharp);
    assert_eq!(parse_border_style("none").unwrap(), BorderStyle::None);
    assert!(parse_border_style("dotted").is_err());

    // `--expect` preserves user spelling and literal spaces, and rejects empty entries.
    assert_eq!(
        parse_expect_spec("return,ctrl-t,alt-enter, ,alt- ,f2").unwrap(),
        vec![
            ExpectKey::new(KeyCode::Enter, "return"),
            ExpectKey::new(KeyCode::CtrlT, "ctrl-t"),
            ExpectKey::new(KeyCode::AltEnter, "alt-enter"),
            ExpectKey::new(KeyCode::Char(' '), " "),
            ExpectKey::new(KeyCode::AltChar(' '), "alt- "),
            ExpectKey::new(KeyCode::F(2), "f2"),
        ]
    );
    assert!(parse_expect_spec("").is_err());
    assert!(parse_expect_spec("return,").is_err());
    assert!(parse_expect_spec(",return").is_err());
    assert!(parse_expect_spec("return,,f2").is_err());
    assert!(parse_expect_spec("bogus-key").is_err());

    // `--preview-window` supports both `:` and `,`, `0%`, 1-based `+N` offset, and overlay mutation.
    let win = parse_preview_window("down:60%:hidden:wrap:follow:border-sharp:+12").unwrap();
    assert_eq!(win.position, PreviewPosition::Down);
    assert_eq!(win.size_percent, 60);
    assert_eq!(win.size_fixed, None);
    assert!(win.hidden);
    assert!(win.wrap);
    assert!(win.follow);
    assert_eq!(win.border, BorderStyle::Sharp);
    assert_eq!(win.scroll_offset, 11);

    let comma = parse_preview_window("up,40%,wrap,+5").unwrap();
    assert_eq!(comma.position, PreviewPosition::Up);
    assert_eq!(comma.size_percent, 40);
    assert!(comma.wrap);
    assert_eq!(comma.scroll_offset, 4);

    assert_eq!(parse_preview_window("+0").unwrap().scroll_offset, 0);
    assert_eq!(parse_preview_window("+1").unwrap().scroll_offset, 0);
    assert_eq!(parse_preview_window("0%").unwrap().size_fixed, Some(0));

    let fixed = parse_preview_window("left:40:noborder").unwrap();
    assert_eq!(fixed.position, PreviewPosition::Left);
    assert_eq!(fixed.size_fixed, Some(40));
    assert_eq!(fixed.border, BorderStyle::None);

    // Overlay preserves previously set fields and leaves target unchanged on error.
    let mut overlay = PreviewWindowSpec::default();
    parse_preview_window_into(&mut overlay, "up,40%,wrap").unwrap();
    parse_preview_window_into(&mut overlay, "border-sharp,+5").unwrap();
    assert_eq!(overlay.position, PreviewPosition::Up);
    assert_eq!(overlay.size_percent, 40);
    assert!(overlay.wrap);
    assert_eq!(overlay.border, BorderStyle::Sharp);
    assert_eq!(overlay.scroll_offset, 4);
    assert!(parse_preview_window_into(&mut overlay, "down,101%").is_err());
    assert_eq!(overlay.position, PreviewPosition::Up);
}
