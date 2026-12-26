use super::{CaptureResult, RAW_CAP, signal_relay, status_to_exit_code};
use crate::core::{tracking, utils};
use anyhow::{Context, Result};
use std::io::{self, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::thread;

// The typed completion signal propagates through anyhow contexts so command handlers return
// without parsing or rerunning the process, keeping cleanup intact.
#[derive(Debug)]
pub(crate) struct Forwarded(pub i32);

impl std::fmt::Display for Forwarded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unfiltered command completed with status {}", self.0)
    }
}

impl std::error::Error for Forwarded {}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Visible,
    WithRelay,
    Probe,
}

fn read_pipe(
    mut pipe: impl Read,
    dest: &mut impl Write,
    cap: usize,
) -> io::Result<Option<Vec<u8>>> {
    let mut prefix = Vec::new();
    pipe.by_ref()
        .take(cap as u64 + 1)
        .read_to_end(&mut prefix)?;
    if prefix.len() <= cap {
        return Ok(Some(prefix));
    }
    dest.write_all(&prefix)?;
    drop(prefix);
    io::copy(&mut pipe, dest)?;
    dest.flush()?;
    Ok(None)
}

fn flush_remaining(dest: &mut impl Write, bytes: Option<Vec<u8>>) -> io::Result<()> {
    if let Some(bytes) = bytes {
        dest.write_all(&bytes)?;
        dest.flush()?;
    }
    Ok(())
}

type Buffered = Option<(Vec<u8>, Vec<u8>)>;

// Drain stdout and stderr independently, flush each stream's buffered prefix only once, and
// forward the shorter sibling stream if the other overflowed.
fn drain(
    child: &mut Child,
    mut out: impl Write,
    mut err: impl Write + Send,
) -> io::Result<Buffered> {
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let child = Mutex::new(child);
    // If writing one pipe fails, stop the child process to unblock the other reader.
    let cancel = |_: &io::Error| {
        if let Ok(mut child) = child.lock() {
            let _ = child.kill();
        }
    };
    let (stdout, stderr) = thread::scope(|scope| -> io::Result<_> {
        let worker = thread::Builder::new().spawn_scoped(scope, || {
            read_pipe(stderr, &mut err, RAW_CAP).inspect_err(cancel)
        })?;
        let stdout = read_pipe(stdout, &mut out, RAW_CAP).inspect_err(cancel);
        let stderr = worker
            .join()
            .map_err(|_| io::Error::other("stderr reader thread failed"))?;
        Ok((stdout?, stderr?))
    })?;
    finish(&mut out, &mut err, stdout, stderr)
}

fn finish(
    out: &mut impl Write,
    err: &mut impl Write,
    stdout: Option<Vec<u8>>,
    stderr: Option<Vec<u8>>,
) -> io::Result<Buffered> {
    match (stdout, stderr) {
        (Some(out), Some(err)) => Ok(Some((out, err))),
        (stdout, stderr) => {
            flush_remaining(out, stdout)?;
            flush_remaining(err, stderr)?;
            Ok(None)
        }
    }
}

fn decode(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(|e| utils::decode_process_output(e.as_bytes()))
}

fn complete(
    data: Buffered,
    exit_code: i32,
    mode: Mode,
    timer: tracking::TimedExecution,
    program: &std::ffi::OsStr,
) -> Result<CaptureResult> {
    if let Some((stdout, stderr)) = data {
        return Ok(CaptureResult {
            stdout: decode(stdout),
            stderr: decode(stderr),
            exit_code,
        });
    }
    if mode == Mode::Probe {
        let cap = RAW_CAP;
        anyhow::bail!("internal probe output exceeded the {cap} byte per-stream limit");
    }
    // Raw output was already forwarded in full, so stop filtering and avoid a second execution.
    let name = std::path::Path::new(program)
        .file_name()
        .unwrap_or(program)
        .to_string_lossy();
    timer.track_passthrough(&name, &tracking::passthrough_label(&name));
    Err(Forwarded(exit_code).into())
}

pub(super) fn capture(cmd: &mut Command, mode: Mode) -> Result<CaptureResult> {
    let timer = tracking::TimedExecution::start();
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to execute command")?;
    let _relay = (mode == Mode::WithRelay).then(|| signal_relay::Relay::install(child.id()));
    let data = match mode {
        Mode::Probe => drain(&mut child, io::sink(), io::sink()),
        _ => drain(&mut child, io::stdout(), io::stderr()),
    };
    // Reap the child process even if a reader or writer fails to prevent zombies.
    if data.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().context("Failed to wait for child")?;
    let data = data.context("failed to forward command output")?;
    let program = cmd.get_program();
    let code = match mode {
        Mode::WithRelay => status_to_exit_code(status),
        _ => utils::exit_code_from_status(&status, &program.to_string_lossy()),
    };
    complete(data, code, mode, timer, program)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_write_an_in_budget_prefix() {
        for bytes in [b"".as_slice(), b"x", b"xy"] {
            let mut dest = Vec::new();
            let kept = read_pipe(bytes, &mut dest, 2).unwrap().unwrap();
            assert_eq!(kept, bytes);
            assert!(dest.is_empty());
        }
    }

    #[test]
    fn first_excess_byte_and_tail_are_forwarded_once() {
        for cap in [0, 1, 5] {
            let input = b"a\xff\r\nbc";
            let mut dest = Vec::new();
            assert!(
                read_pipe(input.as_slice(), &mut dest, cap)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(dest, input);
        }
    }

    #[test]
    fn forward_failures_reach_the_caller() {
        let mut writer = [0; 2];
        let failure = read_pipe(b"1234".as_slice(), &mut writer.as_mut_slice(), 1).unwrap_err();
        assert_eq!(failure.kind(), io::ErrorKind::WriteZero);
        assert_eq!(&writer, b"12");
    }

    #[test]
    fn small_captures_keep_the_console_decoder() {
        let bytes = b"ok\r\n\xffend";
        assert_eq!(decode(bytes.to_vec()), utils::decode_process_output(bytes));
    }
}
