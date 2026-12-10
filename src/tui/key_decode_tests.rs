use super::*;

fn decode_all(bytes: &[u8]) -> Vec<KeyCode> {
    let mut buf = bytes.to_vec();
    let mut out = Vec::new();
    while let Some(k) = decode_pending_bytes(&mut buf, |_| {}) {
        out.push(k);
    }
    out
}

#[test]
fn extract_dsr_preserves_surrounding_keystrokes() {
    let mut buf = b"ab\x1b[18;1Rc".to_vec();
    assert_eq!(extract_dsr_response(&mut buf), Some((18, 1)));
    assert_eq!(buf, b"abc");

    let mut incomplete = b"\x1b[18;".to_vec();
    assert_eq!(extract_dsr_response(&mut incomplete), None);
    assert_eq!(incomplete, b"\x1b[18;");
}

#[test]
fn decode_ctrl_a_through_z_and_specials() {
    assert_eq!(
        decode_all(&[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07]),
        vec![
            KeyCode::CtrlA,
            KeyCode::CtrlB,
            KeyCode::CtrlC,
            KeyCode::CtrlD,
            KeyCode::CtrlE,
            KeyCode::CtrlF,
            KeyCode::CtrlG,
        ]
    );
    assert_eq!(
        decode_all(&[0x08, 0x7f, 0x09, 0x0a, 0x0b, 0x0c, 0x0d]),
        vec![
            KeyCode::CtrlH,
            KeyCode::Backspace,
            KeyCode::Tab,
            KeyCode::CtrlJ,
            KeyCode::CtrlK,
            KeyCode::CtrlL,
            KeyCode::Enter,
        ]
    );
    assert_eq!(
        decode_all(&[0x0e, 0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a]),
        vec![
            KeyCode::CtrlN,
            KeyCode::CtrlO,
            KeyCode::CtrlP,
            KeyCode::CtrlQ,
            KeyCode::CtrlR,
            KeyCode::CtrlS,
            KeyCode::CtrlT,
            KeyCode::CtrlU,
            KeyCode::CtrlV,
            KeyCode::CtrlW,
            KeyCode::CtrlX,
            KeyCode::CtrlY,
            KeyCode::CtrlZ,
        ]
    );
}

#[test]
fn decode_csi_ss3_alt_and_utf8() {
    assert_eq!(
        decode_all(b"\x1b[A\x1b[B\x1b[C\x1b[D\x1b[H\x1b[F\x1b[Z"),
        vec![
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::Right,
            KeyCode::Left,
            KeyCode::Home,
            KeyCode::End,
            KeyCode::BackTab,
        ]
    );
    assert_eq!(
        decode_all(b"\x1b[1~\x1b[3~\x1b[4~\x1b[5~\x1b[6~\x1b[7~\x1b[8~"),
        vec![
            KeyCode::Home,
            KeyCode::Delete,
            KeyCode::End,
            KeyCode::PageUp,
            KeyCode::PageDown,
            KeyCode::Home,
            KeyCode::End,
        ]
    );
    assert_eq!(
        decode_all(b"\x1b[1;2A\x1b[1;2B\x1b[1;3A\x1b[1;3B"),
        vec![
            KeyCode::ShiftUp,
            KeyCode::ShiftDown,
            KeyCode::AltUp,
            KeyCode::AltDown,
        ]
    );
    assert_eq!(
        decode_all(
            b"\x1bOP\x1bOQ\x1bOR\x1bOS\x1b[15~\x1b[17~\x1b[18~\x1b[19~\x1b[20~\x1b[21~\x1b[23~\x1b[24~"
        ),
        vec![
            KeyCode::F(1),
            KeyCode::F(2),
            KeyCode::F(3),
            KeyCode::F(4),
            KeyCode::F(5),
            KeyCode::F(6),
            KeyCode::F(7),
            KeyCode::F(8),
            KeyCode::F(9),
            KeyCode::F(10),
            KeyCode::F(11),
            KeyCode::F(12),
        ]
    );
    assert_eq!(
        decode_all(b"\x1b\r\x1bj\x1b \x1b"),
        vec![
            KeyCode::AltEnter,
            KeyCode::AltChar('j'),
            KeyCode::AltChar(' '),
            KeyCode::Esc,
        ]
    );
    assert_eq!(
        decode_all("café".as_bytes()),
        vec![
            KeyCode::Char('c'),
            KeyCode::Char('a'),
            KeyCode::Char('f'),
            KeyCode::Char('é'),
        ]
    );
    assert_eq!(decode_all(b"\x1b[999~x"), vec![KeyCode::Char('x')]);
}

