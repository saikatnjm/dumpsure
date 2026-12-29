//! Tells someone when a backup or test fails or is missed, by email or webhook, through curl.
//! Every alert is first written down, so one that cannot be sent is tried again.

use crate::{store::Store, util::*};
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, os::unix::fs::OpenOptionsExt, process::Stdio};

/// How to reach someone. Passwords and secret addresses are kept with the other secrets.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Channels {
    pub email: String,
    pub from: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    /// Only the site part, which is safe to show.
    #[serde(default)]
    pub webhook: String,
    #[serde(default)]
    pub ping: String,
}

impl Channels {
    pub fn any(&self) -> bool {
        !self.email.is_empty() || !self.webhook.is_empty()
    }

    pub fn clean(mut self) -> Res<Channels> {
        for f in [&mut self.email, &mut self.from, &mut self.host, &mut self.user] {
            *f = f.trim().to_string();
            if f.contains(char::is_control) {
                return Err(problem("One of the fields has a line break in it.", "Type it again on one line."));
            }
        }
        if self.email.is_empty() {
            return Ok(Channels { webhook: self.webhook, ping: self.ping, ..Channels::default() });
        }
        if self.from.is_empty() {
            self.from = if self.user.contains('@') { self.user.clone() } else { self.email.clone() };
        }
        for a in [&self.email, &self.from] {
            if a.split('@').filter(|p| !p.is_empty()).count() != 2 || a.contains([' ', '<', '>', ',', ';']) {
                return Err(problem(format!("\"{a}\" is not an email address."), "Enter one address, like you@example.com."));
            }
        }
        if self.host.is_empty() || !self.host.chars().all(|c| c.is_ascii_alphanumeric() || "-.:[]".contains(c)) {
            return Err(problem("The mail server is missing or not right.", "Enter its name, such as smtp.example.com."));
        }
        if self.port == 0 {
            self.port = 587;
        }
        Ok(self)
    }
}

/// Checks a web address and returns the part that is safe to show.
pub fn site(url: &str) -> Res<String> {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"));
    let host = rest.and_then(|r| r.split(['/', '?', '#']).next()).unwrap_or("");
    let host = host.rsplit('@').next().unwrap_or("");
    if host.is_empty() || url.contains(char::is_whitespace) || url.contains(char::is_control) {
        return Err(problem("That web address is not right.", "Copy the whole address, starting with https://."));
    }
    Ok(host.into())
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n").replace('\r', "\\r"))
}

