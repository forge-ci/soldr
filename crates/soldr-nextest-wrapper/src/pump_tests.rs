use super::*;
use std::collections::VecDeque;
use std::sync::mpsc;
use std::time::Duration;

enum ReadStep {
    Data(Vec<u8>),
    Error(io::ErrorKind, &'static str),
}

struct ScriptedReader {
    steps: VecDeque<ReadStep>,
}

impl ScriptedReader {
    fn new(steps: impl Into<Vec<ReadStep>>) -> Self {
        Self {
            steps: VecDeque::from(steps.into()),
        }
    }
}

impl Read for ScriptedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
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
            Some(ReadStep::Error(kind, msg)) => Err(io::Error::new(kind, msg)),
        }
    }
}

struct FailingWriter {
    written: Vec<u8>,
    fail_write_after: Option<usize>,
    fail_flush_after: Option<usize>,
    write_calls: usize,
    flush_calls: usize,
    write_error_kind: io::ErrorKind,
    flush_error_kind: io::ErrorKind,
}

impl FailingWriter {
    fn ok() -> Self {
        Self {
            written: Vec::new(),
            fail_write_after: None,
            fail_flush_after: None,
            write_calls: 0,
            flush_calls: 0,
            write_error_kind: io::ErrorKind::BrokenPipe,
            flush_error_kind: io::ErrorKind::WriteZero,
        }
    }

    fn fail_write_on_call(mut self, call_index: usize, kind: io::ErrorKind) -> Self {
        self.fail_write_after = Some(call_index);
        self.write_error_kind = kind;
        self
    }

    fn fail_flush_on_call(mut self, call_index: usize, kind: io::ErrorKind) -> Self {
        self.fail_flush_after = Some(call_index);
        self.flush_error_kind = kind;
        self
    }
}

impl Write for FailingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let idx = self.write_calls;
        self.write_calls += 1;
        if self.fail_write_after == Some(idx) {
            return Err(io::Error::new(
                self.write_error_kind,
                "injected write failure",
            ));
        }
        self.written.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let idx = self.flush_calls;
        self.flush_calls += 1;
        if self.fail_flush_after == Some(idx) {
            return Err(io::Error::new(
                self.flush_error_kind,
                "injected flush failure",
            ));
        }
        Ok(())
    }
}

/// Reader that blocks on a channel until released, modeling a descendant
/// holding a pipe open past the timeout drain deadline.
struct StuckReader {
    release_rx: mpsc::Receiver<()>,
}

impl Read for StuckReader {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        let _ = self.release_rx.recv();
        Ok(0)
    }
}

#[test]
fn clean_eof_forwards_all_bytes_and_preserves_success_and_timeout_messages() {
    let reader = ScriptedReader::new(vec![
        ReadStep::Data(b"hello ".to_vec()),
        ReadStep::Data(b"world\n".to_vec()),
    ]);
    let mut writer = FailingWriter::ok();
    let tail = OutputTail::default();
    let last_output = Mutex::new(Instant::now());

    let outcome = pump_stream(reader, &mut writer, &tail, &last_output);
    assert_eq!(outcome, StreamOutcome::CleanEof { bytes_read: 12 });
    assert_eq!(writer.written, b"hello world\n");
    assert_eq!(tail.bytes(), b"hello world\n");

    let mut summary = DrainSummary::default();
    summary.expect(StreamKind::Stdout);
    summary.expect(StreamKind::Stderr);
    summary.record(StreamReport {
        stream: StreamKind::Stdout,
        outcome,
    });
    summary.record(StreamReport {
        stream: StreamKind::Stderr,
        outcome: StreamOutcome::CleanEof { bytes_read: 0 },
    });
    assert!(summary.all_clean());
    assert_eq!(summary.format_diagnostic(false, false), None);
    assert_eq!(
        summary.format_diagnostic(true, true).as_deref(),
        Some("=== nextest timeout: stdout/stderr drained ===\n")
    );
}

#[test]
fn interrupted_reads_are_retried_until_clean_eof() {
    let reader = ScriptedReader::new(vec![
        ReadStep::Error(io::ErrorKind::Interrupted, "EINTR before data"),
        ReadStep::Data(b"part1-".to_vec()),
        ReadStep::Error(io::ErrorKind::Interrupted, "EINTR mid-stream"),
        ReadStep::Error(io::ErrorKind::Interrupted, "second EINTR"),
        ReadStep::Data(b"part2".to_vec()),
        ReadStep::Error(io::ErrorKind::Interrupted, "EINTR before EOF"),
    ]);
    let mut writer = FailingWriter::ok();
    let tail = OutputTail::default();
    let last_output = Mutex::new(Instant::now());

    let outcome = pump_stream(reader, &mut writer, &tail, &last_output);
    assert_eq!(outcome, StreamOutcome::CleanEof { bytes_read: 11 });
    assert_eq!(writer.written, b"part1-part2");
    assert_eq!(tail.bytes(), b"part1-part2");
}

