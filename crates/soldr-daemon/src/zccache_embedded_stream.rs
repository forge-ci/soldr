//! Live compile output from the embedded service (soldr#3800).
//!
//! Cargo pipelines a dependent crate as soon as rustc reports
//! `{"emit":"metadata","artifact":...}` on stderr. zccache publishes the
//! `.rmeta` before it forwards that line, so the daemon must hand each output
//! chunk to the SESSION relay as it arrives instead of after the whole compile
//! (codegen + link + publication) has finished.
//!
//! The one transformation soldr applies to compiler stderr is removing its own
//! fallback notice from *cached* output. Whether the output is cached is only
//! known at the end, so [`StderrLineFilter`] releases complete lines at once and
//! holds back only (a) a partial trailing line and (b) everything from the first
//! internal notice onward, deciding about the held bytes when the compile ends.

/// One piece of compiler output, in arrival order per stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompileOutput {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
}

/// The terminal result of a streamed compile. Its output has already been
/// delivered through the caller's callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompileDone {
    pub exit_code: i32,
    pub cached: bool,
    /// 1=Hit, 2=Miss, 3=Error (see `CompileResponseBody::cache_outcome`).
    pub cache_outcome: i32,
}

/// Line assembler that applies [`strip_internal_soldr_fallback_notices`] to a
/// stream without delaying ordinary compiler lines.
#[derive(Debug, Default)]
pub(crate) struct StderrLineFilter {
    /// Bytes after the last released newline.
    tail: Vec<u8>,
    /// Once an internal notice is seen, it and everything after it wait here
    /// until [`Self::finish`] knows whether the output was cached.
    held: Option<Vec<u8>>,
}

impl StderrLineFilter {
    /// Accept a chunk; return the bytes that can be forwarded now.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Vec<u8> {
        if let Some(held) = self.held.as_mut() {
            held.extend_from_slice(bytes);
            return Vec::new();
        }
        self.tail.extend_from_slice(bytes);
        let Some(last_newline) = self.tail.iter().rposition(|byte| *byte == b'\n') else {
            return Vec::new();
        };
        let complete: Vec<u8> = self.tail.drain(..=last_newline).collect();
        let mut released = 0;
        for line in complete.split_inclusive(|byte| *byte == b'\n') {
            if is_internal_notice(line) {
                let mut held = complete[released..].to_vec();
                held.append(&mut self.tail);
                self.held = Some(held);
                return complete[..released].to_vec();
            }
            released += line.len();
        }
        complete
    }

    /// The bytes still held back, filtered the way the buffered path filtered
    /// the whole stderr: notices are dropped from cached output only.
    pub(crate) fn finish(self, cached: bool) -> Vec<u8> {
        let mut rest = self.held.unwrap_or_default();
        rest.extend_from_slice(&self.tail);
        if cached {
            strip_internal_soldr_fallback_notices(rest)
        } else {
            rest
        }
    }
}

const NOTICE_PREFIX: &[u8] = b"soldr: compile daemon unavailable after ";
const NOTICE_MIDDLE: &[u8] =
    b"ms \xe2\x80\x94 falling back to direct uncached rustc (soldr#1657); reason=";

fn is_internal_notice(line: &[u8]) -> bool {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let Some(rest) = line.strip_prefix(NOTICE_PREFIX) else {
        return false;
    };
    let Some(middle_at) = rest
        .windows(NOTICE_MIDDLE.len())
        .position(|window| window == NOTICE_MIDDLE)
    else {
        return false;
    };
    let (budget, suffix) = rest.split_at(middle_at);
    !budget.is_empty()
        && budget.iter().all(u8::is_ascii_digit)
        && suffix
            .strip_prefix(NOTICE_MIDDLE)
            .is_some_and(|reason| !reason.is_empty())
}

/// Soldr wrapper failures are operational diagnostics, not compiler output.
/// Older cache entries can contain the once-per-wrapper fallback notice and
/// Cargo persists any replayed stderr under `.fingerprint/output-*`, turning
/// one transient outage into permanent warm-build spam. Drop only that exact
/// internal line at the embedded-cache response boundary.
pub fn strip_internal_soldr_fallback_notices(stderr: Vec<u8>) -> Vec<u8> {
    if !stderr.split(|byte| *byte == b'\n').any(is_internal_notice) {
        return stderr;
    }

    let mut filtered = Vec::with_capacity(stderr.len());
    for line in stderr.split_inclusive(|byte| *byte == b'\n') {
        if !is_internal_notice(line) {
            filtered.extend_from_slice(line);
        }
    }
    filtered
}

