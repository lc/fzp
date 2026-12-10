use std::io;

use crate::domain::{ScoredItem, SearchConfig};
use crate::ports::{CorpusStore, ResultSink};
use crate::text::ansi::strip_ansi_into;

/// Emits ranked `ScoredItem`s to `sink`, stripping ANSI escape sequences when `--ansi` is enabled
/// (matching `fzf`).
pub(super) fn emit_scored_results(
    corpus: &dyn CorpusStore,
    ranked: &[ScoredItem],
    config: &SearchConfig,
    sink: &mut dyn ResultSink,
) -> io::Result<()> {
    let out_delim = config.output_delimiter;
    if config.ansi {
        let mut ansi_scratch = Vec::with_capacity(256);
        for it in ranked {
            let raw = corpus.get_bytes(it.span());
            let clean = strip_ansi_into(raw, &mut ansi_scratch);
            sink.write_item(clean, out_delim)?;
        }
    } else {
        for it in ranked {
            sink.write_item(corpus.get_bytes(it.span()), out_delim)?;
        }
    }
    sink.flush()
}
