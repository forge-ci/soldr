// Streaming compile-journal tail wait, session filtering, rotation stitching, and miss-reason accounting.

/// Wait for the embedded compile journal to contain the expected number
/// of entries for this build.
///
/// soldr#1536: the pre-#1536 version demanded three consecutive 25 ms
/// "stable length" polls even when the journal was already complete,
/// putting a fixed ~75 ms floor on every finalization. Completeness is
/// now judged directly: an entry only counts once its line is
/// newline-terminated (the zccache journal thread writes whole lines),
/// so as soon as `expected_entries` complete lines are visible the wait
/// returns without sleeping at all — the common case, since the journal
/// entries were enqueued before the last compile reply and the daemon
/// ack round-trip already happened. The 2 s deadline only bounds the
/// rare case where the journal writer thread lags.
#[cfg(test)]
fn wait_for_compile_journal_tail(path: &Path, start_offset: u64, expected_entries: u64) -> bool {
    wait_for_session_compile_journal_tail_with(
        path,
        start_offset,
        expected_entries,
        None,
        COMPILE_JOURNAL_TAIL_WAIT,
        || std::thread::sleep(COMPILE_JOURNAL_TAIL_POLL),
    )
}

fn wait_for_session_compile_journal_tail(
    path: &Path,
    start_offset: u64,
    expected_entries: u64,
    session_id: Option<&str>,
) -> bool {
    wait_for_session_compile_journal_tail_with(
        path,
        start_offset,
        expected_entries,
        session_id,
        COMPILE_JOURNAL_TAIL_WAIT,
        || std::thread::sleep(COMPILE_JOURNAL_TAIL_POLL),
    )
}

/// Testable core of [`wait_for_compile_journal_tail`] with an injected
/// sleep so tests can assert the zero-sleep fast path.
#[cfg(test)]
fn wait_for_compile_journal_tail_with(
    path: &Path,
    start_offset: u64,
    expected_entries: u64,
    wait_budget: Duration,
    sleep: impl FnMut(),
) -> bool {
    wait_for_session_compile_journal_tail_with(
        path,
        start_offset,
        expected_entries,
        None,
        wait_budget,
        sleep,
    )
}

fn wait_for_session_compile_journal_tail_with(
    path: &Path,
    start_offset: u64,
    expected_entries: u64,
    session_id: Option<&str>,
    wait_budget: Duration,
    mut sleep: impl FnMut(),
) -> bool {
    let deadline = Instant::now() + wait_budget;
    loop {
        if expected_entries == 0
            || count_complete_session_compile_journal_tail_entries(path, start_offset, session_id)
                .unwrap_or(0)
                >= expected_entries
        {
            return true;
        }
        if Instant::now() >= deadline {
            // Best effort past the deadline: report whether ANY tail
            // (including rotated siblings) showed up so the caller still
            // archives what exists.
            return !journal_tail_slices(path, start_offset).is_empty();
        }
        sleep();
    }
}

/// Count newline-terminated, non-empty journal lines past `start_offset`.
/// A trailing line without its `\n` is still in flight (partial write by
/// the journal thread or a concurrent build) and does not count.
#[cfg(test)]
fn count_complete_compile_journal_tail_entries(path: &Path, start_offset: u64) -> Option<u64> {
    count_complete_session_compile_journal_tail_entries(path, start_offset, None)
}

fn count_complete_session_compile_journal_tail_entries(
    path: &Path,
    start_offset: u64,
    session_id: Option<&str>,
) -> Option<u64> {
    use std::io::BufRead as _;
    let slices = journal_tail_slices(path, start_offset);
    if slices.is_empty() {
        return None;
    }
    let mut count = 0_u64;
    for (slice_path, offset) in slices {
        let Ok(mut file) = std::fs::File::open(slice_path.as_path()) else {
            continue;
        };
        if file.seek(SeekFrom::Start(offset)).is_err() {
            continue;
        }
        let mut reader = std::io::BufReader::new(Read::by_ref(&mut file));
        let mut line = String::new();
        loop {
            line.clear();
            let Ok(bytes) = reader.read_line(&mut line) else {
                break;
            };
            if bytes == 0 {
                break;
            }
            if !line.ends_with('\n') || line.trim().is_empty() {
                continue;
            }
            // soldr#5211: a session event is not one of the awaited compiles.
            if line.contains("\"event\":\"session_fresh_units\"") {
                continue;
            }
            if let Some(target_sid) = session_id {
                if !raw_line_may_match_session(&line, target_sid) {
                    continue;
                }
            }
            count += 1;
        }
    }
    Some(count)
}

