//! Streaming path-leak matchers and boundary-safe target rewriters for sibling
//! worktree seeding (`cook_sibling_seed_types`, forge-ci/soldr#5830).

use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use super::PathAliases;

const STREAM_SCAN_CHUNK_BYTES: usize = 256 * 1024;

/// Precomputed Boyer-Moore-Horspool subslice matcher (owned needle).
#[derive(Debug, Clone)]
pub(crate) struct OwnedSubsliceFinder {
    needle: Vec<u8>,
    skip: [usize; 256],
}

impl OwnedSubsliceFinder {
    pub(crate) fn new(needle: Vec<u8>) -> Self {
        let len = needle.len();
        let mut skip = [len; 256];
        if len > 1 {
            for (idx, &byte) in needle[..len - 1].iter().enumerate() {
                skip[usize::from(byte)] = len - 1 - idx;
            }
        }
        Self { needle, skip }
    }

    pub(crate) fn needle(&self) -> &[u8] {
        &self.needle
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.needle.is_empty()
    }

    pub(crate) fn find_from(&self, haystack: &[u8], start: usize) -> Option<usize> {
        let n = self.needle.len();
        if n == 0 {
            return None;
        }
        let limit = haystack.len().checked_sub(n)?;
        if start > limit {
            return None;
        }
        let last = self.needle[n - 1];
        let prefix = &self.needle[..n - 1];
        let mut i = start;
        while i <= limit {
            let b = haystack[i + n - 1];
            if b == last && &haystack[i..i + n - 1] == prefix {
                return Some(i);
            }
            i += self.skip[usize::from(b)];
        }
        None
    }

    pub(crate) fn contains_in(&self, haystack: &[u8]) -> bool {
        self.find_from(haystack, 0).is_some()
    }
}

/// Path boundary predicate preventing prefix-substring collisions such as
/// `/ws/repo/target-custom` matching `/ws/repo/target` (`ADV3-08`, `ADV3-09`).
pub(crate) fn is_path_boundary_byte(byte: u8) -> bool {
    matches!(
        byte,
        b'/' | b'\\'
            | b'"'
            | b'\''
            | b'\0'
            | b':'
            | b'\n'
            | b'\r'
            | b' '
            | b'\t'
            | b','
            | b']'
            | b'}'
            | b';'
    )
}

pub(crate) fn has_path_boundary_after(haystack: &[u8], end: usize) -> bool {
    match haystack.get(end) {
        None => true,
        Some(&b) => is_path_boundary_byte(b),
    }
}

/// Path-leak scanning policy for a staged file (`ST-11`, `ADV3-08`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LeakScanPolicy {
    /// Binary or non-rewritable file: must NOT contain ANY sibling workspace or
    /// external sibling target path.
    ForbidAll,
    /// Plain text / `.d` / `root-output` / `output` / `stdout` / `stderr`:
    /// sibling target prefix allowed (at a real path boundary); non-target
    /// sibling workspace paths forbidden.
    AllowTargetPrefixPlain,
    /// `fingerprint/*.json`: sibling target prefix (raw or JSON-escaped) allowed
    /// at a real path boundary; non-target sibling workspace paths forbidden.
    AllowTargetPrefixJson,
}

/// Multi-alias, boundary-aware, streaming path-leak matcher (`ADV3-08`, `ADV3-11`).
///
/// Covers:
/// - Both canonical AND raw `sibling_workspace` spellings (symlinked worktrees).
/// - Both canonical AND raw `sibling_target` spellings (including external
///   `CARGO_TARGET_DIR` outside `sibling_workspace`).
/// - JSON-escaped spellings (`\\` / `\"`).
/// - Path-boundary enforcement so `/ws/repo/target-custom` NEVER falsely matches
///   `/ws/repo/target`.
/// - Constant-memory streaming file scan (`STREAM_SCAN_CHUNK_BYTES = 256 KiB`).
pub(crate) struct PathLeakMatcher {
    ws_plain: Vec<OwnedSubsliceFinder>,
    target_plain: Vec<Vec<u8>>,
    ws_json: Vec<OwnedSubsliceFinder>,
    target_json: Vec<Vec<u8>>,
    external_target_plain: Vec<OwnedSubsliceFinder>,
    max_pattern_len: usize,
}

