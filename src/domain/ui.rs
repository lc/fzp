/// Terminal dimensions in columns and rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermSize {
    pub cols: u16,
    pub rows: u16,
}

/// Decoded terminal key input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyCode {
    Char(char),
    AltChar(char),
    Enter,
    AltEnter,
    Esc,
    Backspace,
    AltBackspace,
    Delete,
    Tab,
    BackTab,
    Up,
    Down,
    Left,
    Right,
    ShiftUp,
    ShiftDown,
    AltUp,
    AltDown,
    Home,
    End,
    PageUp,
    PageDown,
    F(u8),
    CtrlA,
    CtrlB,
    CtrlC,
    CtrlD,
    CtrlE,
    CtrlF,
    CtrlG,
    CtrlH,
    CtrlJ,
    CtrlK,
    CtrlL,
    CtrlN,
    CtrlO,
    CtrlP,
    CtrlQ,
    CtrlR,
    CtrlS,
    CtrlT,
    CtrlU,
    CtrlV,
    CtrlW,
    CtrlX,
    CtrlY,
    CtrlZ,
}

impl KeyCode {
    /// Canonical `fzf` key name used for `--expect` output.
    pub fn fzf_name(self) -> String {
        match self {
            KeyCode::Char(' ') => "space".to_string(),
            KeyCode::Char(c) => c.to_string(),
            KeyCode::AltChar(' ') => "alt-space".to_string(),
            KeyCode::AltChar(c) => format!("alt-{}", c),
            KeyCode::Enter => "enter".to_string(),
            KeyCode::AltEnter => "alt-enter".to_string(),
            KeyCode::Esc => "esc".to_string(),
            KeyCode::Backspace => "bspace".to_string(),
            KeyCode::AltBackspace => "alt-bspace".to_string(),
            KeyCode::Delete => "del".to_string(),
            KeyCode::Tab => "tab".to_string(),
            KeyCode::BackTab => "btab".to_string(),
            KeyCode::Up => "up".to_string(),
            KeyCode::Down => "down".to_string(),
            KeyCode::Left => "left".to_string(),
            KeyCode::Right => "right".to_string(),
            KeyCode::ShiftUp => "shift-up".to_string(),
            KeyCode::ShiftDown => "shift-down".to_string(),
            KeyCode::AltUp => "alt-up".to_string(),
            KeyCode::AltDown => "alt-down".to_string(),
            KeyCode::Home => "home".to_string(),
            KeyCode::End => "end".to_string(),
            KeyCode::PageUp => "pgup".to_string(),
            KeyCode::PageDown => "pgdn".to_string(),
            KeyCode::F(n) => format!("f{}", n),
            KeyCode::CtrlA => "ctrl-a".to_string(),
            KeyCode::CtrlB => "ctrl-b".to_string(),
            KeyCode::CtrlC => "ctrl-c".to_string(),
            KeyCode::CtrlD => "ctrl-d".to_string(),
            KeyCode::CtrlE => "ctrl-e".to_string(),
            KeyCode::CtrlF => "ctrl-f".to_string(),
            KeyCode::CtrlG => "ctrl-g".to_string(),
            KeyCode::CtrlH => "ctrl-h".to_string(),
            KeyCode::CtrlJ => "ctrl-j".to_string(),
            KeyCode::CtrlK => "ctrl-k".to_string(),
            KeyCode::CtrlL => "ctrl-l".to_string(),
            KeyCode::CtrlN => "ctrl-n".to_string(),
            KeyCode::CtrlO => "ctrl-o".to_string(),
            KeyCode::CtrlP => "ctrl-p".to_string(),
            KeyCode::CtrlQ => "ctrl-q".to_string(),
            KeyCode::CtrlR => "ctrl-r".to_string(),
            KeyCode::CtrlS => "ctrl-s".to_string(),
            KeyCode::CtrlT => "ctrl-t".to_string(),
            KeyCode::CtrlU => "ctrl-u".to_string(),
            KeyCode::CtrlV => "ctrl-v".to_string(),
            KeyCode::CtrlW => "ctrl-w".to_string(),
            KeyCode::CtrlX => "ctrl-x".to_string(),
            KeyCode::CtrlY => "ctrl-y".to_string(),
            KeyCode::CtrlZ => "ctrl-z".to_string(),
        }
    }
}

/// Terminal event delivered by `TerminalBackend::poll_event`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TermEvent {
    Key(KeyCode),
    Resize(TermSize),
}

/// Prompt and list vertical orientation (`--layout`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LayoutMode {
    #[default]
    Default,
    Reverse,
}

