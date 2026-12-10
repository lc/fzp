use crate::domain::transform::FieldTransform;

/// Scoring scheme matching `fzf --scheme`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScoreScheme {
    #[default]
    Default,
    Path,
    History,
}

/// Case sensitivity mode (`--smart-case`, `-i`, `+i`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CaseMode {
    #[default]
    Smart,
    Ignore,
    Respect,
}

/// Tie-breaking criteria matching `fzf --tiebreak`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TiebreakCriterion {
    Length,
    Pathname,
    Begin,
    End,
    Index,
}

/// Search engine configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchConfig {
    pub scheme: ScoreScheme,
    pub case_mode: CaseMode,
    pub extended: bool,
    pub exact_default: bool,
    pub literal: bool,
    pub sort: bool,
    pub tiebreaks: Vec<TiebreakCriterion>,
    pub explicit_tiebreak: bool,
    pub delimiter: u8,
    pub output_delimiter: u8,
    pub matcher_threads: Option<usize>,
    pub ansi: bool,
    pub tac: bool,
    pub header_lines: usize,
    pub print_query: bool,
    pub field_transform: FieldTransform,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            scheme: ScoreScheme::Default,
            case_mode: CaseMode::Smart,
            extended: true,
            exact_default: false,
            literal: false,
            sort: true,
            tiebreaks: vec![TiebreakCriterion::Length],
            explicit_tiebreak: false,
            delimiter: b'\n',
            output_delimiter: b'\n',
            matcher_threads: None,
            ansi: false,
            tac: false,
            header_lines: 0,
            print_query: false,
            field_transform: FieldTransform::default(),
        }
    }
}

impl SearchConfig {
    /// Returns `true` when any per-line text transformation (`--ansi`, `--nth`, `--with-nth`) is active.
    #[inline]
    pub fn has_line_transforms(&self) -> bool {
        self.ansi || !self.field_transform.is_identity()
    }

    /// Returns the configured matcher thread count, defaulting to available CPU parallelism.
    #[inline]
    pub fn resolve_matcher_threads(&self) -> usize {
        self.matcher_threads
            .unwrap_or_else(|| {
                std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(4)
            })
            .max(1)
    }

    /// True when the zero-copy `-f` fast path can run untouched.
    #[inline]
    pub fn is_fast_filter_eligible(&self) -> bool {
        !self.ansi
            && !self.tac
            && self.header_lines == 0
            && self.field_transform.is_identity()
    }
    /// Returns effective tiebreaks according to scheme defaults if not explicitly overridden.
    pub fn effective_tiebreaks(&self, explicit_tiebreak: bool) -> Vec<TiebreakCriterion> {
        if explicit_tiebreak || self.explicit_tiebreak {
            return self.tiebreaks.clone();
        }
        match self.scheme {
            ScoreScheme::Default => vec![TiebreakCriterion::Length],
            ScoreScheme::Path => vec![TiebreakCriterion::Pathname, TiebreakCriterion::Length],
            ScoreScheme::History => vec![TiebreakCriterion::Index],
        }
    }

    /// Exact `fzf` scan direction (`forward`): `false` when `Pathname` or `End` precedes `Begin`
    /// in the effective tiebreak list (e.g. `--scheme=path` or `--tiebreak=end`), else `true`.
    pub fn is_forward(&self) -> bool {
        let tbs = self.effective_tiebreaks(self.explicit_tiebreak);
        for tb in tbs {
            match tb {
                TiebreakCriterion::Begin => return true,
                TiebreakCriterion::Pathname | TiebreakCriterion::End => return false,
                TiebreakCriterion::Length | TiebreakCriterion::Index => {}
            }
        }
        true
    }
}

/// Directory walker configuration matching `fzf --walker`, `--walker-root`, `--walker-skip`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkerConfig {
    pub roots: Vec<String>,
    pub include_files: bool,
    pub include_dirs: bool,
    pub follow_symlinks: bool,
    pub include_hidden: bool,
    pub skip_dirs: Vec<Vec<u8>>,
    pub walker_threads: Option<usize>,
}

impl Default for WalkerConfig {
    fn default() -> Self {
        Self {
            roots: vec![".".to_string()],
            include_files: true,
            include_dirs: false,
            follow_symlinks: true,
            include_hidden: true,
            skip_dirs: vec![b".git".to_vec(), b"node_modules".to_vec()],
            walker_threads: None,
        }
    }
}

impl WalkerConfig {
    #[inline]
    pub fn should_skip_dir(&self, name: &[u8]) -> bool {
        if !self.include_hidden && name.first() == Some(&b'.') {
            return true;
        }
        for s in &self.skip_dirs {
            if s.as_slice() == name {
                return true;
            }
        }
        false
    }

    #[inline]
    pub fn should_skip_hidden(&self, name: &[u8]) -> bool {
        !self.include_hidden && name.first() == Some(&b'.')
    }
}
