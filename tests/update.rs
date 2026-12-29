//! The daily look for a newer version, against a pretend GitHub. Needs only curl.

use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{atomic::{AtomicUsize, Ordering}, Arc, Mutex},
    thread::sleep,
    time::{Duration, Instant},
};

struct Lab {
    dir: PathBuf,
    server: Option<Child>,
    url: String,
    from: String,
}

impl Drop for Lab {
    fn drop(&mut self) {
        self.stop();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Lab {
    fn stop(&mut self) {
        if let Some(mut s) = self.server.take() {
            let _ = s.kill();
            let _ = s.wait();
        }
    }

    /// Starts Dumpsure and returns the last word of its second line, which is the setup code the first time.
    fn start(&mut self, first: bool) -> String {
        self.stop();
        let mut child = Command::new(env!("CARGO_BIN_EXE_dumpsure")).env("DUMPSURE_NEWEST", &self.from)
            .args(["serve", "--listen", "127.0.0.1:0", "--data"]).arg(self.dir.join("data")).stdout(Stdio::piped()).spawn().unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        self.server = Some(child);
        let mut last = || {
            let mut line = String::new();
            out.read_line(&mut line).unwrap();
            line.trim().rsplit(' ').next().unwrap().to_string()
        };
        self.url = last();
        let code = if first { last() } else { String::new() };
        std::thread::spawn(move || out.read_to_string(&mut String::new()));
        code
    }

    fn ask(&self, path: &str, body: Option<Value>) -> Value {
        let jar = self.dir.join("jar");
        let mut c = Command::new("curl");
        c.args(["-sf", "-b"]).arg(&jar).arg("-c").arg(&jar);
        if let Some(b) = body {
            c.args(["-H", "X-Dumpsure: 1", "--data-raw", &b.to_string()]);
        }
        let o = c.arg(format!("{}/api/{path}", self.url)).output().unwrap();
        assert!(o.status.success(), "{path}");
        serde_json::from_slice(&o.stdout).unwrap()
    }

    /// Wakes the scheduler, as anything that changes a setting does.
    fn wake(&self) {
        self.ask("settings/updates", Some(json!({"on": true})));
    }

    fn update(&self) -> Value {
        self.ask("status", None)["update"].clone()
    }

    fn until(&self, what: &str, ok: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !ok() {
            assert!(Instant::now() < end, "{what}: {}", self.update());
            sleep(Duration::from_millis(50));
        }
    }

    /// Pretends that the last look was so many hours ago.
    fn ago(&self, hours: i64) {
        let db = rusqlite::Connection::open(self.dir.join("data/dumpsure.db")).unwrap();
        db.busy_timeout(Duration::from_secs(10)).unwrap();
        let old: String = db.query_row("select value from settings where key='update'", [], |r| r.get(0)).unwrap();
        let mut v: Value = serde_json::from_str(&old).unwrap();
        v["checked"] = (v["checked"].as_i64().unwrap() - hours * 3600).into();
        db.execute("update settings set value=? where key='update'", [v.to_string()]).unwrap();
    }
}

#[test]
fn tells_once_a_day_and_can_be_off() {
    let github = TcpListener::bind("127.0.0.1:0").unwrap();
    let from = format!("http://{}/a/b/releases/latest", github.local_addr().unwrap());
    let (asked, heard) = (Arc::new(AtomicUsize::new(0)), Arc::new(Mutex::new(String::new())));
    let answer = Arc::new(Mutex::new("302 Found\r\nLocation: /a/b/releases/tag/v99.1.0".to_string()));
    {
        let (asked, heard, answer) = (asked.clone(), heard.clone(), answer.clone());
        std::thread::spawn(move || for c in github.incoming() {
            let mut c = c.unwrap();
            let mut buf = [0; 4096];
            let n = c.read(&mut buf).unwrap();
            *heard.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).into_owned();
            let _ = write!(c, "HTTP/1.1 {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", answer.lock().unwrap());
            asked.fetch_add(1, Ordering::SeqCst);
        });
    }
    let times = || asked.load(Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("ds-update-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let mut l = Lab { dir, server: None, url: String::new(), from };

    // Nobody is asked before Dumpsure is set up.
    let code = l.start(true);
    sleep(Duration::from_millis(700));
    assert_eq!(times(), 0);
    l.ask("setup", Some(json!({"code": code, "password": format!("made-up-{}", std::process::id())})));
    l.wake();
    l.until("found", || l.update() == json!({"version": "99.1.0", "installed": false}));
    let said = heard.lock().unwrap().to_lowercase();
    assert!(!said.contains("dumpsure") && !said.contains("cookie") && !said.contains(env!("CARGO_PKG_VERSION")), "{said}");

    // Once a day, also after restarts.
    l.wake();
    l.start(false);
    l.ago(23);
    l.wake();
    sleep(Duration::from_millis(700));
    assert_eq!(times(), 1);
    assert_eq!(l.update()["version"], "99.1.0", "remembered");

    // Off means that nobody is asked and nothing is shown.
    l.ask("settings/updates", Some(json!({"on": false})));
    l.ago(48);
    l.start(false);
    sleep(Duration::from_millis(700));
    assert_eq!((times(), l.update(), l.ask("settings", None)["updates"].clone()), (1, Value::Null, json!(false)));

    // Odd answers and errors change nothing. This version or an older one is no news.
    for (n, a) in ["500 Oops", "302 Found\r\nLocation: /a/b/releases/tag/v<b>9</b>", "200 OK"].into_iter().enumerate() {
        *answer.lock().unwrap() = a.into();
        l.ago(48);
        l.wake();
        l.until("asked", || times() == n + 2);
        sleep(Duration::from_millis(200));
        assert_eq!(l.update()["version"], "99.1.0", "{a}");
    }
    for v in [env!("CARGO_PKG_VERSION"), "0.0.9"] {
        *answer.lock().unwrap() = format!("302 Found\r\nLocation: /a/b/releases/tag/v{v}");
        let before = times();
        l.ago(48);
        l.wake();
        l.until("no news", || times() > before && l.update().is_null());
    }

    // No internet: tried once, and everything else works on.
    let before = times();
    l.from = "http://127.0.0.1:9/".into();
    l.ago(48);
    l.start(false);
    sleep(Duration::from_millis(700));
    assert!(l.update().is_null() && times() == before);
}