#[test]
fn read_error_returns_typed_outcome_and_never_claims_drained() {
    let reader = ScriptedReader::new(vec![
        ReadStep::Data(b"partial".to_vec()),
        ReadStep::Error(io::ErrorKind::Other, "EIO on child pipe"),
    ]);
    let mut writer = FailingWriter::ok();
    let tail = OutputTail::default();
    let last_output = Mutex::new(Instant::now());

    let outcome = pump_stream(reader, &mut writer, &tail, &last_output);
    assert_eq!(
        outcome,
        StreamOutcome::ReadError {
            bytes_read: 7,
            kind: io::ErrorKind::Other,
            message: "EIO on child pipe".to_owned(),
        }
    );
    assert_eq!(writer.written, b"partial");
    assert_eq!(tail.bytes(), b"partial");

    let mut summary = DrainSummary::default();
    summary.expect(StreamKind::Stdout);
    summary.expect(StreamKind::Stderr);
    summary.record(StreamReport {
        stream: StreamKind::Stdout,
        outcome,
    });
    summary.record(StreamReport {
        stream: StreamKind::Stderr,
        outcome: StreamOutcome::CleanEof { bytes_read: 0 },
    });

    let timeout_msg = summary
        .format_diagnostic(true, true)
        .expect("timeout diagnostic");
    assert!(
        !timeout_msg.contains("stdout/stderr drained"),
        "{timeout_msg}"
    );
    assert!(
        timeout_msg.contains("output diagnostic loss"),
        "{timeout_msg}"
    );
    assert!(timeout_msg.contains("stdout: read error"), "{timeout_msg}");
    assert!(timeout_msg.contains("EIO on child pipe"), "{timeout_msg}");
    assert!(
        timeout_msg.contains("7 bytes read before error"),
        "{timeout_msg}"
    );
    assert!(timeout_msg.contains("thread dump above"), "{timeout_msg}");
    assert!(timeout_msg.contains("surviving output"), "{timeout_msg}");

    let normal_msg = summary
        .format_diagnostic(false, false)
        .expect("normal diagnostic");
    assert!(
        normal_msg.contains("primary test exit status preserved"),
        "{normal_msg}"
    );
    assert!(
        normal_msg.contains("inspect surviving output above"),
        "{normal_msg}"
    );
    assert!(!normal_msg.contains("thread dump"), "{normal_msg}");
}

#[test]
fn writer_error_records_forwarding_loss_while_continuing_to_drain_tail() {
    let reader = ScriptedReader::new(vec![
        ReadStep::Data(b"first".to_vec()),
        ReadStep::Data(b"second".to_vec()),
        ReadStep::Data(b"third".to_vec()),
    ]);
    let mut writer = FailingWriter::ok().fail_write_on_call(1, io::ErrorKind::BrokenPipe);
    let tail = OutputTail::default();
    let last_output = Mutex::new(Instant::now());

    let outcome = pump_stream(reader, &mut writer, &tail, &last_output);
    assert_eq!(
        outcome,
        StreamOutcome::ForwardError {
            bytes_read: 16,
            bytes_forwarded: 5,
            bytes_unforwarded: 11,
            op: ForwardOp::Write,
            kind: io::ErrorKind::BrokenPipe,
            message: "injected write failure".to_owned(),
            read_error: None,
        }
    );
    assert_eq!(writer.written, b"first");
    // Child pipe kept draining into tail so the child does not deadlock and
    // memory-signature matching still sees surviving output.
    assert_eq!(tail.bytes(), b"firstsecondthird");

    let mut summary = DrainSummary::default();
    summary.expect(StreamKind::Stdout);
    summary.expect(StreamKind::Stderr);
    summary.record(StreamReport {
        stream: StreamKind::Stdout,
        outcome,
    });
    summary.record(StreamReport {
        stream: StreamKind::Stderr,
        outcome: StreamOutcome::CleanEof { bytes_read: 4 },
    });

    let msg = summary
        .format_diagnostic(true, true)
        .expect("timeout diagnostic");
    assert!(!msg.contains("stdout/stderr drained"), "{msg}");
    assert!(msg.contains("forwarding write error"), "{msg}");
    assert!(msg.contains("BrokenPipe"), "{msg}");
    assert!(
        msg.contains("5/16 bytes written, 11 bytes unwritten"),
        "{msg}"
    );
    assert!(msg.contains("stderr: clean EOF (4 bytes)"), "{msg}");
    assert!(msg.contains("thread dump above"), "{msg}");
}

