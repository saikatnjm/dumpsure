//! Restore tests on good and deliberately damaged backups, in throwaway containers.
//! Run with: cargo test -- --ignored

use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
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
    main: String,
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = Command::new("docker").args(["rm", "-fv", &self.main]).output();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// One case with its own history, so cases cannot disturb each other.
struct Case<'a> {
    lab: &'a Lab,
    name: &'static str,
    db: &'static str,
}

impl Case<'_> {
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_dumpsure"));
        c.args(args).arg("--data").arg(self.dir().join("data"));
        c
    }

    fn dir(&self) -> PathBuf {
        self.lab.dir.join(self.name)
    }

    fn backup(&self) -> PathBuf {
        let to = self.dir().join("to");
        let o = self.cmd(&["backup", &self.lab.main, self.db, "--to", to.to_str().unwrap()]).output().unwrap();
        assert!(o.status.success(), "{}", text(&o));
        let mut all: Vec<PathBuf> = fs::read_dir(to.join(&self.lab.main)).unwrap().map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "dump")).collect();
        all.sort();
        all.pop().unwrap()
    }

    fn test(&self, more: &[&str]) -> Output {
        let mut a = vec!["test", self.lab.main.as_str(), self.db];
        a.extend(more);
        self.cmd(&a).output().unwrap()
    }

    fn history(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.dir().join("data/dumpsure.db")).unwrap()
    }

    fn verdict(&self) -> String {
        self.history().query_row("select status from tests order by id desc limit 1", [], |r| r.get(0)).unwrap()
    }

    /// Containers and volumes this case's Dumpsure made.
    fn left(&self) -> String {
        let owner: String = self.history().query_row("select value from settings where key='owner'", [], |r| r.get(0)).unwrap_or("none".into());
        let f = format!("label={OURS}={owner}");
        docker(&["ps", "-aq", "--filter", &f]) + &docker(&["volume", "ls", "-q", "--filter", &f])
    }

    fn passes(&self, o: &Output) {
        assert!(o.status.success(), "{}", text(o));
        assert!(text(o).contains("This backup restores."));
        assert_eq!(self.verdict(), "ok");
        assert_eq!(self.left(), "", "containers or volumes left behind");
    }

    fn fails(&self, o: &Output, words: &str) {
        let t = text(o);
        assert!(!o.status.success(), "should have failed: {t}");
        assert!(t.contains(words), "expected \"{words}\" in: {t}");
        assert!(t.contains("What to do:"));
        assert_eq!(self.verdict(), "failed");
        assert_eq!(self.left(), "", "containers or volumes left behind");
        assert!(text(&self.cmd(&["list"]).output().unwrap()).contains("RESTORE TEST FAILED"));
    }

    /// Runs a test until it reports a step, then returns it with its container.
    fn until(&self, step: &str, more: &[&str]) -> (Child, String) {
        let mut a = vec!["test", self.lab.main.as_str(), self.db];
        a.extend(more);
        let mut child = self.cmd(&a).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        while !line.contains(step) {
            line.clear();
            assert!(out.read_line(&mut line).unwrap() > 0, "ended before \"{step}\"");
        }
        std::thread::spawn(move || std::io::copy(&mut out, &mut std::io::sink()));
        let id = self.left().lines().next().unwrap_or("").chars().take(12).collect();
        (child, id)
    }

    /// Puts another dump in place of the real one with a matching checksum, as if
    /// the backup itself had been made wrong. Only a real restore can notice.
    fn swap(&self, dump: &Path, bytes: &[u8]) {
        let sha: String = Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect();
        fs::write(dump, bytes).unwrap();
        let json = PathBuf::from(format!("{}.json", dump.display()));
        let mut m: serde_json::Value = serde_json::from_slice(&fs::read(&json).unwrap()).unwrap();
        m["sha256"] = sha.clone().into();
        m["size_bytes"] = bytes.len().into();
        fs::write(&json, m.to_string()).unwrap();
        self.history().execute("update backups set sha256=?,size=?", rusqlite::params![sha, bytes.len() as i64]).unwrap();
    }
}

impl Lab {
    fn case(&self, name: &'static str, db: &'static str) -> Case<'_> {
        Case { lab: self, name, db }
    }

    fn sql(&self, db: &str, sql: &str) -> String {
        docker(&["exec", &self.main, "psql", "-XqAtU", "postgres", "-v", "ON_ERROR_STOP=1", "-d", db, "-c", sql])
    }

    fn dump(&self, db: &str) -> Vec<u8> {
        Command::new("docker").args(["exec", &self.main, "pg_dump", "-U", "postgres", "-Fc", db]).output().unwrap().stdout
    }
}