impl PathLeakMatcher {
    pub(crate) fn new(ws_aliases: &PathAliases, target_aliases: &PathAliases) -> Self {
        let ws_strings = ws_aliases.unique_strings();
        let target_strings = target_aliases.unique_strings();

        let ws_plain: Vec<OwnedSubsliceFinder> = ws_strings
            .iter()
            .map(|s| OwnedSubsliceFinder::new(s.as_bytes().to_vec()))
            .collect();
        let target_plain: Vec<Vec<u8>> = target_strings
            .iter()
            .map(|s| s.as_bytes().to_vec())
            .collect();

        let mut ws_json = Vec::new();
        for s in &ws_strings {
            let esc = json_escape_str(s);
            if esc != *s {
                ws_json.push(OwnedSubsliceFinder::new(esc.into_bytes()));
            }
        }
        let mut target_json = Vec::new();
        for s in &target_strings {
            target_json.push(json_escape_str(s).into_bytes());
        }

        // External target spellings that do not start with any workspace spelling
        // must still be scanned in binary files (ADV3-08(2)).
        let mut external_target_plain = Vec::new();
        for tgt in &target_strings {
            let covered_by_ws = ws_strings.iter().any(|ws| {
                tgt.starts_with(ws.as_str()) && has_path_boundary_after(tgt.as_bytes(), ws.len())
            });
            if !covered_by_ws {
                external_target_plain.push(OwnedSubsliceFinder::new(tgt.as_bytes().to_vec()));
            }
        }

        let max_pattern_len = ws_plain
            .iter()
            .chain(ws_json.iter())
            .chain(external_target_plain.iter())
            .map(|f| f.needle().len())
            .chain(target_plain.iter().map(Vec::len))
            .chain(target_json.iter().map(Vec::len))
            .max()
            .unwrap_or(0);

        Self {
            ws_plain,
            target_plain,
            ws_json,
            target_json,
            external_target_plain,
            max_pattern_len,
        }
    }

    pub(crate) fn contains_leak_in_bytes(&self, haystack: &[u8], policy: LeakScanPolicy) -> bool {
        let allow_target = matches!(
            policy,
            LeakScanPolicy::AllowTargetPrefixPlain | LeakScanPolicy::AllowTargetPrefixJson
        );
        for finder in &self.ws_plain {
            if Self::finder_has_leak(finder, haystack, allow_target, &self.target_plain) {
                return true;
            }
        }
        if matches!(policy, LeakScanPolicy::ForbidAll) {
            for finder in &self.external_target_plain {
                if finder.contains_in(haystack) {
                    return true;
                }
            }
        }
        if matches!(policy, LeakScanPolicy::AllowTargetPrefixJson) {
            for finder in &self.ws_json {
                if Self::finder_has_leak(finder, haystack, true, &self.target_json) {
                    return true;
                }
            }
        }
        false
    }

    fn finder_has_leak(
        finder: &OwnedSubsliceFinder,
        haystack: &[u8],
        allow_target: bool,
        targets: &[Vec<u8>],
    ) -> bool {
        if finder.is_empty() || finder.needle().len() > haystack.len() {
            return false;
        }
        if !allow_target {
            return finder.contains_in(haystack);
        }
        let mut i = 0;
        while let Some(pos) = finder.find_from(haystack, i) {
            let matched_target_len =
                targets
                    .iter()
                    .filter(|target| !target.is_empty())
                    .find_map(|target| {
                        let end = pos + target.len();
                        (end <= haystack.len()
                            && &haystack[pos..end] == target.as_slice()
                            && has_path_boundary_after(haystack, end))
                        .then_some(target.len())
                    });
            match matched_target_len {
                Some(tlen) => i = pos + tlen,
                None => return true,
            }
        }
        false
    }

