//! Makes one backup: a plain dump file, its checksum and a small manifest.

use crate::{
    db::{no_tables, Kind, Session, Table},
    docker::{container, docker, remove_scratch, Running, Target},
    files, mongo, mysql, place, postgres, redis,
    store::{Backup, Good, Store},
    util::*,
};
use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

pub struct Options {
    pub container: String,
    pub database: String,
    pub folder: PathBuf,
    pub user: Option<String>,
    pub password: Option<String>,
    /// Never let a backup leave the disk with less free space than this.
    pub keep_free: u64,
    pub limit: u64,
}

#[derive(Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    #[serde(default)]
    pub kind: Kind,
    pub database: String,
    pub container: String,
    pub image: String,
    /// The exact image, in case its name later points to another version.
    #[serde(default)]
    pub image_id: String,
    #[serde(alias = "postgres_version")]
    pub version: String,
    pub started: String,
    pub finished: String,
    pub file: String,
    pub size_bytes: u64,
    pub sha256: String,
    /// "exact": counted at the same moment as the dump, or in the dump itself.
    pub row_counts: String,
    /// Size of the live database, to know how much space a restore needs.
    #[serde(default)]
    pub database_bytes: u64,
    /// User names the database may mention. A single-database backup does not include them.
    #[serde(default)]
    pub roles: Vec<String>,
    /// MySQL's and MariaDB's lower_case_table_names, which a copy has to share.
    #[serde(default)]
    pub letter_case: u8,
    #[serde(default)]
    pub tables: Vec<Table>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<files::Contents>,
}

impl Manifest {
    /// For databases tables and rows, for files their number and size.
    pub fn counts(&self) -> (i64, i64) {
        match &self.files {
            Some(f) => (f.files, f.bytes as i64),
            None => (self.tables.len() as i64, self.tables.iter().map(|t| t.rows).sum()),
        }
    }
}

pub fn with(path: &Path, extra: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(extra);
    s.into()
}

/// Names our database sessions. Unique to this backup, even when two copies of
/// Dumpsure use the same database, and can be worked out again after a crash.
fn app_name(dump: &Path, started: i64) -> String {
    let id = Sha256::digest(format!("{}|{started}", dump.display()));
    format!("dumpsure-backup-{}", &hex(&id)[..16])
}

/// Removes only the temporary files this backup itself made.
fn remove_partials(dump: &Path) {
    for extra in [".partial", ".sha256.partial", ".json.partial"] {
        let _ = fs::remove_file(with(dump, extra));
    }
}

fn free(folder: &Path) -> Res<u64> {
    free_space(folder).map_err(|e| file_problem("check free space in", folder, &e))
}

fn too_full(folder: &Path, free: u64, need: u64) -> Problem {
    problem(
        format!(
            "Not enough disk space: {} has {} free, and this backup needs about {}.",
            folder.display(), size(free), size(need)
        ),
        "Free some space or choose another folder, then back up again.",
    )
}

fn save(path: &Path, bytes: &[u8]) -> Res<()> {
    let go = || -> std::io::Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
        f.write_all(bytes)?;
        f.sync_all()
    };
    go().map_err(|e| file_problem("save", path, &e))
}

/// Cleans up after a run that was killed. Call only while holding the lock.
pub fn recover(store: &Store) -> Res<()> {
    crate::restore::recover(store)?;
    for b in store.unfinished()? {
        let bucket = place::is_bucket(&b.file);
        let dump = PathBuf::from(&b.file);
        if bucket {
            // Only this run used the name, so what it left is ours to remove.
            let _ = place::remove(store, &b.file);
        } else {
            remove_partials(&dump);
            if let Some(good) = complete(&dump) {
                // Killed after the last rename: the backup is whole, only the note was missing.
                store.good(b.id, &good)?;
                continue;
            }
            if !dump.exists() {
                for extra in [".sha256", ".json"] {
                    let _ = fs::remove_file(with(&dump, extra));
                }
            }
        }
        if let Ok(c) = container(&b.container) {
            Target {
                kind: c.kind, container: c.id, name: c.name, database: b.database.clone(),
                user: b.user.clone(), password: None, limit: 20,
            }
            .end_sessions(&app_name(&dump, b.started));
        }
        let why = problem("The backup was interrupted before it finished, so nothing was kept.", "Back up again.");
        store.failed(b.id, "interrupted", now(), &why)?;
        store.alert("backup-failed", &format!("{} was not backed up", b.database), &why)?;
    }
    store.clear_staging();
    Ok(())
}

