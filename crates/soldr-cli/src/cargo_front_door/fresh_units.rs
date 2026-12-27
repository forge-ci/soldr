//! soldr#5211 -- count the units cargo found up to date.
//!
//! A fresh unit never reaches rustc, so a warm build records 0 hits and 0
//! misses, the same numbers as a cache bypass. Cargo reports freshness only in
//! its JSON artifact messages. For the compile verbs whose stdout carries
//! nothing else, soldr asks the *same* cargo run for
//! `json-render-diagnostics` (cargo still renders diagnostics on stderr
//! itself), reads the messages off stdout and relays every other byte.
//!
//! The count stays unknown for every other invocation: `test`, `run`, `bench`,
//! `nextest` and `doc`, a human `--message-format`, `--porcelain` and
//! `--debug`. An unknown count is never written as 0.

use std::io::{BufRead, Write};
use std::sync::OnceLock;

/// The flag soldr adds when the caller asked for no message format.
const INJECTED_FORMAT: &str = "--message-format=json-render-diagnostics";

/// How this invocation's count is obtained.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum FreshUnitsMode {
    /// Not obtainable without changing what the caller sees.
    #[default]
    Off,
    /// soldr adds the message format and keeps cargo's messages to itself.
    Strip,
    /// The caller asked for JSON: read along and pass every byte through.
    Tee,
}

/// The mode for one invocation and, once cargo has finished, its count.
#[derive(Debug, Default)]
pub(crate) struct FreshUnits {
    mode: FreshUnitsMode,
    count: OnceLock<u64>,
}

impl FreshUnits {
    /// The plan for a front-door run. Without the cache there is no session to
    /// record on; porcelain, `--debug` and packed DWARF own cargo's output.
    pub(crate) fn for_front_door(args: &[String], cache_enabled: bool) -> Self {
        let available = cache_enabled
            && !super::porcelain::enabled()
            && !super::debug_trace::enabled()
            && !embeds_packed_dwarf();
        Self::plan(
            args,
            super::subcommand::first_cargo_subcommand(args),
            available,
        )
    }

    /// `available` is false when something else owns cargo's output.
    pub(crate) fn plan(args: &[String], subcommand: Option<&str>, available: bool) -> Self {
        Self {
            mode: if available {
                mode_for(args, subcommand)
            } else {
                FreshUnitsMode::Off
            },
            count: OnceLock::new(),
        }
    }

    pub(crate) fn mode(&self) -> FreshUnitsMode {
        self.mode
    }

    pub(crate) fn count(&self) -> Option<u64> {
        self.count.get().copied()
    }

    pub(crate) fn record(&self, count: u64) {
        let _ = self.count.set(count);
    }

    /// Count from stdout that was captured whole by another mode.
    pub(crate) fn record_captured(&self, stdout: &[u8]) {
        let mut tally = Tally::default();
        for line in stdout.split(|byte| *byte == b'\n') {
            tally.observe(line);
        }
        if let Some(count) = tally.finished {
            self.record(count);
        }
    }
}

pub(crate) fn embeds_packed_dwarf() -> bool {
    crate::core::EnvKey::SoldrEmbedPackedDwarf
        .get_os()
        .map(|value| crate::core::flag_value(&value.to_string_lossy()))
        .unwrap_or(false)
}

fn mode_for(args: &[String], subcommand: Option<&str>) -> FreshUnitsMode {
    if !matches!(
        subcommand,
        Some("build" | "b" | "check" | "c" | "clippy" | "rustc")
    ) {
        return FreshUnitsMode::Off;
    }
    let mut cargo_args = args.iter().take_while(|arg| arg.as_str() != "--");
    while let Some(arg) = cargo_args.next() {
        // `clippy --fix` drives its own message stream.
        if arg == "--fix" {
            return FreshUnitsMode::Off;
        }
        let format = if arg == "--message-format" {
            cargo_args.next().map(String::as_str)
        } else {
            arg.strip_prefix("--message-format=")
        };
        if let Some(format) = format {
            return if format.starts_with("json") {
                FreshUnitsMode::Tee
            } else {
                FreshUnitsMode::Off
            };
        }
    }
    FreshUnitsMode::Strip
}

