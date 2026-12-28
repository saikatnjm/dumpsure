//! Backups and restore tests of folders and Docker volumes, with made-up files.
//! Run with: cargo test --test files -- --ignored

use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicBool, Ordering::SeqCst},
    thread::sleep,
    time::{Duration, Instant},
};

const LABEL: &str = "dumpsure.dev-test=1";
const OURS: &str = "dumpsure.restore-test";

fn text(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

fn docker(args: &[&str]) -> String {
    let o = Command::new("docker").args(args).output().unwrap();
    assert!(o.status.success(), "docker {args:?}: {}", text(&o));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

struct Lab {
    dir: PathBuf,
    volume: String,
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = Command::new("docker").args(["volume", "rm", "-f", &self.volume]).output();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Lab {
    fn new(name: &str) -> Lab {
        let id = format!("ds-files-{name}-{}", std::process::id());
        let l = Lab { dir: std::env::temp_dir().join(&id), volume: id };
        fs::create_dir_all(l.dir.join("site")).unwrap();
        l
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_dumpsure"));
        c.args(args).arg("--data").arg(self.dir.join("data"));
        c
    }

    fn site(&self) -> String {
        self.dir.join("site").to_str().unwrap().into()
    }

    fn backup(&self, kind: &str, name: &str) -> Command {
        self.cmd(&["backup", kind, name, "--to", self.dir.join("to").to_str().unwrap()])
    }

    fn restores(&self, kind: &str, name: &str) -> String {
        let o = self.cmd(&["test", kind, name]).output().unwrap();
        assert_eq!(self.left(), "", "left behind");
        good(&o)
    }

    fn file(&self) -> PathBuf {
        let mut all: Vec<PathBuf> = ["volumes", "folders"].iter()
            .filter_map(|d| fs::read_dir(self.dir.join("to").join(d)).ok()).flatten().map(|e| e.unwrap().path()).filter(|p| p.extension().is_some_and(|e| e == "gz")).collect();
        all.sort_by_key(|p| fs::metadata(p).unwrap().modified().unwrap());
        all.pop().unwrap()
    }

    fn history(&self) -> Connection {
        Connection::open(self.dir.join("data/dumpsure.db")).unwrap()
    }

    fn left(&self) -> String {
        let owner: String = self.history().query_row("select value from settings where key='owner'", [], |r| r.get(0)).unwrap_or("none".into());
        let f = format!("label={OURS}={owner}");
        docker(&["ps", "-aq", "--filter", &f]) + &docker(&["volume", "ls", "-q", "--filter", &f])
    }

    /// Puts another archive in place of the real one with a matching checksum.
    fn swap(&self, tar: &[u8]) {
        let path = self.file();
        let mut z = GzEncoder::new(vec![], Compression::fast());
        z.write_all(tar).unwrap();
        let bytes = z.finish().unwrap();
        let sha: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
        fs::write(&path, &bytes).unwrap();
        let json = PathBuf::from(format!("{}.json", path.display()));
        let mut m: serde_json::Value = serde_json::from_slice(&fs::read(&json).unwrap()).unwrap();
        m["sha256"] = sha.clone().into();
        m["size_bytes"] = bytes.len().into();
        fs::write(&json, m.to_string()).unwrap();
        self.history().execute("update backups set sha256=?,size=?", rusqlite::params![sha, bytes.len() as i64]).unwrap();
    }

    fn in_volume(&self, mode: &str, script: &str) -> String {
        docker(&["run", "--rm", "--network", "none", "--label", LABEL, "-v", &format!("{}:/d{mode}", self.volume), "--entrypoint", "sh", "postgres:15", "-c", script])
    }
}

fn good(o: &Output) -> String {
    assert!(o.status.success(), "{}", text(o));
    text(o)
}

fn fails(o: &Output, words: &str) {
    let t = text(o);
    assert!(!o.status.success(), "should have failed: {t}");
    assert!(t.contains(words) && t.contains("What to do:"), "expected \"{words}\" in: {t}");
}

fn unzip(p: &Path) -> Vec<u8> {
    let mut all = vec![];
    GzDecoder::new(fs::File::open(p).unwrap()).read_to_end(&mut all).unwrap();
    all
}

#[test]
#[ignore = "needs Docker and the postgres:15 image"]
fn volume() {
    let l = Lab::new("volume");
    // As on a computer where Dumpsure never copied a volume. It is made again when needed.
    let _ = Command::new("docker").args(["rmi", "dumpsure-empty:1"]).output();
    docker(&["volume", "create", "--label", LABEL, &l.volume]);
    fails(&l.backup("volume", "no-such-volume-here").output().unwrap(), "There is no Docker volume");
    fails(&l.backup("volume", &l.volume).output().unwrap(), "has no files in it");
    // Other owners, closed rights, links, and a SQLite database whose app was killed.
    let app = l.dir.join("app.db");
    let c = Connection::open(&app).unwrap();
    c.execute_batch("pragma journal_mode=wal; create table t(a); insert into t values(1),(2),(3);").unwrap();
    let helper = format!("{}-fill", l.volume);
    docker(&["create", "--name", &helper, "--label", LABEL, "-v", &format!("{}:/d", l.volume), "postgres:15"]);
    for s in ["", "-wal"] {
        docker(&["cp", &format!("{}{s}", app.display()), &format!("{helper}:/d/app.db{s}")]);
    }
    docker(&["rm", &helper]);
    l.in_volume("", "cd /d; mkdir -p uploads/a; echo secret > uploads/a/closed; chmod 600 uploads/a/closed; chown -R 1234:5678 uploads; chmod 4755 app.db-wal; ln -s /etc/passwd link; seq 100000 > many");
    let state = || l.in_volume(":ro", "cd /d; find . -printf '%p %m %U %G %s %T@ %l\\n' | sort; find . -type f -exec md5sum {} + | sort");
    let before = state();
    let o = good(&l.backup("volume", &l.volume).output().unwrap());
    assert!(o.contains("3 files") && !o.contains("Warning"), "{o}");
    assert_eq!(l.left(), "", "left behind");
    assert!(l.restores("volume", &l.volume).contains("3 files match"), "{o}");
    assert_eq!(state(), before, "the volume was changed");

    // The steps on the page, without Dumpsure.
    let copy = format!("{}-copy", l.volume);
    docker(&["volume", "create", "--label", LABEL, &copy]);
    let out = Command::new("docker").args(["run", "--rm", "-i", "--network", "none", "-v", &format!("{copy}:/d"), "--entrypoint", "tar", "postgres:15", "xz", "-C", "/d"])
        .stdin(fs::File::open(l.file()).unwrap()).output().unwrap();
    let seen = docker(&["run", "--rm", "--network", "none", "-v", &format!("{copy}:/d"), "--entrypoint", "sh", "postgres:15", "-c", "stat -c '%n %a %u %g' /d/uploads/a/closed; tail -1 /d/many"]);
    docker(&["volume", "rm", &copy]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(seen, "/d/uploads/a/closed 600 1234 5678\n100000");

    // Killed in the middle: nothing half done is shown or left.
    l.in_volume("", "head -c 300000000 /dev/urandom > /d/big");
    let mut run = l.backup("volume", &l.volume).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let end = Instant::now() + Duration::from_secs(30);
    let part = || fs::read_dir(l.dir.join("to/volumes")).unwrap().any(|e| e.unwrap().path().to_str().unwrap().ends_with(".partial"));
    while !part() {
        assert!(Instant::now() < end && run.try_wait().unwrap().is_none(), "never started copying");
        sleep(Duration::from_millis(5));
    }
    sleep(Duration::from_millis(300));
    run.kill().unwrap();
    run.wait().unwrap();
    assert!(text(&l.cmd(&["list"]).output().unwrap()).contains("INTERRUPTED"));
    assert!(!part(), "half a backup is left");
    assert_eq!(l.left(), "", "left behind");

    // The live data of a database is refused.
    let db = format!("{}-db", l.volume);
    docker(&["run", "-d", "--name", &db, "--label", LABEL, "--network", "none", "-e", "POSTGRES_HOST_AUTH_METHOD=trust", "-v", &format!("{}:/other", l.volume), "postgres:15"]);
    let o = l.backup("volume", &l.volume).output().unwrap();
    docker(&["rm", "-fv", &db]);
    fails(&o, "holds the live data of the database in");
}

#[test]
#[ignore = "needs Docker"]
fn folder() {
    let l = Lab::new("folder");
    let site = l.site();
    let at = |n: &str| l.dir.join("site").join(n);
    fails(&l.backup("folder", &site).output().unwrap(), "has no files in it");
    fails(&l.backup("folder", "/not/here").output().unwrap(), "is not there");
    fails(&l.backup("folder", "/").output().unwrap(), "cannot be backed up as a whole");
    fs::write(at("index.html"), "<h1>hello</h1>").unwrap();
    fails(&l.cmd(&["backup", "folder", &site, "--to", at("backups").to_str().unwrap()]).output().unwrap(), "inside the folder that is being backed up");
    fs::write(at("closed"), "x").unwrap();
    fs::set_permissions(at("closed"), std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
    if fs::File::open(at("closed")).is_err() {
        fails(&l.backup("folder", &site).output().unwrap(), "may not read");
    }
    fs::remove_file(at("closed")).unwrap();

    // Everything at work: a SQLite app, a growing log, and a file rewritten all the time.
    let live = Connection::open(at("app.db")).unwrap();
    live.execute_batch("pragma journal_mode=wal; pragma wal_autocheckpoint=50; create table t(a,b); insert into t select value, hex(randomblob(200)) from (with recursive s(value) as (select 1 union all select value+1 from s where value<20000) select value from s)").unwrap();
    let old = Connection::open(at("old.db")).unwrap();
    old.execute_batch("create table t(a); insert into t values(1)").unwrap();
    old.busy_timeout(Duration::from_secs(5)).unwrap();
    let stop = AtomicBool::new(false);
    let (live, old) = (std::sync::Mutex::new(live), std::sync::Mutex::new(old));
    let (n, names) = std::thread::scope(|s| {
        s.spawn(|| {
            let mut log = fs::File::create(at("app.log")).unwrap();
            let c = live.lock().unwrap();
            while !stop.load(SeqCst) {
                c.execute("insert into t values(0, hex(randomblob(200)))", []).unwrap();
                log.write_all(b"one more line\n").unwrap();
            }
        });
        s.spawn(|| {
            while !stop.load(SeqCst) {
                old.lock().unwrap().execute("insert into t values(1)", []).unwrap();
                sleep(Duration::from_millis(5));
            }
        });
        sleep(Duration::from_millis(300));
        let o = l.backup("folder", &site).output().unwrap();
        stop.store(true, SeqCst);
        let o = good(&o);
        assert!(!o.contains("Warning"), "{o}");
        (20_000, o)
    });
    assert!(names.contains("4 files"), "{names}");
    let out = l.dir.join("out");
    tar::Archive::new(&unzip(&l.file())[..]).unpack(&out).unwrap();
    let copy = Connection::open(out.join("app.db")).unwrap();
    assert!(copy.query_row("select count(*) from t", [], |r| r.get::<_, i64>(0)).unwrap() > n);
    assert!(l.restores("folder", &site).contains("4 files match") );
    assert!(l.restores("folder", &site).contains("2 SQLite databases are healthy."));

    // Damage that keeps the checksum right: a changed byte, a missing end, an extra file.
    let tar = unzip(&l.file());
    let mut one = tar.clone();
    let spot = tar.windows(5).position(|w| w == b"hello").unwrap();
    one[spot] = b'j';
    l.swap(&one);
    fails(&l.cmd(&["test", "folder", &site]).output().unwrap(), "not the same");
    l.swap(&tar[..tar.len() / 2]);
    fails(&l.cmd(&["test", "folder", &site]).output().unwrap(), "What to do");
    let mut more = tar::Builder::new(vec![]);
    let mut h = tar::Header::new_gnu();
    h.set_size(1);
    h.set_uid(0);
    h.set_gid(0);
    h.set_mtime(0);
    h.set_mode(0o644);
    more.append_data(&mut h, "index.html", &b"x"[..]).unwrap();
    l.swap(&more.into_inner().unwrap());
    fails(&l.cmd(&["test", "folder", &site]).output().unwrap(), "is not complete: 1 file came back, but 4 files were backed up");
    assert_eq!(l.left(), "", "left behind");

    // A database that is already damaged where it runs is noticed too.
    drop((live, old));
    let mut bytes = fs::read(at("app.db")).unwrap();
    let middle = bytes.len() / 2 / 4096 * 4096;
    bytes[middle..middle + 3000].fill(0xee);
    fs::write(at("app.db"), bytes).unwrap();
    good(&l.backup("folder", &site).output().unwrap());
    fails(&l.cmd(&["test", "folder", &site]).output().unwrap(), "The SQLite database app.db is damaged");
}
