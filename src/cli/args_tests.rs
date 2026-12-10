use super::args::{parse_args, parse_args_with_env};
use crate::domain::{
    BindAction, BindEvent, BorderStyle, ExpectKey, FieldDelimiter, HeightSpec, KeyCode,
    PreviewPosition,
};
use crate::shell::{self, ShellKind};

#[test]
fn parse_args_covers_preview_layout_fields_and_bindings() {
    let opts = parse_args([
        "--preview-window=down:40%:wrap:follow:border-sharp:+5",
        "--preview",
        "bat --color=always {}",
        "--height=~40%",
        "--min-height",
        "12",
        "--border",
        "--ansi",
        "-d:",
        "--nth=1,3..",
        "--with-nth=2..",
        "--bind=ctrl-y:execute-silent(pbcopy)+abort",
        "--bind",
        "ctrl-r:reload(find .)",
        "--expect=ctrl-t,alt-enter",
        "--tac",
        "--header",
        "Line 1\nLine 2",
        "--header-lines=2",
        "--print-query",
    ])
    .unwrap();

    let prev = opts.interactive.preview.as_ref().unwrap();
    assert_eq!(prev.command, "bat --color=always {}");
    assert_eq!(prev.window.position, PreviewPosition::Down);
    assert_eq!(prev.window.size_percent, 40);
    assert!(prev.window.wrap);
    assert!(prev.window.follow);
    assert_eq!(prev.window.border, BorderStyle::Sharp);
    assert_eq!(prev.window.scroll_offset, 4);

    assert_eq!(opts.interactive.height, HeightSpec::AdaptivePercent(40));
    assert_eq!(opts.interactive.min_height, 12);
    assert_eq!(opts.interactive.border, BorderStyle::Rounded);
    assert!(opts.search.ansi);
    assert_eq!(
        opts.search.field_transform.delimiter,
        FieldDelimiter::Byte(b':')
    );
    assert_eq!(opts.search.field_transform.nth.len(), 2);
    assert_eq!(opts.search.field_transform.with_nth.len(), 1);
    assert_eq!(opts.interactive.bindings.len(), 2);
    assert_eq!(
        opts.interactive.bindings[0].event,
        BindEvent::Key(KeyCode::CtrlY)
    );
    assert_eq!(
        opts.interactive.bindings[1].actions,
        vec![BindAction::Reload("find .".to_string())]
    );
    assert_eq!(
        opts.interactive.expect,
        vec![
            ExpectKey::new(KeyCode::CtrlT, "ctrl-t"),
            ExpectKey::new(KeyCode::AltEnter, "alt-enter"),
        ]
    );
    assert!(opts.search.tac);
    assert_eq!(opts.interactive.header, vec!["Line 1", "Line 2"]);
    assert_eq!(opts.search.header_lines, 2);
    assert!(opts.search.print_query);

    let border_sharp = parse_args(["--border", "sharp"]).unwrap();
    assert_eq!(border_sharp.interactive.border, BorderStyle::Sharp);

    let shell_zsh = parse_args(["--zsh"]).unwrap();
    assert_eq!(shell_zsh.shell, Some(ShellKind::Zsh));
    let shell_bash = parse_args(["--bash"]).unwrap();
    assert_eq!(shell_bash.shell, Some(ShellKind::Bash));
    let shell_fish = parse_args(["--fish"]).unwrap();
    assert_eq!(shell_fish.shell, Some(ShellKind::Fish));
}

#[test]
fn boolean_inverse_flags_override_prior_and_env_defaults() {
    let opts = parse_args_with_env(
        [
            "-m",
            "--no-sort",
            "+x",
            "-e",
            "--expect=ctrl-t",
            "-1",
            "-0",
            "--literal",
            "--read0",
            "--print0",
            "--ansi",
            "--tac",
        ],
        [
            "--no-multi",
            "--sort",
            "-x",
            "+e",
            "--no-expect",
            "--no-select-1",
            "--no-exit-0",
            "--no-literal",
            "--no-read0",
            "--no-print0",
            "--no-ansi",
            "--no-tac",
        ],
    )
    .unwrap();

    assert!(!opts.interactive.multi);
    assert!(opts.search.sort);
    assert!(opts.search.extended);
    assert!(!opts.search.exact_default);
    assert!(opts.interactive.expect.is_empty());
    assert!(!opts.interactive.select_1);
    assert!(!opts.interactive.exit_0);
    assert!(!opts.search.literal);
    assert_eq!(opts.search.delimiter, b'\n');
    assert_eq!(opts.search.output_delimiter, b'\n');
    assert!(!opts.search.ansi);
    assert!(!opts.search.tac);

    // `+m`, `--extended`, `--no-exact` aliases behave identically.
    let aliases = parse_args(["-m", "+m", "+x", "--extended", "-e", "--no-exact"]).unwrap();
    assert!(!aliases.interactive.multi);
    assert!(aliases.search.extended);
    assert!(!aliases.search.exact_default);
}

#[test]
fn walker_root_equals_multi_roots_replacement_and_env_isolation() {
    // `--walker-root=` consumes multiple trailing roots and replaces earlier occurrences.
    let opts = parse_args([
        "--walker-root=/first",
        "/second",
        "--walker-root=/third",
        "/fourth",
        "--ansi",
    ])
    .unwrap();
    assert!(opts.explicit_walker_root);
    assert_eq!(opts.walker.roots, vec!["/third", "/fourth"]);
    assert!(opts.search.ansi);

    // `--walker-root` in `FZP_DEFAULT_OPTS` sets roots without setting `explicit_walker_root`,
    // so piped stdin is not hijacked.
    let from_env =
        parse_args_with_env(["--walker-root=/env_root", "/env_two"], ["-f", "a"]).unwrap();
    assert!(!from_env.explicit_walker_root);
    assert_eq!(from_env.walker.roots, vec!["/env_root", "/env_two"]);

    // CLI `--walker-root` replaces env roots and sets `explicit_walker_root`.
    let overridden =
        parse_args_with_env(["--walker-root=/env_root"], ["--walker-root", "/cli_root"]).unwrap();
    assert!(overridden.explicit_walker_root);
    assert_eq!(overridden.walker.roots, vec!["/cli_root"]);
}