/// TUI height specification (`--height`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HeightSpec {
    #[default]
    FullScreen,
    Fixed(u16),
    Percent(u8),
    AdaptiveFixed(u16),
    AdaptivePercent(u8),
}

impl HeightSpec {
    /// Resolves maximum inline rows for a given terminal height, or `None` for full-screen mode.
    /// `min_height` acts as a floor only for percentage heights (matching `fzf --min-height`).
    pub fn resolve_max_rows(self, term_rows: u16, min_height: u16) -> Option<u16> {
        let cap = term_rows.max(1);
        let raw = match self {
            HeightSpec::FullScreen => return None,
            HeightSpec::Fixed(n) | HeightSpec::AdaptiveFixed(n) => n,
            HeightSpec::Percent(pct) | HeightSpec::AdaptivePercent(pct) => {
                (((term_rows as u32 * pct.min(100) as u32) / 100) as u16).max(min_height)
            }
        };
        Some(raw.min(cap).max(1))
    }

    #[inline]
    pub fn is_adaptive(self) -> bool {
        matches!(
            self,
            HeightSpec::AdaptiveFixed(_) | HeightSpec::AdaptivePercent(_)
        )
    }
}

/// Terminal presentation mode requested on `TerminalBackend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScreenMode {
    #[default]
    Alternate,
    Inline {
        height: HeightSpec,
        min_height: u16,
        min_rows: u16,
    },
}

impl ScreenMode {
    /// Resolves the maximum row allocation for the current terminal height.
    #[inline]
    pub fn resolved_max_rows(self, term_rows: u16) -> u16 {
        let cap = term_rows.max(1);
        match self {
            ScreenMode::Alternate => cap,
            ScreenMode::Inline {
                height, min_height, ..
            } => height.resolve_max_rows(cap, min_height).unwrap_or(cap),
        }
    }

    #[inline]
    pub fn is_adaptive(self) -> bool {
        match self {
            ScreenMode::Alternate => false,
            ScreenMode::Inline { height, .. } => height.is_adaptive(),
        }
    }
}

/// Box-drawing border style (`--border` and preview window borders).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BorderStyle {
    #[default]
    None,
    Rounded,
    Sharp,
    Bold,
    Double,
    Horizontal,
    Vertical,
    Top,
    Bottom,
    Left,
    Right,
}

impl BorderStyle {
    #[inline]
    pub fn has_top(self) -> bool {
        !matches!(
            self,
            BorderStyle::None
                | BorderStyle::Vertical
                | BorderStyle::Bottom
                | BorderStyle::Left
                | BorderStyle::Right
        )
    }

    #[inline]
    pub fn has_bottom(self) -> bool {
        !matches!(
            self,
            BorderStyle::None
                | BorderStyle::Vertical
                | BorderStyle::Top
                | BorderStyle::Left
                | BorderStyle::Right
        )
    }

    #[inline]
    pub fn has_left(self) -> bool {
        !matches!(
            self,
            BorderStyle::None
                | BorderStyle::Horizontal
                | BorderStyle::Top
                | BorderStyle::Bottom
                | BorderStyle::Right
        )
    }

    #[inline]
    pub fn has_right(self) -> bool {
        !matches!(
            self,
            BorderStyle::None
                | BorderStyle::Horizontal
                | BorderStyle::Top
                | BorderStyle::Bottom
                | BorderStyle::Left
        )
    }

    /// Returns `(tl, tr, bl, br, h, v)` box-drawing strings.
    pub fn glyphs(
        self,
    ) -> (
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
    ) {
        match self {
            BorderStyle::Rounded => ("╭", "╮", "╰", "╯", "─", "│"),
            BorderStyle::Sharp
            | BorderStyle::Horizontal
            | BorderStyle::Vertical
            | BorderStyle::Top
            | BorderStyle::Bottom
            | BorderStyle::Left
            | BorderStyle::Right => ("┌", "┐", "└", "┘", "─", "│"),
            BorderStyle::Bold => ("┏", "┓", "┗", "┛", "━", "┃"),
            BorderStyle::Double => ("╔", "╗", "╚", "╝", "═", "║"),
            BorderStyle::None => (" ", " ", " ", " ", " ", " "),
        }
    }
}

/// Placement of the `--preview` pane relative to the candidate list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PreviewPosition {
    #[default]
    Right,
    Left,
    Up,
    Down,
}

/// Preview pane geometry and behavior (`--preview-window`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewWindowSpec {
    pub position: PreviewPosition,
    pub size_percent: u8,
    pub size_fixed: Option<u16>,
    pub hidden: bool,
    pub border: BorderStyle,
    pub wrap: bool,
    pub follow: bool,
    pub scroll_offset: usize,
}