#[test]
fn needs_followup_handles_long_csi_split_utf8_alt_utf8_and_double_esc() {
    // Long SGR mouse sequence (>16 bytes, <64 bytes) waits for terminator.
    assert!(needs_followup(b"\x1b[<35;1234;5678"));
    assert!(needs_followup(b"\x1b[<35;1234;56789"));
    assert!(!needs_followup(b"\x1b[<35;1234;56789M"));

    // Cap at 64 bytes total stops waiting.
    let mut len_63 = b"\x1b[".to_vec();
    len_63.extend_from_slice(&[b'1'; 61]);
    assert_eq!(len_63.len(), 63);
    assert!(needs_followup(&len_63));

    let mut len_64 = b"\x1b[".to_vec();
    len_64.extend_from_slice(&[b'1'; 62]);
    assert_eq!(len_64.len(), 64);
    assert!(!needs_followup(&len_64));

    // Incomplete UTF-8 and Alt+UTF-8 wait; illegal UTF-8 lead bytes do not wait.
    assert!(needs_followup(b"\xc3"));
    assert!(!needs_followup(b"\xc3\xa9"));
    assert!(needs_followup(b"\x1b\xc3"));
    assert!(!needs_followup(b"\x1b\xc3\xa9"));
    assert!(needs_followup(b"\x1b\xe2\x82"));
    assert!(!needs_followup(b"\xf5"));
    assert!(!needs_followup(b"\xc0"));
    assert!(!needs_followup(b"\xc1"));
    assert!(!needs_followup(b"\x1b\xf5"));
    assert!(!needs_followup(b"\x1b\xc0"));
    assert!(!needs_followup(b"\xed\xa0"));

    // Legacy double-ESC modified arrows/CSI wait for full sequence.
    assert!(needs_followup(b"\x1b\x1b"));
    assert!(needs_followup(b"\x1b\x1b["));
    assert!(needs_followup(b"\x1b\x1b[1;"));
    assert!(!needs_followup(b"\x1b\x1b[A"));
    assert!(needs_followup(b"\x1b\x1bO"));
    assert!(!needs_followup(b"\x1b\x1bOA"));
}

#[test]
fn long_and_malformed_csi_never_leak_parameter_bytes() {
    // Complete long SGR mouse sequence followed by normal character.
    assert_eq!(
        decode_all(b"\x1b[<35;1234;56789Mz"),
        vec![KeyCode::Char('z')]
    );

    // Split long SGR mouse sequence arrives in two reads via follow-up.
    let mut split_sgr = b"\x1b[<35;1234;5678".to_vec();
    let mut pushed = false;
    let key = decode_pending_bytes(&mut split_sgr, |buf| {
        if !pushed {
            pushed = true;
            buf.extend_from_slice(b"9Mk");
        }
    });
    assert!(pushed);
    assert_eq!(key, Some(KeyCode::Char('k')));
    assert!(split_sgr.is_empty());

    // Overlong unterminated CSI (>64 bytes) discards all parameter bytes without leaking.
    let mut overlong = b"\x1b[".to_vec();
    overlong.extend_from_slice(&[b'9'; 70]);
    assert_eq!(decode_all(&overlong), Vec::<KeyCode>::new());

    // Overlong CSI terminated by final byte still consumes through terminator and preserves next char.
    overlong.push(b'M');
    overlong.push(b'q');
    assert_eq!(decode_all(&overlong), vec![KeyCode::Char('q')]);

    // Malformed CSI interrupted by control byte discards params and preserves the interrupting byte.
    assert_eq!(decode_all(b"\x1b[12;34\x03"), vec![KeyCode::CtrlC]);
    assert_eq!(decode_all(b"\x1b[12;34\x1b[A"), vec![KeyCode::Up]);

    // Parameter byte after intermediate byte (out-of-order CSI) discards through final byte.
    assert_eq!(decode_all(b"\x1b[1 2mx"), vec![KeyCode::Char('x')]);

    // Truncated CSI after timeout discards params without leaking digits.
    assert_eq!(decode_all(b"\x1b[12;34"), Vec::<KeyCode>::new());
}