/// The checksum and length of everything left to read.
pub fn fingerprint(from: &mut impl Read) -> std::io::Result<(String, u64)> {
    let (mut hash, mut total, mut buf) = (Sha256::new(), 0u64, vec![0u8; 256 * 1024]);
    loop {
        let n = from.read(&mut buf)?;
        if n == 0 {
            return Ok((hex(&hash.finalize()), total));
        }
        hash.update(&buf[..n]);
        total += n as u64;
    }
}

/// Checks a finished file against its manifest, byte for byte.
fn complete(dump: &Path) -> Option<Good> {
    let m: Manifest = serde_json::from_slice(&fs::read(with(dump, ".json")).ok()?).ok()?;
    let (sha256, total) = fingerprint(&mut File::open(dump).ok()?).ok()?;
    let (tables, rows) = m.counts();
    (sha256 == m.sha256 && total == m.size_bytes).then(|| Good {
        finished: now(),
        size: total as i64,
        sha256: m.sha256,
        tables,
        rows,
        warning: None,
        version: m.version,
    })
}

pub fn run(store: &Store, o: &Options, say: &mut dyn FnMut(&str)) -> Res<Backup> {
    let c = container(&o.container)?;
    if c.kind == Kind::Redis && o.database != redis::ALL {
        return Err(problem("Redis can only be backed up as a whole.", format!("Use \"{}\" in place of a database name.", redis::ALL)));
    }
    let to = o.folder.to_string_lossy().into_owned();
    let bucket = place::is_bucket(&to);
    // A backup for a bucket is first made whole on this computer.
    let folder = if bucket {
        store.staging()?
    } else {
        std::path::absolute(&o.folder).map_err(|e| file_problem("use", &o.folder, &e))?.join(c.kind.shelf(&c.name))
    };
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&folder)
        .map_err(|e| file_problem("create", &folder, &e))?;

    let started = now();
    let base = format!("{}_{}", safe_name(o.database.trim_start_matches('/')), stamp(started));
    let mut n = 1;
    let (dump, file) = loop {
        let name = if n == 1 { format!("{base}{}", c.kind.ending()) } else { format!("{base}-{n}{}", c.kind.ending()) };
        let dump = folder.join(&name);
        let file = if bucket { format!("{to}/{}/{name}", c.kind.shelf(&c.name)) } else { dump.to_string_lossy().into_owned() };
        let taken = dump.exists() || with(&dump, ".partial").exists() || store.has_file(&file)?;
        if !taken && !(bucket && place::exists(store, &file)?) {
            break (dump, file);
        }
        n += 1;
    };

    let id = store.begin(c.kind, &c.name, &o.database, o.user.as_deref(), Path::new(&file), started)?;
    let app = app_name(Path::new(&file), started);
    let part = Part { store, o, folder: &folder, dump: &dump, started, id };
    let target = Target {
        kind: c.kind, container: c.id, name: c.name.clone(), database: o.database.clone(),
        user: o.user.clone(), password: o.password.clone(), limit: o.limit,
    };
    let made = if c.kind == Kind::Files { part.files(&target, say) } else { part.database(&target, (&c.image, &c.image_id), &app, say) };
    let result = made.and_then(|good| {
        if bucket {
            say("Uploading to the bucket");
            place::upload(store, &dump, &file, o.limit).inspect_err(|_| {
                let _ = place::remove(store, &file);
            })?;
        }
        Ok(good)
    });
    if bucket {
        store.clear_staging();
    }
    match result {
        Ok(good) => store.good(id, &good)?,
        Err(why) => {
            remove_partials(&dump);
            target.end_sessions(&app);
            store.failed(id, "failed", now(), &why)?;
            return Err(why);
        }
    }
    store.last_good(&c.name, &o.database)?.ok_or_else(|| {
        problem("The backup was saved but is missing from the history.", "Run the backup again.")
    })
}

/// Writes the backup file while working out its checksum, and stops before it
/// fills the disk that the database itself may be using.
struct Saver<'a> {
    file: File,
    path: &'a Path,
    folder: &'a Path,
    keep_free: u64,
    hash: Sha256,
    total: u64,
    checked: u64,
    trouble: Option<Problem>,
}

