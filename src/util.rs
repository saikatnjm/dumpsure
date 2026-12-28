//! Small helpers: errors in plain words, time, disk space and file names.

use std::{ffi::CString, fmt, io, os::unix::ffi::OsStrExt, path::Path};

/// Every failure says what happened and what to do next.
#[derive(Debug, Clone)]
pub struct Problem {
    pub what: String,
    pub next: String,
}

impl Problem {
    /// Both parts in one text, as kept in the history.
    pub fn split(text: &str) -> (&str, &str) {
        text.split_once("\nWhat to do: ").unwrap_or((text, "Try again."))
    }
}

pub type Res<T> = Result<T, Problem>;

pub fn problem(what: impl Into<String>, next: impl Into<String>) -> Problem {
    Problem { what: what.into(), next: next.into() }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}\nWhat to do: {}", self.what, self.next)
    }
}

/// Turns a file error into a Problem, naming a full disk as exactly that.
pub fn file_problem(action: &str, path: &Path, e: &io::Error) -> Problem {
    let what = format!("Could not {action} {}: {e}.", path.display());
    match e.raw_os_error() {
        Some(libc::ENOSPC | libc::EDQUOT) => problem(
            format!(
                "The disk is full, so the backup could not be saved in {}.",
                path.parent().unwrap_or(path).display()
            ),
            "Free some space or choose another folder, then back up again.",
        ),
        Some(libc::EACCES | libc::EPERM | libc::EROFS) => problem(
            what,
            "Check that the user running Dumpsure may write to this folder.",
        ),
        _ => problem(what, "Check that the disk is connected and healthy, then try again."),
    }
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

pub fn local(t: i64) -> libc::tm {
    // SAFETY: both pointers are valid for the call; an all-zero tm is a valid value.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm
    }
}

/// 2026-12-28T02:00:00+06:00
pub fn iso(t: i64) -> String {
    let m = local(t);
    let off = m.tm_gmtoff / 60;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{}{:02}:{:02}",
        m.tm_year + 1900, m.tm_mon + 1, m.tm_mday, m.tm_hour, m.tm_min, m.tm_sec,
        if off < 0 { '-' } else { '+' }, off.abs() / 60, off.abs() % 60
    )
}

/// Mon, 28 Dec 2026 02:00:00 +0600, as emails want it.
pub fn mail_date(t: i64) -> String {
    let m = local(t);
    let off = m.tm_gmtoff / 60;
    let days = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let months = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    format!(
        "{}, {:02} {} {} {:02}:{:02}:{:02} {}{:02}{:02}",
        days[m.tm_wday as usize], m.tm_mday, months[m.tm_mon as usize], m.tm_year + 1900,
        m.tm_hour, m.tm_min, m.tm_sec, if off < 0 { '-' } else { '+' }, off.abs() / 60, off.abs() % 60
    )
}

/// A helper program that is ended after `limit` seconds, or when we are.
pub fn tool(name: &str, limit: u64) -> std::process::Command {
    use std::os::unix::process::CommandExt;
    let mut c = std::process::Command::new("timeout");
    c.args(["-k", "10", &limit.to_string(), name]);
    // SAFETY: prctl is async-signal-safe and only affects the new process.
    unsafe {
        c.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    c
}

/// 2026-12-28_0200, used in file names.
pub fn stamp(t: i64) -> String {
    let m = local(t);
    format!(
        "{:04}-{:02}-{:02}_{:02}{:02}",
        m.tm_year + 1900, m.tm_mon + 1, m.tm_mday, m.tm_hour, m.tm_min
    )
}

/// Bytes the current user can still write on the disk holding `path`.
pub fn free_space(path: &Path) -> io::Result<u64> {
    let c = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: `c` is a valid C string and `s` is a valid out pointer.
    unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut s) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(s.f_bavail as u64 * s.f_frsize as u64)
    }
}

pub fn size(bytes: u64) -> String {
    let b = bytes as f64;
    match bytes {
        0..=999 => format!("{bytes} bytes"),
        1_000..=999_999 => format!("{:.0} KB", b / 1e3),
        1_000_000..=999_999_999 => format!("{:.1} MB", b / 1e6),
        _ => format!("{:.2} GB", b / 1e9),
    }
}

/// "1 table", "2 tables", "1,204,331 rows"
pub fn count(n: i64, word: &str) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    format!("{out} {word}{}", if n == 1 { "" } else { "s" })
}

/// A database or container name made safe for a file name.
pub fn safe_name(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c } else { '_' })
        .take(80)
        .collect();
    if s.is_empty() || s.starts_with(['.', '-']) { format!("_{s}") } else { s }
}

pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    // SAFETY: the buffer is valid for N bytes. Short reads cannot happen under 256 bytes.
    let got = unsafe { libc::getrandom(b.as_mut_ptr().cast(), N, 0) };
    assert!(got == N as isize, "the system gave no random numbers");
    b
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words() {
        assert_eq!(count(1, "table"), "1 table");
        assert_eq!(count(0, "row"), "0 rows");
        assert_eq!(count(1204331, "row"), "1,204,331 rows");
        assert_eq!(count(100, "row"), "100 rows");
    }

    #[test]
    fn names_cannot_escape_the_folder() {
        assert_eq!(safe_name("../../etc"), "_.._.._etc");
        assert_eq!(safe_name("a b/c"), "a_b_c");
        assert_eq!(safe_name("-rf"), "_-rf");
        assert_eq!(safe_name(""), "_");
    }
}