    /// Stream-scan a file for path leaks using a bounded 256 KiB buffer with
    /// exact overlap so large `.rlib`/`.so`/`.a` binaries never blow up heap RAM
    /// (`ADV3-11`, `Adv-2-04`).
    pub(crate) fn scan_file_streaming(
        &self,
        path: &Path,
        policy: LeakScanPolicy,
    ) -> io::Result<bool> {
        if self.max_pattern_len == 0 {
            return Ok(false);
        }
        let mut file = fs::File::open(path)?;
        // Margin guarantees that any match starting before `safe_end` has its full
        // target prefix + 1 boundary byte inside the current window.
        let margin = self.max_pattern_len.saturating_add(1);
        let mut buf = vec![0u8; STREAM_SCAN_CHUNK_BYTES + margin];
        let mut carry = 0usize;
        loop {
            let n = file.read(&mut buf[carry..])?;
            let valid_len = carry + n;
            if valid_len == 0 {
                return Ok(false);
            }
            let eof = n == 0;
            if eof {
                return Ok(self.contains_leak_in_bytes(&buf[..valid_len], policy));
            }
            let scan_limit = valid_len.saturating_sub(margin);
            if scan_limit > 0 {
                if self.contains_leak_in_window(&buf[..valid_len], scan_limit, policy) {
                    return Ok(true);
                }
                let keep = valid_len - scan_limit;
                buf.copy_within(scan_limit..valid_len, 0);
                carry = keep;
            } else {
                carry = valid_len;
            }
        }
    }

    /// Scan matches starting at `pos < start_limit` inside `window` (whose full
    /// length includes `margin` lookahead bytes for boundary + target prefix).
    fn contains_leak_in_window(
        &self,
        window: &[u8],
        start_limit: usize,
        policy: LeakScanPolicy,
    ) -> bool {
        let allow_target = matches!(
            policy,
            LeakScanPolicy::AllowTargetPrefixPlain | LeakScanPolicy::AllowTargetPrefixJson
        );
        for finder in &self.ws_plain {
            if Self::finder_has_leak_before(
                finder,
                window,
                start_limit,
                allow_target,
                &self.target_plain,
            ) {
                return true;
            }
        }
        if matches!(policy, LeakScanPolicy::ForbidAll) {
            for finder in &self.external_target_plain {
                if finder
                    .find_from(window, 0)
                    .is_some_and(|pos| pos < start_limit)
                {
                    return true;
                }
            }
        }
        if matches!(policy, LeakScanPolicy::AllowTargetPrefixJson) {
            for finder in &self.ws_json {
                if Self::finder_has_leak_before(
                    finder,
                    window,
                    start_limit,
                    true,
                    &self.target_json,
                ) {
                    return true;
                }
            }
        }
        false
    }

    fn finder_has_leak_before(
        finder: &OwnedSubsliceFinder,
        window: &[u8],
        start_limit: usize,
        allow_target: bool,
        targets: &[Vec<u8>],
    ) -> bool {
        if finder.is_empty() || finder.needle().len() > window.len() {
            return false;
        }
        let mut i = 0;
        while let Some(pos) = finder.find_from(window, i) {
            if pos >= start_limit {
                return false;
            }
            if !allow_target {
                return true;
            }
            let matched_target_len =
                targets
                    .iter()
                    .filter(|target| !target.is_empty())
                    .find_map(|target| {
                        let end = pos + target.len();
                        (end <= window.len()
                            && &window[pos..end] == target.as_slice()
                            && has_path_boundary_after(window, end))
                        .then_some(target.len())
                    });
            match matched_target_len {
                Some(tlen) => i = pos + tlen,
                None => return true,
            }
        }
        false
    }
}

/// Syntax of a rewritable text artifact (`ADV3-09`, `ST-11`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RewriteSyntax {
    PlainText,
    DepInfo,
    JsonString,
}

