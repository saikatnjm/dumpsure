//! History, kept in one small SQLite file.

use crate::{
    alerts::Channels,
    db::Kind,
    place::Bucket,
    plan::Plan,
    util::{file_problem, now, problem, Problem, Res},
};
use rusqlite::{params, Connection, Row};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    os::{fd::AsRawFd, unix::fs::DirBuilderExt},
    path::{Path, PathBuf},
};

pub struct Store {
    db: Connection,
    dir: PathBuf,
}

/// Held while a backup runs, so two never run at once.
pub struct Lock(#[allow(dead_code)] File);

#[derive(Debug, Clone)]
pub struct Backup {
    pub id: i64,
    pub container: String,
    pub database: String,
    pub user: Option<String>,
    pub file: String,
    pub status: String,
    pub started: i64,
    pub size: i64,
    pub tables: i64,
    pub rows: i64,
    pub warning: Option<String>,
    pub error: Option<String>,
    pub sha256: Option<String>,
    /// 0 kept, 1 being removed, 2 removed because it was old.
    pub removed: i64,
    pub version: Option<String>,
    pub kind: Kind,
}

pub struct Alert {
    pub id: i64,
    pub kind: String,
    pub title: String,
    pub body: String,
    pub tries: i64,
    /// Where it already arrived.
    pub done: i64,
}

/// A database the user asked us to look after.
#[derive(Debug, Clone)]
pub struct Protected {
    pub id: i64,
    pub container: String,
    pub database: String,
    pub user: Option<String>,
    pub folder: String,
    pub fresh: Option<Fresh>,
    pub added: i64,
    pub kind: Kind,
}

impl Protected {
    /// What people call it. Redis has one backup of everything, so its container says more.
    pub fn label(&self) -> &str {
        if self.kind == Kind::Redis { &self.container } else { &self.database }
    }
}

/// "The newest row in this table should be at most this many hours older than the backup."
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Fresh {
    pub schema: String,
    pub table: String,
    pub column: String,
    pub hours: i64,
}

/// One restore test, with the backup it tried.
#[derive(Debug, Clone)]
pub struct Test {
    pub status: String,
    pub started: i64,
    pub finished: i64,
    pub note: Option<String>,
    pub error: Option<String>,
    pub backup: i64,
    pub backup_started: i64,
    pub backup_file: String,
}

fn read_test(r: &Row) -> rusqlite::Result<Test> {
    Ok(Test {
        status: r.get(0)?, started: r.get(1)?, finished: r.get(2)?, note: r.get(3)?, error: r.get(4)?,
        backup: r.get(5)?, backup_started: r.get(6)?, backup_file: r.get(7)?,
    })
}

fn read_protected(r: &Row) -> rusqlite::Result<Protected> {
    Ok(Protected { id: r.get(0)?, container: r.get(1)?, database: r.get(2)?, user: r.get(3)?, folder: r.get(4)?,
        fresh: r.get::<_, Option<String>>(5)?.and_then(|f| serde_json::from_str(&f).ok()), added: r.get(6)?, kind: Kind::from_id(&r.get::<_, String>(7)?) })
}

const COLS: &str = "id,container,db,user,file,status,started,size,tables,rows,warning,error,sha256,removed,version,kind";

fn read(r: &Row) -> rusqlite::Result<Backup> {
    Ok(Backup {
        id: r.get(0)?,
        container: r.get(1)?,
        database: r.get(2)?,
        user: r.get(3)?,
        file: r.get(4)?,
        status: r.get(5)?,
        started: r.get(6)?,
        size: r.get(7)?,
        tables: r.get(8)?,
        rows: r.get(9)?,
        warning: r.get(10)?,
        error: r.get(11)?,
        sha256: r.get(12)?,
        removed: r.get(13)?,
        version: r.get(14)?,
        kind: Kind::from_id(&r.get::<_, String>(15)?),
    })
}

fn bad(e: rusqlite::Error) -> Problem {
    problem(
        format!("Could not use Dumpsure's history file: {e}."),
        "Check free disk space and the permissions of the data folder.",
    )
}

pub struct Good {
    pub finished: i64,
    pub size: i64,
    pub sha256: String,
    pub tables: i64,
    pub rows: i64,
    pub warning: Option<String>,
    pub version: String,
}

impl Store {
    pub fn open(dir: &Path) -> Res<Store> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| file_problem("create", dir, &e))?;
        let db = Connection::open(dir.join("dumpsure.db")).map_err(bad)?;
        db.busy_timeout(std::time::Duration::from_secs(10)).map_err(bad)?;
        db.execute_batch(
            "create table if not exists backups(
               id integer primary key, container text not null, db text not null, user text,
               file text not null,
               status text not null check(status in ('running','ok','failed','interrupted')),
               started integer not null, finished integer, size integer not null default 0,
               sha256 text, tables integer not null default 0, rows integer not null default 0,
               warning text, error text);
             create table if not exists databases(
               id integer primary key, container text not null, db text not null, user text,
               folder text not null, unique(container,db));
             create table if not exists settings(key text primary key, value text not null);
             create table if not exists sessions(token text primary key, expires integer not null);
             create index if not exists backups_by_db on backups(container,db,id);
             create table if not exists tests(
               id integer primary key, backup integer not null references backups(id),
               status text not null check(status in ('running','ok','failed','interrupted')),
               started integer not null, finished integer, note text, error text);
             create table if not exists alerts(
               id integer primary key, at integer not null, kind text not null, title text not null, body text not null,
               status text not null default 'waiting' check(status in ('waiting','sent','gave up')),
               tries integer not null default 0, next_try integer not null default 0, done integer not null default 0, error text);
             create index if not exists tests_by_backup on tests(backup,id);",
        )
        .map_err(bad)?;
        for (table, column, kind) in [
            ("databases", "fresh", "text"),
            ("databases", "added", "integer not null default 0"),
            ("backups", "removed", "integer not null default 0"),
            ("backups", "version", "text"),
            ("databases", "kind", "text not null default 'postgresql'"),
            ("backups", "kind", "text not null default 'postgresql'"),
        ] {
            let has: bool = db
                .query_row("select exists(select 1 from pragma_table_info(?) where name=?)", [table, column], |r| r.get(0))
                .map_err(bad)?;
            if !has {
                db.execute_batch(&format!("alter table {table} add column {column} {kind}")).map_err(bad)?;
            }
        }
        db.execute_batch("pragma user_version=5").map_err(bad)?;
        Ok(Store { db, dir: dir.into() })
    }

    /// None when another Dumpsure is busy. The system frees it if we are killed.
    pub fn lock(&self) -> Res<Option<Lock>> {
        let path = self.dir.join("lock");
        let f = File::create(&path).map_err(|e| file_problem("create", &path, &e))?;
        // SAFETY: the descriptor belongs to `f`, which is open.
        let got = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
        Ok(got.then_some(Lock(f)))
    }

    pub fn begin(&self, kind: Kind, container: &str, db: &str, user: Option<&str>, file: &Path, started: i64) -> Res<i64> {
        self.db
            .execute(
                "insert into backups(container,db,user,file,status,started,kind) values(?,?,?,?,'running',?,?)",
                params![container, db, user, file.to_string_lossy(), started, kind.id()],
            )
            .map_err(bad)?;
        Ok(self.db.last_insert_rowid())
    }

    pub fn good(&self, id: i64, g: &Good) -> Res<()> {
        self.db
            .execute(
                "update backups set status='ok',finished=?,size=?,sha256=?,tables=?,rows=?,warning=?,version=? where id=?",
                params![g.finished, g.size, g.sha256, g.tables, g.rows, g.warning, g.version, id],
            )
            .map_err(bad)?;
        Ok(())
    }

    pub fn failed(&self, id: i64, status: &str, finished: i64, why: &Problem) -> Res<()> {
        self.db
            .execute(
                "update backups set status=?,finished=?,error=? where id=?",
                params![status, finished, why.to_string(), id],
            )
            .map_err(bad)?;
        Ok(())
    }

    fn select(&self, rest: &str, p: impl rusqlite::Params) -> Res<Vec<Backup>> {
        let mut q = self.db.prepare(&format!("select {COLS} from backups {rest}")).map_err(bad)?;
        let rows = q.query_map(p, read).map_err(bad)?.collect::<Result<_, _>>();
        rows.map_err(bad)
    }

    pub fn recent(&self) -> Res<Vec<Backup>> {
        self.select("order by id desc limit 20", [])
    }

    pub fn unfinished(&self) -> Res<Vec<Backup>> {
        self.select("where status='running'", [])
    }

    pub fn last_good(&self, container: &str, db: &str) -> Res<Option<Backup>> {
        let q = "where status='ok' and removed=0 and container=? and db=? order by id desc limit 1";
        Ok(self.select(q, [container, db])?.pop())
    }

    pub fn last_try(&self, container: &str, db: &str) -> Res<Option<Backup>> {
        Ok(self.select("where container=? and db=? order by id desc limit 1", [container, db])?.pop())
    }

    pub fn databases(&self) -> Res<Vec<Protected>> {
        let mut q = self
            .db
            .prepare("select id,container,db,user,folder,fresh,added,kind from databases order by db,container")
            .map_err(bad)?;
        let rows = q.query_map([], read_protected).map_err(bad)?.collect::<Result<_, _>>();
        rows.map_err(bad)
    }

    pub fn database(&self, id: i64) -> Res<Option<Protected>> {
        Ok(self.databases()?.into_iter().find(|d| d.id == id))
    }

    /// Adds a database, or changes how an already protected one is backed up.
    pub fn protect(&self, kind: Kind, container: &str, db: &str, user: Option<&str>, folder: &str) -> Res<i64> {
        self.db
            .query_row(
                "insert into databases(container,db,user,folder,added,kind) values(?,?,?,?,?,?)
                 on conflict(container,db) do update set user=excluded.user,folder=excluded.folder,kind=excluded.kind
                 returning id",
                params![container, db, user, folder, now(), kind.id()],
                |r| r.get(0),
            )
            .map_err(bad)
    }

    pub fn set_fresh(&self, id: i64, fresh: Option<&Fresh>) -> Res<()> {
        let text = fresh.map(|f| serde_json::to_string(f).expect("plain data"));
        self.db.execute("update databases set fresh=? where id=?", params![text, id]).map_err(bad).map(|_| ())
    }

    pub fn begin_test(&self, backup: i64, started: i64) -> Res<i64> {
        self.db
            .execute("insert into tests(backup,status,started) values(?,'running',?)", [backup, started])
            .map_err(bad)?;
        Ok(self.db.last_insert_rowid())
    }

    pub fn end_test(&self, id: i64, status: &str, note: Option<&str>, error: Option<&Problem>) -> Res<()> {
        self.db
            .execute(
                "update tests set status=?,finished=?,note=?,error=? where id=?",
                params![status, now(), note, error.map(|e| e.to_string()), id],
            )
            .map_err(bad)
            .map(|_| ())
    }

    pub fn interrupt_tests(&self) -> Res<usize> {
        self.db.execute("update tests set status='interrupted',finished=? where status='running'", [now()]).map_err(bad)
    }

    fn one_test(&self, rest: &str, p: impl rusqlite::Params) -> Res<Option<Test>> {
        use rusqlite::OptionalExtension;
        self.db
            .query_row(
                &format!(
                    "select t.status,t.started,t.finished,t.note,t.error,b.id,b.started,b.file \
                     from tests t join backups b on b.id=t.backup where t.status<>'running' and {rest} order by t.id desc limit 1"
                ),
                p,
                read_test,
            )
            .optional()
            .map_err(bad)
    }

    /// The latest finished or interrupted test of any backup of this database.
    pub fn last_test(&self, container: &str, db: &str) -> Res<Option<Test>> {
        self.one_test("b.container=? and b.db=?", [container, db])
    }

    /// The latest test that reached a verdict.
    pub fn last_verdict(&self, container: &str, db: &str) -> Res<Option<Test>> {
        self.one_test("t.status<>'interrupted' and b.container=? and b.db=?", [container, db])
    }

    /// The newest backup, other than `not`, that passed a test and has not failed one since.
    pub fn proven_other(&self, container: &str, db: &str, not: i64) -> Res<Option<Test>> {
        self.one_test(
            "t.status='ok' and b.removed=0 and b.container=? and b.db=? and b.id<>? and not exists \
             (select 1 from tests x where x.backup=t.backup and x.id>t.id and x.status='failed')",
            params![container, db, not],
        )
    }

    pub fn test_of(&self, backup: i64) -> Res<Option<Test>> {
        self.one_test("t.status<>'interrupted' and b.id=?", [backup])
    }

    /// Names this installation, so two of them never touch each other's containers.
    pub fn owner(&self) -> Res<String> {
        if let Some(o) = self.setting("owner")? {
            return Ok(o);
        }
        let new = crate::util::hex(&crate::util::random::<8>());
        self.set("owner", Some(&new))?;
        Ok(new)
    }

    /// Forgets a database. Its backup files and history stay.
    pub fn unprotect(&self, id: i64) -> Res<()> {
        self.db.execute("delete from databases where id=?", [id]).map_err(bad).map(|_| ())
    }

    pub fn setting(&self, key: &str) -> Res<Option<String>> {
        use rusqlite::OptionalExtension;
        self.db.query_row("select value from settings where key=?", [key], |r| r.get(0)).optional().map_err(bad)
    }

    pub fn set(&self, key: &str, value: Option<&str>) -> Res<()> {
        match value {
            Some(v) => self.db.execute("insert or replace into settings values(?,?)", [key, v]),
            None => self.db.execute("delete from settings where key=?", [key]),
        }
        .map_err(bad)
        .map(|_| ())
    }

    pub fn add_session(&self, token: &str, at: i64, expires: i64) -> Res<()> {
        self.db.execute("delete from sessions where expires<?", [at]).map_err(bad)?;
        self.db.execute("insert into sessions values(?,?)", params![token, expires]).map_err(bad).map(|_| ())
    }

    pub fn has_session(&self, token: &str, at: i64) -> Res<bool> {
        self.db
            .query_row("select exists(select 1 from sessions where token=? and expires>=?)", params![token, at], |r| r.get(0))
            .map_err(bad)
    }

    /// Ends one session, or all of them.
    pub fn end_session(&self, token: Option<&str>) -> Res<()> {
        self.db.execute("delete from sessions where ?1 is null or token=?1", [token]).map_err(bad).map(|_| ())
    }

    fn secrets_path(&self) -> PathBuf {
        self.dir.join("secrets.json")
    }

    fn secrets(&self) -> Res<std::collections::BTreeMap<String, String>> {
        let p = self.secrets_path();
        match fs::read(&p) {
            Ok(b) => serde_json::from_slice(&b)
                .map_err(|_| problem("The saved passwords could not be read.", "Delete secrets.json in the data folder, then enter your passwords again.")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
            Err(e) => Err(file_problem("read", &p, &e)),
        }
    }

    pub fn secret(&self, id: &str) -> Res<Option<String>> {
        Ok(self.secrets()?.remove(id))
    }

    /// Secrets live in their own file that only this user can read. A database's
    /// password is stored under its number.
    pub fn set_secret(&self, id: &str, value: Option<&str>) -> Res<()> {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        let mut all = self.secrets()?;
        match value {
            Some(v) => all.insert(id.into(), v.into()),
            None => all.remove(id),
        };
        let (path, new) = (self.secrets_path(), self.dir.join("secrets.json.new"));
        let write = || -> std::io::Result<()> {
            let _ = fs::remove_file(&new);
            let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&new)?;
            f.write_all(&serde_json::to_vec(&all)?)?;
            f.sync_all()?;
            fs::rename(&new, &path)
        };
        write().map_err(|e| file_problem("save", &path, &e))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// A private folder for files on their way to or from a bucket. Use it only while holding the lock.
    pub fn staging(&self) -> Res<PathBuf> {
        let p = self.dir.join("staging");
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&p).map_err(|e| file_problem("create", &p, &e))?;
        Ok(p)
    }

    pub fn clear_staging(&self) {
        let _ = fs::remove_dir_all(self.dir.join("staging"));
    }

    fn json<T: serde::de::DeserializeOwned>(&self, key: &str) -> Res<Option<T>> {
        Ok(self.setting(key)?.and_then(|t| serde_json::from_str(&t).ok()))
    }

    pub fn set_json(&self, key: &str, value: &impl Serialize) -> Res<()> {
        self.set(key, Some(&serde_json::to_string(value).expect("plain data")))
    }

    pub fn plan(&self) -> Res<Option<Plan>> {
        self.json("plan")
    }

    pub fn channels(&self) -> Res<Channels> {
        Ok(self.json("alerts")?.unwrap_or_default())
    }

    pub fn bucket(&self) -> Res<Option<Bucket>> {
        self.json("bucket")
    }

    /// Sends future backups of every database that uses the bucket to its new address.
    pub fn move_bucket(&self, path: &str) -> Res<()> {
        self.db.execute("update databases set folder=? where folder like 's3://%'", [path]).map_err(bad).map(|_| ())
    }

    pub fn has_file(&self, file: &str) -> Res<bool> {
        self.db.query_row("select exists(select 1 from backups where file=?)", [file], |r| r.get(0)).map_err(bad)
    }

    pub fn backup(&self, id: i64) -> Res<Option<Backup>> {
        Ok(self.select("where id=?", [id])?.pop())
    }

    /// Good backups that are still there, newest first.
    pub fn kept(&self, container: &str, db: &str) -> Res<Vec<Backup>> {
        self.select("where status='ok' and removed=0 and container=? and db=? order by id desc", [container, db])
    }

    /// Every backup that is still kept, and the latest tries of any kind, newest first.
    pub fn history(&self) -> Res<Vec<Backup>> {
        self.select("where (status='ok' and removed=0) or id>(select max(id) from backups)-300 order by id desc", [])
    }

    /// The latest tests of all databases, newest first, each with its container and database.
    pub fn tests(&self) -> Res<Vec<(Test, String, String)>> {
        let mut q = self
            .db
            .prepare(
                "select t.status,t.started,t.finished,t.note,t.error,b.id,b.started,b.file,b.container,b.db \
                 from tests t join backups b on b.id=t.backup where t.status<>'running' order by t.id desc limit 300",
            )
            .map_err(bad)?;
        let rows = q.query_map([], |r| Ok((read_test(r)?, r.get(8)?, r.get(9)?))).map_err(bad)?.collect::<Result<_, _>>();
        rows.map_err(bad)
    }

    pub fn removing(&self, container: &str, db: &str) -> Res<Vec<(i64, String)>> {
        let all = self.select("where removed=1 and container=? and db=?", [container, db])?;
        Ok(all.into_iter().map(|b| (b.id, b.file)).collect())
    }

    pub fn set_removed(&self, id: i64, state: i64) -> Res<()> {
        self.db.execute("update backups set removed=? where id=?", [state, id]).map_err(bad).map(|_| ())
    }

    /// Notes something down to tell the user. The web service sends it.
    pub fn alert(&self, kind: &str, title: &str, p: &Problem) -> Res<()> {
        if !self.channels()?.any() {
            return Ok(());
        }
        let body = format!("{p}\n\nComputer: {}\nTime: {}", crate::alerts::here(), crate::util::iso(now()));
        self.db
            .execute("insert into alerts(at,kind,title,body) values(?,?,?,?)", params![now(), kind, title, body])
            .map_err(bad)?;
        self.db.execute("delete from alerts where id<=(select max(id) from alerts)-500", []).map_err(bad).map(|_| ())
    }

    pub fn waiting_alerts(&self, at: i64) -> Res<Vec<Alert>> {
        // News older than two days helps nobody; the screen still shows the problem itself.
        self.db.execute("update alerts set status='gave up' where status='waiting' and at<?", [at - 2 * 86_400]).map_err(bad)?;
        let mut q = self
            .db
            .prepare("select id,kind,title,body,tries,done from alerts where status='waiting' and next_try<=? order by id limit 20")
            .map_err(bad)?;
        let rows = q
            .query_map([at], |r| Ok(Alert { id: r.get(0)?, kind: r.get(1)?, title: r.get(2)?, body: r.get(3)?, tries: r.get(4)?, done: r.get(5)? }))
            .map_err(bad)?
            .collect::<Result<_, _>>();
        rows.map_err(bad)
    }

    pub fn alert_sent(&self, id: i64) -> Res<()> {
        self.db.execute("update alerts set status='sent',error=null where id=?", [id]).map_err(bad).map(|_| ())
    }

    pub fn alert_failed(&self, id: i64, next: i64, done: i64, why: &Problem) -> Res<()> {
        self.db
            .execute("update alerts set tries=tries+1,next_try=?,done=?,error=? where id=?", params![next, done, why.to_string(), id])
            .map_err(bad)
            .map(|_| ())
    }

    /// Why the newest alert has not arrived, if it has not.
    pub fn alert_trouble(&self) -> Res<Option<String>> {
        use rusqlite::OptionalExtension;
        let row: Option<Option<String>> = self
            .db
            .query_row("select case when status='sent' then null else error end from alerts order by id desc limit 1", [], |r| r.get(0))
            .optional()
            .map_err(bad)?;
        Ok(row.flatten())
    }

    pub fn retry_alerts(&self) -> Res<()> {
        self.db.execute("update alerts set next_try=0,error=case status when 'waiting' then error end where status<>'sent'", []).map_err(bad).map(|_| ())
    }
}