#[test]
fn preview_window_and_expect_overlay_and_accumulate_across_flags() {
    let opts = parse_args_with_env(
        ["--preview-window=up,40%,wrap", "--expect=return,ctrl-t"],
        [
            "--preview=cat {}",
            "--preview-window=border-sharp:+5",
            "--expect=alt-enter,ctrl-t",
        ],
    )
    .unwrap();

    let prev = opts.interactive.preview.as_ref().unwrap();
    assert_eq!(prev.window.position, PreviewPosition::Up);
    assert_eq!(prev.window.size_percent, 40);
    assert!(prev.window.wrap);
    assert_eq!(prev.window.border, BorderStyle::Sharp);
    assert_eq!(prev.window.scroll_offset, 4);

    assert_eq!(
        opts.interactive.expect,
        vec![
            ExpectKey::new(KeyCode::Enter, "return"),
            ExpectKey::new(KeyCode::CtrlT, "ctrl-t"),
            ExpectKey::new(KeyCode::AltEnter, "alt-enter"),
        ]
    );

    // `--no-expect` clears accumulated keys; subsequent `--expect` starts fresh.
    let reset = parse_args(["--expect=return", "--no-expect", "--expect=f2"]).unwrap();
    assert_eq!(
        reset.interactive.expect,
        vec![ExpectKey::new(KeyCode::F(2), "f2")]
    );
}

#[test]
fn min_height_and_walker_validation_reject_malformed_inputs() {
    assert_eq!(
        parse_args(["--min-height=10+"])
            .unwrap()
            .interactive
            .min_height,
        10
    );
    assert!(parse_args(["--min-height=10+++"]).is_err());
    assert!(parse_args(["--min-height=+"]).is_err());
    assert!(parse_args(["--min-height=0"]).is_err());

    assert!(parse_args(["--walker="]).is_err());
    assert!(parse_args(["--walker=hidden"]).is_err());
    assert!(parse_args(["--walker=follow,hidden"]).is_err());
    assert!(parse_args(["--walker=file"]).is_ok());
    assert!(parse_args(["--walker=dir,hidden"]).is_ok());
}

#[test]
fn shell_integration_scripts_enforce_safety_and_precedence_invariants() {
    let bash = shell::script(ShellKind::Bash);
    let er_pos = bash
        .find(r#"bind -m emacs-standard '"\er": redraw-current-line'"#)
        .expect("bash must bind \\er before \\ec");
    let ec_pos = bash
        .find(r#"bind -m emacs-standard '"\ec":"#)
        .expect("bash must bind \\ec");
    assert!(er_pos < ec_pos);
    assert!(bash.contains(r#"bind -m emacs-standard '"\C-z": vi-editing-mode'"#));
    assert!(bash.contains(r#"bind -m vi-command '"\C-z": emacs-editing-mode'"#));
    assert!(bash.contains(r#"bind -m vi-insert '"\C-z": emacs-editing-mode'"#));
    assert!(!bash.contains("${FZP_DEFAULT_OPTS:-"));
    assert!(bash.contains("${FZP_DEFAULT_OPTS-${FZF_DEFAULT_OPTS-}}"));
    assert!(bash.contains("--walker=file,dir,follow,hidden --height=40%"));
    assert!(bash.contains("--walker=dir,follow,hidden --height=40%"));
    assert!(bash.contains("--no-multi"));
    assert!(bash.contains("--print0"));
    assert!(bash.contains("IFS= read -r -d ''"));
    assert!(!bash.contains("--with-nth=2.."));

    let zsh = shell::script(ShellKind::Zsh);
    assert!(!zsh.contains("echo "));
    assert!(zsh.contains(r#"print -r -- "${FZP_CMD:-fzp}""#));
    assert!(zsh.contains(r#"print -rn -- "${(q)item} ""#));
    assert!(!zsh.contains("${FZP_DEFAULT_OPTS:-"));
    assert!(zsh.contains("${FZP_DEFAULT_OPTS-${FZF_DEFAULT_OPTS-}}"));
    assert!(zsh.contains("--walker=file,dir,follow,hidden --height=40%"));
    assert!(zsh.contains("--walker=dir,follow,hidden --height=40%"));
    assert!(zsh.contains("--print0"));
    assert!(zsh.contains("IFS= read -r -d ''"));
    assert!(zsh.contains(r#"builtin cd -q -- "$dir""#));
    assert!(!zsh.contains("zle accept-line"));
    assert!(zsh.contains("emulate -L zsh"));
    assert!(zsh.contains(r"num=${selected[1]%\*}"));
    assert!(zsh.contains("--no-multi"));
    assert!(zsh.contains(r"--delimiter='\s+'"));

    let fish = shell::script(ShellKind::Fish);
    assert!(fish.contains("--walker=file,dir,follow,hidden --height=40%"));
    assert!(fish.contains("--walker=dir,follow,hidden --height=40%"));
    assert!(fish.contains("| string collect"));
    assert!(fish.contains("--query=(commandline | string collect)"));
    assert!(fish.contains("--print0"));
    assert!(fish.contains("while read -lz line"));
    assert!(fish.contains("--no-multi"));
}