impl Write for Saver<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let n = self.file.write(bytes)?;
        self.hash.update(&bytes[..n]);
        self.total += n as u64;
        if self.total - self.checked >= 1_000_000 {
            self.checked = self.total;
            let left = free_space(self.folder)?;
            if left < self.keep_free {
                self.trouble = Some(too_full(self.folder, left, self.keep_free));
                return Err(std::io::ErrorKind::StorageFull.into());
            }
        }
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

impl Saver<'_> {
    fn why(&mut self, e: &std::io::Error) -> Problem {
        self.trouble.take().unwrap_or_else(|| file_problem("save", self.path, e))
    }

    fn finish(self) -> Res<(String, u64)> {
        self.file.sync_all().map_err(|e| file_problem("save", self.path, &e))?;
        Ok((hex(&self.hash.finalize()), self.total))
    }
}

/// Hands on everything a dump program writes. Fails unless it ended well.
fn pour(mut running: Running, name: &str, mut to: impl FnMut(&[u8]) -> Res<()>) -> Res<String> {
    let mut from = running.output.take().expect("piped");
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = from.read(&mut buf).map_err(|e| problem(format!("Lost the connection to {name}: {e}."), "Try again."))?;
        if n == 0 {
            drop(from);
            return running.said();
        }
        to(&buf[..n])?;
    }
}

/// What the details file says about the contents.
#[derive(Default)]
struct Inside {
    roles: Vec<String>,
    letter_case: u8,
    tables: Vec<Table>,
    files: Option<files::Contents>,
    /// The counts are from around the same time, not from the copy itself.
    loose: bool,
}

/// One backup in the making.
struct Part<'a> {
    store: &'a Store,
    o: &'a Options,
    folder: &'a Path,
    dump: &'a Path,
    started: i64,
    id: i64,
}

