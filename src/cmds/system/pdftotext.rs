use crate::core::stream::status_to_exit_code;
use crate::core::tracking::{self, TimedExecution};
use crate::core::utils::{ChildArgExt, resolved_command};
use anyhow::Result;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::process::Stdio;

const LIMIT: u64 = 8192;
const NOTICE: &str = "Preview truncated at 8192 bytes. Use -f N -l N for a page range or re-run without --preview for exact extraction.";

fn preview(mut source: impl Read) -> io::Result<(Vec<u8>, u64)> {
    let mut bytes = Vec::new();
    source.by_ref().take(LIMIT).read_to_end(&mut bytes)?;
    let omitted = io::copy(&mut source, &mut io::sink())?;
    let total = bytes.len() as u64 + omitted;
    if omitted > 0 {
        if let Err(error) = std::str::from_utf8(&bytes)
            && error.error_len().is_none()
        {
            bytes.truncate(error.valid_up_to());
        }
        bytes.extend_from_slice(b"\n");
        bytes.extend_from_slice(NOTICE.as_bytes());
        bytes.extend_from_slice(b"\n");
    }
    Ok((bytes, total))
}

pub fn run(args: &[OsString]) -> Result<i32> {
    let timer = TimedExecution::start();
    let (requested, args) = match args {
        [flag, rest @ ..] if flag == "--preview" => (true, rest),
        _ => (false, args),
    };
    let mut cmd = resolved_command("pdftotext");
    cmd.child_args(args);
    if !requested || args.last().is_none_or(|a| a != "-") {
        return Ok(status_to_exit_code(cmd.status()?));
    }
    run_preview(cmd, args, timer)
}

fn run_preview(
    mut cmd: std::process::Command,
    args: &[OsString],
    timer: TimedExecution,
) -> Result<i32> {
    let mut child = cmd.stdout(Stdio::piped()).spawn()?;
    let result = preview(child.stdout.take().expect("piped stdout"));
    let status = child.wait()?;
    let (shown, total) = result?;
    io::stdout().lock().write_all(&shown)?;
    let label = format!("pdftotext {}", tracking::args_display(args));
    timer.track_bytes(
        &label,
        "rtk pdftotext --preview",
        total as usize,
        &String::from_utf8_lossy(&shown),
    );
    Ok(status_to_exit_code(status))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_budget_keeps_page_breaks_and_no_notice() {
        for n in [0, 1, 8192] {
            let input = vec![12; n];
            assert_eq!(preview(input.as_slice()).unwrap(), (input, n as u64));
        }
    }

    #[test]
    fn preview_drains_and_trims_only_a_partial_codepoint() {
        for n in [8190, 8191, 8192] {
            let input = format!("{}中{}", "A".repeat(n), "B".repeat(10000));
            let (out, total) = preview(input.as_bytes()).unwrap();
            assert_eq!(total as usize, input.len());
            assert_eq!(
                String::from_utf8(out).unwrap(),
                format!("{}\n{NOTICE}\n", "A".repeat(n))
            );
        }
    }
}