/// Resolve the ordered `(path, start_offset)` slices covering `[start_offset..EOF]`
/// across zccache's 50 MiB global journal rotation (`compile_journal.jsonl.<ts>`
/// or `compile_journal.jsonl.1`, soldr#5768 T6-3).
fn journal_tail_slices(source: &Path, start_offset: u64) -> Vec<(crate::core::NormalizedPath, u64)> {
    let current_len = std::fs::metadata(source).map(|m| m.len()).ok();
    if let Some(len) = current_len {
        if len >= start_offset {
            return if len > start_offset {
                vec![(crate::core::NormalizedPath::new(source), start_offset)]
            } else {
                Vec::new()
            };
        }
    }
    // Rotation occurred (`current_len < start_offset`, or `source` was just
    // renamed): find rotated siblings `<name>.*` ordered oldest -> newest.
    let mut slices = Vec::new();
    if let (Some(parent), Some(base_name)) =
        (source.parent(), source.file_name().and_then(|n| n.to_str()))
    {
        let parent_norm = crate::core::NormalizedPath::new(parent);
        let prefix = format!("{base_name}.");
        let mut rotated: Vec<(
            std::time::SystemTime,
            String,
            crate::core::NormalizedPath,
            u64,
        )> = std::fs::read_dir(parent)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().to_str()?.to_string();
                if !name.starts_with(&prefix) {
                    return None;
                }
                let meta = entry.metadata().ok()?;
                if !meta.is_file() {
                    return None;
                }
                let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
                Some((mtime, name.clone(), parent_norm.join(&name), meta.len()))
            })
            .collect();
        rotated.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        if let Some(start_idx) = rotated
            .iter()
            .rposition(|(_, _, _, len)| *len >= start_offset)
        {
            for (idx, (_, _, path, len)) in rotated.into_iter().enumerate().skip(start_idx) {
                let offset = if idx == start_idx { start_offset } else { 0 };
                if len > offset {
                    slices.push((path, offset));
                }
            }
        }
    }
    if current_len.is_some_and(|len| len > 0) {
        slices.push((crate::core::NormalizedPath::new(source), 0));
    }
    slices
}

/// Fast pre-filter before full JSON parsing (soldr#5768, T6-3): if the line
/// explicitly carries a non-null `session_id` that does not contain `target_sid`,
/// reject it immediately without parsing into `serde_json::Value`.
fn raw_line_may_match_session(line: &str, target_sid: &str) -> bool {
    if !line.contains("\"session_id\"") {
        return true;
    }
    if line.contains("\"session_id\":null") || line.contains("\"session_id\": null") {
        return true;
    }
    line.contains(target_sid)
}

#[derive(serde::Deserialize)]
struct JournalLineMeta<'a> {
    #[serde(default, borrow)]
    session_id: Option<std::borrow::Cow<'a, str>>,
    #[serde(default, borrow)]
    outcome: Option<std::borrow::Cow<'a, str>>,
    #[serde(default, borrow)]
    miss_reason: Option<std::borrow::Cow<'a, str>>,
}

fn record_miss_reason(
    counts: &mut BTreeMap<String, u64>,
    outcome: Option<&str>,
    miss_reason: Option<&str>,
) {
    if !matches!(outcome, Some("miss" | "link_miss")) {
        return;
    }
    let reason = miss_reason
        .filter(|reason| !reason.trim().is_empty())
        .unwrap_or("unknown")
        .to_string();
    *counts.entry(reason).or_insert(0) += 1;
}

