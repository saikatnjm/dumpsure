//! Backups and restore tests of MySQL and MariaDB, in throwaway containers with made-up data.
//! Run with: cargo test --test mysql -- --ignored

use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

const LABEL: &str = "dumpsure.dev-test=1";
const OURS: &str = "dumpsure.restore-test";
const CLIENT: &str = "export MYSQL_PWD=\"$PW\"; exec $(command -v mariadb || command -v mysql) --default-character-set=utf8mb4 \"$@\"";

fn text(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

fn docker(args: &[&str]) -> String {
    let o = Command::new("docker").args(args).output().unwrap();
    assert!(o.status.success(), "docker {args:?}: {}", text(&o));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

fn secret() -> String {
    format!("root-{:x}", std::process::id().wrapping_mul(2_654_435_761))
}

struct Lab {
    dir: PathBuf,
    main: String,
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = Command::new("docker").args(["rm", "-fv", &self.main]).output();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Things that often trip up a dump: text that looks like SQL, odd names, bytes,
/// generated columns, triggers, routines and events, views, foreign keys, partitions.
const HARD: &str = r#"
create database `odd-db`; use `odd-db`;
create table notes(id int primary key auto_increment, body text, n int generated always as (length(body)) stored, b blob, d datetime(6), bits bit(5), j json);
insert into notes(body,b,d,bits,j) values ('it''s; (a), \\ "q"\nINSERT INTO `notes` VALUES (1),(2);',0x00ff27,now(6),b'101','{"a": "(1),(2);"}'),(null,null,null,null,null),('ভাষা 😀','',now(),b'0','[]');
insert into notes(body,d) with recursive s(i) as (select 1 union all select i+1 from s where i<900) select concat('note ''',i,'(; ',repeat('x',i)),now() from s;
create table child(id int primary key, note int, foreign key (note) references notes(id)); insert into child values (1,1),(2,2);
create table `we``ird (x) VALUES` (`a (b` int, `VALUES (` int); insert into `we``ird (x) VALUES` values (1,2),(3,4);
create table nothing(a int);
create table old(a int) engine=MyISAM; insert into old values (1),(2);
create table part(a int) partition by range(a) (partition p0 values less than (10), partition p1 values less than maxvalue); insert into part values (1),(20);
create view v as select id from notes;
delimiter //
create trigger tr after insert on nothing for each row begin
INSERT INTO `old` VALUES (5),(6);
end//
create procedure p() begin
INSERT INTO `old` VALUES (5),(6);
end//
create function f() returns int deterministic return 1//
create event ev on schedule every 1 second starts now() + interval 1 day do
INSERT INTO `old` VALUES (5)//
delimiter ;
create database empty_one;
create database busy; use busy; create table live(id int primary key auto_increment, t varchar(50)); create table calm(a int); insert into calm values (1),(2),(3);
create database big; use big; create table b(id int primary key auto_increment, t varchar(200));
insert into b(t) with recursive s(i) as (select 1 union all select i+1 from s where i<1000) select md5(rand()) from s;
create user 'part'@'localhost' identified by 'part-made-up'; grant select on `odd-db`.notes to 'part'@'localhost';
create user 'app'@'localhost' identified by 'app-made-up'; grant all on `odd-db`.* to 'app'@'localhost';
"#;

impl Lab {
    fn new(name: &str, image: &str, more: &[&str]) -> Lab {
        let id = format!("ds-{name}-{}", std::process::id());
        let l = Lab { dir: std::env::temp_dir().join(&id), main: id };
        fs::create_dir_all(&l.dir).unwrap();
        let password = format!("MYSQL_ROOT_PASSWORD={}", secret());
        let mut a = vec!["run", "-d", "--name", &l.main, "--label", LABEL, "--network", "none", "--cpus", "1", "--memory", "768m", "-e", &password, image];
        a.extend(more);
        docker(&a);
        let end = Instant::now() + Duration::from_secs(120);
        while !l.client(&["-h127.0.0.1", "-uroot", "-e", "select 1"]).output().unwrap().status.success() {
            if Instant::now() > end {
                let log = Command::new("docker").args(["logs", "--tail", "20", &l.main]).output().unwrap();
                panic!("{image} did not start: {}", text(&log));
            }
            sleep(Duration::from_millis(300));
        }
        let mut c = l.client(&["-uroot"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        c.stdin.take().unwrap().write_all(HARD.as_bytes()).unwrap();
        let o = c.wait_with_output().unwrap();
        assert!(o.status.success(), "{}", text(&o));
        for _ in 0..8 {
            l.sql("big", "insert into b(t) select concat(md5(rand()),md5(rand()),md5(rand()),md5(rand())) from b");
        }
        l
    }

    fn client(&self, args: &[&str]) -> Command {
        let mut c = Command::new("docker");
        c.args(["exec", "-i", "-e", &format!("PW={}", secret()), &self.main, "sh", "-c", CLIENT, "sh"]).args(args);
        c
    }

    fn sql(&self, db: &str, sql: &str) -> String {
        let o = self.client(&["-uroot", "-BN", db, "-e", sql]).output().unwrap();
        assert!(o.status.success(), "{sql}: {}", text(&o));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    fn cmd(&self, case: &str, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_dumpsure"));
        c.args(args).arg("--data").arg(self.dir.join(case).join("data"));
        c
    }

    fn backup(&self, case: &str, db: &str, more: &[&str]) -> Command {
        let to = self.dir.join(case).join("to");
        let mut c = self.cmd(case, &["backup", &self.main, db, "--to", to.to_str().unwrap()]);
        c.args(more);
        c
    }

    fn files(&self, case: &str) -> Vec<PathBuf> {
        let Ok(all) = fs::read_dir(self.dir.join(case).join("to").join(&self.main)) else { return vec![] };
        let mut all: Vec<PathBuf> = all.map(|e| e.unwrap().path()).collect();
        all.sort();
        all
    }

    fn dump(&self, case: &str) -> PathBuf {
        self.files(case).into_iter().rfind(|p| p.to_str().unwrap().ends_with(".sql.gz")).unwrap()
    }

    fn history(&self, case: &str) -> rusqlite::Connection {
        rusqlite::Connection::open(self.dir.join(case).join("data/dumpsure.db")).unwrap()
    }

    /// Containers and volumes this case's Dumpsure made.
    fn left(&self, case: &str) -> String {
        let owner: String = self.history(case).query_row("select value from settings where key='owner'", [], |r| r.get(0)).unwrap_or("none".into());
        let f = format!("label={OURS}={owner}");
        docker(&["ps", "-aq", "--filter", &f]) + &docker(&["volume", "ls", "-q", "--filter", &f])
    }

    fn restores(&self, case: &str, db: &str) -> String {
        let o = self.cmd(case, &["test", &self.main, db]).output().unwrap();
        assert!(o.status.success(), "{}", text(&o));
        assert_eq!(self.left(case), "", "left behind");
        text(&o)
    }

    /// Our programs still at work inside the database's container.
    fn programs(&self) -> String {
        docker(&["exec", &self.main, "sh", "-c", "for p in /proc/[0-9]*; do grep -qsz ^DUMPSURE_RUN= $p/environ && tr '\\0' ' ' < $p/cmdline; done; true"])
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
    assert!(!t.contains(&secret()), "the password was shown");
}

fn unzip(dump: &Path) -> String {
    let mut s = String::new();
    GzDecoder::new(fs::File::open(dump).unwrap()).read_to_string(&mut s).unwrap();
    s
}

/// Puts other SQL in place of the real dump with a matching checksum, as if the
/// backup itself had been made wrong. Only a real restore can notice.
fn swap(l: &Lab, case: &str, sql: &str) {
    let dump = l.dump(case);
    let mut z = GzEncoder::new(vec![], Compression::fast());
    z.write_all(sql.as_bytes()).unwrap();
    let bytes = z.finish().unwrap();
    let sha: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    fs::write(&dump, &bytes).unwrap();
    let json = PathBuf::from(format!("{}.json", dump.display()));
    let mut m: serde_json::Value = serde_json::from_slice(&fs::read(&json).unwrap()).unwrap();
    m["sha256"] = sha.clone().into();
    m["size_bytes"] = bytes.len().into();
    fs::write(&json, m.to_string()).unwrap();
    l.history(case).execute("update backups set sha256=?,size=?", rusqlite::params![sha, bytes.len() as i64]).unwrap();
}

fn hard(l: &Lab) {
    let state = || docker(&["inspect", "--format", "{{.State.StartedAt}} {{.State.Pid}}", &l.main])
        + &l.sql("odd-db", "checksum table notes, child, old, part, nothing; show databases; select user from mysql.user");
    let before = state();
    good(&l.backup("hard", "odd-db", &[]).output().unwrap());
    let sql = unzip(&l.dump("hard"));
    for part in ["TRIGGER", "PROCEDURE `p`", "FUNCTION `f`", "EVENT `ev`", "VIEW `v`", "ভাষা 😀"] {
        assert!(sql.contains(part) || sql.contains(&part.to_lowercase()), "{part} is missing");
    }
    let m: serde_json::Value = serde_json::from_slice(&fs::read(format!("{}.json", l.dump("hard").display())).unwrap()).unwrap();
    for t in m["tables"].as_array().unwrap() {
        let name = t["name"].as_str().unwrap();
        assert_eq!(l.sql("odd-db", &format!("select count(*) from `{}`", name.replace('`', "``"))), t["rows"].to_string(), "{name}");
    }
    assert!(l.restores("hard", "odd-db").contains("6 tables and 911 rows match."));
    assert_eq!(state(), before, "the live database changed");

    // Damage that keeps the checksum right.
    let line = sql.lines().position(|l| l.starts_with("INSERT INTO `child`")).unwrap();
    let mut lines: Vec<&str> = sql.lines().collect();
    let end = (line..).find(|i| lines[*i].ends_with(");")).unwrap();
    lines.drain(line..=end);
    let cases = [
        (lines.join("\n"), "The table child has 0 rows, but should have 2 rows."),
        (sql.replace("CREATE TABLE `nothing`", "CREATE TABLE `other`").replace("`nothing`", "`other`").replace(" on nothing ", " on other "), "The table nothing is missing."),
        (sql[..sql.find("CREATE TABLE `part`").unwrap()].to_string(), "The table part is missing."),
        (sql.replacen("CREATE TABLE `old`", "CREATE TABEL `old`", 1), "The backup did not restore."),
    ];
    // Two of them on each database: the code that notices is the same.
    let skip = if l.main.contains("mysql") { 0 } else { 2 };
    for (sql, words) in cases.into_iter().skip(skip).take(2) {
        swap(l, "hard", &sql);
        fails(&l.cmd("hard", &["test", &l.main, "odd-db"]).output().unwrap(), words);
        assert_eq!(l.left("hard"), "", "left behind");
    }
}

fn busy(l: &Lab) {
    let mut writer = l.client(&["-uroot", "busy"]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let mut input = writer.stdin.take().unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                let _ = input.write_all(b"insert into live(t) values ('a'),('b'),('c');\n").and_then(|()| input.flush());
                sleep(Duration::from_millis(1));
            }
        });
        sleep(Duration::from_millis(300));
        let o = l.backup("busy", "busy", &[]).output().unwrap();
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        good(&o);
    });
    let _ = writer.kill();
    let _ = writer.wait();
    l.restores("busy", "busy");
}

fn logins(l: &Lab) {
    let file = |name: &str, text: &str| {
        let p = l.dir.join(name);
        fs::write(&p, text).unwrap();
        p.to_str().unwrap().to_string()
    };
    let (wrong, part, app) = (file("pw-wrong", "nope\n"), file("pw-part", "part-made-up\n"), file("pw-app", "app-made-up\n"));
    fails(&l.backup("logins", "odd-db", &["--password-file", &wrong]).output().unwrap(), "refused the user name or password");
    fails(&l.backup("logins", "nope", &[]).output().unwrap(), "Unknown database");
    fails(&l.backup("logins", "empty_one", &[]).output().unwrap(), "has no tables");
    assert!(l.files("logins").is_empty(), "{:?}", l.files("logins"));
    // A user who sees only one table must never look like a full backup.
    let o = l.backup("logins", "odd-db", &["--user", "part", "--password-file", &part]).output().unwrap();
    assert!(!o.status.success() || text(&o).contains("may not see every table"), "{}", text(&o));
    let login = ["--user", "app", "--password-file", &app];
    if l.main.contains("mysql") {
        // Here only root sees the text of root's own procedures. Leaving them out in silence would be wrong.
        fails(&l.backup("app", "odd-db", &login).output().unwrap(), "Use root instead");
        l.sql("mysql", "grant show_routine on *.* to 'app'@'localhost'");
    }
    let o = good(&l.backup("app", "odd-db", &login).output().unwrap());
    assert!(!o.contains("Warning"), "{o}");
    assert!(good(&l.cmd("app", &["find", &l.main]).output().unwrap()).ends_with("big\nbusy\nempty_one\nodd-db\n"));
}

fn killed(l: &Lab) {
    let mut c = l.backup("killed", "big", &[]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let end = Instant::now() + Duration::from_secs(30);
    while !l.files("killed").iter().any(|f| f.to_str().unwrap().ends_with(".partial") && fs::metadata(f).is_ok_and(|m| m.len() > 100_000)) {
        assert!(Instant::now() < end, "never started copying");
        sleep(Duration::from_millis(5));
    }
    let programs = l.programs();
    assert!(programs.contains("dump"), "{programs}");
    assert!(!programs.contains(&secret()), "the password is in the arguments");
    c.kill().unwrap();
    c.wait().unwrap();
    assert!(text(&l.cmd("killed", &["list"]).output().unwrap()).contains("INTERRUPTED"));
    assert!(l.files("killed").is_empty(), "{:?}", l.files("killed"));
    // The other lane may be copying too, but never for long.
    let end = Instant::now() + Duration::from_secs(8);
    while !l.programs().is_empty() {
        assert!(Instant::now() < end, "still at work in the container: {}", l.programs());
        sleep(Duration::from_millis(200));
    }
    good(&l.backup("killed", "big", &[]).output().unwrap());
    let secret = secret();
    for f in ["data/dumpsure.db", "data/dumpsure.db-wal"] {
        let bytes = fs::read(l.dir.join("killed").join(f)).unwrap_or_default();
        assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()), "the password is in {f}");
    }
}

fn all(name: &str, image: &str, more: &[&str]) {
    let l = Lab::new(name, image, more);
    let run = |what: &str, case: fn(&Lab)| {
        let t = Instant::now();
        case(&l);
        eprintln!("pass {name} {what} ({:.1}s)", t.elapsed().as_secs_f32());
    };
    std::thread::scope(|s| {
        s.spawn(|| run("hard", hard));
        run("logins", logins);
        run("killed", killed);
        run("busy", busy);
    });
}

#[test]
#[ignore = "needs Docker and the mysql:8.4 image"]
fn mysql() {
    all("mysql", "mysql:8.4", &[]);
}

#[test]
#[ignore = "needs Docker and the mariadb:11.8 image"]
fn mariadb() {
    // This server ignores upper and lower case in names, which the copy must do too.
    all("mariadb", "mariadb:11.8", &["--lower-case-table-names=1", "--event-scheduler=ON"]);
}
