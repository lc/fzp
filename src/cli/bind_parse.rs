//! Parsers for `--bind`, `--expect`, `--height`, `--border`, and `--preview-window`.

use crate::domain::{
    BindAction, BindEvent, BorderStyle, HeightSpec, KeyBinding, KeyCode, PreviewPosition,
    PreviewWindowSpec,
};

pub fn parse_key_name(s: &str) -> Result<KeyCode, String> {
    if s.is_empty() {
        return Err("empty key name".to_string());
    }

    let mut chars = s.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        return Ok(KeyCode::Char(ch));
    }

    let lower = s.to_ascii_lowercase();
    match lower.as_str() {
        "enter" | "return" | "ctrl-m" => return Ok(KeyCode::Enter),
        "alt-enter" | "alt-return" => return Ok(KeyCode::AltEnter),
        "esc" | "escape" => return Ok(KeyCode::Esc),
        "tab" | "ctrl-i" => return Ok(KeyCode::Tab),
        "btab" | "shift-tab" => return Ok(KeyCode::BackTab),
        "bspace" | "bs" | "backspace" => return Ok(KeyCode::Backspace),
        "del" | "delete" => return Ok(KeyCode::Delete),
        "space" => return Ok(KeyCode::Char(' ')),
        "alt-space" => return Ok(KeyCode::AltChar(' ')),
        "up" => return Ok(KeyCode::Up),
        "down" => return Ok(KeyCode::Down),
        "left" => return Ok(KeyCode::Left),
        "right" => return Ok(KeyCode::Right),
        "shift-up" => return Ok(KeyCode::ShiftUp),
        "shift-down" => return Ok(KeyCode::ShiftDown),
        "alt-up" => return Ok(KeyCode::AltUp),
        "alt-down" => return Ok(KeyCode::AltDown),
        "home" => return Ok(KeyCode::Home),
        "end" => return Ok(KeyCode::End),
        "pgup" | "page-up" => return Ok(KeyCode::PageUp),
        "pgdn" | "page-down" => return Ok(KeyCode::PageDown),
        _ => {}
    }

    if let Some(rest) = lower.strip_prefix("f") {
        if let Ok(n) = rest.parse::<u8>() {
            if (1..=12).contains(&n) {
                return Ok(KeyCode::F(n));
            }
        }
    }

    if let Some(rest) = lower.strip_prefix("ctrl-") {
        if rest.len() == 1 {
            let key = match rest.as_bytes()[0] {
                b'a' => Some(KeyCode::CtrlA),
                b'b' => Some(KeyCode::CtrlB),
                b'c' => Some(KeyCode::CtrlC),
                b'd' => Some(KeyCode::CtrlD),
                b'e' => Some(KeyCode::CtrlE),
                b'f' => Some(KeyCode::CtrlF),
                b'g' => Some(KeyCode::CtrlG),
                b'h' => Some(KeyCode::CtrlH),
                b'j' => Some(KeyCode::CtrlJ),
                b'k' => Some(KeyCode::CtrlK),
                b'l' => Some(KeyCode::CtrlL),
                b'n' => Some(KeyCode::CtrlN),
                b'o' => Some(KeyCode::CtrlO),
                b'p' => Some(KeyCode::CtrlP),
                b'q' => Some(KeyCode::CtrlQ),
                b'r' => Some(KeyCode::CtrlR),
                b's' => Some(KeyCode::CtrlS),
                b't' => Some(KeyCode::CtrlT),
                b'u' => Some(KeyCode::CtrlU),
                b'v' => Some(KeyCode::CtrlV),
                b'w' => Some(KeyCode::CtrlW),
                b'x' => Some(KeyCode::CtrlX),
                b'y' => Some(KeyCode::CtrlY),
                b'z' => Some(KeyCode::CtrlZ),
                _ => None,
            };
            if let Some(k) = key {
                return Ok(k);
            }
        }
    }

    if lower.starts_with("alt-") {
        // Preserve original character case after the 4-byte ASCII "alt-" prefix.
        let rest = &s[4..];
        let mut rchars = rest.chars();
        if let (Some(ch), None) = (rchars.next(), rchars.next()) {
            return Ok(KeyCode::AltChar(ch));
        }
    }

    Err(format!("unknown key name '{}'", s))
}