/// Single-pass, boundary-checked target path prefix rewriter (`ADV3-09`).
///
/// Replaces canonical and raw sibling target spellings in a single left-to-right
/// scan so nested destinations (such as `target/lint-targets/<lane>` seeded from
/// `workspace_root/target`) NEVER double-rewrite, `/ws/target-custom` NEVER
/// matches `/ws/target`, and JSON strings always receive properly escaped `to`
/// paths.
#[derive(Debug, Clone)]
pub(crate) struct TargetRewrite {
    plain_froms: Vec<String>,
    plain_to: String,
    dep_froms: Vec<String>,
    dep_to: String,
    json_froms: Vec<String>,
    json_to: String,
}

impl TargetRewrite {
    pub(crate) fn new(norm_from: &str, norm_to: &str, raw_from: &str) -> Self {
        let mut plain_froms = Vec::new();
        for cand in [norm_from, raw_from] {
            if !cand.is_empty() && cand != norm_to && !plain_froms.iter().any(|p| p == cand) {
                plain_froms.push(cand.to_owned());
            }
        }
        // Longest-first avoids shorter prefix shadowing longer spelling.
        plain_froms.sort_by_key(|a| std::cmp::Reverse(a.len()));

        let dep_to = dep_info_escape_path(norm_to);
        let mut dep_froms = Vec::new();
        for cand in &plain_froms {
            let escaped = dep_info_escape_path(cand);
            if !escaped.is_empty() && escaped != dep_to && !dep_froms.iter().any(|p| p == &escaped)
            {
                dep_froms.push(escaped);
            }
            if !dep_froms.iter().any(|p| p == cand) && cand != &dep_to {
                dep_froms.push(cand.clone());
            }
        }
        dep_froms.sort_by_key(|a| std::cmp::Reverse(a.len()));

        let json_to = json_escape_str(norm_to);
        let mut json_froms = Vec::new();
        for cand in &plain_froms {
            let escaped = json_escape_str(cand);
            if !escaped.is_empty()
                && escaped != json_to
                && !json_froms.iter().any(|p| p == &escaped)
            {
                json_froms.push(escaped);
            }
            if !json_froms.iter().any(|p| p == cand) && cand != &json_to {
                json_froms.push(cand.clone());
            }
        }
        json_froms.sort_by_key(|a| std::cmp::Reverse(a.len()));

        Self {
            plain_froms,
            plain_to: norm_to.to_owned(),
            dep_froms,
            dep_to,
            json_froms,
            json_to,
        }
    }

    pub(crate) fn rewrite_text(&self, text: &str, syntax: RewriteSyntax) -> Option<String> {
        let (froms, to) = match syntax {
            RewriteSyntax::PlainText => (&self.plain_froms, self.plain_to.as_str()),
            RewriteSyntax::DepInfo => (&self.dep_froms, self.dep_to.as_str()),
            RewriteSyntax::JsonString => (&self.json_froms, self.json_to.as_str()),
        };
        single_pass_boundary_replace(text, froms, to)
    }
}

pub(crate) fn single_pass_boundary_replace(
    text: &str,
    froms: &[String],
    to: &str,
) -> Option<String> {
    if froms.is_empty() {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = String::new();
    let mut cursor = 0usize;
    let mut changed = false;

    while cursor < bytes.len() {
        let matched = froms.iter().find_map(|from| {
            let fb = from.as_bytes();
            let end = cursor + fb.len();
            if end <= bytes.len()
                && &bytes[cursor..end] == fb
                && has_path_boundary_after(bytes, end)
            {
                Some(fb.len())
            } else {
                None
            }
        });
        if let Some(match_len) = matched {
            if !changed {
                out.reserve(text.len());
                out.push_str(&text[..cursor]);
                changed = true;
            }
            out.push_str(to);
            cursor += match_len;
        } else {
            let ch_len = text[cursor..].chars().next().map_or(1, char::len_utf8);
            if changed {
                out.push_str(&text[cursor..cursor + ch_len]);
            }
            cursor += ch_len;
        }
    }
    changed.then_some(out)
}

pub(crate) fn json_escape_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            other => out.push(other),
        }
    }
    out
}

fn dep_info_escape_path(s: &str) -> String {
    s.replace(' ', "\\ ")
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "path component normalization"
)]
pub(crate) fn lexically_normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| lexically_normalize_path(path))
}