fn filter_and_sanitize_journal_line<'a>(
    trimmed: &'a str,
    session_id: Option<&str>,
    counts: &mut BTreeMap<String, u64>,
) -> Option<std::borrow::Cow<'a, str>> {
    if let Some(target_sid) = session_id {
        if !raw_line_may_match_session(trimmed, target_sid) {
            return None;
        }
    }
    if !trimmed.contains("\"env\"") {
        // Fast path: no `"env"` field to sanitize — avoid building a full
        // `serde_json::Value` DOM tree and stream verbatim.
        let meta = serde_json::from_str::<JournalLineMeta<'_>>(trimmed).ok()?;
        if let (Some(target_sid), Some(entry_sid)) = (session_id, meta.session_id.as_deref()) {
            if entry_sid != target_sid {
                return None;
            }
        }
        record_miss_reason(counts, meta.outcome.as_deref(), meta.miss_reason.as_deref());
        return Some(std::borrow::Cow::Borrowed(trimmed));
    }
    // Defense-in-depth at the Soldr archive boundary (zccache#1149):
    // sanitize any `"env"` array and count miss reasons in one parse.
    let mut value = serde_json::from_str::<serde_json::Value>(trimmed).ok()?;
    if let Some(target_sid) = session_id {
        if let Some(entry_sid) = value.get("session_id").and_then(serde_json::Value::as_str) {
            if entry_sid != target_sid {
                return None;
            }
        }
    }
    record_miss_reason(
        counts,
        value.get("outcome").and_then(serde_json::Value::as_str),
        value.get("miss_reason").and_then(serde_json::Value::as_str),
    );
    if let Some(object) = value.as_object_mut() {
        if let Some(raw_env) = object.remove("env") {
            let env = serde_json::from_value::<Vec<(String, String)>>(raw_env).ok();
            if let Some(sanitized) = zccache::daemon::compile_journal::sanitize_journal_env(env) {
                if let Ok(safe) = serde_json::to_value(sanitized) {
                    object.insert("env".to_string(), safe);
                }
            }
        }
    }
    serde_json::to_string(&value)
        .ok()
        .map(std::borrow::Cow::Owned)
}