/// `final_args` with the message format placed ahead of any `--`.
pub(crate) fn with_injected_format(mode: FreshUnitsMode, final_args: &[String]) -> Vec<String> {
    let mut args = final_args.to_vec();
    if mode == FreshUnitsMode::Strip {
        let end = args
            .iter()
            .position(|arg| arg == "--")
            .unwrap_or(args.len());
        args.insert(end, INJECTED_FORMAT.to_string());
    }
    args
}

#[derive(Default)]
struct Tally {
    fresh: u64,
    /// The count, once cargo reported a successful build.
    finished: Option<u64>,
    done: bool,
}

impl Tally {
    /// Returns true when `line` is one of cargo's own JSON messages.
    fn observe(&mut self, line: &[u8]) -> bool {
        if self.done || !line.starts_with(b"{") {
            return false;
        }
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
            return false;
        };
        match value.get("reason").and_then(serde_json::Value::as_str) {
            Some("compiler-artifact") => {
                if value.get("fresh").and_then(serde_json::Value::as_bool) == Some(true) {
                    self.fresh += 1;
                }
            }
            Some("build-finished") => {
                self.done = true;
                if value.get("success").and_then(serde_json::Value::as_bool) == Some(true) {
                    self.finished = Some(self.fresh);
                }
            }
            Some("compiler-message" | "build-script-executed") => {}
            _ => return false,
        }
        true
    }
}

fn flush_retrying_interrupted(writer: &mut impl Write) -> std::io::Result<()> {
    loop {
        match writer.flush() {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

/// Copy cargo's stdout to `writer`, counting fresh units on the way.
///
/// Lines are read whole only until `build-finished`; anything a caller's
/// process prints after it is copied as it arrives. `on_count` fires as soon
/// as the build reports success, so a descendant that keeps the pipe open
/// cannot withhold the count. Returning drops the reader, so a closed
/// `writer` reaches cargo as a broken pipe.
pub(crate) fn relay(
    mut reader: impl BufRead,
    mut writer: impl Write,
    strip: bool,
    on_count: impl FnOnce(u64),
) -> std::io::Result<()> {
    let mut tally = Tally::default();
    let mut on_count = Some(on_count);
    let mut line = Vec::new();
    while !tally.done {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        let is_cargo_message = tally.observe(&line);
        if !(strip && is_cargo_message) {
            writer.write_all(&line)?;
            flush_retrying_interrupted(&mut writer)?;
        }
        if let Some(count) = tally.finished {
            if let Some(report) = on_count.take() {
                report(count);
            }
        }
    }
    loop {
        let consumed = {
            let chunk = match reader.fill_buf() {
                Ok(chunk) => chunk,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            };
            if chunk.is_empty() {
                return Ok(());
            }
            writer.write_all(chunk)?;
            flush_retrying_interrupted(&mut writer)?;
            chunk.len()
        };
        reader.consume(consumed);
    }
}

/// Progress of a relay running beside cargo.
pub(crate) enum RelayMessage {
    Wrote,
    Count(u64),
    Done,
}

/// Run [`relay`] from cargo's stdout to this process's stdout on a thread.
pub(crate) fn spawn_stdout_relay(
    stdout: std::process::ChildStdout,
    strip: bool,
) -> std::sync::mpsc::Receiver<RelayMessage> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let writer = Progress {
            inner: super::line_relay::LineAtomicWriter::new(std::io::stdout()),
            tx: tx.clone(),
        };
        let count = tx.clone();
        // A read or write error ends the relay; cargo then sees its pipe close.
        let _ = relay(std::io::BufReader::new(stdout), writer, strip, move |n| {
            let _ = count.send(RelayMessage::Count(n));
        });
        let _ = tx.send(RelayMessage::Done);
    });
    rx
}