#[test]
fn decode_rechecks_followup_after_discarding_ignored_escape() {
    // Focus-in followed by bare ESC whose "[A" arrives during follow-up must decode as Up, not Esc.
    let mut buf = b"\x1b[I\x1b".to_vec();
    let mut followup_calls = 0usize;
    let key = decode_pending_bytes(&mut buf, |pending| {
        followup_calls += 1;
        assert_eq!(pending, b"\x1b");
        pending.extend_from_slice(b"[A");
    });
    assert_eq!(followup_calls, 1);
    assert_eq!(key, Some(KeyCode::Up));
    assert!(buf.is_empty());

    // Focus-in followed by incomplete UTF-8 lead byte waits for continuation byte.
    let mut utf8_buf = b"\x1b[I\xc3".to_vec();
    let mut utf8_followup = 0usize;
    let ch = decode_pending_bytes(&mut utf8_buf, |pending| {
        utf8_followup += 1;
        assert_eq!(pending, b"\xc3");
        pending.push(0xa9);
    });
    assert_eq!(utf8_followup, 1);
    assert_eq!(ch, Some(KeyCode::Char('é')));
    assert!(utf8_buf.is_empty());
}

#[test]
fn decode_alt_modified_sequences_and_double_esc_arrows() {
    assert_eq!(decode_all(b"\x1b\x7f"), vec![KeyCode::AltBackspace]);
    assert_eq!(decode_all(b"\x1b\x08"), vec![KeyCode::AltBackspace]);
    assert_eq!(decode_all(b"\x1b\n"), vec![KeyCode::AltEnter]);
    assert_eq!(decode_all(b"\x1b\r"), vec![KeyCode::AltEnter]);

    // Alt + multi-byte UTF-8 (2-, 3-, and 4-byte scalars, plus split across follow-up).
    assert_eq!(decode_all("\x1bé".as_bytes()), vec![KeyCode::AltChar('é')]);
    assert_eq!(decode_all("\x1b€".as_bytes()), vec![KeyCode::AltChar('€')]);
    assert_eq!(
        decode_all("\x1b😀".as_bytes()),
        vec![KeyCode::AltChar('😀')]
    );
    let mut split_alt_utf8 = b"\x1b\xc3".to_vec();
    let key = decode_pending_bytes(&mut split_alt_utf8, |pending| {
        assert_eq!(pending, b"\x1b\xc3");
        pending.push(0xa9);
    });
    assert_eq!(key, Some(KeyCode::AltChar('é')));
    assert!(split_alt_utf8.is_empty());

    // Standalone double-ESC after timeout still emits two Esc keys.
    assert_eq!(decode_all(b"\x1b\x1b"), vec![KeyCode::Esc, KeyCode::Esc]);

    // Legacy double-ESC modified arrows and CSI.
    assert_eq!(decode_all(b"\x1b\x1b[A"), vec![KeyCode::AltUp]);
    assert_eq!(decode_all(b"\x1b\x1b[B"), vec![KeyCode::AltDown]);
    assert_eq!(
        decode_all(b"\x1b\x1b[C\x1b\x1b[Dx"),
        vec![KeyCode::Char('x')]
    );
    assert_eq!(
        decode_all(b"\x1b\x1bOA\x1b\x1bOB"),
        vec![KeyCode::AltUp, KeyCode::AltDown]
    );

    // Split legacy double-ESC Up arrow arriving in two parts.
    let mut split_double = b"\x1b\x1b".to_vec();
    let double_key = decode_pending_bytes(&mut split_double, |pending| {
        assert_eq!(pending, b"\x1b\x1b");
        pending.extend_from_slice(b"[A");
    });
    assert_eq!(double_key, Some(KeyCode::AltUp));
    assert!(split_double.is_empty());

    // Standalone Alt+[ and Alt+O after follow-up timeout emit AltChar rather than being swallowed.
    assert_eq!(decode_all(b"\x1b["), vec![KeyCode::AltChar('[')]);
    assert_eq!(decode_all(b"\x1bO"), vec![KeyCode::AltChar('O')]);
}