fn parse_bind_event(s: &str) -> Result<BindEvent, String> {
    match s.to_ascii_lowercase().as_str() {
        "change" => Ok(BindEvent::Change),
        "start" => Ok(BindEvent::Start),
        "load" => Ok(BindEvent::Load),
        "focus" => Ok(BindEvent::Focus),
        "zero" => Ok(BindEvent::Zero),
        "one" => Ok(BindEvent::One),
        "result" => Ok(BindEvent::Result),
        _ => Ok(BindEvent::Key(parse_key_name(s)?)),
    }
}

fn matching_close_delim(open: u8) -> Option<u8> {
    match open {
        b'(' => Some(b')'),
        b'[' => Some(b']'),
        b'{' => Some(b'}'),
        b'<' => Some(b'>'),
        b'~' => Some(b'~'),
        _ => None,
    }
}

/// Scans a delimited action argument starting at `open_pos` (which points at `open`),
/// respecting nested paired delimiters, backslash escapes, and single/double quotes.
/// Returns `(arg_slice, next_pos_after_close)`.
fn scan_delimited_arg(spec: &str, open_pos: usize) -> Result<(&str, usize), String> {
    let bytes = spec.as_bytes();
    let open = bytes[open_pos];
    let close = matching_close_delim(open)
        .ok_or_else(|| format!("invalid action delimiter '{}'", open as char))?;
    let nested = open != close;
    let start = open_pos + 1;
    let mut i = start;
    let mut depth: usize = 1;
    let mut in_sq = false;
    let mut in_dq = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_sq {
            if b == b'\'' {
                in_sq = false;
            }
            i += 1;
            continue;
        }
        if in_dq {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_dq = false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if b == b'\'' {
            in_sq = true;
            i += 1;
            continue;
        }
        if b == b'"' {
            in_dq = true;
            i += 1;
            continue;
        }
        if nested && b == open {
            depth += 1;
            i += 1;
            continue;
        }
        if b == close {
            depth -= 1;
            if depth == 0 {
                return Ok((&spec[start..i], i + 1));
            }
        }
        i += 1;
    }

    Err(format!(
        "unclosed '{}' in --bind action argument",
        open as char
    ))
}

fn accepts_colon_arg(action_lower: &str) -> bool {
    matches!(
        action_lower,
        "reload" | "execute" | "execute-silent" | "become" | "change-prompt"
    )
}

