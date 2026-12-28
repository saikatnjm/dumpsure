//! Tests against real, throwaway PostgreSQL containers holding fake data.
//! Run with: cargo test -- --ignored

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

const BIN: &str = env!("CARGO_BIN_EXE_dumpsure");
const LABEL: &str = "dumpsure.dev-test=1";

fn text(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

fn docker(args: &[&str]) -> String {
    let o = Command::new("docker").args(args).output().unwrap();
    assert!(o.status.success(), "docker {args:?}: {}", text(&o));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// Made up at run time, so finding it anywhere is a real leak.
fn secret() -> String {
    format!("pw-{:x}-{:x}", std::process::id(), std::process::id().wrapping_mul(2_654_435_761))
}

/// Removes our containers and files, whether the tests pass or not.
struct Lab {
    dir: PathBuf,
    id: String,
}

impl Drop for Lab {
    fn drop(&mut self) {
        for n in ["main", "stop", "pass", "again"] {
            let _ = Command::new("docker").args(["rm", "-fv", &self.name(n)]).output();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Lab {
    fn name(&self, n: &str) -> String {
        format!("ds-test-{}-{n}", self.id)
    }

    fn start(&self, n: &str, env: &[&str]) {
        let name = self.name(n);
        let mut a = vec!["run", "-d", "--name", &name, "--label", LABEL, "--network", "none", "--cpus", "1", "--memory", "512m"];
        for e in env {
            a.extend(["-e", e]);
        }
        a.push("postgres:15");
        docker(&a);
    }

    fn ready(&self, n: &str) {
        let end = Instant::now() + Duration::from_secs(60);
        // Port 5432 on 127.0.0.1 opens only after the first-run setup is over.
        while !Command::new("docker")
            .args(["exec", &self.name(n), "pg_isready", "-qh", "127.0.0.1"])
            .status().unwrap().success()
        {
            assert!(Instant::now() < end, "{n} did not start");
            sleep(Duration::from_millis(300));
        }
    }

    fn sql(&self, n: &str, db: &str, sql: &str) -> String {
        docker(&["exec", &self.name(n), "psql", "-XqAtU", "postgres", "-v", "ON_ERROR_STOP=1", "-d", db, "-c", sql])
    }

    fn cmd(&self, case: &str, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.args(args).arg("--data").arg(self.dir.join(case).join("data"));
        c
    }

    fn backup(&self, case: &str, n: &str, db: &str, more: &[&str]) -> Command {
        let to = self.dir.join(case).join("to");
        let name = self.name(n);
        let mut a = vec!["backup", name.as_str(), db, "--to", to.to_str().unwrap()];
        a.extend(more);
        self.cmd(case, &a)
    }

    fn files(&self, case: &str, n: &str) -> Vec<PathBuf> {
        let d = self.dir.join(case).join("to").join(self.name(n));
        let mut v: Vec<_> = fs::read_dir(d).map(|r| r.map(|e| e.unwrap().path()).collect()).unwrap_or_default();
        v.sort();
        v
    }

    fn list(&self, case: &str) -> String {
        text(&self.cmd(case, &["list"]).output().unwrap())
    }

    /// Starts a backup and returns once data is flowing into the partial file.
    fn midway(&self, case: &str, n: &str, db: &str) -> std::process::Child {
        let child = self.backup(case, n, db, &[]).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
        let end = Instant::now() + Duration::from_secs(40);
        while !self.files(case, n).iter().any(|f| is(f, "partial") && fs::metadata(f).is_ok_and(|m| m.len() > 500_000)) {
            assert!(Instant::now() < end, "{case}: dump did not start");
            sleep(Duration::from_millis(10));
        }
        child
    }

    fn ours(&self, n: &str, db: &str) -> String {
        self.sql(n, "postgres", &format!("select count(*) from pg_stat_activity where application_name like 'dumpsure-%' and datname='{db}'"))
    }
}

fn is(f: &Path, ext: &str) -> bool {
    f.extension().is_some_and(|e| e == ext)
}

fn fails(o: &Output, words: &str) {
    let t = text(o);
    assert!(!o.status.success(), "should have failed: {t}");
    assert!(t.contains(words), "expected \"{words}\" in: {t}");
    assert!(t.contains("What to do:"), "no advice in: {t}");
}

fn works(o: &Output) {
    assert!(o.status.success(), "{}", text(o));
}

const SHOP: &str = r#"
create table orders(id serial primary key, note text);
insert into orders(note) select md5(g::text) from generate_series(1,5000) g;
create table "we""ird :name \ 'x" (a int); insert into "we""ird :name \ 'x" values (1),(2);
create table nothing(a int);
create schema "Other"; create table "Other".t(a int); insert into "Other".t values (7);
create table part(a int) partition by range(a);
create table part1 partition of part for values from (0) to (10); insert into part values (1),(2),(3);
create table base(a int); create table kid() inherits (base); insert into base values (1); insert into kid values (2),(3);
"#;

fn good_backup(l: &Lab) {
    let state = || {
        let c = l.name("main");
        docker(&["inspect", "--format", "{{.State.StartedAt}} {{.RestartCount}} {{.State.Pid}}", &c])
            + &l.sql("main", "shop", "select md5(string_agg(o::text,'' order by id)) from orders o")
            + &l.sql("main", "shop", "select n_tup_ins+n_tup_upd+n_tup_del from pg_stat_database d, pg_stat_user_tables where relname='orders' and datname='shop'")
    };
    let before = state();
    works(&l.backup("good", "main", "shop", &[]).output().unwrap());
    works(&l.backup("good", "main", "shop", &[]).output().unwrap());
    assert_eq!(before, state(), "the source changed");

    let f = l.files("good", "main");
    assert_eq!(f.len(), 6, "two whole backups expected: {f:?}");
    let dir = f[0].parent().unwrap();
    for s in f.iter().filter(|f| is(f, "sha256")) {
        works(&Command::new("sha256sum").arg("-c").arg(s).current_dir(dir).output().unwrap());
    }
    let m: serde_json::Value = serde_json::from_slice(&fs::read(f.iter().find(|f| is(f, "json")).unwrap()).unwrap()).unwrap();
    let tables = m["tables"].as_array().unwrap();
    assert_eq!(tables.len(), 8);
    assert_eq!(m["row_counts"], "exact");

    // Restore by hand, without Dumpsure, and compare every table.
    l.sql("again", "postgres", "create database back");
    let dump = fs::File::open(f.iter().find(|f| is(f, "dump")).unwrap()).unwrap();
    works(&Command::new("docker")
        .args(["exec", "-i", &l.name("again"), "pg_restore", "-U", "postgres", "--no-owner", "--exit-on-error", "-d", "back"])
        .stdin(dump).output().unwrap());
    for t in tables {
        let q = |k: &str| format!("\"{}\"", t[k].as_str().unwrap().replace('"', "\"\""));
        let n = l.sql("again", "back", &format!("select count(*) from only {}.{}", q("schema"), q("name")));
        assert_eq!(n, t["rows"].to_string(), "{t}");
    }
}

fn counts_match_while_rows_arrive(l: &Lab) {
    let c = l.name("main");
    let mut writer = Command::new("docker")
        .args(["exec", &c, "sh", "-c", "for i in $(seq 400); do echo 'insert into live select generate_series(1,50);'; done | psql -qU postgres -d busy"])
        .spawn().unwrap();
    while l.sql("main", "busy", "select count(*)>200 from live") != "t" {}
    works(&l.backup("busy", "main", "busy", &[]).output().unwrap());
    writer.wait().unwrap();
    let f = l.files("busy", "main");
    let m: serde_json::Value = serde_json::from_slice(&fs::read(f.iter().find(|f| is(f, "json")).unwrap()).unwrap()).unwrap();
    l.sql("again", "postgres", "create database busy");
    works(&Command::new("docker")
        .args(["exec", "-i", &l.name("again"), "pg_restore", "-U", "postgres", "--exit-on-error", "-d", "busy"])
        .stdin(fs::File::open(f.iter().find(|f| is(f, "dump")).unwrap()).unwrap()).output().unwrap());
    let restored = l.sql("again", "busy", "select count(*) from live");
    assert_eq!(restored, m["tables"][0]["rows"].to_string());
}

fn passwords(l: &Lab) {
    fs::create_dir_all(l.dir.join("pass")).unwrap();
    let (right, wrong) = (l.dir.join("pass/right"), l.dir.join("pass/wrong"));
    fs::write(&right, format!("{}\n", secret())).unwrap();
    fs::write(&wrong, "nope-nope\n").unwrap();
    fails(&l.backup("pass", "pass", "postgres", &[]).output().unwrap(), "refused the user name or password");
    let o = l.backup("pass", "pass", "postgres", &["--password-file", wrong.to_str().unwrap()]).output().unwrap();
    fails(&o, "refused the user name or password");
    assert!(!text(&o).contains("nope-nope"));
    assert!(l.files("pass", "pass").is_empty());

    let run = l.backup("pass", "pass", "postgres", &["--password-file", right.to_str().unwrap()])
        .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut seen = String::new();
    for _ in 0..15 {
        seen += &text(&Command::new("ps").args(["-eo", "args"]).output().unwrap());
        sleep(Duration::from_millis(40));
    }
    let o = run.wait_with_output().unwrap();
    works(&o);
    assert!(!seen.contains(&secret()), "password in process arguments");
    assert!(!text(&o).contains(&secret()), "password in output");
    let mut kept = fs::read(l.dir.join("pass/data/dumpsure.db")).unwrap();
    for f in l.files("pass", "pass") {
        kept.extend(fs::read(f).unwrap());
    }
    assert!(!String::from_utf8_lossy(&kept).contains(&secret()), "password was stored");
}

fn wrong_places(l: &Lab) {
    fails(&l.backup("wrong", "main", "empty", &[]).output().unwrap(), "has no tables");
    fails(&l.backup("wrong", "main", "nosuch", &[]).output().unwrap(), "does not exist");
    fails(&l.backup("wrong", "missing", "shop", &[]).output().unwrap(), "No running PostgreSQL container");
    fails(&l.backup("wrong", "main", "shop", &["--keep-free", "99999999"]).output().unwrap(), "Not enough disk space");
    assert!(l.files("wrong", "main").is_empty());
    assert_eq!(l.list("wrong").matches("FAILED").count(), 3);
    let o = l.backup("wrong", "main", "hollow", &[]).output().unwrap();
    works(&o);
    assert!(text(&o).contains("Every table is empty"), "{}", text(&o));
}

/// The first backup is tiny, so the early space check passes and the disk
/// really does fill up while the second one is being written.
fn full_disk(l: &Lab) {
    works(&l.backup("full", "main", "grow", &[]).output().unwrap());
    l.sql("main", "grow", "insert into g select md5(random()::text)||md5(random()::text)||md5(random()::text) from generate_series(1,250000)");
    let small = l.dir.join("full/small");
    fs::create_dir_all(&small).unwrap();
    for (keep, words) in [("0", "The disk is full"), ("3", "Not enough disk space")] {
        let o = Command::new("unshare")
            .args(["-rm", "sh", "-c", r#"mount -t tmpfs -o size=12m t "$1" && "$2" backup "$3" grow --to "$1" --data "$4" --keep-free "$5"; c=$?; find "$1" -type f | sed "s/^/LEFT /"; exit $c"#, "sh"])
            .arg(&small).arg(BIN).arg(l.name("main")).arg(l.dir.join("full/data")).arg(keep)
            .output().unwrap();
        fails(&o, words);
        assert!(!text(&o).contains("LEFT "), "files left behind: {}", text(&o));
    }
    assert_eq!(l.list("full").matches("FAILED").count(), 2);
    assert_eq!(l.ours("main", "grow"), "0");
}

fn killed_midway(l: &Lab) {
    let mut child = l.midway("kill", "main", "big");
    fails(&l.backup("kill", "main", "big", &[]).output().unwrap(), "already running");
    assert!(l.list("kill").contains("running now"));
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(!l.files("kill", "main").iter().any(|f| is(f, "dump")), "a partial file looks finished");
    let after = l.list("kill");
    assert!(after.contains("INTERRUPTED") && !after.contains("saved"), "{after}");
    assert!(l.files("kill", "main").is_empty(), "partial files were left");
    let end = Instant::now() + Duration::from_secs(10);
    while l.ours("main", "big") != "0" {
        assert!(Instant::now() < end, "sessions left in the source database");
        sleep(Duration::from_millis(200));
    }
}

fn dump_dies_midway(l: &Lab) {
    let child = l.midway("dies", "main", "big2");
    l.sql("main", "postgres", "select pg_terminate_backend(pid) from pg_stat_activity where application_name like 'dumpsure-%' and datname='big2'");
    fails(&child.wait_with_output().unwrap(), "Problem:");
    assert!(l.files("dies", "main").is_empty());
}

fn container_stops_midway(l: &Lab) {
    let child = l.midway("stop", "stop", "big");
    docker(&["kill", &l.name("stop")]);
    fails(&child.wait_with_output().unwrap(), "Problem:");
    assert!(l.files("stop", "stop").is_empty());
    assert!(l.list("stop").contains("FAILED"));
}

#[test]
#[ignore = "needs Docker and the postgres:15 image"]
fn real_containers() {
    let id = std::process::id().to_string();
    let l = Lab { dir: std::env::temp_dir().join(format!("ds-test-{id}")), id };
    fs::create_dir_all(&l.dir).unwrap();
    let trust = ["POSTGRES_HOST_AUTH_METHOD=trust"];
    std::thread::scope(|s| {
        for n in ["main", "stop", "again"] {
            let l = &l;
            s.spawn(move || l.start(n, &trust));
        }
        l.start("pass", &[&format!("POSTGRES_PASSWORD={}", secret()), "POSTGRES_INITDB_ARGS=--auth-local=scram-sha-256"]);
    });
    for n in ["main", "stop", "again", "pass"] {
        l.ready(n);
    }
    docker(&["exec", "-e", &format!("PGPASSWORD={}", secret()), &l.name("pass"), "psql", "-qU", "postgres", "-c", "create table t as select 1 a"]);
    for d in ["shop", "busy", "empty", "hollow", "grow", "big", "big2"] {
        l.sql("main", "postgres", &format!("create database {d}"));
    }
    l.sql("stop", "postgres", "create database big");
    l.sql("main", "shop", SHOP);
    l.sql("main", "busy", "create table live(a int)");
    l.sql("main", "hollow", "create table t(a int)");
    l.sql("main", "grow", "create table g(a text); insert into g values ('x')");
    let big = "create table b as select md5(random()::text)||md5(random()::text)||md5(random()::text) a from generate_series(1,250000)";
    std::thread::scope(|s| {
        s.spawn(|| l.sql("stop", "big", big));
        l.sql("main", "big", big);
        l.sql("main", "big2", big);
    });

    type Case = (&'static str, fn(&Lab));
    let lanes: [&[Case]; 2] = [
        &[("good_backup", good_backup), ("passwords", passwords), ("wrong_places", wrong_places), ("dump_dies_midway", dump_dies_midway)],
        &[("counts_match_while_rows_arrive", counts_match_while_rows_arrive), ("full_disk", full_disk), ("killed_midway", killed_midway), ("container_stops_midway", container_stops_midway)],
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