/// Runs curl with its settings on standard input, so addresses and passwords stay out of sight.
fn curl(lines: &[(&str, String)]) -> Res<String> {
    let mut text = String::from("silent\nshow-error\nfail\ngloboff\nmax-time = 30\nconnect-timeout = 10\noutput = \"/dev/null\"\n");
    for (k, v) in lines {
        text += &if v.is_empty() { format!("{k}\n") } else { format!("{k} = {}\n", quote(v)) };
    }
    let failed = |e: std::io::Error| problem(format!("Could not start curl: {e}."), "Check that curl is installed.");
    let mut c = tool("curl", 40);
    // -q: ignore any personal curl settings.
    c.args(["-q", "-K", "-"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = c.spawn().map_err(failed)?;
    if let Some(mut i) = child.stdin.take() {
        let _ = i.write_all(text.as_bytes());
    }
    let out = child.wait_with_output().map_err(failed)?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let next = "Check the address and your internet connection.";
    Err(match out.status.code() {
        Some(127) => problem("Sending alerts needs curl, which is not installed.", "Install it (for example `sudo apt install curl`)."),
        Some(5..=7) => problem("The server could not be reached.", next),
        Some(28 | 124) => problem("The server did not answer in time.", next),
        Some(22) => problem("The web address refused the message.", "Copy the address again from the service you use."),
        Some(55) => problem("The mail server refused the message.", "Check both email addresses."),
        Some(64) => problem("The mail server does not offer a safe connection.", "Check the port. 587 and 465 are the usual ones."),
        Some(67) => problem("The mail server refused the user name or password.", "Check both. Some providers need an app password."),
        Some(35 | 60) => problem("The server's security certificate is not valid.", "Check the address."),
        _ => {
            let e = String::from_utf8_lossy(&out.stderr);
            problem(format!("It could not be sent: {}", e.trim().chars().take(200).collect::<String>()), "Check the Alerts page.")
        }
    })
}

/// Where a web address sends its visitors.
pub fn leads_to(url: &str) -> Res<String> {
    curl(&[("url", url.into()), ("proto", "=http,https".into()), ("write-out", "%{redirect_url}".into())])
}

fn base64(data: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for (i, c) in data.chunks(3).enumerate() {
        if i > 0 && i % 19 == 0 {
            out += "\r\n";
        }
        let n = u32::from(c[0]) << 16 | u32::from(*c.get(1).unwrap_or(&0)) << 8 | u32::from(*c.get(2).unwrap_or(&0));
        for k in 0..4 {
            out.push(if k <= c.len() { ABC[(n >> (18 - 6 * k)) as usize & 63] as char } else { '=' });
        }
    }
    out
}

fn mail(c: &Channels, password: Option<&str>, title: &str, body: &str, store: &Store) -> Res<()> {
    // Short pieces, because one encoded word may only be 75 letters long.
    let mut subject = String::new();
    let mut piece = String::new();
    for ch in title.chars().filter(|c| !c.is_control()).chain(['\0']) {
        if (ch == '\0' || piece.len() + ch.len_utf8() > 42) && !piece.is_empty() {
            subject += &format!("{}=?UTF-8?B?{}?=", if subject.is_empty() { "" } else { "\r\n " }, base64(piece.as_bytes()));
            piece.clear();
        }
        if ch != '\0' {
            piece.push(ch);
        }
    }
    let text = format!(
        "From: Dumpsure <{}>\r\nTo: <{}>\r\nSubject: {subject}\r\nDate: {}\r\nMessage-ID: <{}@dumpsure>\r\nMIME-Version: 1.0\r\n\
         Content-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n",
        c.from, c.email, mail_date(now()), hex(&random::<12>()), base64(body.as_bytes())
    );
    let path = store.dir().join(format!("mail-{}", hex(&random::<8>())));
    let write = || -> std::io::Result<()> {
        fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?.write_all(text.as_bytes())
    };
    write().map_err(|e| file_problem("write", &path, &e))?;
    let scheme = if c.port == 465 { "smtps" } else { "smtp" };
    let mut lines = vec![
        ("url", format!("{scheme}://{}:{}", c.host, c.port)),
        ("mail-from", c.from.clone()),
        ("mail-rcpt", c.email.clone()),
        ("upload-file", path.to_string_lossy().into_owned()),
    ];
    match password {
        // Never send a password over a connection that is not encrypted.
        Some(p) => lines.extend([("ssl-reqd", String::new()), ("user", format!("{}:{p}", c.user))]),
        None => lines.push(("ssl", String::new())),
    }
    let sent = curl(&lines);
    let _ = fs::remove_file(&path);
    sent.map(drop)
}

fn hook(url: &str, title: &str, body: &str, kind: &str) -> Res<()> {
    let text = format!("{title}\n{body}");
    // "text" and "content" are what common chat services look for.
    let json = serde_json::json!({"text": text, "content": text, "title": title, "message": body, "event": kind});
    curl(&[
        ("url", url.into()),
        ("proto", "=http,https".into()),
        ("header", "Content-Type: application/json".into()),
        ("data-raw", json.to_string()),
    ])
    .map(drop)
}

const EMAIL: i64 = 1;
const WEBHOOK: i64 = 2;

/// Sends one message everywhere it should go, except where `done` says it already arrived.
pub fn send(store: &Store, title: &str, body: &str, kind: &str, done: &mut i64) -> Res<()> {
    let c = store.channels()?;
    if !c.any() {
        return Err(problem("No email or webhook is set up.", "Add one on the Alerts page."));
    }
    let mut wrong = None;
    if !c.email.is_empty() && *done & EMAIL == 0 {
        let password = store.secret("smtp")?;
        match mail(&c, password.as_deref(), title, body, store) {
            Ok(()) => *done |= EMAIL,
            Err(p) => wrong = Some(problem(format!("Email: {}", p.what), p.next)),
        }
    }
    if let Some(url) = store.secret("webhook")?.filter(|_| !c.webhook.is_empty() && *done & WEBHOOK == 0) {
        match hook(&url, title, body, kind) {
            Ok(()) => *done |= WEBHOOK,
            Err(p) => wrong = Some(problem(format!("Webhook: {}", p.what), p.next)),
        }
    }
    wrong.map_or(Ok(()), Err)
}

/// Sends what is waiting. Tries again for about a day, less and less often.
pub fn deliver(store: &Store) -> Res<()> {
    if !store.channels()?.any() {
        return Ok(());
    }
    for a in store.waiting_alerts(now())? {
        let mut done = a.done;
        match send(store, &a.title, &a.body, &a.kind, &mut done) {
            Ok(()) => store.alert_sent(a.id)?,
            Err(p) => {
                eprintln!("Alert problem: {}", p.what);
                let wait = (60i64 << a.tries.min(7)).min(7200);
                store.alert_failed(a.id, now() + wait, done, &p)?;
                // The next one would most likely wait just as long. Backups must not wait for it.
                break;
            }
        }
    }
    Ok(())
}

/// Tells an outside monitor that all is well. If this computer dies, the pings
/// stop, and the monitor raises the alarm that we no longer can.
pub fn ping(store: &Store) -> Res<()> {
    match store.secret("ping")?.filter(|_| store.channels().is_ok_and(|c| !c.ping.is_empty())) {
        Some(url) => curl(&[("url", url), ("proto", "=http,https".into())]).map(drop),
        None => Ok(()),
    }
}

/// The name of this computer, to tell servers apart in messages.
pub fn here() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname").map(|s| s.trim().to_string()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes() {
        assert_eq!(base64(b"a"), "YQ==");
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(base64("shop: ✓".as_bytes()), "c2hvcDog4pyT");
        assert_eq!(quote("a\"b\\c\nd"), r#""a\"b\\c\nd""#);
    }

    #[test]
    fn addresses() {
        assert_eq!(site("https://me:pw@hooks.example.com/T0/secret").unwrap(), "hooks.example.com");
        assert!(site("ftp://x").is_err() && site("https://").is_err() && site("https://a b").is_err());
        let c = |email: &str| Channels { email: email.into(), host: "smtp.example.com".into(), ..Channels::default() }.clean();
        assert_eq!(c(" a@b.c ").unwrap().port, 587);
        assert!(c("nope").is_err() && c("a@b.c\nBcc: x@y.z").is_err());
    }
}