/// Stream, session-filter, sanitize, archive, and count build miss reasons in
/// a single pass over `[start_offset..EOF]` (including rotated siblings when a
/// 50 MiB rotation occurred during the build; soldr#5768 T6-3).
fn archive_session_compile_journal_tail(
    source: &Path,
    archive_dir: &Path,
    file_name: &str,
    start_offset: u64,
    session_id: Option<&str>,
) -> (
    Option<String>,
    Vec<crate::daemon::protocol::BuildMissReason>,
) {
    use std::io::BufRead as _;
    let slices = journal_tail_slices(source, start_offset);
    if slices.is_empty() {
        return (None, Vec::new());
    }

    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    let dest = crate::core::NormalizedPath::new(archive_dir).join(file_name);
    let mut writer: Option<std::io::BufWriter<std::fs::File>> = None;
    let mut wrote_any = false;
    let total_slices = slices.len();

    for (slice_idx, (slice_path, offset)) in slices.into_iter().enumerate() {
        let Ok(mut file) = std::fs::File::open(slice_path.as_path()) else {
            continue;
        };
        if file.seek(SeekFrom::Start(offset)).is_err() {
            continue;
        }
        let is_last_slice = slice_idx + 1 == total_slices;
        let mut reader = std::io::BufReader::new(Read::by_ref(&mut file));
        let mut line = String::new();
        let mut saw_newline_in_slice = false;
        loop {
            line.clear();
            let Ok(bytes) = reader.read_line(&mut line) else {
                break;
            };
            if bytes == 0 {
                break;
            }
            if line.ends_with('\n') {
                saw_newline_in_slice = true;
            } else if is_last_slice && saw_newline_in_slice {
                // soldr#1536: drop a trailing partial line (an in-flight write
                // by the journal thread or a concurrent build) so the archive
                // holds only complete JSONL records.
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some(formatted) =
                filter_and_sanitize_journal_line(trimmed, session_id, &mut counts)
            else {
                continue;
            };
            if writer.is_none() {
                if std::fs::create_dir_all(archive_dir).is_err() {
                    return (None, sorted_miss_reasons(counts));
                }
                match std::fs::File::create(&dest) {
                    Ok(out) => writer = Some(std::io::BufWriter::new(out)),
                    Err(_) => return (None, sorted_miss_reasons(counts)),
                }
            }
            if let Some(out) = writer.as_mut() {
                if out.write_all(formatted.as_bytes()).is_ok() && out.write_all(b"\n").is_ok() {
                    wrote_any = true;
                }
            }
        }
    }

    if let Some(mut out) = writer {
        let _ = out.flush();
    }
    let archived = wrote_any.then(|| dest.as_path().display().to_string());
    (archived, sorted_miss_reasons(counts))
}

#[cfg(test)]
fn copy_session_artifact_tail(
    source: &Path,
    archive_dir: &Path,
    file_name: &str,
    start_offset: u64,
) -> Option<String> {
    archive_session_compile_journal_tail(source, archive_dir, file_name, start_offset, None).0
}

#[cfg(test)]
fn read_build_miss_reasons(
    compile_journal_path: Option<&Path>,
) -> Vec<crate::daemon::protocol::BuildMissReason> {
    compile_journal_path
        .map(read_build_miss_reasons_from_journal)
        .unwrap_or_default()
}

#[cfg(test)]
fn read_build_miss_reasons_from_journal(
    journal_path: &Path,
) -> Vec<crate::daemon::protocol::BuildMissReason> {
    let Ok(raw) = std::fs::read_to_string(journal_path) else {
        return Vec::new();
    };
    parse_build_miss_reasons_from_journal(&raw)
}

#[cfg(test)]
fn parse_build_miss_reasons_from_journal(
    journal_body: &str,
) -> Vec<crate::daemon::protocol::BuildMissReason> {
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    for line in journal_body.lines() {
        let Ok(meta) = serde_json::from_str::<JournalLineMeta<'_>>(line) else {
            continue;
        };
        record_miss_reason(
            &mut counts,
            meta.outcome.as_deref(),
            meta.miss_reason.as_deref(),
        );
    }
    sorted_miss_reasons(counts)
}

fn sorted_miss_reasons(
    counts: BTreeMap<String, u64>,
) -> Vec<crate::daemon::protocol::BuildMissReason> {
    let mut reasons: Vec<_> = counts
        .into_iter()
        .map(|(reason, count)| crate::daemon::protocol::BuildMissReason { reason, count })
        .collect();
    reasons.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.reason.cmp(&b.reason)));
    reasons
}


#[cfg(test)]
mod compile_journal_tail_t6_tests {
    use super::*;

    /// RED -> GREEN for soldr#5768 (T6-3): interleaved multi-session global
    /// `compile_journal.jsonl` entries must be filtered strictly by `session_id`
    /// while computing exact per-session `miss_reasons` in the same single
    /// streaming pass (no cross-session write amplification or miss pollution).
    #[test]
    fn session_filtered_tail_archive_isolates_entries_and_miss_reasons() {
        let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let source = root.path().join("compile_journal.jsonl");
        std::fs::write(&source, "{\"session_id\":\"pre\",\"outcome\":\"hit\"}\n").expect("seed");
        let start_offset = std::fs::metadata(&source).expect("meta").len();

        let mut appended = String::new();
        for i in 0..200 {
            let reason_a = if i % 2 == 0 {
                "context_not_found"
            } else {
                "input_fingerprint_mismatch"
            };
            appended.push_str(&format!(
                "{{\"session_id\":\"sess-a\",\"outcome\":\"miss\",\"miss_reason\":\"{reason_a}\",\"crate\":\"a-{i}\"}}\n"
            ));
            appended.push_str(&format!(
                "{{\"session_id\":\"sess-b\",\"outcome\":\"miss\",\"miss_reason\":\"other_session_reason\",\"crate\":\"b-{i}\"}}\n"
            ));
        }
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&source)
            .expect("open append");
        file.write_all(appended.as_bytes()).expect("append");
        drop(file);

