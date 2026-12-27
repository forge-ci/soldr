//! soldr#5569: `EINTR` (`ErrorKind::Interrupted`) retry tests for the Cargo
//! capture pipe readers in `output_capture.rs`.

use super::*;
use std::collections::VecDeque;
use std::io;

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

fn interrupted_steps(chunks: &[&[u8]]) -> Vec<ReadStep> {
    let mut steps = vec![ReadStep::Error(
        io::ErrorKind::Interrupted,
        "EINTR before first chunk",
    )];
    for chunk in chunks {
        steps.push(ReadStep::Data(chunk.to_vec()));
        steps.push(ReadStep::Error(
            io::ErrorKind::Interrupted,
            "EINTR between chunks",
        ));
        steps.push(ReadStep::Error(
            io::ErrorKind::Interrupted,
            "consecutive EINTR",
        ));
    }
    steps
}

#[test]
fn capture_pipe_reader_silent_retries_eintr_until_eof() {
    let reader = ScriptedReader::new(interrupted_steps(&[
        b"porcelain-line-1\n",
        b"porcelain-line-2\n",
        b"tail",
    ]));
    let rx = spawn_capture_pipe_reader_silent(reader);
    let captured = drain_capture_pipe_after_child_exit(&rx, "test silent EINTR");
    assert_eq!(captured, b"porcelain-line-1\nporcelain-line-2\ntail");
}

#[test]
fn capture_pipe_reader_to_stdout_retries_eintr_until_eof() {
    let artifact = br#"{"reason":"compiler-artifact","fresh":true}"#;
    let finished = br#"{"reason":"build-finished","success":true}"#;
    let reader = ScriptedReader::new(interrupted_steps(&[artifact, b"\n", finished, b"\n"]));
    let rx = spawn_capture_pipe_reader_to_stdout(reader, None);
    let captured = drain_capture_pipe_after_child_exit(&rx, "test stdout EINTR");

    let mut expected = Vec::new();
    expected.extend_from_slice(artifact);
    expected.push(b'\n');
    expected.extend_from_slice(finished);
    expected.push(b'\n');
    assert_eq!(captured, expected);

    let units = fresh_units::FreshUnits::default();
    units.record_captured(&captured);
    assert_eq!(units.count(), Some(1));
}

#[test]
fn capture_pipe_reader_diagnostic_retries_eintr_until_eof() {
    let reader = ScriptedReader::new(interrupted_steps(&[
        b"warning: first line\n",
        b"error[E0425]: second line\n",
    ]));
    let rx = spawn_capture_pipe_reader(reader, None);
    let captured = drain_capture_pipe_after_child_exit(&rx, "test stderr EINTR");
    assert_eq!(
        captured,
        b"warning: first line\nerror[E0425]: second line\n"
    );
}

#[test]
fn capture_pipe_readers_stop_cleanly_on_non_eintr_error() {
    let make_reader = || {
        ScriptedReader::new(vec![
            ReadStep::Data(b"partial".to_vec()),
            ReadStep::Error(io::ErrorKind::BrokenPipe, "broken pipe"),
            ReadStep::Data(b"never-read".to_vec()),
        ])
    };

    let silent_rx = spawn_capture_pipe_reader_silent(make_reader());
    assert_eq!(
        drain_capture_pipe_after_child_exit(&silent_rx, "test silent EPIPE"),
        b"partial"
    );

    let stdout_rx = spawn_capture_pipe_reader_to_stdout(make_reader(), None);
    assert_eq!(
        drain_capture_pipe_after_child_exit(&stdout_rx, "test stdout EPIPE"),
        b"partial"
    );

    let diag_rx = spawn_capture_pipe_reader(make_reader(), None);
    assert_eq!(
        drain_capture_pipe_after_child_exit(&diag_rx, "test stderr EPIPE"),
        b"partial"
    );
}