#[test]
fn invalid_utf8_discards_only_ill_formed_prefix_and_preserves_ascii() {
    assert_eq!(
        decode_all(b"\xf5abc"),
        vec![KeyCode::Char('a'), KeyCode::Char('b'), KeyCode::Char('c')]
    );
    assert_eq!(decode_all(b"\xe2\x82x"), vec![KeyCode::Char('x')]);
    assert_eq!(
        decode_all(b"\xc0abc"),
        vec![KeyCode::Char('a'), KeyCode::Char('b'), KeyCode::Char('c')]
    );
    assert_eq!(decode_all(b"\xc1\x81z"), vec![KeyCode::Char('z')]);
    assert_eq!(
        decode_all(b"\xed\xa0\x80ok"),
        vec![KeyCode::Char('o'), KeyCode::Char('k')]
    );
    assert_eq!(decode_all(b"\xf0\x9f\x98!"), vec![KeyCode::Char('!')]);
    assert_eq!(
        decode_all(b"\xffabc"),
        vec![KeyCode::Char('a'), KeyCode::Char('b'), KeyCode::Char('c')]
    );
    assert_eq!(
        decode_all(b"\x80\xbfabc"),
        vec![KeyCode::Char('a'), KeyCode::Char('b'), KeyCode::Char('c')]
    );
    assert_eq!(decode_all(b"\xf4\x90\x80\x80z"), vec![KeyCode::Char('z')]);
    assert_eq!(
        decode_all(b"\x1b\xf5ab"),
        vec![KeyCode::Char('a'), KeyCode::Char('b')]
    );
    assert_eq!(decode_all(b"\x1b\xe2\x82x"), vec![KeyCode::Char('x')]);
}

#[test]
fn decode_pending_nonblocking_preserves_split_escapes_and_utf8() {
    // Split CSI arrow must NOT turn into Esc or drain buffer.
    let mut esc = b"\x1b".to_vec();
    assert_eq!(decode_pending_nonblocking(&mut esc), None);
    assert_eq!(esc, b"\x1b");

    let mut csi = b"\x1b[".to_vec();
    assert_eq!(decode_pending_nonblocking(&mut csi), None);
    assert_eq!(csi, b"\x1b[");

    // Once the final byte arrives, decodes as Up.
    csi.push(b'A');
    assert_eq!(decode_pending_nonblocking(&mut csi), Some(KeyCode::Up));
    assert!(csi.is_empty());

    // Split multi-byte UTF-8 stays intact instead of being dropped.
    let mut utf8 = vec![0xe6, 0xbc];
    assert_eq!(decode_pending_nonblocking(&mut utf8), None);
    assert_eq!(utf8, vec![0xe6, 0xbc]);
    utf8.push(0xa2);
    assert_eq!(
        decode_pending_nonblocking(&mut utf8),
        Some(KeyCode::Char('漢'))
    );
    assert!(utf8.is_empty());

    // Ignored focus-in escape followed by split ESC leaves the ESC intact.
    let mut mix = b"\x1b[I\x1b[".to_vec();
    assert_eq!(decode_pending_nonblocking(&mut mix), None);
    assert_eq!(mix, b"\x1b[");

    // Full paste burst decodes completely without blocking.
    let mut burst = b"libbinpy\r".to_vec();
    let mut keys = Vec::new();
    while let Some(k) = decode_pending_nonblocking(&mut burst) {
        keys.push(k);
    }
    assert_eq!(
        keys,
        vec![
            KeyCode::Char('l'),
            KeyCode::Char('i'),
            KeyCode::Char('b'),
            KeyCode::Char('b'),
            KeyCode::Char('i'),
            KeyCode::Char('n'),
            KeyCode::Char('p'),
            KeyCode::Char('y'),
            KeyCode::Enter,
        ]
    );
    assert!(burst.is_empty());
}