fn build_bind_action(name: &str, arg: Option<&str>) -> Result<BindAction, String> {
    let lower = name.to_ascii_lowercase();
    let require_arg = || {
        arg.map(str::to_string)
            .ok_or_else(|| format!("--bind action '{}' requires an argument", name))
    };
    let reject_arg = || -> Result<(), String> {
        if arg.is_some() {
            Err(format!(
                "--bind action '{}' does not accept an argument",
                name
            ))
        } else {
            Ok(())
        }
    };

    match lower.as_str() {
        "abort" | "cancel" => {
            reject_arg()?;
            Ok(BindAction::Abort)
        }
        "accept" => {
            reject_arg()?;
            Ok(BindAction::Accept)
        }
        "accept-non-empty" => {
            reject_arg()?;
            Ok(BindAction::AcceptNonEmpty)
        }
        "up" => {
            reject_arg()?;
            Ok(BindAction::Up)
        }
        "down" => {
            reject_arg()?;
            Ok(BindAction::Down)
        }
        "page-up" | "pgup" => {
            reject_arg()?;
            Ok(BindAction::PageUp)
        }
        "page-down" | "pgdn" => {
            reject_arg()?;
            Ok(BindAction::PageDown)
        }
        "half-page-up" => {
            reject_arg()?;
            Ok(BindAction::HalfPageUp)
        }
        "half-page-down" => {
            reject_arg()?;
            Ok(BindAction::HalfPageDown)
        }
        "top" | "first" => {
            reject_arg()?;
            Ok(BindAction::Top)
        }
        "bottom" | "last" => {
            reject_arg()?;
            Ok(BindAction::Bottom)
        }
        "toggle" => {
            reject_arg()?;
            Ok(BindAction::Toggle)
        }
        "toggle-down" => {
            reject_arg()?;
            Ok(BindAction::ToggleDown)
        }
        "toggle-up" => {
            reject_arg()?;
            Ok(BindAction::ToggleUp)
        }
        "select-all" => {
            reject_arg()?;
            Ok(BindAction::SelectAll)
        }
        "deselect-all" => {
            reject_arg()?;
            Ok(BindAction::DeselectAll)
        }
        "toggle-all" => {
            reject_arg()?;
            Ok(BindAction::ToggleAll)
        }
        "clear-selection" => {
            reject_arg()?;
            Ok(BindAction::ClearSelection)
        }
        "clear-query" => {
            reject_arg()?;
            Ok(BindAction::ClearQuery)
        }
        "toggle-preview" => {
            reject_arg()?;
            Ok(BindAction::TogglePreview)
        }
        "preview-up" => {
            let n = parse_optional_scroll_count(name, arg)?;
            Ok(BindAction::PreviewUp(n))
        }
        "preview-down" => {
            let n = parse_optional_scroll_count(name, arg)?;
            Ok(BindAction::PreviewDown(n))
        }
        "preview-page-up" => {
            reject_arg()?;
            Ok(BindAction::PreviewPageUp)
        }
        "preview-page-down" => {
            reject_arg()?;
            Ok(BindAction::PreviewPageDown)
        }
        "preview-half-page-up" => {
            reject_arg()?;
            Ok(BindAction::PreviewHalfPageUp)
        }
        "preview-half-page-down" => {
            reject_arg()?;
            Ok(BindAction::PreviewHalfPageDown)
        }
        "preview-top" => {
            reject_arg()?;
            Ok(BindAction::PreviewTop)
        }
        "preview-bottom" => {
            reject_arg()?;
            Ok(BindAction::PreviewBottom)
        }
        "reload" => Ok(BindAction::Reload(require_arg()?)),
        "execute" => Ok(BindAction::Execute(require_arg()?)),
        "execute-silent" => Ok(BindAction::ExecuteSilent(require_arg()?)),
        "become" => Ok(BindAction::Become(require_arg()?)),
        "change-prompt" => Ok(BindAction::ChangePrompt(require_arg()?)),
        _ => Err(format!("unknown --bind action '{}'", name)),
    }
}

fn parse_optional_scroll_count(name: &str, arg: Option<&str>) -> Result<usize, String> {
    match arg {
        None | Some("") => Ok(1),
        Some(raw) => {
            let n: usize = raw
                .trim()
                .parse()
                .map_err(|_| format!("invalid count '{}' for '{}'", raw, name))?;
            if n == 0 {
                return Err(format!("count for '{}' must be >= 1", name));
            }
            Ok(n)
        }
    }
}

/// Parses a comma-separated `--bind` specification into a list of `KeyBinding` rules.
///
/// Each rule has the form `event:action[+action...]`, where parameterized command actions
/// (`execute`, `execute-silent`, `reload`, `become`, `change-prompt`) accept arguments
/// delimited by `(...)`, `[...]`, `{...}`, `<...>`, `~...~`, or `:rest-of-spec`, and
/// `preview-up` / `preview-down` accept an optional delimited line count (e.g. `preview-up(3)`).
pub fn parse_bind_spec(spec: &str) -> Result<Vec<KeyBinding>, String> {
    let bytes = spec.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;
    let mut out = Vec::new();

    while pos < len {
        while pos < len && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= len {
            break;
        }

        let ev_start = pos;
        while pos < len && bytes[pos] != b':' {
            pos += 1;
        }
        if pos >= len {
            return Err(format!(
                "missing ':' in --bind rule '{}'",
                &spec[ev_start..]
            ));
        }
        let event_str = spec[ev_start..pos].trim();
        let event = parse_bind_event(event_str)?;
        pos += 1;

        let mut actions = Vec::new();
        loop {
            while pos < len && (bytes[pos] == b' ' || bytes[pos] == b'\t') {
                pos += 1;
            }
            let act_start = pos;
            while pos < len
                && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'-' || bytes[pos] == b'_')
            {
                pos += 1;
            }
            if pos == act_start {
                return Err(format!(
                    "expected action name in --bind near '{}'",
                    &spec[pos..]
                ));
            }
            let act_name = &spec[act_start..pos];
            let act_lower = act_name.to_ascii_lowercase();

            let mut arg: Option<&str> = None;
            if pos < len {
                let next_b = bytes[pos];
                if matching_close_delim(next_b).is_some() {
                    let (slice, next_pos) = scan_delimited_arg(spec, pos)?;
                    arg = Some(slice);
                    pos = next_pos;
                } else if next_b == b':' && accepts_colon_arg(&act_lower) {
                    // `action:rest` consumes the remainder of the --bind spec, matching fzf.
                    arg = Some(&spec[pos + 1..]);
                    pos = len;
                }
            }

            actions.push(build_bind_action(act_name, arg)?);

            while pos < len && (bytes[pos] == b' ' || bytes[pos] == b'\t') {
                pos += 1;
            }
            if pos >= len {
                break;
            }
            match bytes[pos] {
                b'+' => {
                    pos += 1;
                }
                b',' => {
                    pos += 1;
                    break;
                }
                other => {
                    return Err(format!(
                        "unexpected character '{}' in --bind near '{}'",
                        other as char,
                        &spec[pos..]
                    ));
                }
            }
        }

        out.push(KeyBinding { event, actions });
    }

    Ok(out)
}