/// Things that often trip up a restore: extensions, access rules naming other
/// users, odd names, generated columns, views, partitions, another text encoding.
const HARD: &str = r#"
create role app_user login; create role "odd ""role'";
create extension pg_trgm;
create table notes(id int generated always as identity primary key, body text, size int generated always as (length(body)) stored);
insert into notes(body) select 'note '||g from generate_series(1,500) g;
create index on notes using gin (body gin_trgm_ops);
alter table notes enable row level security;
create policy p on notes for select to app_user, "odd ""role'" using (true);
alter table notes owner to app_user;
create table "we""ird :name \ 'x" (a int); insert into "we""ird :name \ 'x" values (1),(2);
create materialized view mv as select count(*) n from notes;
create function twice(i int) returns int language sql as 'select i*2';
create table part(a int) partition by range(a); create table part1 partition of part for values from (0) to (10); insert into part values (1);
"#;

fn good(l: &Lab) {
    let state = || {
        docker(&["inspect", "--format", "{{.State.StartedAt}} {{.RestartCount}} {{.State.Pid}}", &l.main])
            + &l.sql("hard", "select md5(string_agg(n::text,'' order by id)) from notes n")
            + &l.sql("postgres", "select string_agg(datname||':'||rolname,',' order by datname,rolname) from pg_database,pg_roles")
    };
    let c = l.case("good", "hard");
    c.backup();
    let before = state();
    let o = c.test(&[]);
    c.passes(&o);
    assert!(text(&o).contains("4 tables and 503 rows match"), "{}", text(&o));
    assert_eq!(before, state(), "the source changed");
    assert!(text(&c.cmd(&["list"]).output().unwrap()).contains("restore test passed"));
}

fn default_database(l: &Lab) {
    let c = l.case("default", "postgres");
    c.backup();
    c.passes(&c.test(&[]));
}

fn locked_down(l: &Lab) {
    let c = l.case("locked", "big");
    c.backup();
    let (child, id) = c.until("Restoring", &[]);
    let got = docker(&["inspect", "--format",
        "{{.HostConfig.NetworkMode}} {{len .HostConfig.PortBindings}} {{.HostConfig.Memory}} {{.HostConfig.NanoCpus}} {{.HostConfig.PidsLimit}} {{.HostConfig.Privileged}} {{len .HostConfig.Binds}}", &id]);
    assert_eq!(got, "none 0 1073741824 1000000000 256 false 1");
    assert!(text(&c.cmd(&["test", &l.main, "big"]).output().unwrap()).contains("already running"));
    let o = child.wait_with_output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(c.left(), "");
}

fn damaged_files(l: &Lab) {
    let c = l.case("damaged", "small");
    let dump = c.backup();
    let whole = fs::read(&dump).unwrap();
    fs::write(&dump, &whole[..whole.len() - 100]).unwrap();
    c.fails(&c.test(&[]), "The backup file is damaged");
    let mut flipped = whole.clone();
    let middle = flipped.len() / 2;
    flipped[middle] ^= 1;
    fs::write(&dump, &flipped).unwrap();
    c.fails(&c.test(&[]), "checksum is wrong");
    let json = PathBuf::from(format!("{}.json", dump.display()));
    let details = fs::read(&json).unwrap();
    fs::write(&dump, &whole).unwrap();
    fs::remove_file(&json).unwrap();
    c.fails(&c.test(&[]), "details file");
    fs::write(&json, details).unwrap();
    fs::remove_file(&dump).unwrap();
    c.fails(&c.test(&[]), "file is gone");
    fs::write(&dump, &whole).unwrap();
    c.passes(&c.test(&[]));
    c.fails(&c.test(&["--keep-free", "99999999"]), "Not enough disk space");
}

/// These files are "valid": their checksums match. Only restoring finds them out.
fn wrong_contents(l: &Lab) {
    let c = l.case("contents", "parts");
    let dump = c.backup();
    let whole = fs::read(&dump).unwrap();
    c.swap(&dump, &whole[..whole.len() - 2000]);
    c.fails(&c.test(&[]), "The backup did not restore.");
    for (sql, words) in [
        ("delete from a where id=1", "The table public.a has 99,999 rows, but should have 100,000 rows."),
        ("drop table b", "The table public.b is missing."),
        ("drop table a", "is missing."),
    ] {
        l.sql("parts", sql);
        c.swap(&dump, &l.dump("parts"));
        c.fails(&c.test(&[]), words);
    }
}

