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

    // Escaped braces and non-placeholder shell/awk syntax stay untouched.
    let esc_cmd = expand_template("awk '{print $1}' \\{} \\{1\\} ${HOME} {{}}", &ctx);
    assert_eq!(
        esc_cmd.command,
        "awk '{print $1}' {} {1} ${HOME} {'  alpha : beta : gamma  '}"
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
