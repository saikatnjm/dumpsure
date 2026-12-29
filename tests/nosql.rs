//! Backups and restore tests of MongoDB and Redis, in throwaway containers with made-up data.
//! Run with: cargo test --test nosql -- --ignored
//! Other versions: DUMPSURE_TEST_REDIS=valkey/valkey:8 DUMPSURE_TEST_MONGO=mongo:7.0

use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::PathBuf,
    process::{Command, Output, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

const LABEL: &str = "dumpsure.dev-test=1";
const OURS: &str = "dumpsure.restore-test";

/// The version to test, which can be another one than usual.
fn image(name: &str, usual: &str) -> String {
    std::env::var(format!("DUMPSURE_TEST_{name}")).unwrap_or_else(|_| usual.into())
}

fn text(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

fn docker(args: &[&str]) -> String {
    let o = Command::new("docker").args(args).output().unwrap();
    assert!(o.status.success(), "docker {args:?}: {}", text(&o));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// With the characters that break careless quoting.
fn secret() -> String {
    format!("ro\"o't$x \\:{:x}", std::process::id().wrapping_mul(2_654_435_761))
}

struct Lab {
    dir: PathBuf,
    main: String,
    ending: &'static str,
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = Command::new("docker").args(["rm", "-fv", &self.main]).output();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Lab {
    fn new(name: &str, ending: &'static str, run: &[&str]) -> Lab {
        let id = format!("ds-{name}-{}", std::process::id());
        let l = Lab { dir: std::env::temp_dir().join(&id), main: id, ending };
        fs::create_dir_all(&l.dir).unwrap();
        docker(&[&["run", "-d", "--name", &l.main, "--label", LABEL, "--network", "none", "--cpus", "1", "--memory", "768m"], run].concat());
        l
    }

    fn inside(&self, script: &str) -> Output {
        Command::new("docker").args(["exec", "-e", &format!("PW={}", secret()), &self.main, "sh", "-c", script]).output().unwrap()
    }

    fn wait(&self, script: &str) {
        let end = Instant::now() + Duration::from_secs(60);
        while !self.inside(script).status.success() {
            assert!(Instant::now() < end, "did not start: {}", text(&Command::new("docker").args(["logs", "--tail", "9", &self.main]).output().unwrap()));
            sleep(Duration::from_millis(500));
        }
    }

    fn mongo(&self, db: &str, js: &str) -> String {
        let o = Command::new("docker").args(["exec", "-e", &format!("PW={}", secret()), &self.main, "mongosh", "--quiet", "--norc", "--nodb", "--eval",
            &format!("const s=connect('mongodb://127.0.0.1/');s.getSiblingDB('admin').auth('boss',process.env.PW);const db=s.getSiblingDB('{db}');{js}")]).output().unwrap();
        good(&o).trim().to_string()
    }

    fn redis(&self, commands: &str) -> String {
        let mut c = Command::new("docker").args(["exec", "-i", "-e", &format!("REDISCLI_AUTH={}", secret()), &self.main, "redis-cli"])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        c.stdin.take().unwrap().write_all(commands.as_bytes()).unwrap();
        let said = good(&c.wait_with_output().unwrap()).trim().to_string();
        assert!(!said.contains("ERR"), "{said}");
        said
    }

    fn cmd(&self, case: &str, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_dumpsure"));
        c.args(args).arg("--data").arg(self.dir.join(case).join("data"));
        c
    }

    fn backup(&self, case: &str, db: &str, more: &[&str]) -> Command {
        let mut c = self.cmd(case, &["backup", &self.main, db, "--to", self.dir.join(case).join("to").to_str().unwrap()]);
        c.args(more);
        c
    }

    fn files(&self, case: &str) -> Vec<PathBuf> {
        let Ok(all) = fs::read_dir(self.dir.join(case).join("to").join(&self.main)) else { return vec![] };
        let mut all: Vec<PathBuf> = all.map(|e| e.unwrap().path()).collect();
        all.sort();
        all
    }

    fn file(&self, case: &str) -> PathBuf {
        self.files(case).into_iter().rfind(|p| p.to_str().unwrap().ends_with(self.ending)).unwrap()
    }

    fn contents(&self, case: &str) -> Vec<u8> {
        let mut all = vec![];
        GzDecoder::new(fs::File::open(self.file(case)).unwrap()).read_to_end(&mut all).unwrap();
        all
    }

    fn details(&self, case: &str) -> serde_json::Value {
        serde_json::from_slice(&fs::read(format!("{}.json", self.file(case).display())).unwrap()).unwrap()
    }

    fn history(&self, case: &str) -> rusqlite::Connection {
        rusqlite::Connection::open(self.dir.join(case).join("data/dumpsure.db")).unwrap()
    }

    fn left(&self, case: &str) -> String {
        let owner: String = self.history(case).query_row("select value from settings where key='owner'", [], |r| r.get(0)).unwrap_or("none".into());
        let f = format!("label={OURS}={owner}");
        docker(&["ps", "-aq", "--filter", &f]) + &docker(&["volume", "ls", "-q", "--filter", &f])
    }

    fn test(&self, case: &str, db: &str) -> Output {
        let o = self.cmd(case, &["test", &self.main, db]).output().unwrap();
        assert_eq!(self.left(case), "", "left behind");
        o
    }

    /// Puts something else in place of the real backup with a matching checksum.
    fn swap(&self, case: &str, with: &[u8]) {
        let path = self.file(case);
        let mut z = GzEncoder::new(vec![], Compression::fast());
        z.write_all(with).unwrap();
        let bytes = z.finish().unwrap();
        let sha: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
        fs::write(&path, &bytes).unwrap();
        let mut m = self.details(case);
        m["sha256"] = sha.clone().into();
        m["size_bytes"] = bytes.len().into();
        fs::write(format!("{}.json", path.display()), m.to_string()).unwrap();
        self.history(case).execute("update backups set sha256=?,size=?", rusqlite::params![sha, bytes.len() as i64]).unwrap();
    }

    /// Our programs still at work inside the database's container, and files we left there.
    fn traces(&self) -> String {
        text(&self.inside("for p in /proc/[0-9]*; do grep -qsz ^DUMPSURE_RUN= $p/environ && tr '\\0' ' ' < $p/cmdline; done; ls -d /dev/shm/dumpsure* /tmp/dumpsure* /root/.mongodb 2>/dev/null; true"))
    }

    fn killed(&self, db: &str) {
        let mut c = self.backup("killed", db, &[]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let end = Instant::now() + Duration::from_secs(40);
        while !self.files("killed").iter().any(|f| f.to_str().unwrap().ends_with(".partial") && fs::metadata(f).is_ok_and(|m| m.len() > 100_000)) {
            assert!(Instant::now() < end, "never started copying");
            assert!(c.try_wait().unwrap().is_none(), "over too soon: {}", text(&self.cmd("killed", &["list"]).output().unwrap()));
            sleep(Duration::from_millis(5));
        }
        let programs = self.traces();
        assert!(programs.contains("mongodump") || programs.contains("--rdb"), "{programs}");
        assert!(!programs.contains(&secret()), "the password is in the arguments");
        c.kill().unwrap();
        c.wait().unwrap();
        assert!(text(&self.cmd("killed", &["list"]).output().unwrap()).contains("INTERRUPTED"));
        assert!(self.files("killed").is_empty(), "{:?}", self.files("killed"));
        let end = Instant::now() + Duration::from_secs(8);
        while !self.traces().is_empty() {
            assert!(Instant::now() < end, "still in the container: {}", self.traces());
            sleep(Duration::from_millis(200));
        }
        good(&self.backup("killed", db, &[]).output().unwrap());
        let secret = secret();
        for f in ["data/dumpsure.db", "data/dumpsure.db-wal"] {
            let bytes = fs::read(self.dir.join("killed").join(f)).unwrap_or_default();
            assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()), "the password is in {f}");
        }
    }

    fn secret_file(&self, name: &str, words: &str) -> String {
        let p = self.dir.join(format!("pw-{name}"));
        fs::write(&p, format!("{words}\n")).unwrap();
        p.to_str().unwrap().into()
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

#[test]
#[ignore = "needs Docker and the mongo:8.0 image"]
fn mongodb() {
    let image = &image("MONGO", "mongo:8.0");
    let l = Lab::new("mongo", ".archive.gz", &["-e", "MONGO_INITDB_ROOT_USERNAME=boss", "-e", &format!("MONGO_INITDB_ROOT_PASSWORD={}", secret()), image, "--wiredTigerCacheSizeGB", "0.25"]);
    l.wait("mongosh --quiet --norc --nodb --eval \"connect('mongodb://127.0.0.1/').getSiblingDB('admin').auth('boss',process.env.PW)\"");
    l.mongo("shop", "db.orders.insertMany([...Array(3000).keys()].map(i=>({i,t:'ভাষা `(5 documents)`',made:new Date(Date.now()-i*1000),n:NumberDecimal('1.10'),b:new BinData(0,'AP8n')})));\
        db.orders.createIndex({i:1},{unique:true});db.getCollection('odd (7 documents)').insertOne({a:1});db.createCollection('none');db.createCollection('capped',{capped:true,size:5000});db.capped.insertOne({a:1});\
        db.createView('v','orders',[]);db.createCollection('ts',{timeseries:{timeField:'t'}});db.ts.insertOne({t:new Date(),a:1});\
        db.createUser({user:'app',pwd:'app-made-up',roles:['readWrite']});\
        s.getSiblingDB('other').x.insertOne({a:1});s.getSiblingDB('other').createUser({user:'own',pwd:'own-made-up',roles:['read']});s.getSiblingDB('admin').createUser({user:'far',pwd:'far-made-up',roles:[{role:'read',db:'other'}]});\
        const b=s.getSiblingDB('big');for(let k=0;k<30;k++)b.b.insertMany([...Array(1000).keys()].map(i=>({k,t:Array.from({length:40},()=>Math.random().toString(36)).join('')})))");
    let state = || l.mongo("shop", "print(JSON.stringify([db.runCommand({dbHash:1}).collections,s.getSiblingDB('admin').runCommand({listDatabases:1,nameOnly:true}).databases,db.getUsers().users.length]))");
    let before = state();

    // Everything there comes back.
    let o = good(&l.backup("hard", "shop", &[]).output().unwrap());
    assert!(o.contains("5 collections, 3,003 documents") && !o.contains("Warning"), "{o}");
    assert!(good(&l.test("hard", "shop")).contains("5 collections and 3,003 documents match."));
    assert_eq!(state(), before, "the live database changed");
    assert_eq!(l.traces(), "", "left in the container");

    // Damage that keeps the checksum right.
    let whole = l.contents("hard");
    l.mongo("shop", "db.orders.deleteOne({i:5})");
    good(&l.backup("less", "shop", &[]).output().unwrap());
    l.swap("hard", &l.contents("less"));
    fails(&l.test("hard", "shop"), "The collection orders has 2,999 documents, but should have 3,000 documents.");
    l.swap("hard", &whole[..whole.len() / 2]);
    fails(&l.test("hard", "shop"), "What to do");

    // Logins.
    let (wrong, app, far) = (l.secret_file("wrong", "nope"), l.secret_file("app", "app-made-up"), l.secret_file("far", "far-made-up"));
    fails(&l.backup("logins", "shop", &["--password-file", &wrong]).output().unwrap(), "refused the user name or password");
    fails(&l.backup("logins", "shop", &["--user", "far", "--password-file", &far]).output().unwrap(), "may not read everything");
    fails(&l.backup("logins", "shpo", &[]).output().unwrap(), "has no collections");
    assert!(l.files("logins").is_empty());
    // An app's own user may not read time series, so that would not be everything.
    fails(&l.backup("logins", "shop", &["--user", "app", "--password-file", &app]).output().unwrap(), "may not read everything");
    // A user can belong to the whole server or to one database.
    good(&l.backup("far", "other", &["--user", "far", "--password-file", &far]).output().unwrap());
    let own = l.secret_file("own", "own-made-up");
    good(&l.backup("own", "other", &["--user", "own", "--password-file", &own]).output().unwrap());
    let found = good(&l.cmd("own", &["find", &l.main]).output().unwrap());
    assert!(found.ends_with("big\nother\nshop\n"), "{found}");

    l.killed("big");

    // A server without any login.
    let open = Lab::new("mongo-open", ".archive.gz", &[image, "--wiredTigerCacheSizeGB", "0.25"]);
    open.wait("mongosh --quiet --norc shop --eval 'db.a.insertOne({a:1})'");
    good(&open.backup("open", "shop", &[]).output().unwrap());
    drop(open);

    // An app that writes all the time.
    let mut writer = Command::new("docker").args(["exec", "-e", &format!("PW={}", secret()), &l.main, "mongosh", "--quiet", "--norc", "--nodb", "--eval",
        "const s=connect('mongodb://127.0.0.1/');s.getSiblingDB('admin').auth('boss',process.env.PW);const e=Date.now()+180000,o=s.getSiblingDB('other');while(Date.now()<e&&!o.stop.findOne())for(let k=0;k<50;k++)s.getSiblingDB('shop').orders.insertOne({i:Math.random()})"])
        .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    sleep(Duration::from_secs(2));
    let o = l.backup("busy", "shop", &[]).output().unwrap();
    let early = writer.try_wait().unwrap().is_some();
    l.mongo("other", "db.stop.insertOne({a:1})");
    let said = good(&writer.wait_with_output().unwrap());
    assert!(!early, "the writer had already stopped: {said}");
    good(&o);
    good(&l.test("busy", "shop"));
}

#[test]
#[ignore = "needs Docker and the redis:7 image"]
fn redis() {
    let image = &image("REDIS", "redis:7");
    let valkey = image.contains("valkey");
    let l = Lab::new("redis", ".rdb.gz", &[image, "redis-server", "--databases", "20", "--enable-debug-command", "yes", "--requirepass", &secret()]);
    l.wait("REDISCLI_AUTH=\"$PW\" redis-cli ping | grep -q PONG");
    let login = l.secret_file("login", &secret());
    let login = ["--password-file", login.as_str()];
    fails(&l.backup("logins", "all keys", &[]).output().unwrap(), "refused the user name or password");
    fails(&l.backup("logins", "all keys", &login).output().unwrap(), "holds no keys");

    // Every type of value, small and large, as each is stored in its own way.
    let many = |f: &dyn Fn(u32) -> String| (0..700).map(f).collect::<Vec<_>>().join(" ");
    let long = "y".repeat(100);
    let mut all = format!("set s 1\nset text \"{}\"\nset number 12345678901\nset soon x px 6000\nset later x ex 90000\nset nx \"\\xff\\x00\\n\"\n", "abc ".repeat(9000));
    for (name, n) in [("small", 3), ("large", 700)] {
        let take = |s: String, per: usize| s.split(' ').take(n * per).collect::<Vec<_>>().join(" ");
        all += &format!("rpush l{name} {}\n", take(many(&|i| format!("{long}{i}")), 1));
        all += &format!("sadd i{name} {}\nsadd s{name} {}\n", take(many(&|i| i.to_string()), 1), take(many(&|i| format!("m{i}")), 1));
        all += &format!("zadd z{name} {}\n", take(many(&|i| format!("{i}.5 m{i}")), 2));
        all += &format!("hset h{name} {}\nhset e{name} {}\nhexpire e{name} 5000 fields 2 f0 f1\n", take(many(&|i| format!("f{i} v{i}")), 2), take(many(&|i| format!("f{i} v{i}")), 2));
    }
    if valkey {
        // Valkey 8 has no end time for a single field.
        all = all.lines().filter(|l| !l.starts_with("hexpire")).map(|l| format!("{l}\n")).collect();
    }
    // Redis 8 brings types of its own, which are stored by add-ons.
    let own = l.inside("REDISCLI_AUTH=\"$PW\" redis-cli module list | grep -q ReJSON").status.success();
    if own {
        all += "json.set doc $ '{\"a\":[1,2,{\"b\":null}]}'\nbf.add bloom a\ncf.add cuckoo a\ntopk.reserve top 5\ncms.initbydim cms 100 5\ntdigest.create td\n\
            ts.create temp labels room a\nts.add temp 1000 21.5\nvadd vec values 3 0.1 0.2 0.3 thing\nft.create idx on hash prefix 1 h schema f0 text\n";
        // Newer types of 8.12: arrays, end times in sets, compressed bitmaps, shared field names, and streams that notice repeats.
        all += "arset ar 0 5 x\narset ar 9 1.5\narset ar 5000000 a-much-longer-text-than-the-others\narinsert ar2 x\n\
            sadd xs a b\nsexpire xs 5000 members 1 a\nsadd xl m0 m1\nconfig set set-max-listpack-entries 1\nsadd xl m2\nsexpire xl 5000 members 1 m1\n\
            config set bitmap-default-roaring yes\nsetbit roar 400000000 1\nxadd idem * a 1\nxadd idem idmp p1 i9 * a 1\nxgroup create idem g 0\nxreadgroup group g al count 9 streams idem >\n\
            config set hash-min-template-entries 1\nconfig set hash-max-template-entries 100\nhset tm1 name a age 1\nhset tm2 name b age 2\n";
        all += &format!("hset tm3 name {long} age 3\nhset tm4 name {long} age 4\n");
    }
    let keys = if own { 41 } else { 23 };
    all += "geoadd geo 90.4 23.8 dhaka\npfadd hll a b c\nsetbit bits 70000 1\n";
    all += &(0..300).map(|i| format!("xadd stream * a {i}\n")).collect::<String>();
    all += "xgroup create stream g 0\nxreadgroup group g alice count 9 streams stream >\nxgroup create stream g2 $\n";
    all += "select 19\nset other 1\nfunction load \"#!lua name=lib\\nredis.register_function('f', function() return 1 end)\"\n";
    l.redis(&all);
    let state = || l.redis("debug digest\ndbsize\nselect 19\ndbsize\nconfig get save\nconfig get dir");
    let o = good(&l.backup("hard", "all keys", &login).output().unwrap());
    assert!(o.contains(&format!("2 databases, {keys} keys")) && !o.contains("Warning"), "{o}");
    // One of them expires in the meantime, which is not a loss.
    sleep(Duration::from_secs(6));
    let before = state();
    assert!(good(&l.test("hard", "all keys")).contains(&format!("2 databases and {keys} keys match.")));
    assert_eq!(state(), before, "the live database changed");
    assert_eq!(l.traces(), "", "left in the container");

    let whole = l.contents("hard");
    l.redis("del geo");
    good(&l.backup("less", "all keys", &login).output().unwrap());
    l.swap("hard", &l.contents("less"));
    fails(&l.test("hard", "all keys"), &format!("The database 0 has {} keys, but should have {} keys.", keys - 3, keys - 1));
    l.swap("hard", &whole[..whole.len() / 2]);
    fails(&l.test("hard", "all keys"), "The backup did not restore.");
    let mut changed = whole.clone();
    let spot = whole.windows(8).position(|w| w == b"abc abc ").unwrap_or(whole.len() / 2);
    changed[spot] ^= 1;
    l.swap("hard", &changed);
    fails(&l.test("hard", "all keys"), "The backup did not restore.");

    // Logins.
    let wrong = l.secret_file("wrong", "nope");
    fails(&l.backup("logins", "all keys", &["--password-file", &wrong]).output().unwrap(), "refused the user name or password");
    fails(&l.backup("logins", "0", &login).output().unwrap(), "as a whole");
    l.redis("acl setuser weak on >weak-made-up ~* +info +ping\nacl setuser copy on >copy-made-up ~* +info +ping +sync +psync +replconf");
    let (weak, copy) = (l.secret_file("weak", "weak-made-up"), l.secret_file("copy", "copy-made-up"));
    fails(&l.backup("logins", "all keys", &["--user", "weak", "--password-file", &weak]).output().unwrap(), "may not read everything");
    assert!(l.files("logins").is_empty());
    good(&l.backup("copy", "all keys", &["--user", "copy", "--password-file", &copy]).output().unwrap());

    // An app that writes all the time.
    let mut writer = Command::new("docker").args(["exec", "-e", &format!("REDISCLI_AUTH={}", secret()), &l.main, "redis-benchmark", "-t", "set", "-n", "100000000", "-r", "100000", "-d", "300", "-c", "5", "-q", "-a", &secret()])
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    sleep(Duration::from_secs(2));
    good(&l.backup("busy", "all keys", &login).output().unwrap());
    assert!(writer.try_wait().unwrap().is_none(), "the writer had already stopped");
    let _ = l.inside("pkill redis-benchmar || kill $(grep -ls redis-benchmark /proc/[0-9]*/comm | cut -d/ -f3)");
    let _ = writer.wait();
    good(&l.test("busy", "all keys"));

    // Now it is large enough to catch in the middle. The image's own variable holds the password.
    drop(l);
    let l = Lab::new("redis", ".rdb.gz", &["-e", &format!("REDIS_PASSWORD={}", secret()), image, "redis-server", "--enable-debug-command", "yes", "--requirepass", &secret()]);
    l.wait("REDISCLI_AUTH=\"$PW\" redis-cli ping | grep -q PONG");
    l.redis("debug populate 400000 key 300");
    l.killed("all keys");
    good(&l.test("killed", "all keys"));
}