/// Other containers coming and going must not disturb us.
fn busy_docker(l: &Lab) {
    let mut churn = Command::new("sh")
        .args(["-c", &format!("for i in 1 2 3 4 5 6 7 8 9 10 11 12; do docker run --rm --label {LABEL} --network none --entrypoint true postgres:15; done")])
        .spawn().unwrap();
    let c = l.case("busy", "small");
    while churn.try_wait().unwrap().is_none() {
        let o = c.cmd(&["find"]).output().unwrap();
        assert!(o.status.success() && text(&o).contains(&l.main), "{}", text(&o));
    }
}

fn hangs(l: &Lab) {
    let c = l.case("hang", "big");
    c.backup();
    let (child, id) = c.until("Restoring", &["--max-minutes", "0.2"]);
    // Docker refuses to start a program in a paused container, so the restore must be at work first.
    let end = Instant::now() + Duration::from_secs(10);
    while !docker(&["top", &id]).contains("pg_restore") {
        assert!(Instant::now() < end, "the restore never started");
    }
    docker(&["pause", &id]);
    let t = Instant::now();
    c.fails(&child.wait_with_output().unwrap(), "did not finish within 12 seconds");
    assert!(t.elapsed() < Duration::from_secs(40));
}

fn database_dies(l: &Lab) {
    let c = l.case("dies", "big");
    c.backup();
    let (child, id) = c.until("Restoring", &[]);
    docker(&["kill", &id]);
    c.fails(&child.wait_with_output().unwrap(), "stopped by itself");
}

fn killed(l: &Lab) {
    let c = l.case("killed", "big");
    c.backup();
    // Someone else's restore test, which ours must leave alone.
    let other = format!("{}-other", l.main);
    docker(&["create", "--name", &other, "--label", LABEL, "--label", &format!("{OURS}=somebody-else"), "--network", "none", "postgres:15"]);
    let (mut child, id) = c.until("Restoring", &[]);
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(!id.is_empty() && !c.left().is_empty());
    let list = text(&c.cmd(&["list"]).output().unwrap());
    let kept = docker(&["ps", "-aq", "--filter", &format!("name={other}")]);
    docker(&["rm", "-fv", &other]);
    assert!(list.contains("not tested") && !list.contains("passed"), "{list}");
    assert_eq!(c.verdict(), "interrupted");
    assert_eq!(c.left(), "", "containers left after the next start");
    assert!(!kept.is_empty(), "another Dumpsure's container was removed");
}

#[test]
#[ignore = "needs Docker and the postgres:15 image"]
fn real_restores() {
    let id = std::process::id();
    let l = Lab { dir: std::env::temp_dir().join(format!("ds-restore-{id}")), main: format!("ds-restore-{id}") };
    fs::create_dir_all(&l.dir).unwrap();
    docker(&["run", "-d", "--name", &l.main, "--label", LABEL, "--network", "none", "--cpus", "2", "--memory", "512m", "-e", "POSTGRES_HOST_AUTH_METHOD=trust", "postgres:15"]);
    let end = Instant::now() + Duration::from_secs(60);
    while !Command::new("docker").args(["exec", &l.main, "pg_isready", "-qh", "127.0.0.1"]).status().unwrap().success() {
        assert!(Instant::now() < end);
        sleep(Duration::from_millis(300));
    }
    l.sql("postgres", "create database hard template template0 encoding 'LATIN1' lc_collate 'C' lc_ctype 'C'");
    l.sql("postgres", "create database small");
    l.sql("postgres", "create database big");
    l.sql("postgres", "create table t as select 1 a");
    l.sql("hard", HARD);
    l.sql("postgres", "create database parts");
    for d in ["small", "parts"] {
        l.sql(d, "create table a as select g id, md5(g::text) t from generate_series(1,100000) g; create table b as select 1 x; create table c as select 1 x");
    }
    l.sql("big", "create table b as select md5(random()::text)||md5(random()::text)||md5(random()::text) a from generate_series(1,300000)");

    type Run = (&'static str, fn(&Lab));
    let lanes: [&[Run]; 3] = [
        &[("good", good), ("default_database", default_database), ("damaged_files", damaged_files)],
        &[("wrong_contents", wrong_contents), ("busy_docker", busy_docker)],
        &[("locked_down", locked_down), ("database_dies", database_dies), ("killed", killed), ("hangs", hangs)],
    ];
    let failed: Vec<&str> = std::thread::scope(|s| {
        let l = &l;
        let running: Vec<_> = lanes.iter().map(|lane| s.spawn(move || {
            lane.iter().filter_map(|(name, case)| {
                let t = Instant::now();
                let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| case(l))).is_ok();
                eprintln!("{} {name} ({:.1}s)", if ok { "pass" } else { "FAIL" }, t.elapsed().as_secs_f32());
                (!ok).then_some(*name)
            }).collect::<Vec<_>>()
        })).collect();
        running.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    assert!(failed.is_empty(), "failed: {failed:?}");
}
