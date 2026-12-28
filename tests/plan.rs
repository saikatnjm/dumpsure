//! Schedule, alerts, retention, downloads and buckets, with everything on this computer.
//! Run with: cargo test -- --ignored   (the bucket test needs rclone)

mod common;

use common::*;
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread::{sleep, spawn},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const DAY: i64 = 86_400;

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}

/// Minutes after midnight, local time.
fn minute(ahead: i64) -> i64 {
    let o = Command::new("date").args(["-d", &format!("@{}", now() + ahead * 60), "+%H %M"]).output().unwrap();
    let t = String::from_utf8(o.stdout).unwrap();
    let (h, m) = t.trim().split_once(' ').unwrap();
    h.parse::<i64>().unwrap() * 60 + m.parse::<i64>().unwrap()
}

/// A web address that collects the messages it gets, answering with the given status.
fn hook(status: &'static str) -> (String, mpsc::Receiver<Value>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}/hidden-path", l.local_addr().unwrap().port());
    let (send, get) = mpsc::channel();
    spawn(move || {
        for c in l.incoming() {
            let mut c = BufReader::new(c.unwrap());
            let (mut line, mut len) = (String::new(), 0);
            while c.read_line(&mut line).unwrap() > 2 {
                if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
                line.clear();
            }
            let mut body = vec![0; len];
            c.read_exact(&mut body).unwrap();
            write!(c.get_mut(), "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            let _ = send.send(serde_json::from_slice(&body).unwrap_or(Value::Null));
        }
    });
    (url, get)
}

/// A mail server that accepts one letter after another.
fn mailbox() -> (u16, mpsc::Receiver<String>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let (send, get) = mpsc::channel();
    let talk = move |c: TcpStream| -> std::io::Result<String> {
        let mut c = BufReader::new(c);
        let (mut all, mut line, mut letter) = (String::new(), String::new(), false);
        write!(c.get_mut(), "220 test\r\n")?;
        while c.read_line(&mut line)? > 0 {
            all += &line;
            let word = line.trim_end().to_uppercase();
            let say = if letter {
                if word != "." { line.clear(); continue; }
                letter = false;
                "250 ok"
            } else if word == "DATA" { letter = true; "354 go" } else if word == "QUIT" { "221 bye" } else { "250 ok" };
            write!(c.get_mut(), "{say}\r\n")?;
            if word == "QUIT" { break; }
            line.clear();
        }
        Ok(all)
    };
    spawn(move || for c in l.incoming() { let _ = send.send(talk(c.unwrap()).unwrap_or_default()); });
    (port, get)
}

fn decoded(letter: &str) -> String {
    let body = letter.split("\r\n\r\n").nth(1).unwrap().split("\r\n.").next().unwrap();
    let mut c = Command::new("base64").args(["-d", "-i"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    c.stdin.take().unwrap().write_all(body.as_bytes()).unwrap();
    String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap()
}

fn next<T>(get: &mpsc::Receiver<T>, what: &str) -> T {
    get.recv_timeout(Duration::from_secs(20)).unwrap_or_else(|_| panic!("no message: {what}"))
}

fn wait(what: &str, secs: u64, ready: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while !ready() {
        assert!(Instant::now() < end, "never happened: {what}");
        sleep(Duration::from_millis(200));
    }
}

fn alerts(url: Option<&str>) -> Value {
    json!({"email": "", "from": "", "host": "", "port": 0, "user": "", "password": null, "webhook_url": url, "ping_url": null})
}

#[test]
#[ignore = "needs Docker and the postgres:15 image"]
fn schedule_alerts_and_retention() {
    let s = &mut Site::new("plan");
    let folder = s.dir.join("to");
    let id = s.protect(folder.to_str().unwrap());
    let plan = |at: i64| json!({"on": true, "backup_at": at, "test_day": 0, "test_at": 180, "daily": 2, "weekly": 0, "monthly": 0});

    // The promised plan is on from the start.
    let (_, set) = s.get("/api/settings");
    assert_eq!((&set["plan"]["backup_at"], &set["plan"]["test_at"], &set["plan"]["daily"]), (&json!(120), &json!(180), &json!(7)));
    says(&s.post("/api/settings/plan", plan(1440)), 400, "not possible");

    // Alert settings: mistakes are caught, and a saved address is never shown again.
    says(&s.post("/api/settings/alerts/test", json!({})), 400, "No email or webhook");
    says(&s.post("/api/settings/alerts", alerts(Some("file:///etc/passwd"))), 400, "not right");
    let (url, got) = hook("200 OK");
    assert_eq!(s.post("/api/settings/alerts", alerts(Some(&url))).0, 200);
    assert_eq!(s.post("/api/settings/alerts/test", json!({})).0, 200);
    assert!(next(&got, "test alert")["text"].as_str().unwrap().contains("alerts work"));
    assert!(!s.get("/api/settings").1.to_string().contains("hidden-path"));
    assert!(!String::from_utf8_lossy(&fs::read(s.dir.join("data/dumpsure.db")).unwrap()).contains("hidden-path"));

    // Email, with the address of a mail server that has no encryption and needs no password.
    let (port, letters) = mailbox();
    let mut both = alerts(None);
    (both["email"], both["host"], both["port"]) = (json!("me@example.com"), json!("127.0.0.1"), json!(port));
    assert_eq!(s.post("/api/settings/alerts", both.clone()).0, 200);
    assert_eq!(s.post("/api/settings/alerts/test", json!({})).0, 200);
    let l = next(&letters, "test email");
    assert!(l.contains("RCPT TO:<me@example.com>") && decoded(&l).contains("alerts work"), "{l}");
    next(&got, "the webhook still works too");
    // A password is never sent without encryption.
    (both["user"], both["password"]) = (json!("me"), json!(made_up("mail")));
    s.post("/api/settings/alerts", both);
    says(&s.post("/api/settings/alerts/test", json!({})), 400, "safe connection");
    assert!(!next(&letters, "a refused try").contains("AUTH"));
    next(&got, "webhook");
    s.post("/api/settings/alerts", alerts(None));

    // Planned for the next minute: it runs by itself.
    assert!(s.first()["good"].is_null());
    assert_eq!(s.post("/api/settings/plan", plan(minute(1))).0, 200);
    wait("the planned backup", 75, || !s.first()["good"].is_null());
    let d = s.settled();
    let first = PathBuf::from(d["good"]["file"].as_str().unwrap());
    assert!(got.try_recv().is_err(), "an alert although all went well");

    // Download gives back the same bytes, and only to someone logged in.
    let (_, list) = s.get("/api/activity");
    let path = format!("/api/download/{}", list["backups"][0]["id"]);
    let out = s.dir.join("got.dump");
    let (code, _) = s.curl(&path, None, &["-o", out.to_str().unwrap()]);
    assert_eq!((code, fs::read(&out).unwrap()), (200, fs::read(&first).unwrap()));
    assert_eq!(s.curl("/api/download/999", None, &[]).0, 404);
    let o = Command::new("curl").args(["-s", "-o", "/dev/null", "-w", "%{http_code}", &format!("{}{path}", s.url)]).output().unwrap();
    assert_eq!(o.stdout, b"401");

    // Four older backups. Nothing may go before a test has passed.
    let db = s.history();
    for n in 1..5 {
        let old = first.with_file_name(format!("shop_old-{n}.dump"));
        for e in ["", ".json", ".sha256"] {
            fs::copy(format!("{}{e}", first.display()), format!("{}{e}", old.display())).unwrap();
        }
        db.execute(
            "insert into backups(id,container,db,file,status,started,finished,size,sha256,tables,rows) select ?,container,db,?,status,started-?,finished-?,size,sha256,tables,rows from backups where file=?",
            rusqlite::params![-n, old.to_str().unwrap(), n * DAY, n * DAY, first.to_str().unwrap()],
        ).unwrap();
    }
    let dumps = || fs::read_dir(first.parent().unwrap()).unwrap().filter(|e| e.as_ref().unwrap().path().extension().is_some_and(|x| x == "dump")).count();
    let strange = first.with_file_name("mine.dump");
    fs::write(&strange, "not ours").unwrap();
    s.run("backup", &id);
    assert_eq!(dumps(), 7, "something was removed without a passed test");
    // The oldest is the proven one: it stays, and so do files Dumpsure did not make.
    db.execute("insert into tests(backup,status,started,finished,note) values(-4,'ok',1,1,'x')", []).unwrap();
    s.run("backup", &id);
    let left = |n: i64| first.with_file_name(format!("shop_old-{n}.dump")).exists();
    assert!(left(4), "the last proven backup was removed");
    assert!(left(1) && !left(2) && !left(3), "days are not kept as planned");
    assert!(strange.exists());
    assert_eq!(dumps(), 6, "three from today, yesterday's, the proven one, and the user's own file");

    // A failed test stops the cleaning, sends an alert, and keeps the proven backup.
    let newest = PathBuf::from(s.first()["good"]["file"].as_str().unwrap());
    let good = fs::read(&newest).unwrap();
    fs::write(&newest, &good[..good.len() / 2]).unwrap();
    s.run("test", &id);
    let a = next(&got, "failed test");
    assert!(a["event"] == "test-failed" && a["text"].as_str().unwrap().contains("shop: the restore test failed"), "{a}");
    s.run("backup", &id);
    assert_eq!(dumps(), 7, "cleaned up although the last test failed");
    assert!(left(4));

    // Off while a backup was planned: noticed, told, and made up for.
    s.stop();
    let mut late: Value = serde_json::from_str(&db.query_row("select value from settings where key='plan'", [], |r| r.get::<_, String>(0)).unwrap()).unwrap();
    (late["backup_at"], late["since"]) = (json!(minute(-20)), json!(now() - 3 * DAY));
    db.execute("update settings set value=? where key='plan'", [late.to_string()]).unwrap();
    db.execute("update databases set added=added-?", [3 * DAY]).unwrap();
    db.execute("update backups set started=started-7200,finished=finished-7200", []).unwrap();
    // Tests count too, so that only the backup is late.
    db.execute("update tests set started=?", [now()]).unwrap();
    s.start();
    let a = next(&got, "missed backup");
    assert!(a["event"] == "missed" && a["text"].as_str().unwrap().contains("a planned backup was missed"), "{a}");
    wait("the late backup", 30, || s.first()["good"]["at"].as_i64().is_some_and(|t| t > now() - 120));
    s.settled();
    assert!(got.recv_timeout(Duration::from_secs(2)).is_err(), "told twice");
    // Cut short by a restart: it is done again, without calling it missed.
    s.stop();
    let good = "select count(*) from backups where status='ok'";
    let count = || db.query_row(good, [], |r| r.get::<_, i64>(0)).unwrap();
    db.execute("update backups set status='interrupted' where id=(select max(id) from backups)", []).unwrap();
    let had = count();
    s.start();
    wait("the backup is done again", 30, || count() == had + 1);
    s.settled();
    assert!(got.try_recv().is_err(), "a cut short backup was called missed");

    // The database stops: an alert says so. One that cannot be sent is shown and tried again.
    let (bad, refused) = hook("500 No");
    s.post("/api/settings/alerts", alerts(Some(&bad)));
    docker(&["kill", &s.db]);
    s.run("backup", &id);
    next(&refused, "failed backup");
    wait("the page tells about the alert", 10, || !s.get("/api/status").1["alert_problem"].is_null());
    s.post("/api/settings/alerts", alerts(Some(&url)));
    let a = next(&got, "failed backup, second try");
    assert!(a["event"] == "backup-failed" && a["text"].as_str().unwrap().contains("shop was not backed up"), "{a}");
    wait("the alert problem goes away", 10, || s.get("/api/status").1["alert_problem"].is_null());

    // Email is down and the webhook works: the retry goes only to email.
    let mut both = alerts(None);
    (both["email"], both["host"], both["port"]) = (json!("me@example.com"), json!("127.0.0.1"), json!(1));
    assert_eq!(s.post("/api/settings/alerts", both.clone()).0, 200);
    s.run("backup", &id);
    next(&got, "webhook while email is down");
    wait("email trouble is shown", 10, || s.get("/api/status").1["alert_problem"]["what"].as_str().is_some_and(|w| w.starts_with("Email")));
    both["port"] = json!(port);
    s.post("/api/settings/alerts", both);
    assert!(decoded(&next(&letters, "email, second try")).contains("No running PostgreSQL container"));
    assert!(got.recv_timeout(Duration::from_secs(2)).is_err(), "the webhook was told twice");
}

struct Bucket(Child);

impl Drop for Bucket {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A pretend S3 service that keeps its files in a folder.
fn s3(root: &Path, port: u16) -> Bucket {
    let path = format!("{}/.cache/dumpsure-tools:{}", std::env::var("HOME").unwrap(), std::env::var("PATH").unwrap());
    let child = Command::new("rclone").env("PATH", path).env("RCLONE_CONFIG", "").env("RCLONE_AUTH_KEY", format!("\"key1,{}\"", made_up("s3")))
        .args(["serve", "s3", "--addr", &format!("127.0.0.1:{port}"), "--vfs-cache-mode", "off", "--dir-cache-time", "0s"]).arg(root)
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("rclone is needed for this test");
    wait("the pretend S3 service", 20, || TcpStream::connect(("127.0.0.1", port)).is_ok());
    Bucket(child)
}

#[test]
#[ignore = "needs Docker, the postgres:15 image and rclone"]
fn bucket() {
    let s = &mut Site::new("s3");
    let root = s.dir.join("s3");
    fs::create_dir_all(root.join("my-backups")).unwrap();
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let cloud = s3(&root, port);
    let id = s.protect(s.dir.join("to").to_str().unwrap());
    let form = |bucket: &str, secret: &str| json!({"endpoint": format!("http://127.0.0.1:{port}"), "region": "", "bucket": bucket, "prefix": "pg", "key": "key1", "secret": secret});
    let secret = made_up("s3");

    // Wrong details are refused before anything is saved.
    let to_bucket = json!({"container": s.db, "database": "shop", "folder": "bucket", "user": null, "password": null});
    says(&s.post("/api/databases", to_bucket.clone()), 400, "No bucket is set up");
    says(&s.post("/api/settings/bucket", form("my-backups", "wrong")), 400, "refused the access key");
    says(&s.post("/api/settings/bucket", form("nope", &secret)), 400, "not found");
    says(&s.post("/api/settings/bucket", form("a/b", &secret)), 400, "bucket name");
    let (code, v) = s.post("/api/settings/bucket", form("my-backups", &secret));
    assert_eq!((code, &v["path"]), (200, &json!("s3://my-backups/pg")), "{v}");
    assert!(!s.get("/api/settings").1.to_string().contains(&secret));
    assert_eq!(s.post("/api/databases", to_bucket).1["id"], id);

    // Nobody can read the secret in the list of running programs.
    let (done, watch) = mpsc::channel::<()>();
    let look = secret.clone();
    let spy = spawn(move || {
        let mut seen = 0;
        while watch.try_recv().is_err() {
            for p in fs::read_dir("/proc").unwrap().flatten() {
                let line = fs::read(p.path().join("cmdline")).unwrap_or_default();
                let line = String::from_utf8_lossy(&line);
                seen += u32::from(line.contains("copyto"));
                assert!(!line.contains(&look), "the secret is in a program's arguments");
            }
        }
        seen
    });
    let d = s.run("backup", &id);
    assert!(d["problem"].is_null(), "{d}");
    let file = d["good"]["file"].as_str().unwrap().to_string();
    assert!(file.starts_with(&format!("s3://my-backups/pg/{}/shop_", s.db)), "{file}");
    let stored = root.join(file.strip_prefix("s3://").unwrap());
    assert!(stored.exists() && fs::read_dir(stored.parent().unwrap()).unwrap().count() == 3);
    let staging = s.dir.join("data/staging");
    assert!(!staging.exists(), "a copy was left on this computer");
    let d = s.run("test", &id);
    done.send(()).unwrap();
    assert!(spy.join().unwrap() > 0, "rclone was never seen running");
    assert_eq!(d["proven"]["latest"], true, "{d}");
    assert!(!staging.exists());

    // Download comes straight from the bucket.
    let (_, list) = s.get("/api/activity");
    let out = s.dir.join("got.dump");
    s.curl(&format!("/api/download/{}", list["backups"][0]["id"]), None, &["-o", out.to_str().unwrap()]);
    let good = fs::read(&stored).unwrap();
    assert_eq!(fs::read(&out).unwrap(), good);

    // Damage in the bucket is found, because the test fetches the stored file.
    let mut bad = good.clone();
    bad[good.len() / 2] ^= 1;
    fs::write(&stored, &bad).unwrap();
    let d = s.run("test", &id);
    assert!(d["problem"]["what"].as_str().unwrap().contains("checksum"), "{d}");
    fs::remove_file(&stored).unwrap();
    let d = s.run("test", &id);
    assert!(d["problem"]["what"].as_str().unwrap().contains("no longer in the bucket"), "{d}");
    fs::write(&stored, &good).unwrap();
    assert!(s.run("test", &id)["problem"].is_null());

    // Retention removes from the bucket too, and only what is too old.
    let db = s.history();
    db.execute("update backups set started=started-?,finished=finished-?", [5 * DAY, 5 * DAY]).unwrap();
    s.post("/api/settings/plan", json!({"on": true, "backup_at": minute(120), "test_day": 0, "test_at": minute(120), "daily": 1, "weekly": 0, "monthly": 0}));
    s.run("backup", &id);
    assert!(stored.exists(), "the proven backup was removed");
    let d = s.run("test", &id);
    assert!(d["problem"].is_null(), "{d}");
    assert!(!stored.exists(), "the old backup is still there");

    // The bucket cannot be reached: said plainly, no false OK, nothing left behind.
    let before = s.first()["good"]["file"].clone();
    drop(cloud);
    let d = s.run("backup", &id);
    assert!(d["problem"]["what"].as_str().unwrap().contains("could not be reached"), "{d}");
    assert_eq!(d["good"]["file"], before);
    let d = s.run("test", &id);
    assert!(d["problem"]["what"].as_str().unwrap().contains("could not be reached"), "{d}");
    assert!(!staging.exists());
}