pub fn parse_expect_spec(spec: &str) -> Result<Vec<KeyCode>, String> {
    let mut out = Vec::new();
    for part in spec.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        out.push(parse_key_name(trimmed)?);
    }
    Ok(out)
}

/// Parses a `--height` specification (`40%`, `~40%`, `20`, `~20`, `100%`).
pub fn parse_height_spec(spec: &str) -> Result<HeightSpec, String> {
    let s = spec.trim();
    if s.is_empty() {
        return Err("empty --height specification".to_string());
    }
    let (adaptive, rest) = match s.strip_prefix('~') {
        Some(r) => (true, r),
        None => (false, s),
    };
    if let Some(pct_str) = rest.strip_suffix('%') {
        let pct: u8 = pct_str
            .parse()
            .map_err(|_| format!("invalid --height '{}'", spec))?;
        if pct == 0 || pct > 100 {
            return Err(format!(
                "invalid --height '{}': percentage must be in 1..=100",
                spec
            ));
        }
        return Ok(if adaptive {
            HeightSpec::AdaptivePercent(pct)
        } else {
            HeightSpec::Percent(pct)
        });
    }
    let lines: u16 = rest
        .parse()
        .map_err(|_| format!("invalid --height '{}'", spec))?;
    if lines == 0 {
        return Err(format!("invalid --height '{}': lines must be >= 1", spec));
    }
    Ok(if adaptive {
        HeightSpec::AdaptiveFixed(lines)
    } else {
        HeightSpec::Fixed(lines)
    })
}

pub fn parse_border_style(spec: &str) -> Result<BorderStyle, String> {
    match spec.trim().to_ascii_lowercase().as_str() {
        "rounded" => Ok(BorderStyle::Rounded),
        "sharp" => Ok(BorderStyle::Sharp),
        "bold" => Ok(BorderStyle::Bold),
        "double" => Ok(BorderStyle::Double),
        "horizontal" => Ok(BorderStyle::Horizontal),
        "vertical" => Ok(BorderStyle::Vertical),
        "top" => Ok(BorderStyle::Top),
        "bottom" => Ok(BorderStyle::Bottom),
        "left" => Ok(BorderStyle::Left),
        "right" => Ok(BorderStyle::Right),
        "none" => Ok(BorderStyle::None),
        _ => Err(format!(
            "invalid --border style '{}': expected rounded|sharp|bold|double|horizontal|vertical|top|bottom|left|right|none",
            spec
        )),
    }
}

