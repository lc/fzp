use std::path::PathBuf;

use crate::domain::FieldDelimiter;

use super::placeholder::{expand_template, shell_quote_posix, PlaceholderContext};

#[test]
fn shell_quote_posix_escapes_injection_and_quotes() {
    assert_eq!(shell_quote_posix(b""), "''");
    assert_eq!(shell_quote_posix(b"simple"), "'simple'");
    assert_eq!(shell_quote_posix(b"a b"), "'a b'");
    assert_eq!(shell_quote_posix(b"it's"), "'it'\\''s'");
    assert_eq!(shell_quote_posix(b"$(rm -rf /)"), "'$(rm -rf /)'");
    assert_eq!(shell_quote_posix(b"`id`; $HOME"), "'`id`; $HOME'");
    assert_eq!(shell_quote_posix(b"a\xffb"), "'a\u{FFFD}b'");
    assert_eq!(shell_quote_posix(b"foo\0bar"), "'foobar'");
    assert_eq!(shell_quote_posix(b"\0a\0'b\0"), "'a'\\''b'");
}

#[test]
fn expand_template_core_placeholders_fields_and_flags() {
    let delim = FieldDelimiter::Byte(b':');
    let selected: &[(u32, &[u8])] = &[(1, b"x:y:z"), (4, b"p:q:r")];
    let ctx = PlaceholderContext {
        query: "my query",
        current: Some((2, b"  alpha : beta : gamma  ")),
        selected,
        delimiter: &delim,
        ansi: false,
    };

    let cmd = expand_template(
        "echo {} {q} {n} {+} {+n} {1} {2..} {-1} {1,3} {r1} {s1} {+1} {+2..}",
        &ctx,
    );
    assert_eq!(
        cmd.command,
        concat!(
            "echo '  alpha : beta : gamma  ' 'my query' 2 ",
            "'x:y:z' 'p:q:r' 1 4 ",
            "'alpha' 'beta : gamma' 'gamma' 'alpha : gamma' ",
            "alpha '  alpha ' ",
            "'x' 'p' 'y:z' 'q:r'"
        )
    );

    // Raw `{r}` and whitespace-preserving `{s}` on whole line.
    let raw_cmd = expand_template("raw={r} space={s}", &ctx);
    assert_eq!(
        raw_cmd.command,
        "raw=  alpha : beta : gamma   space='  alpha : beta : gamma  '"
    );

    // Escaped placeholders strip the escape backslash; non-placeholder braces stay verbatim.
    let esc_cmd = expand_template("awk '{print $1}' \\{} \\{1} \\\\{} ${HOME} {{}}", &ctx);
    assert_eq!(
        esc_cmd.command,
        "awk '{print $1}' {} {1} \\'  alpha : beta : gamma  ' ${HOME} {'  alpha : beta : gamma  '}"
    );
}

#[test]
fn expand_template_ansi_stripping_and_empty_context() {
    let delim = FieldDelimiter::Byte(b':');
    let ansi_item = b"\x1b[31mfoo\x1b[0m:\x1b[32mbar\x1b[0m";

    let ctx_ansi = PlaceholderContext {
        query: "q",
        current: Some((0, ansi_item)),
        selected: &[],
        delimiter: &delim,
        ansi: true,
    };
    let expanded = expand_template("cmd {} {1} {2} {+}", &ctx_ansi);
    assert_eq!(expanded.command, "cmd 'foo:bar' 'foo' 'bar' 'foo:bar'");

    // Empty current and empty selected produce empty quoted placeholders without shifting args.
    let ctx_empty = PlaceholderContext {
        query: "abc",
        current: None,
        selected: &[],
        delimiter: &delim,
        ansi: false,
    };
    let empty_cmd = expand_template("cmd {} {+} {n} {+n} {1} {q}", &ctx_empty);
    assert_eq!(empty_cmd.command, "cmd '' '' '' '' '' 'abc'");
}