        let (archived_path, miss_reasons) = archive_session_compile_journal_tail(
            &source,
            &root.path().join("history/sess-a"),
            "compile_journal.jsonl",
            start_offset,
            Some("sess-a"),
        );
        let archived_path = archived_path.expect("archived path");
        let archived_body = std::fs::read_to_string(&archived_path).expect("read archive");
        let lines: Vec<&str> = archived_body.lines().collect();
        assert_eq!(
            lines.len(),
            200,
            "session A archive must contain only session A's 200 lines, not session B's"
        );
        assert!(
            lines
                .iter()
                .all(|l| l.contains("\"sess-a\"") && !l.contains("\"sess-b\"")),
            "session B entries must never leak into session A's archive"
        );
        assert_eq!(
            miss_reasons,
            vec![
                crate::daemon::protocol::BuildMissReason {
                    reason: "context_not_found".to_string(),
                    count: 100,
                },
                crate::daemon::protocol::BuildMissReason {
                    reason: "input_fingerprint_mismatch".to_string(),
                    count: 100,
                },
            ],
            "miss reasons must count only session A in the single pass"
        );
    }

    /// RED -> GREEN for soldr#5768 (T6-3): when the global journal rotates
    /// mid-build (`current_len < start_offset`), archiving must seamlessly
    /// stitch `[start_offset..EOF]` from the rotated sibling (`.1` or
    /// timestamped `.2026-...`) plus `[0..EOF]` from the fresh file without
    /// losing entries or miss counts.
    #[test]
    fn session_filtered_tail_archive_survives_global_journal_rotation() {
        let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let source = root.path().join("compile_journal.jsonl");
        let rotated = root.path().join("compile_journal.jsonl.1");

        let prefix = "{\"session_id\":\"old\",\"outcome\":\"hit\"}\n".repeat(20);
        let start_offset = prefix.len() as u64;
        let pre_rot_tail = concat!(
            "{\"session_id\":\"sess-rot\",\"outcome\":\"miss\",\"miss_reason\":\"pre_rotation\"}\n",
            "{\"session_id\":\"other\",\"outcome\":\"miss\",\"miss_reason\":\"wrong_session\"}\n",
        );
        std::fs::write(&rotated, format!("{prefix}{pre_rot_tail}")).expect("write rotated");
        // Fresh post-rotation file is much shorter than `start_offset`.
        std::fs::write(
            &source,
            concat!(
                "{\"session_id\":\"sess-rot\",\"outcome\":\"miss\",\"miss_reason\":\"post_rotation\"}\n",
                "{\"session_id\":\"sess-rot\",\"outcome\":\"hit\"}\n",
            ),
        )
        .expect("write fresh post-rotation file");
        assert!(std::fs::metadata(&source).unwrap().len() < start_offset);

        assert_eq!(
            count_complete_session_compile_journal_tail_entries(
                &source,
                start_offset,
                Some("sess-rot"),
            ),
            Some(3),
            "tail entry count must include matching lines across rotation"
        );

        let (archived_path, miss_reasons) = archive_session_compile_journal_tail(
            &source,
            &root.path().join("history/rot"),
            "compile_journal.jsonl",
            start_offset,
            Some("sess-rot"),
        );
        let archived_body =
            std::fs::read_to_string(archived_path.expect("archived path")).expect("read archive");
        let lines: Vec<&str> = archived_body.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("pre_rotation"));
        assert!(lines[1].contains("post_rotation"));
        assert!(lines[2].contains("\"hit\""));
        assert_eq!(
            miss_reasons,
            vec![
                crate::daemon::protocol::BuildMissReason {
                    reason: "post_rotation".to_string(),
                    count: 1,
                },
                crate::daemon::protocol::BuildMissReason {
                    reason: "pre_rotation".to_string(),
                    count: 1,
                },
            ]
        );
    }
}