pub fn parse_preview_window(spec: &str) -> Result<PreviewWindowSpec, String> {
    let mut win = PreviewWindowSpec::default();
    for raw_tok in spec.split(':') {
        let tok = raw_tok.trim();
        if tok.is_empty() {
            continue;
        }
        let lower = tok.to_ascii_lowercase();
        match lower.as_str() {
            "right" => win.position = PreviewPosition::Right,
            "left" => win.position = PreviewPosition::Left,
            "up" | "top" => win.position = PreviewPosition::Up,
            "down" | "bottom" => win.position = PreviewPosition::Down,
            "hidden" => win.hidden = true,
            "nohidden" => win.hidden = false,
            "wrap" => win.wrap = true,
            "nowrap" => win.wrap = false,
            "follow" => win.follow = true,
            "nofollow" => win.follow = false,
            "border" | "border-rounded" => win.border = BorderStyle::Rounded,
            "border-sharp" => win.border = BorderStyle::Sharp,
            "border-bold" => win.border = BorderStyle::Bold,
            "border-double" => win.border = BorderStyle::Double,
            "border-horizontal" => win.border = BorderStyle::Horizontal,
            "border-vertical" => win.border = BorderStyle::Vertical,
            "border-top" => win.border = BorderStyle::Top,
            "border-bottom" => win.border = BorderStyle::Bottom,
            "border-left" => win.border = BorderStyle::Left,
            "border-right" => win.border = BorderStyle::Right,
            "border-none" | "noborder" => win.border = BorderStyle::None,
            _ => {
                if let Some(off_str) = tok.strip_prefix('+') {
                    let off: usize = off_str
                        .parse()
                        .map_err(|_| format!("invalid --preview-window scroll offset '{}'", tok))?;
                    win.scroll_offset = off;
                } else if let Some(pct_str) = tok.strip_suffix('%') {
                    let pct: u8 = pct_str
                        .parse()
                        .map_err(|_| format!("invalid --preview-window size '{}'", tok))?;
                    if pct == 0 || pct > 100 {
                        return Err(format!(
                            "invalid --preview-window size '{}': expected 1%..=100%",
                            tok
                        ));
                    }
                    win.size_percent = pct;
                    win.size_fixed = None;
                } else if let Ok(fixed) = tok.parse::<u16>() {
                    win.size_fixed = Some(fixed);
                } else {
                    return Err(format!("invalid --preview-window option '{}'", tok));
                }
            }
        }
    }
    Ok(win)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_name_parsing_covers_named_ctrl_alt_fn_and_single_chars() {
        assert_eq!(parse_key_name("enter").unwrap(), KeyCode::Enter);
        assert_eq!(parse_key_name("alt-enter").unwrap(), KeyCode::AltEnter);
        assert_eq!(parse_key_name("btab").unwrap(), KeyCode::BackTab);
        assert_eq!(parse_key_name("shift-tab").unwrap(), KeyCode::BackTab);
        assert_eq!(parse_key_name("bspace").unwrap(), KeyCode::Backspace);
        assert_eq!(parse_key_name("bs").unwrap(), KeyCode::Backspace);
        assert_eq!(parse_key_name("del").unwrap(), KeyCode::Delete);
        assert_eq!(parse_key_name("space").unwrap(), KeyCode::Char(' '));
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
                actions: vec![BindAction::Reload("rg --line-number {q} || true".to_string())],
            }]
        );

        assert!(parse_bind_spec("ctrl-a:execute(unclosed").is_err());
        assert!(parse_bind_spec("ctrl-a:unknown-action").is_err());
        assert!(parse_bind_spec("missing-colon").is_err());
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

        assert_eq!(
            parse_expect_spec("ctrl-t,alt-enter,f2").unwrap(),
            vec![KeyCode::CtrlT, KeyCode::AltEnter, KeyCode::F(2)]
        );

        let win = parse_preview_window("down:60%:hidden:wrap:follow:border-sharp:+12").unwrap();
        assert_eq!(win.position, PreviewPosition::Down);
        assert_eq!(win.size_percent, 60);
        assert_eq!(win.size_fixed, None);
        assert!(win.hidden);
        assert!(win.wrap);
        assert!(win.follow);
        assert_eq!(win.border, BorderStyle::Sharp);
        assert_eq!(win.scroll_offset, 12);

        let fixed = parse_preview_window("left:40:noborder").unwrap();
        assert_eq!(fixed.position, PreviewPosition::Left);
        assert_eq!(fixed.size_fixed, Some(40));
        assert_eq!(fixed.border, BorderStyle::None);
    }
}
