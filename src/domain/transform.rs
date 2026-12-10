/// Field delimiter specification matching `fzf -d` / `--delimiter`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FieldDelimiter {
    /// Default awk-style delimiter: runs of ASCII whitespace separate tokens.
    #[default]
    Whitespace,
    /// Single-byte literal delimiter (SIMD fast path, e.g. `:`, `,`, `\t`, `/`).
    Byte(u8),
    /// Multi-byte literal delimiter.
    Literal(Vec<u8>),
    /// Character-class delimiter matching any single byte in `set` (e.g. `[/:]` or `[-_]`).
    CharClass(Vec<u8>),
}

/// 1-based inclusive field range matching `fzf --nth` / `--with-nth` syntax.
///
/// Negative indices count from the last token (`-1` is the last field).
/// `None` for `begin` means start from field 1 (`..M`); `None` for `end` means through
/// the last field (`N..`); `(None, None)` selects the entire line (`..`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldRange {
    pub begin: Option<i32>,
    pub end: Option<i32>,
}

impl FieldRange {
    pub const ALL: Self = Self {
        begin: None,
        end: None,
    };

    /// Resolves this 1-based (possibly negative) range against `num_fields` tokens into a
    /// 0-based inclusive `(start, end)` token index pair, or `None` if out of bounds / empty.
    #[inline]
    pub fn resolve(self, num_fields: usize) -> Option<(usize, usize)> {
        if num_fields == 0 {
            return None;
        }
        let n = num_fields as i64;
        let start_1 = match self.begin {
            None => 1i64,
            Some(b) if b > 0 => b as i64,
            Some(b) if b < 0 => n + (b as i64) + 1,
            Some(_) => return None,
        };
        let end_1 = match self.end {
            None => n,
            Some(e) if e > 0 => e as i64,
            Some(e) if e < 0 => n + (e as i64) + 1,
            Some(_) => return None,
        };
        if start_1 > end_1 || end_1 < 1 || start_1 > n {
            return None;
        }
        let lo = (start_1.max(1) - 1) as usize;
        let hi = (end_1.min(n) - 1) as usize;
        Some((lo, hi))
    }
}

/// Field selection and display transformation (`-d`, `--nth`, `--with-nth`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FieldTransform {
    pub delimiter: FieldDelimiter,
    pub nth: Vec<FieldRange>,
    pub with_nth: Vec<FieldRange>,
}

impl FieldTransform {
    /// True when neither `--nth` nor `--with-nth` alters matching or display.
    #[inline]
    pub fn is_identity(&self) -> bool {
        self.nth.is_empty() && self.with_nth.is_empty()
    }
}
