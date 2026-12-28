//! Makes one backup: a plain pg_dump file, its checksum and a small manifest.

use crate::{
    place,
    postgres::{container, no_tables, Table, Target},
    store::{Backup, Good, Store},
    util::*,
};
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
    pub database: String,
    pub container: String,
    pub image: String,
    /// The exact image, in case its name later points to another version.
    #[serde(default)]
    pub image_id: String,
    pub postgres_version: String,
    pub started: String,
    pub finished: String,
    pub file: String,
    pub size_bytes: u64,
    pub sha256: String,
    /// "exact": counted in the same snapshot as the dump.
    pub row_counts: String,
    /// Size of the live database, to know how much space a restore needs.
    #[serde(default)]
    pub database_bytes: u64,
    /// User names the database may mention. A single-database backup does not include them.
    #[serde(default)]
    pub roles: Vec<String>,
    pub tables: Vec<Table>,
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
                container: c.id, name: c.name, database: b.database.clone(),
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
    (sha256 == m.sha256 && total == m.size_bytes).then(|| Good {
        finished: now(),
        size: total as i64,
        sha256: m.sha256,
        tables: m.tables.len() as i64,
        rows: m.tables.iter().map(|t| t.rows).sum(),
        warning: None,
        version: m.postgres_version,
    })
}

pub fn run(store: &Store, o: &Options, say: &mut dyn FnMut(&str)) -> Res<Backup> {
    let c = container(&o.container)?;
    let to = o.folder.to_string_lossy().into_owned();
    let bucket = place::is_bucket(&to);
    // A backup for a bucket is first made whole on this computer.
    let folder = if bucket {
        store.staging()?
    } else {
        std::path::absolute(&o.folder).map_err(|e| file_problem("use", &o.folder, &e))?.join(safe_name(&c.name))
    };
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&folder)
        .map_err(|e| file_problem("create", &folder, &e))?;

    let started = now();
    let base = format!("{}_{}", safe_name(&o.database), stamp(started));
    let mut n = 1;
    let (dump, file) = loop {
        let name = if n == 1 { format!("{base}.dump") } else { format!("{base}-{n}.dump") };
        let dump = folder.join(&name);
        let file = if bucket { format!("{to}/{}/{name}", safe_name(&c.name)) } else { dump.to_string_lossy().into_owned() };
        let taken = dump.exists() || with(&dump, ".partial").exists() || store.has_file(&file)?;
        if !taken && !(bucket && place::exists(store, &file)?) {
            break (dump, file);
        }
        n += 1;
    };

    let id = store.begin(&c.name, &o.database, o.user.as_deref(), Path::new(&file), started)?;
    let app = app_name(Path::new(&file), started);
    let target = Target {
        container: c.id, name: c.name.clone(), database: o.database.clone(),
        user: o.user.clone(), password: o.password.clone(), limit: o.limit,
    };
    let result = make(store, o, &target, (&c.image, &c.image_id), &folder, &dump, &app, started, say).and_then(|good| {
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

#[allow(clippy::too_many_arguments)]
fn make(
    store: &Store, o: &Options, target: &Target, image: (&str, &str), folder: &Path, dump: &Path,
    app: &str, started: i64, say: &mut dyn FnMut(&str),
) -> Res<Good> {
    say("Connecting to the database");
    let mut session = target.session(app)?;
    let version = session.ask("show server_version")?;
    let db_size: u64 = session
        .ask("select pg_database_size(current_database())")?
        .parse()
        .map_err(|_| crate::postgres::odd_answer("database size"))?;

    let last = store.last_good(&target.name, &target.database)?;
    let guess = last.as_ref().map_or(db_size, |b| (b.size as u64).saturating_mul(3) / 2);
    let (space, need) = (free(folder)?, guess.saturating_add(o.keep_free));
    if space < need {
        return Err(too_full(folder, space, need));
    }

    say("Counting rows");
    let snapshot = session.snapshot()?;
    let tables = session.tables()?;
    let roles = session.roles()?;
    if tables.is_empty() {
        return Err(no_tables(&target.database));
    }
    let rows: i64 = tables.iter().map(|t| t.rows).sum();
    let warning = (rows == 0).then(|| match &last {
        Some(b) if b.rows > 0 => format!(
            "Every table is empty now, but the last backup had {}. Check your database.",
            count(b.rows, "row")
        ),
        _ => "Every table is empty. Check that this is the right database.".to_string(),
    });

    say("Copying the database");
    let part = with(dump, ".partial");
    let mut running = target.dump(app, &snapshot)?;
    let mut from = running.output.take().expect("piped");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&part)
        .map_err(|e| file_problem("create", &part, &e))?;
    let (mut hash, mut total, mut checked) = (Sha256::new(), 0u64, 0u64);
    let mut head = Vec::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = from.read(&mut buf).map_err(|e| {
            problem(format!("Lost the connection to {}: {e}.", target.name), "Try again.")
        })?;
        if n == 0 {
            break;
        }
        if head.len() < 5 {
            head.extend_from_slice(&buf[..n.min(5)]);
        }
        file.write_all(&buf[..n]).map_err(|e| file_problem("save", &part, &e))?;
        hash.update(&buf[..n]);
        total += n as u64;
        // Stop before we fill the disk that the database itself may be using.
        if total - checked >= 1_000_000 {
            checked = total;
            let left = free(folder)?;
            if left < o.keep_free {
                return Err(too_full(folder, left, o.keep_free));
            }
        }
    }
    drop(from);
    running.finish()?;
    if !head.starts_with(b"PGDMP") {
        return Err(problem("pg_dump did not produce a backup file.", "Try again, and report this if it repeats."));
    }
    file.sync_all().map_err(|e| file_problem("save", &part, &e))?;
    drop(session);

    say("Saving the file");
    let finished = now();
    let sha256 = hex(&hash.finalize());
    let name = dump.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let manifest = Manifest {
        format: 1,
        database: target.database.clone(),
        container: target.name.clone(),
        image: image.0.into(),
        image_id: image.1.into(),
        postgres_version: version.clone(),
        started: iso(started),
        finished: iso(finished),
        file: name.clone(),
        size_bytes: total,
        sha256: sha256.clone(),
        row_counts: "exact".into(),
        database_bytes: db_size,
        roles,
        tables,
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
    Ok(Good { finished, size: total as i64, sha256, tables: manifest.tables.len() as i64, rows, warning, version })
}