#[cfg(test)]
mod fallback_output_tests {
    use super::{strip_internal_soldr_fallback_notices, StderrLineFilter};

    const NOTICE: &[u8] = b"soldr: compile daemon unavailable after 30000ms \xe2\x80\x94 falling back to direct uncached rustc (soldr#1657); reason=daemon unavailable\n";

    #[test]
    fn cached_internal_fallback_notice_is_removed_without_touching_diagnostics() {
        let input = b"warning: first\n\
soldr: compile daemon unavailable after 30000ms \xe2\x80\x94 falling back to direct uncached rustc (soldr#1657); reason=daemon unavailable\n\
error[E0001]: real compiler diagnostic\r\n\
note: contains soldr: compile daemon unavailable after but is user text"
            .to_vec();
        let filtered = strip_internal_soldr_fallback_notices(input);
        assert_eq!(
            filtered,
            b"warning: first\n\
error[E0001]: real compiler diagnostic\r\n\
note: contains soldr: compile daemon unavailable after but is user text"
        );
    }

    #[test]
    fn near_prefix_compiler_diagnostic_is_preserved() {
        let input = b"soldr: compile daemon unavailable after lunch; this is user text\n".to_vec();
        assert_eq!(strip_internal_soldr_fallback_notices(input.clone()), input);
    }

    #[test]
    fn compiler_stderr_without_internal_notice_is_byte_identical() {
        let input = b"\0non-utf8:\xff\r\nreal stderr without trailing newline".to_vec();
        assert_eq!(strip_internal_soldr_fallback_notices(input.clone()), input);
    }

    /// Feed `chunks` through the filter, returning (released before finish,
    /// everything in order).
    fn run(chunks: &[&[u8]], cached: bool) -> (Vec<u8>, Vec<u8>) {
        let mut filter = StderrLineFilter::default();
        let mut early = Vec::new();
        for chunk in chunks {
            early.extend(filter.push(chunk));
        }
        let mut all = early.clone();
        all.extend(filter.finish(cached));
        (early, all)
    }

    #[test]
    fn complete_lines_are_released_immediately() {
        let (early, all) = run(&[b"{\"emit\":\"metadata\"}\n", b"partial"], false);
        assert_eq!(early, b"{\"emit\":\"metadata\"}\n");
        assert_eq!(all, b"{\"emit\":\"metadata\"}\npartial");
    }

    #[test]
    fn a_line_split_across_chunks_is_released_once_complete() {
        let (early, _) = run(&[b"{\"emit\":", b"\"metadata\"}\nnext"], false);
        assert_eq!(early, b"{\"emit\":\"metadata\"}\n");
    }

    #[test]
    fn a_notice_split_across_chunks_is_removed_from_cached_output() {
        let (head, rest) = NOTICE.split_at(25);
        let (_, all) = run(
            &[b"warning: a\nsol", &head[3..], rest, b"warning: b\n"],
            true,
        );
        assert_eq!(all, b"warning: a\nwarning: b\n");
    }

    #[test]
    fn a_notice_is_kept_in_live_output_and_order_is_preserved() {
        let mut expected = b"warning: a\n".to_vec();
        expected.extend_from_slice(NOTICE);
        expected.extend_from_slice(b"warning: b");
        let (early, all) = run(&[b"warning: a\n", NOTICE, b"warning: b"], false);
        assert_eq!(early, b"warning: a\n");
        assert_eq!(all, expected);
    }

    #[test]
    fn streamed_filter_matches_the_buffered_filter() {
        let mut whole = b"x\n".to_vec();
        whole.extend_from_slice(NOTICE);
        whole.extend_from_slice(b"y\r\nz");
        for cached in [false, true] {
            for split in 0..whole.len() {
                let (a, b) = whole.split_at(split);
                let (_, all) = run(&[a, b], cached);
                let buffered = if cached {
                    strip_internal_soldr_fallback_notices(whole.clone())
                } else {
                    whole.clone()
                };
                assert_eq!(all, buffered, "split at {split}, cached={cached}");
            }
        }
    }
}