impl Default for PreviewWindowSpec {
    fn default() -> Self {
        Self {
            position: PreviewPosition::Right,
            size_percent: 50,
            size_fixed: None,
            hidden: false,
            border: BorderStyle::Rounded,
            wrap: false,
            follow: false,
            scroll_offset: 0,
        }
    }
}

/// Full preview specification (`--preview` + `--preview-window`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewSpec {
    pub command: String,
    pub window: PreviewWindowSpec,
}

/// Event trigger for `--bind`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum BindEvent {
    Key(KeyCode),
    Change,
    Start,
    Load,
    Focus,
    Zero,
    One,
    Result,
}

/// Action executed when a `--bind` event fires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindAction {
    Abort,
    Cancel,
    Accept,
    AcceptNonEmpty,
    Up,
    Down,
    PageUp,
    PageDown,
    HalfPageUp,
    HalfPageDown,
    Top,
    Bottom,
    Toggle,
    ToggleDown,
    ToggleUp,
    SelectAll,
    DeselectAll,
    ToggleAll,
    ClearSelection,
    ClearQuery,
    TogglePreview,
    PreviewUp(usize),
    PreviewDown(usize),
    PreviewPageUp,
    PreviewPageDown,
    PreviewHalfPageUp,
    PreviewHalfPageDown,
    PreviewTop,
    PreviewBottom,
    Reload(String),
    Execute(String),
    ExecuteSilent(String),
    Become(String),
    ChangePrompt(String),
}

/// Single `--bind` rule mapping one event to one or more chained actions (`+`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyBinding {
    pub event: BindEvent,
    pub actions: Vec<BindAction>,
}

/// Expected key entry retaining the user-supplied spelling for `--expect` output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectKey {
    pub key: KeyCode,
    pub name: String,
}

impl ExpectKey {
    pub fn new(key: KeyCode, name: impl Into<String>) -> Self {
        Self {
            key,
            name: name.into(),
        }
    }

    pub fn canonical(key: KeyCode) -> Self {
        Self {
            key,
            name: key.fzf_name(),
        }
    }
}

/// Interactive TUI configuration shared across CLI, renderer, and controller.
#[derive(Debug, Clone)]
pub struct InteractiveConfig {
    pub initial_query: String,
    pub prompt: String,
    pub multi: bool,
    pub layout: LayoutMode,
    pub height: HeightSpec,
    pub min_height: u16,
    pub border: BorderStyle,
    pub select_1: bool,
    pub exit_0: bool,
    pub no_color: bool,
    pub explicit_tiebreak: bool,
    pub header: Vec<String>,
    pub preview: Option<PreviewSpec>,
    pub bindings: Vec<KeyBinding>,
    pub expect: Vec<ExpectKey>,
}

impl InteractiveConfig {
    /// Returns the user-supplied key name if `key` is registered via `--expect`.
    pub fn expect_match(&self, key: KeyCode) -> Option<&str> {
        self.expect
            .iter()
            .find(|e| e.key == key)
            .map(|e| e.name.as_str())
    }
}

impl Default for InteractiveConfig {
    fn default() -> Self {
        Self {
            initial_query: String::new(),
            prompt: "> ".to_string(),
            multi: false,
            layout: LayoutMode::Default,
            height: HeightSpec::FullScreen,
            min_height: 10,
            border: BorderStyle::None,
            select_1: false,
            exit_0: false,
            no_color: false,
            explicit_tiebreak: false,
            header: Vec::new(),
            preview: None,
            bindings: Vec::new(),
            expect: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::HeightSpec;

    #[test]
    fn height_spec_min_height_applies_only_to_percent_modes() {
        assert_eq!(HeightSpec::FullScreen.resolve_max_rows(40, 10), None);
        // Fixed and adaptive-fixed heights ignore `min_height` (matching `fzf`).
        assert_eq!(HeightSpec::Fixed(5).resolve_max_rows(40, 10), Some(5));
        assert_eq!(
            HeightSpec::AdaptiveFixed(5).resolve_max_rows(40, 10),
            Some(5)
        );
        assert_eq!(HeightSpec::Fixed(50).resolve_max_rows(40, 10), Some(40));
        // Percentage heights apply `min_height`, clamped to terminal rows.
        assert_eq!(HeightSpec::Percent(10).resolve_max_rows(40, 10), Some(10));
        assert_eq!(
            HeightSpec::AdaptivePercent(10).resolve_max_rows(40, 10),
            Some(10)
        );
        assert_eq!(HeightSpec::Percent(50).resolve_max_rows(40, 10), Some(20));
        assert_eq!(HeightSpec::Percent(10).resolve_max_rows(6, 10), Some(6));
    }
}
