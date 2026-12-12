//! Terminal input: visible prompts and hidden password entry.
//!
//! Hidden entry turns echo off with `stty -echo` on Unix terminals (no terminal crate is in the
//! workspace and unsafe code is forbidden). Elsewhere, or when stdin is not a terminal, the
//! password is read as a plain line and stays visible.

use std::io::{self, BufRead as _, IsTerminal as _, Write as _};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

use zeroize::Zeroizing;

/// Set while echo is turned off, so the Ctrl-C handler can turn it back on.
static ECHO_OFF: AtomicBool = AtomicBool::new(false);

/// Input ended.
#[derive(Debug)]
pub(crate) struct Eof;

impl std::fmt::Display for Eof {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EOF when reading a line")
    }
}

/// Prints `prompt` without a newline and reads one line, without its line ending.
///
/// # Errors
/// [`Eof`] when stdin is closed or unreadable.
pub(crate) fn input(prompt: &str) -> Result<String, Eof> {
    print!("{prompt}");
    let _ = io::stdout().flush();
    read_line().map(|line| line.to_string())
}

fn read_line() -> Result<Zeroizing<String>, Eof> {
    let mut line = Zeroizing::new(String::new());
    match io::stdin().lock().read_line(&mut line) {
        Ok(0) | Err(_) => Err(Eof),
        Ok(_) => {
            let trimmed = line.trim_end_matches(['\n', '\r']).len();
            line.truncate(trimmed);
            Ok(line)
        }
    }
}

fn stty(arg: &str) -> bool {
    Command::new("stty")
        .arg(arg)
        .stdin(Stdio::inherit())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Turns terminal echo back on if [`password`] turned it off.
pub(crate) fn restore_echo() {
    if ECHO_OFF.swap(false, Ordering::SeqCst) {
        stty("echo");
    }
}

/// Like `getpass.getpass`: prints `prompt`, reads a line with echo off, then prints a newline.
///
/// # Errors
/// [`Eof`] when stdin is closed or unreadable.
pub(crate) fn password(prompt: &str) -> Result<Zeroizing<String>, Eof> {
    print!("{prompt}");
    let _ = io::stdout().flush();
    let hide = cfg!(unix) && io::stdin().is_terminal() && stty("-echo");
    if hide {
        ECHO_OFF.store(true, Ordering::SeqCst);
    }
    let line = read_line();
    if hide {
        restore_echo();
        println!();
    }
    line
}
