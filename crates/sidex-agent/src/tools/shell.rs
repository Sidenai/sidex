use super::{get_int, get_str, get_str_or, resolve_path, Args};
use crate::ToolContext;
use anyhow::{bail, Result};
use std::io::Read;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const MAX_OUTPUT_BYTES: usize = 100_000;

fn build_shell_command(command: &str) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", command]).creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", command]);
        cmd
    }
}

/// Truncate `s` to at most `max_bytes` bytes on a valid UTF-8 char boundary.
fn truncate_utf8(s: &mut String, max_bytes: usize) {
    if s.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
}

pub fn run(args: &Args, ctx: &ToolContext) -> Result<String> {
    let command = get_str(args, "command");
    if command.is_empty() {
        bail!("command is required");
    }
    let timeout_sec = get_int(args, "timeout", 30).clamp(1, 300) as u64;
    let work_dir = resolve_path(ctx, get_str_or(args, "working_directory", &ctx.cwd));

    if !std::path::Path::new(&work_dir).is_dir() {
        bail!("working_directory {work_dir:?} does not exist");
    }

    let mut child = build_shell_command(command)
        .current_dir(&work_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| anyhow::anyhow!("failed to spawn: {e}"))?;

    // Drain stdout and stderr concurrently so commands emitting more than the
    // OS pipe buffer do not deadlock while we wait for exit.
    let stdout_handle = child.stdout.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });

    let timeout = Duration::from_secs(timeout_sec);
    let start = Instant::now();
    let mut poll_delay = Duration::from_millis(2);

    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {
                if start.elapsed() >= timeout {
                    // Kill while we still own the unreaped Child handle (avoids PID reuse).
                    let _ = child.kill();
                    let _ = child.wait();
                    bail!("command timed out after {timeout_sec}s and was killed");
                }
                thread::sleep(poll_delay);
                poll_delay = (poll_delay * 2).min(Duration::from_millis(25));
            }
            Err(e) => bail!("failed to wait on process: {e}"),
        }
    };

    let mut result = String::new();
    if let Some(handle) = stdout_handle {
        if let Ok(bytes) = handle.join() {
            result.push_str(&String::from_utf8_lossy(&bytes));
        }
    }
    if let Some(handle) = stderr_handle {
        if let Ok(bytes) = handle.join() {
            if !bytes.is_empty() {
                result.push_str(&String::from_utf8_lossy(&bytes));
            }
        }
    }
    if !status.success() {
        if let Some(code) = status.code() {
            result.push_str(&format!("\nexit code: {code}"));
        }
    }
    if result.is_empty() {
        result = "(command produced no output)".into();
    }
    if result.len() > MAX_OUTPUT_BYTES {
        truncate_utf8(&mut result, MAX_OUTPUT_BYTES);
        result.push_str("\n...(truncated)");
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_utf8_respects_char_boundary() {
        // 'é' is 2 bytes (0xC3 0xA9); placing it across the 5-byte boundary
        // would panic with String::truncate(5).
        let mut s = "aaaaé".to_string(); // 4 + 2 = 6 bytes
        truncate_utf8(&mut s, 5);
        assert_eq!(s, "aaaa");

        // 4-byte emoji straddling boundary
        let mut emoji = "ab😀cd".to_string(); // 2 + 4 + 2 = 8 bytes
        truncate_utf8(&mut emoji, 4);
        assert_eq!(emoji, "ab");
    }
}
