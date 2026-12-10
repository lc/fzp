//! Parsers for `--bind`, `--expect`, `--height`, `--border`, and `--preview-window`.

use crate::domain::{
    BindAction, BindEvent, BorderStyle, ExpectKey, HeightSpec, KeyBinding, KeyCode,
    PreviewPosition, PreviewWindowSpec,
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
        "alt-bspace" | "alt-bs" | "alt-backspace" => return Ok(KeyCode::AltBackspace),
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
        b'!' | b'@' | b'#' | b'$' | b'%' | b'^' | b'&' | b'*' | b';' | b'/' | b'|' | b'~' => {
            Some(open)
        }
        _ => None,
    }
}

/// Scans a delimited action argument starting at `open_pos` (which points at `open`).
///
/// Paired delimiters (`()[]{}<>`) track balanced delimiter nesting without quote or backslash
/// swallowing (matching `fzf`, so `change-prompt(Don't> )` and `change-prompt(C:\)` close cleanly).
/// Symmetric delimiters (`!@#$%^&*;/|~`) end at the next identical byte.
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

    while i < bytes.len() {
        let b = bytes[i];
        if nested && b == open {
            depth += 1;
        } else if b == close {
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
        "abort" => {
            reject_arg()?;
            Ok(BindAction::Abort)
        }
        "cancel" => {
            reject_arg()?;
            Ok(BindAction::Cancel)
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
        "clear-selection" | "clear-multi" => {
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

fn is_alt_space_token(s: &str) -> bool {
    s.len() == 5 && s[..4].eq_ignore_ascii_case("alt-") && s.as_bytes()[4] == b' '
}

/// Parses a comma-separated `--bind` specification into a list of `KeyBinding` rules.
///
/// Each rule has the form `event:action[+action...]`, where parameterized command actions
/// (`execute`, `execute-silent`, `reload`, `become`, `change-prompt`) accept arguments
/// delimited by paired (`(...)`, `[...]`, `{...}`, `<...>`) or symmetric (`!@#$%^&*;/|~`)
/// delimiters, or `:rest-of-spec`, and `preview-up` / `preview-down` accept an optional
/// delimited line count (e.g. `preview-up(3)`).
pub fn parse_bind_spec(spec: &str) -> Result<Vec<KeyBinding>, String> {
    let bytes = spec.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;
    let mut out = Vec::new();

    while pos < len {
        while pos < len && bytes[pos].is_ascii_whitespace() {
            // Preserve a literal space key binding (` :abort`).
            if bytes[pos] == b' ' && pos + 1 < len && bytes[pos + 1] == b':' {
                break;
            }
            pos += 1;
        }
        if pos >= len {
            break;
        }

        let ev_start = pos;
        if bytes[pos] == b':' {
            // Literal `:` key binding (`::abort`).
            pos += 1;
        } else {
            while pos < len && bytes[pos] != b':' {
                pos += 1;
            }
            if pos + 1 < len
                && bytes[pos] == b':'
                && bytes[pos + 1] == b':'
                && spec[ev_start..pos].eq_ignore_ascii_case("alt-")
            {
                pos += 1;
            }
        }
        if pos >= len || bytes[pos] != b':' {
            return Err(format!(
                "missing ':' in --bind rule '{}'",
                &spec[ev_start..]
            ));
        }
        let raw_event = &spec[ev_start..pos];
        let event_str = if raw_event == " " || is_alt_space_token(raw_event) {
            raw_event
        } else {
            raw_event.trim()
        };
        let event = parse_bind_event(event_str)?;
        pos += 1;

        let mut actions = Vec::new();
        loop {
            while pos < len && bytes[pos].is_ascii_whitespace() {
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

            while pos < len && bytes[pos].is_ascii_whitespace() {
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

fn normalize_expect_token(part: &str) -> &str {
    if part == " " {
        return " ";
    }
    let trimmed_start = part.trim_start();
    if is_alt_space_token(trimmed_start) {
        return trimmed_start;
    }
    part.trim()
}

/// Parses a comma-separated `--expect` key list, retaining user-supplied key spellings
/// and rejecting empty or malformed entries.
pub fn parse_expect_spec(spec: &str) -> Result<Vec<ExpectKey>, String> {
    if spec.is_empty() {
        return Err("empty --expect key list".to_string());
    }
    let mut out = Vec::new();
    for part in spec.split(',') {
        let token = normalize_expect_token(part);
        if token.is_empty() {
            return Err(format!("empty key entry in --expect '{}'", spec));
        }
        let key = parse_key_name(token)?;
        out.push(ExpectKey::new(key, token));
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

/// Overlays tokens from `spec` (delimited by `:` or `,`) onto `win` atomically.
pub fn parse_preview_window_into(win: &mut PreviewWindowSpec, spec: &str) -> Result<(), String> {
    let mut next = win.clone();
    for raw_tok in spec.split([':', ',']) {
        let tok = raw_tok.trim();
        if tok.is_empty() {
            continue;
        }
        let lower = tok.to_ascii_lowercase();
        match lower.as_str() {
            "right" => next.position = PreviewPosition::Right,
            "left" => next.position = PreviewPosition::Left,
            "up" | "top" => next.position = PreviewPosition::Up,
            "down" | "bottom" => next.position = PreviewPosition::Down,
            "hidden" => next.hidden = true,
            "nohidden" => next.hidden = false,
            "wrap" => next.wrap = true,
            "nowrap" => next.wrap = false,
            "follow" => next.follow = true,
            "nofollow" => next.follow = false,
            "border" | "border-rounded" => next.border = BorderStyle::Rounded,
            "border-sharp" => next.border = BorderStyle::Sharp,
            "border-bold" => next.border = BorderStyle::Bold,
            "border-double" => next.border = BorderStyle::Double,
            "border-horizontal" => next.border = BorderStyle::Horizontal,
            "border-vertical" => next.border = BorderStyle::Vertical,
            "border-top" => next.border = BorderStyle::Top,
            "border-bottom" => next.border = BorderStyle::Bottom,
            "border-left" => next.border = BorderStyle::Left,
            "border-right" => next.border = BorderStyle::Right,
            "border-none" | "noborder" => next.border = BorderStyle::None,
            _ => {
                if let Some(off_str) = tok.strip_prefix('+') {
                    let off: usize = off_str
                        .parse()
                        .map_err(|_| format!("invalid --preview-window scroll offset '{}'", tok))?;
                    // Preview scroll offsets are 1-based (`+0` and `+1` both map to row 0).
                    next.scroll_offset = off.saturating_sub(1);
                } else if let Some(pct_str) = tok.strip_suffix('%') {
                    let pct: u8 = pct_str
                        .parse()
                        .map_err(|_| format!("invalid --preview-window size '{}'", tok))?;
                    if pct > 100 {
                        return Err(format!(
                            "invalid --preview-window size '{}': expected 0%..=100%",
                            tok
                        ));
                    }
                    if pct == 0 {
                        next.size_fixed = Some(0);
                    } else {
                        next.size_percent = pct;
                        next.size_fixed = None;
                    }
                } else if let Ok(fixed) = tok.parse::<u16>() {
                    next.size_fixed = Some(fixed);
                } else {
                    return Err(format!("invalid --preview-window option '{}'", tok));
                }
            }
        }
    }
    *win = next;
    Ok(())
}

pub fn parse_preview_window(spec: &str) -> Result<PreviewWindowSpec, String> {
    let mut win = PreviewWindowSpec::default();
    parse_preview_window_into(&mut win, spec)?;
    Ok(win)
}
