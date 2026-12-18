//! Keep crash reporting outside the game process, including for native failures.

use std::{
    ffi::OsString,
    io::{self, Read, Write},
    path::PathBuf,
    process::{Command, ExitStatus, Stdio},
    ptr,
};
use windows_sys::Win32::{
    Foundation::STATUS_CONTROL_C_EXIT,
    UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW},
};

const SUPERVISED: &str = "MIR_PLAYER_SUPERVISED";
const STDERR_LIMIT: usize = 32 * 1024;
const DIALOG_LIMIT: usize = 1400;

pub(crate) fn is_supervised() -> bool {
    std::env::var_os(SUPERVISED).is_some()
}

pub(crate) fn supervise(args: &[OsString]) -> i32 {
    match run_child(args) {
        Ok((status, stderr)) => {
            let code = status.code().unwrap_or(1);
            if should_report(code) {
                report(
                    &format!("Game exited with code 0x{:08X}.", code as u32),
                    &stderr,
                );
            }
            code
        }
        Err(error) => {
            let message = format!("Could not run the game process: {error}");
            eprintln!("{message}");
            report(&message, "");
            1
        }
    }
}

fn run_child(args: &[OsString]) -> io::Result<(ExitStatus, String)> {
    let mut child = Command::new(std::env::current_exe()?)
        .args(args)
        .env(SUPERVISED, "1")
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stderr = child.stderr.take().expect("child stderr is piped");
    let mut tail = Vec::with_capacity(STDERR_LIMIT);
    let mut buffer = [0; 4096];
    loop {
        match stderr.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                let bytes = &buffer[..count];
                let _ = io::stderr().write_all(bytes);
                let excess = (tail.len() + count).saturating_sub(STDERR_LIMIT);
                tail.drain(..excess);
                tail.extend_from_slice(bytes);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    drop(stderr);
    let status = child.wait()?;
    Ok((status, String::from_utf8_lossy(&tail).into_owned()))
}

fn should_report(code: i32) -> bool {
    code != 0 && code != STATUS_CONTROL_C_EXIT
}

fn report(summary: &str, stderr: &str) {
    let stderr = stderr.trim();
    let log = save_report(summary, stderr).ok();
    let mut message = format!("{summary}\r\n\r\n");
    if stderr.is_empty() {
        message.push_str("The game process did not provide an error message.");
    } else {
        message.extend(stderr.chars().take(DIALOG_LIMIT));
        if stderr.chars().nth(DIALOG_LIMIT).is_some() {
            message.push_str("\r\n…");
        }
    }
    if let Some(path) = log {
        message.push_str(&format!("\r\n\r\nCrash log:\r\n{}", path.display()));
    }
    let message: Vec<_> = message
        .encode_utf16()
        .map(|unit| if unit == 0 { 0xfffd } else { unit })
        .chain([0])
        .collect();
    let title: Vec<_> = "MIR Player — Game Error"
        .encode_utf16()
        .chain([0])
        .collect();
    // Both strings are NUL-terminated and remain valid until the modal call returns.
    unsafe {
        MessageBoxW(
            ptr::null_mut(),
            message.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}

fn save_report(summary: &str, stderr: &str) -> io::Result<PathBuf> {
    let mut file = tempfile::Builder::new()
        .prefix("mir-player-crash-")
        .suffix(".log")
        .tempfile()?;
    writeln!(
        file,
        "MIR Player {}\n{summary}\n\n{stderr}",
        env!("CARGO_PKG_VERSION")
    )?;
    let (_, path) = file.keep()?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::STATUS_ACCESS_VIOLATION;

    #[test]
    fn crash_dialog_reports_errors_and_native_exceptions() {
        assert!(!should_report(0));
        assert!(!should_report(STATUS_CONTROL_C_EXIT));
        assert!(should_report(1));
        assert!(should_report(101));
        assert!(should_report(STATUS_ACCESS_VIOLATION));
    }
}