impl Part<'_> {
    /// Refuses to start when the disk is nearly full. `size` is that of the original.
    fn room(&self, target: &Target, size: u64) -> Res<Option<Backup>> {
        let last = self.store.last_good(&target.name, &target.database)?;
        let guess = last.as_ref().map_or(size, |b| (b.size as u64).saturating_mul(3) / 2);
        let (space, need) = (free(self.folder)?, guess.saturating_add(self.o.keep_free));
        if space < need { Err(too_full(self.folder, space, need)) } else { Ok(last) }
    }

    /// Opens the file under its temporary name.
    fn saver<'s>(&'s self, path: &'s Path) -> Res<Saver<'s>> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| file_problem("create", path, &e))?;
        Ok(Saver { file, path, folder: self.folder, keep_free: self.o.keep_free, hash: Sha256::new(), total: 0, checked: 0, trouble: None })
    }

    /// Copies a folder or a volume.
    fn files(&self, target: &Target, say: &mut dyn FnMut(&str)) -> Res<Good> {
        say("Looking through the files");
        files::check(&target.name, &target.database, Some(self.folder))?;
        let owner = self.store.owner()?;
        let job = files::Job { container: &target.name, name: &target.database, owner: &owner, id: self.id, limit: self.o.limit };
        let volume = target.name == files::VOLUME;
        // Safe copies of SQLite databases are made here first.
        let work = self.store.staging()?.join("work");
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&work).map_err(|e| file_problem("create", &work, &e))?;
        if volume {
            self.store.set("leftovers", Some("1"))?;
        }
        let result = self.copy_files(target, &job, &work, volume, say);
        let _ = fs::remove_dir_all(&work);
        if volume {
            match remove_scratch(&owner) {
                Ok(()) => self.store.set("leftovers", None)?,
                Err(p) => eprintln!("{p}"),
            }
        }
        result
    }

    fn copy_files(&self, target: &Target, job: &files::Job, work: &Path, volume: bool, say: &mut dyn FnMut(&str)) -> Res<Good> {
        let seen = job.measure(work)?;
        if seen.files == 0 {
            return Err(files::nothing(&target.database));
        }
        self.room(target, seen.bytes)?;
        let place = if volume { PathBuf::from(docker(&["info", "--format", "{{.DockerRootDir}}"])?.trim()) } else { work.to_path_buf() };
        let (space, need) = (free(&place)?, seen.largest_sqlite.saturating_add(self.o.keep_free));
        if seen.largest_sqlite > 0 && space < need {
            return Err(problem(
                format!("Not enough disk space to copy a SQLite database safely: {} has {} free, and this needs about {}.", place.display(), size(space), size(need)),
                "Free some space, then back up again.",
            ));
        }

        say("Copying the files");
        let part = with(self.dump, ".partial");
        let mut out = self.saver(&part)?;
        // Photos and archives do not shrink, and a higher level takes four times as long to find out.
        let mut zip = GzEncoder::new(&mut out, Compression::new(1));
        let said = pour(job.start("pack", work)?, &target.database, |b| zip.write_all(b).map_err(|e| zip.get_mut().why(&e)))?;
        if let Err(e) = zip.try_finish() {
            return Err(zip.get_mut().why(&e));
        }
        drop(zip);
        let contents = files::report(&said)?;
        if contents.files == 0 {
            return Err(files::nothing(&target.database));
        }
        let (sha256, total) = out.finish()?;
        let warning = contents.note.as_ref().map(|n| {
            let more = contents.changed - 1;
            let more = if more > 0 { format!(". The same goes for {}", count(more, "other file")) } else { String::new() };
            format!("{n}{more}. Its copy may be mixed up. Back up when the app that writes it is quiet.")
        });
        let bytes = contents.bytes;
        self.seal(target, ("", ""), String::new(), bytes, warning, (sha256, total), Inside { files: Some(contents), ..Inside::default() }, say)
    }

    /// Dumps a database.
    fn database(&self, target: &Target, image: (&str, &str), app: &str, say: &mut dyn FnMut(&str)) -> Res<Good> {
    say("Connecting to the database");
    let mut session = target.session(app)?;
    let version = session.version()?;
    let db_size = session.size()?;

    let last = self.room(target, db_size)?;

    let (table, row) = target.kind.words();
    say(&format!("Counting {row}s"));
    let (mut roles, mut letter_case) = (vec![], 0);
    let mut warning = None;
    let snapshot = match &mut session {
        Session::Pg(s) => {
            let frozen = s.snapshot()?;
            roles = s.roles()?;
            frozen
        }
        Session::My(s) => {
            letter_case = s.letter_case()?;
            if !s.sees_all()? {
                warning = Some("This database user may not see every table and trigger, so some could be missing. Use root, or a user with all rights on this database.".to_string());
            }
            String::new()
        }
        Session::Mongo(_) => String::new(),
        Session::Redis(s) => {
            if s.is_part_of_a_cluster() {
                warning = Some("This Redis is one part of a cluster, and only its own keys are in the backup. Back up the other parts too.".to_string());
            }
            String::new()
        }
    };
    let mut tables = match &mut session {
        Session::Mongo(s) => s.quick_tables()?,
        s => s.tables()?,
    };
    if tables.is_empty() {
        return Err(no_tables(target.kind, &target.name, &target.database));
    }

    say("Copying the database");
    let part = with(self.dump, ".partial");
    let mut out = self.saver(&part)?;
    let mut head = Vec::new();
    let mut loose = false;
    match &mut session {
        Session::Pg(_) => {
            pour(postgres::dump(target, app, &snapshot)?, &target.name, |b| {
                if head.len() < 5 {
                    head.extend_from_slice(&b[..b.len().min(5)]);
                }
                out.write_all(b).map_err(|e| out.why(&e))
            })?;
            if !head.starts_with(b"PGDMP") {
                return Err(problem("pg_dump did not produce a backup file.", "Try again, and report this if it repeats."));
            }
        }
        Session::My(live) => {
            let mut contents = mysql::Contents::default();
            let mut zip = GzEncoder::new(&mut out, Compression::new(3));
            pour(mysql::dump(target, app)?, &target.name, |b| {
                contents.read(b);
                zip.write_all(b).map_err(|e| zip.get_mut().why(&e))
            })?;
            if let Err(e) = zip.try_finish() {
                return Err(zip.get_mut().why(&e));
            }
            drop(zip);
            let (found, loose) = mysql::check(live, &tables, &contents)?;
            tables = found;
            warning = warning.or(loose);
        }
        Session::Mongo(live) => {
            let mut zip = GzEncoder::new(&mut out, Compression::new(3));
            let said = pour(live.dump()?, &target.name, |b| zip.write_all(b).map_err(|e| zip.get_mut().why(&e)))?;
            if let Err(e) = zip.try_finish() {
                return Err(zip.get_mut().why(&e));
            }
            drop(zip);
            tables = mongo::check(live, &tables, &said)?;
        }
        Session::Redis(live) => {
            let mut zip = GzEncoder::new(&mut out, Compression::new(3));
            let (mut tail, mut total) = (redis::Tail::default(), 0);
            let mut keep = |b: &[u8]| {
                total += b.len() as u64;
                zip.write_all(b).map_err(|e| zip.get_mut().why(&e))
            };
            let said = pour(live.dump()?, &target.name, |b| tail.pass(b, &mut keep))?;
            keep(&tail.end(&said))?;
            if let Err(e) = zip.try_finish() {
                return Err(zip.get_mut().why(&e));
            }
            drop(zip);
            let cut = || problem("The copy ended before it was complete.", "Try again, and report this if it repeats.");
            if redis::length(&said).is_some_and(|n| n != total) {
                return Err(cut());
            }
            // Counted in the file itself, so it is the same moment by nature.
            let file = File::open(&part).map_err(|e| file_problem("read", &part, &e))?;
            match redis::count(std::io::BufReader::new(GzDecoder::new(file))).map_err(|_| cut())? {
                Some(found) => tables = found.into_iter().map(|(db, rows)| Table { schema: String::new(), name: db.to_string(), rows }).collect(),
                None => loose = true,
            }
        }
    }
    drop(session);
    let (sha256, total) = out.finish()?;

    let rows: i64 = tables.iter().map(|t| t.rows).sum();
    let empty = (rows == 0).then(|| match &last {
        Some(b) if b.rows > 0 => format!(
            "Every {table} is empty now, but the last backup had {}. Check your database.",
            count(b.rows, row)
        ),
        _ => format!("Every {table} is empty. Check that this is the right database."),
    });

    self.seal(target, image, version, db_size, empty.or(warning), (sha256, total), Inside { roles, letter_case, tables, files: None, loose }, say)
}

    /// Writes the details, then gives everything its real name.
    #[allow(clippy::too_many_arguments)]
    fn seal(
        &self, target: &Target, image: (&str, &str), version: String, original: u64, warning: Option<String>,
        (sha256, total): (String, u64), inside: Inside, say: &mut dyn FnMut(&str),
    ) -> Res<Good> {
        let (dump, folder) = (self.dump, self.folder);
    say("Saving the file");
    let finished = now();
    let name = dump.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let manifest = Manifest {
        format: 1,
        kind: target.kind.exactly(&version),
        database: target.database.clone(),
        container: target.name.clone(),
        image: image.0.into(),
        image_id: image.1.into(),
        version: version.clone(),
        started: iso(self.started),
        finished: iso(finished),
        file: name.clone(),
        size_bytes: total,
        sha256: sha256.clone(),
        row_counts: if inside.loose { "approximate" } else { "exact" }.into(),
        database_bytes: original,
        roles: inside.roles,
        letter_case: inside.letter_case,
        tables: inside.tables,
        files: inside.files,
    };
    let json = serde_json::to_vec_pretty(&manifest).expect("plain data");
    save(&with(dump, ".json.partial"), &json)?;
    save(&with(dump, ".sha256.partial"), format!("{sha256}  {name}\n").as_bytes())?;
    // The dump gets its real name last, so a file called .dump is always whole.
    for extra in [".json", ".sha256", ""] {
        let to = with(dump, extra);
        fs::rename(with(dump, &format!("{extra}.partial")), &to).map_err(|e| file_problem("save", &to, &e))?;
    }
    File::open(folder)
        .and_then(|d| d.sync_all())
        .map_err(|e| file_problem("save", folder, &e))?;
    let (tables, rows) = manifest.counts();
    Ok(Good { finished, size: total as i64, sha256, tables, rows, warning, version })
}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_version_0_1_0_wrote() {
        let old = r#"{"format":1,"database":"shop","container":"db","image":"postgres:15","postgres_version":"15.19","started":"","finished":"",
            "file":"shop.dump","size_bytes":1,"sha256":"","row_counts":"exact","tables":[{"schema":"public","name":"t","rows":3}]}"#;
        let m: Manifest = serde_json::from_str(old).unwrap();
        assert_eq!((m.kind, m.version.as_str(), m.tables[0].label().as_str()), (Kind::Postgresql, "15.19", "public.t"));
    }
}