#[test]
fn flush_error_on_final_chunk_reports_forwarding_flush_error() {
    let reader = ScriptedReader::new(vec![ReadStep::Data(b"buffered".to_vec())]);
    let mut writer = FailingWriter::ok().fail_flush_on_call(0, io::ErrorKind::WriteZero);
    let tail = OutputTail::default();
    let last_output = Mutex::new(Instant::now());

    let outcome = pump_stream(reader, &mut writer, &tail, &last_output);
    assert_eq!(
        outcome,
        StreamOutcome::ForwardError {
            bytes_read: 8,
            bytes_forwarded: 8,
            bytes_unforwarded: 0,
            op: ForwardOp::Flush,
            kind: io::ErrorKind::WriteZero,
            message: "injected flush failure".to_owned(),
            read_error: None,
        }
    );
    assert_eq!(tail.bytes(), b"buffered");

    let mut summary = DrainSummary::default();
    summary.expect(StreamKind::Stdout);
    summary.expect(StreamKind::Stderr);
    summary.record(StreamReport {
        stream: StreamKind::Stdout,
        outcome: StreamOutcome::CleanEof { bytes_read: 10 },
    });
    summary.record(StreamReport {
        stream: StreamKind::Stderr,
        outcome,
    });

    let msg = summary
        .format_diagnostic(true, false)
        .expect("timeout diagnostic");
    assert!(!msg.contains("stdout/stderr drained"), "{msg}");
    assert!(msg.contains("stderr: forwarding flush error"), "{msg}");
    assert!(msg.contains("WriteZero"), "{msg}");
    assert!(
        msg.contains("8/8 bytes written before flush failure"),
        "{msg}"
    );
    assert!(msg.contains("inspect surviving output above"), "{msg}");
    assert!(!msg.contains("thread dump"), "{msg}");
}

#[test]
fn stuck_pipe_reports_incomplete_drain_distinct_from_eof_and_errors() {
    let (done_tx, done_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let last_output = Arc::new(Mutex::new(Instant::now()));

    let mut summary = DrainSummary::default();
    summary.expect(StreamKind::Stdout);
    summary.expect(StreamKind::Stderr);
    let mut pending = 2usize;

    let stuck_tail = OutputTail::default();
    let stuck_tx = done_tx.clone();
    let stuck_activity = Arc::clone(&last_output);
    let stuck_handle = std::thread::spawn(move || {
        pump_to_channel(
            StreamKind::Stdout,
            StuckReader { release_rx },
            Vec::new(),
            stuck_tail,
            stuck_tx,
            stuck_activity,
        );
    });

    let clean_tail = OutputTail::default();
    let clean_activity = Arc::clone(&last_output);
    let clean_handle = std::thread::spawn(move || {
        pump_to_channel(
            StreamKind::Stderr,
            ScriptedReader::new(vec![ReadStep::Data(b"ok\n".to_vec())]),
            Vec::new(),
            clean_tail,
            done_tx,
            clean_activity,
        );
    });

    collect_until_deadline(
        &done_rx,
        &mut summary,
        &mut pending,
        Instant::now() + Duration::from_millis(80),
    );

    assert_eq!(pending, 1);
    assert_eq!(summary.stdout, Some(StreamOutcome::IncompleteDrain));
    assert_eq!(
        summary.stderr,
        Some(StreamOutcome::CleanEof { bytes_read: 3 })
    );
    assert!(summary.has_incomplete_drain());
    assert!(!summary.all_clean());

    let msg = summary
        .format_diagnostic(true, true)
        .expect("incomplete drain diagnostic");
    assert!(!msg.contains("stdout/stderr drained"), "{msg}");
    assert!(
        msg.contains("output drain incomplete after SIGKILL"),
        "{msg}"
    );
    assert!(
        msg.contains("stdout: incomplete drain (pipe did not reach EOF before deadline)"),
        "{msg}"
    );
    assert!(msg.contains("stderr: clean EOF (3 bytes)"), "{msg}");
    assert!(msg.contains("thread dump above"), "{msg}");

    let _ = release_tx.send(());
    let _ = stuck_handle.join();
    let _ = clean_handle.join();
}