/// Tells the waiter that bytes are still moving.
struct Progress<W> {
    inner: W,
    tx: std::sync::mpsc::Sender<RelayMessage>,
}

impl<W: Write> Write for Progress<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(buf)?;
        let _ = self.tx.send(RelayMessage::Wrote);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl FreshUnits {
    /// Wait for a relay to finish once cargo has exited, keeping its count.
    /// `idle` bounds the wait on a descendant that holds the pipe open.
    pub(crate) fn finish_relay(
        &self,
        rx: &std::sync::mpsc::Receiver<RelayMessage>,
        idle: std::time::Duration,
    ) {
        loop {
            match rx.recv_timeout(idle) {
                Ok(RelayMessage::Wrote) => {}
                Ok(RelayMessage::Count(count)) => self.record(count),
                Ok(RelayMessage::Done) => return,
                Err(err) => {
                    eprintln!("soldr: cargo stdout relay did not finish: {err}");
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_string()).collect()
    }

    fn mode(line: &[&str]) -> FreshUnitsMode {
        mode_for(&args(line), line.first().copied())
    }

    #[test]
    fn only_verbs_with_a_quiet_stdout_are_counted() {
        for verb in ["build", "b", "check", "c", "clippy", "rustc"] {
            assert_eq!(mode(&[verb]), FreshUnitsMode::Strip, "{verb}");
        }
        for verb in ["test", "run", "bench", "nextest", "doc", "metadata"] {
            assert_eq!(mode(&[verb]), FreshUnitsMode::Off, "{verb}");
        }
        assert_eq!(mode(&["clippy", "--fix"]), FreshUnitsMode::Off);
    }

    #[test]
    fn a_requested_message_format_is_never_replaced() {
        assert_eq!(
            mode(&["check", "--message-format=json"]),
            FreshUnitsMode::Tee
        );
        assert_eq!(
            mode(&["check", "--message-format", "short"]),
            FreshUnitsMode::Off
        );
        assert_eq!(
            mode(&["clippy", "--", "--message-format=short"]),
            FreshUnitsMode::Strip
        );
    }

    #[test]
    fn the_format_is_injected_before_the_separator() {
        let line = args(&["clippy", "--", "-D", "warnings"]);
        assert_eq!(
            with_injected_format(FreshUnitsMode::Strip, &line),
            args(&["clippy", INJECTED_FORMAT, "--", "-D", "warnings"])
        );
        assert_eq!(with_injected_format(FreshUnitsMode::Off, &line), line);
    }

    const STREAM: &str = concat!(
        "{\"reason\":\"compiler-artifact\",\"fresh\":true}\n",
        "{\"reason\":\"compiler-artifact\",\"fresh\":false}\n",
        "{\"cfg\":\"not cargo's\"}\n",
        "{\"reason\":\"build-finished\",\"success\":true}\n",
        "{\"reason\":\"compiler-artifact\",\"fresh\":true}\n",
        "no newline"
    );

    fn run_relay(stream: &str, strip: bool) -> (String, Option<u64>) {
        let mut out = Vec::new();
        let mut count = None;
        relay(stream.as_bytes(), &mut out, strip, |n| count = Some(n)).expect("relay");
        (String::from_utf8(out).expect("utf-8"), count)
    }

    #[test]
    fn relay_strips_cargo_messages_and_keeps_every_other_byte() {
        let (out, count) = run_relay(STREAM, true);
        assert_eq!(count, Some(1));
        assert_eq!(
            out,
            "{\"cfg\":\"not cargo's\"}\n{\"reason\":\"compiler-artifact\",\"fresh\":true}\nno newline"
        );
        assert_eq!(run_relay(STREAM, false).0, STREAM);
    }

    #[test]
    fn a_build_that_did_not_succeed_has_no_count() {
        let failed = "{\"reason\":\"build-finished\",\"success\":false}\n";
        assert_eq!(run_relay(failed, true).1, None);
        let cut_off = "{\"reason\":\"compiler-artifact\",\"fresh\":true}\n";
        assert_eq!(run_relay(cut_off, true).1, None);
        let units = FreshUnits::default();
        units.record_captured(cut_off.as_bytes());
        assert_eq!(units.count(), None);
    }

    enum ReadStep {
        Data(Vec<u8>),
        Error(std::io::ErrorKind, &'static str),
    }

    struct ScriptedReader {
        steps: std::collections::VecDeque<ReadStep>,
    }

    impl ScriptedReader {
        fn new(steps: Vec<ReadStep>) -> Self {
            Self {
                steps: std::collections::VecDeque::from(steps),
            }
        }
    }

    impl std::io::Read for ScriptedReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            match self.steps.pop_front() {
                None => Ok(0),
                Some(ReadStep::Data(bytes)) => {
                    let len = bytes.len().min(buf.len());
                    buf[..len].copy_from_slice(&bytes[..len]);
                    if len < bytes.len() {
                        self.steps.push_front(ReadStep::Data(bytes[len..].to_vec()));
                    }
                    Ok(len)
                }
                Some(ReadStep::Error(kind, msg)) => Err(std::io::Error::new(kind, msg)),
            }
        }
    }

    /// soldr#5569: `EINTR` during or after `build-finished` must be retried so
    /// trailing output is preserved and cargo's stdout pipe is not closed early.
    #[test]
    fn relay_retries_eintr_before_and_after_build_finished() {
        let make_reader = || {
            std::io::BufReader::new(ScriptedReader::new(vec![
                ReadStep::Error(std::io::ErrorKind::Interrupted, "EINTR before start"),
                ReadStep::Data(b"{\"reason\":\"compiler-artifact\",\"fresh\":true}\n".to_vec()),
                ReadStep::Error(std::io::ErrorKind::Interrupted, "EINTR before finished"),
                ReadStep::Data(b"{\"reason\":\"build-finished\",\"success\":true}\n".to_vec()),
                ReadStep::Error(
                    std::io::ErrorKind::Interrupted,
                    "EINTR right after finished",
                ),
                ReadStep::Data(b"trailing-1\n".to_vec()),
                ReadStep::Error(std::io::ErrorKind::Interrupted, "EINTR between tail chunks"),
                ReadStep::Data(b"trailing-2".to_vec()),
                ReadStep::Error(std::io::ErrorKind::Interrupted, "EINTR before EOF"),
            ]))
        };

        let mut stripped_out = Vec::new();
        let mut stripped_count = None;
        relay(make_reader(), &mut stripped_out, true, |n| {
            stripped_count = Some(n);
        })
        .expect("strip relay must retry EINTR");
        assert_eq!(stripped_count, Some(1));
        assert_eq!(
            String::from_utf8(stripped_out).expect("utf-8"),
            "trailing-1\ntrailing-2"
        );

        let mut tee_out = Vec::new();
        let mut tee_count = None;
        relay(make_reader(), &mut tee_out, false, |n| tee_count = Some(n))
            .expect("tee relay must retry EINTR");
        assert_eq!(tee_count, Some(1));
        assert_eq!(
            String::from_utf8(tee_out).expect("utf-8"),
            concat!(
                "{\"reason\":\"compiler-artifact\",\"fresh\":true}\n",
                "{\"reason\":\"build-finished\",\"success\":true}\n",
                "trailing-1\n",
                "trailing-2"
            )
        );
    }

    #[test]
    fn relay_propagates_non_eintr_error_after_build_finished() {
        let reader = std::io::BufReader::new(ScriptedReader::new(vec![
            ReadStep::Data(b"{\"reason\":\"build-finished\",\"success\":true}\n".to_vec()),
            ReadStep::Error(std::io::ErrorKind::BrokenPipe, "broken pipe"),
        ]));
        let mut out = Vec::new();
        let err =
            relay(reader, &mut out, true, |_| {}).expect_err("non-EINTR error must propagate");
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
    }
}