#[test]
fn expand_template_temp_files_raii_cleanup() {
    let delim = FieldDelimiter::Byte(b':');
    let selected: &[(u32, &[u8])] = &[(0, b"alpha:1"), (1, b"beta:2")];
    let ctx = PlaceholderContext {
        query: "",
        current: Some((0, b"alpha:1")),
        selected,
        delimiter: &delim,
        ansi: false,
    };

    let created_paths: Vec<PathBuf>;
    {
        let expanded = expand_template("cat {f} {+f} {+1f}", &ctx);
        assert_eq!(expanded.temp_files().len(), 3);
        created_paths = expanded.temp_files().to_vec();

        // Each path must exist on disk with exact newline-terminated content and be quoted.
        assert_eq!(
            std::fs::read(&created_paths[0]).unwrap(),
            b"alpha:1\n"
        );
        assert_eq!(
            std::fs::read(&created_paths[1]).unwrap(),
            b"alpha:1\nbeta:2\n"
        );
        assert_eq!(
            std::fs::read(&created_paths[2]).unwrap(),
            b"alpha\nbeta\n"
        );
        for p in &created_paths {
            let quoted = shell_quote_posix(p.to_string_lossy().as_bytes());
            assert!(expanded.command.contains(&quoted));
        }
    }

    // Drop must remove all temporary files.
    for p in &created_paths {
        assert!(!p.exists(), "temp file {p:?} was not cleaned up on Drop");
    }
}

#[test]
fn expand_template_strips_interior_nul_in_quoted_and_raw_modes() {
    let delim = FieldDelimiter::Byte(b':');
    let ctx = PlaceholderContext {
        query: "foo\0bar",
        current: Some((0, b"left\0part:right\0part")),
        selected: &[],
        delimiter: &delim,
        ansi: false,
    };

    let cmd = expand_template("cmd {} {r} {1} {r2} {q} {rq}", &ctx);
    assert!(!cmd.command.contains('\0'));
    assert_eq!(
        cmd.command,
        "cmd 'leftpart:rightpart' leftpart:rightpart 'leftpart' rightpart 'foobar' foobar"
    );
}

#[test]
fn expand_template_preserves_non_placeholder_backslashes_and_handles_double_backslash() {
    let delim = FieldDelimiter::Whitespace;
    let ctx = PlaceholderContext {
        query: "q",
        current: Some((0, b"val")),
        selected: &[],
        delimiter: &delim,
        ansi: false,
    };

    assert_eq!(
        expand_template(r"sed 's/a\{1,3\}/b/'", &ctx).command,
        r"sed 's/a\{1,3\}/b/'"
    );
    assert_eq!(expand_template(r"\{}", &ctx).command, "{}");
    assert_eq!(expand_template(r"\\{}", &ctx).command, r"\'val'");
    assert_eq!(expand_template(r"\\\{}", &ctx).command, r"\{}");
    assert_eq!(expand_template(r"\\\\{}", &ctx).command, r"\\'val'");
    assert_eq!(expand_template(r"\{foo} \}", &ctx).command, r"\{foo} \}");
}

#[test]
fn expand_template_query_fields_use_whitespace_and_s_ranges_preserve_trailing_space() {
    // Query ranges `{q:N}` tokenize on whitespace even when item delimiter is `:`.
    let colon = FieldDelimiter::Byte(b':');
    let ctx_colon = PlaceholderContext {
        query: "  first:token   second:token  third ",
        current: Some((0, b"a:b:c")),
        selected: &[],
        delimiter: &colon,
        ansi: false,
    };
    let q_cmd = expand_template("echo {q:1} {q:2} {q:2..}", &ctx_colon);
    assert_eq!(
        q_cmd.command,
        "echo 'first:token' 'second:token' 'second:token  third'"
    );

    // Whitespace-delimited `{s..}` / `{s-1}` / `{s1}` preserve trailing whitespace while
    // excluding leading whitespace before field 1 (matching `fzf 0.70.0`).
    let ws = FieldDelimiter::Whitespace;
    let ctx_ws = PlaceholderContext {
        query: "",
        current: Some((0, b"  alpha   beta  ")),
        selected: &[],
        delimiter: &ws,
        ansi: false,
    };
    assert_eq!(expand_template("{s..}", &ctx_ws).command, "'alpha   beta  '");
    assert_eq!(expand_template("{s1}", &ctx_ws).command, "'alpha   '");
    assert_eq!(expand_template("{s2}", &ctx_ws).command, "'beta  '");
    assert_eq!(expand_template("{s-1}", &ctx_ws).command, "'beta  '");
    assert_eq!(expand_template("{s1..2}", &ctx_ws).command, "'alpha   beta  '");
    assert_eq!(expand_template("{s}", &ctx_ws).command, "'  alpha   beta  '");
    assert_eq!(expand_template("{..}", &ctx_ws).command, "'alpha   beta'");
    assert_eq!(expand_template("{1}", &ctx_ws).command, "'alpha'");
    assert_eq!(expand_template("{-1}", &ctx_ws).command, "'beta'");
}
