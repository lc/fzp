//! Embedded shell keybinding scripts for zsh, bash, and fish (`--zsh`, `--bash`, `--fish`).

/// Target shell for keybinding integration output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellKind {
    Zsh,
    Bash,
    Fish,
}

const ZSH_SCRIPT: &str = include_str!("zsh.sh");
const BASH_SCRIPT: &str = include_str!("bash.sh");
const FISH_SCRIPT: &str = include_str!("fish.fish");

/// Returns the embedded integration script for `kind`.
pub fn script(kind: ShellKind) -> &'static str {
    match kind {
        ShellKind::Zsh => ZSH_SCRIPT,
        ShellKind::Bash => BASH_SCRIPT,
        ShellKind::Fish => FISH_SCRIPT,
    }
}
