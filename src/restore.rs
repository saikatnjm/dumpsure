//! Proves that a backup restores: puts the stored file into a brand-new
//! temporary database and compares every table with what was counted at backup time.

use crate::{
    backup::{fingerprint, with, Manifest},
    db::{self, Kind, Table},
    docker::{docker, remove_scratch, Scratch},
    files, place,
    store::{Backup, Fresh, Store, Test},
    util::*,
};
use flate2::read::GzDecoder;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{Seek, SeekFrom},
    path::Path,
    sync::atomic::{AtomicBool, Ordering::SeqCst},
    time::{Duration, Instant},
};

pub struct Options {
    pub container: String,
    pub database: String,
    pub keep_free: u64,
    pub limit: u64,
}

const AGAIN: &str = "Back up again, then test the new backup. Keep your older backups until one passes.";

/// Removes what a killed test left behind. Call only while holding the lock.
pub fn recover(store: &Store) -> Res<()> {
    if store.interrupt_tests()? > 0 {
        let why = problem("A restore test was interrupted before it finished, so it proved nothing.", "Test again.");
        store.alert("test-failed", "A restore test did not finish", &why)?;
    }
    if store.setting("leftovers")?.is_some() {
        // If Docker is down this is tried again at the next start.
        match remove_scratch(&store.owner()?) {
            Ok(()) => store.set("leftovers", None)?,
            Err(p) => eprintln!("{p}"),
        }
    }
    Ok(())
}

/// Tests the newest good backup of a database.
pub fn run(store: &Store, o: &Options, say: &mut dyn FnMut(&str)) -> Res<Test> {
    let b = store.last_good(&o.container, &o.database)?.ok_or_else(|| {
        problem(format!("There is no backup of \"{}\" to test yet.", o.database), "Back up first, then test.")
    })?;
    let fresh = store
        .databases()?
        .into_iter()
        .find(|d| d.container == b.container && d.database == b.database)
        .and_then(|d| d.fresh);
    let id = store.begin_test(b.id, now())?;
    let result = check(store, o, &b, fresh.as_ref(), id, say);
    store.clear_staging();
    if store.setting("leftovers")?.is_some() {
        say("Cleaning up");
        match remove_scratch(&store.owner()?) {
            Ok(()) => store.set("leftovers", None)?,
            Err(p) => eprintln!("{p}"),
        }
    }
    match result {
        Ok(note) => store.end_test(id, "ok", Some(&note), None)?,
        Err(p) => {
            store.end_test(id, "failed", None, Some(&p))?;
            return Err(p);
        }
    }
    store.test_of(b.id)?.ok_or_else(|| problem("The test result was not saved.", "Test again."))
}

/// An image on this computer that can run the backup's version, and
/// the folders it keeps data in. Never downloads anything.
fn image(m: &Manifest) -> Res<(String, Vec<String>)> {
    let plain = m.kind.image(&m.version);
    for name in [&m.image_id, &m.image, &plain] {
        if name.is_empty() || name.starts_with('-') {
            continue;
        }
        if let Ok(v) = docker(&["image", "inspect", "--format", "{{json .Config.Volumes}}", name]) {
            let volumes: Option<BTreeMap<String, serde_json::Value>> = serde_json::from_str(&v).unwrap_or_default();
            return Ok((name.clone(), volumes.unwrap_or_default().into_keys().collect()));
        }
    }
    Err(problem(
        format!("The restore test needs the Docker image {}, which is not on this computer.", m.image),
        format!("Run `docker pull {}`, then test again.", m.image),
    ))
}

fn check(store: &Store, o: &Options, b: &Backup, fresh: Option<&Fresh>, id: i64, say: &mut dyn FnMut(&str)) -> Res<String> {
    let end = Instant::now() + Duration::from_secs(o.limit);
    let fetched;
    let path = if place::is_bucket(&b.file) {
        let staging = store.staging()?;
        let free = free_space(&staging).map_err(|e| file_problem("check free space in", &staging, &e))?;
        let need = (b.size as u64).saturating_add(o.keep_free);
        if free < need {
            return Err(problem(
                format!("Not enough disk space to fetch the backup: {} is free, and it needs about {}.", size(free), size(need)),
                "Free some space, then test again. The backup itself was not judged.",
            ));
        }
        say("Fetching the backup");
        fetched = place::download(store, &b.file, &staging, o.limit)?;
        fetched.as_path()
    } else {
        Path::new(&b.file)
    };

    say("Checking the file");
    let mut file = File::open(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => problem(
            "The backup file is gone, or its disk is not connected.",
            "Connect the disk if you use one. Otherwise, back up again.",
        ),
        _ => file_problem("read", path, &e),
    })?;
    let m: Manifest = fs::read(with(path, ".json"))
        .ok()
        .and_then(|j| serde_json::from_slice(&j).ok())
        .ok_or_else(|| problem("The details file next to the backup is missing or damaged, so there is nothing to compare with.", AGAIN))?;
    let (sha256, size_now) = fingerprint(&mut file).map_err(|e| file_problem("read", path, &e))?;
    if size_now != m.size_bytes {
        return Err(problem(
            format!("The backup file is damaged: it should be {} bytes, but it is {size_now}.", m.size_bytes),
            AGAIN,
        ));
    }
    if sha256 != m.sha256 || b.sha256.as_ref() != Some(&sha256) {
        return Err(problem("The backup file was changed or damaged after it was saved: its checksum is wrong.", AGAIN));
    }

    let root = docker(&["info", "--format", "{{.DockerRootDir}}"])?;
    let root = Path::new(root.trim());
    let room = || free_space(root).map_err(|e| file_problem("check free space in", root, &e));
    // The restored copy, plus room for the database's own working files.
    let need = m.database_bytes.saturating_add(m.database_bytes / 5).saturating_add(match m.kind {
        Kind::Postgresql => 300_000_000,
        Kind::Files => 0,
        Kind::Redis => 100_000_000,
        _ => 600_000_000,
    }).saturating_add(o.keep_free);
    let space = room()?;
    if space < need {
        return Err(problem(
            format!("Not enough disk space for a restore test: Docker's disk has {} free, and the test needs about {}.", size(space), size(need)),
            "Free some space, then test again. The backup itself was not judged.",
        ));
    }

    let owner = store.owner()?;
    if let Some(before) = &m.files {
        store.set("leftovers", Some("1"))?;
        say("Restoring into a temporary volume");
        file.seek(SeekFrom::Start(0)).map_err(|e| file_problem("read", path, &e))?;
        let name = files::helper_name(&owner, "test", id);
        let kill = || {
            let _ = docker(&["kill", &name]);
        };
        let job = || {
            let after = files::unpack(&owner, id, &mut GzDecoder::new(&mut file), o.limit)?;
            say("Comparing every file");
            files::compare(before, &after).map_or(Ok(after), Err)
        };
        let after = guarded(&room, o, end, &kill, &|| true, job)?;
        let mut note = format!("{} {}, {}.", count(after.files, "file"), if after.files == 1 { "matches" } else { "match" }, size(after.bytes));
        if after.sqlite > 0 {
            note += &format!(" {} {} healthy.", count(after.sqlite, "SQLite database"), if after.sqlite == 1 { "is" } else { "are" });
        }
        return Ok(note);
    }

    let (image, volumes) = image(&m)?;
    say("Starting a temporary database");
    store.set("leftovers", Some("1"))?;
    let scratch = db::scratch(&m, &owner, id, &image, &volumes)?;
    guarded(&room, o, end, &|| scratch.kill(), &|| scratch.running(), || restore(&scratch, &mut file, &m, b, fresh, end, say))
}

/// Runs a restore, and stops it before it fills the disk.
fn guarded<T>(
    room: &(dyn Fn() -> Res<u64> + Sync), o: &Options, end: Instant, kill: &(dyn Fn() + Sync), alive: &dyn Fn() -> bool,
    job: impl FnOnce() -> Res<T>,
) -> Res<T> {
    let (done, full) = (AtomicBool::new(false), AtomicBool::new(false));
    let (result, running) = std::thread::scope(|s| {
        // Docker cannot cap a container's disk use here, so watch it ourselves.
        s.spawn(|| {
            while !done.load(SeqCst) {
                if room().is_ok_and(|r| r < o.keep_free) {
                    full.store(true, SeqCst);
                    kill();
                    return;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        });
        let r = job();
        done.store(true, SeqCst);
        (r, alive())
    });
    if full.load(SeqCst) {
        return Err(problem(
            "The restore test was stopped because the disk was almost full.",
            "Free some space, then test again. The backup itself was not judged.",
        ));
    }
    // Time limits are whole seconds, so the last one can end just before `end`.
    if result.is_err() && Instant::now() + Duration::from_secs(2) >= end {
        return Err(problem(
            format!("The restore test did not finish within {}, so it was stopped.", took(o.limit)),
            "Test again. If this repeats, allow more time with --max-minutes.",
        ));
    }
    if result.is_err() && !running {
        return Err(problem(
            "The temporary database stopped by itself during the restore test, so the backup was not judged.",
            "Check that this computer has enough free memory, then test again.",
        ));
    }
    result
}

fn took(seconds: u64) -> String {
    if seconds < 120 { count(seconds as i64, "second") } else { count(seconds as i64 / 60, "minute") }
}

fn restore(
    scratch: &Scratch, file: &mut File, m: &Manifest, b: &Backup, fresh: Option<&Fresh>,
    end: Instant, say: &mut dyn FnMut(&str),
) -> Res<String> {
    // At least one second, so that a passed deadline still ends in a clean failure.
    let left = || end.saturating_duration_since(Instant::now()).as_secs().max(1);
    let start = Instant::now();
    while !db::ready(scratch)? {
        if Instant::now() >= end || start.elapsed() > Duration::from_secs(180) {
            return Err(problem("The temporary database did not start in time.", "Check that this computer is not overloaded, then test again."));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    let same = |version: String| {
        let (was, is) = (m.kind.series(&m.version), m.kind.series(&version));
        // Before 0.2.1, Valkey was noted as the Redis it says it is.
        let old_note = version.contains("Valkey") && !m.version.contains("Valkey");
        if (was == is || old_note) && m.kind.exactly(&version) == m.kind {
            return Ok(());
        }
        Err(problem(
            format!("The backup came from {} {was}, but the image {} now holds {} {is}.", m.kind.name(), m.image, m.kind.exactly(&version).name()),
            format!("Run `docker pull {}`, then test again.", m.kind.image(&m.version)),
        ))
    };
    if m.kind != Kind::Redis {
        same(scratch.target(m.kind.lobby(), left()).session("dumpsure-restore")?.version()?)?;
    }

    say("Restoring the backup");
    file.seek(SeekFrom::Start(0)).map_err(|e| file_problem("read", Path::new(&b.file), &e))?;
    let done = if m.kind == Kind::Postgresql {
        db::restore(scratch, file, m, left())
    } else {
        db::restore(scratch, &mut GzDecoder::new(file), m, left())
    };
    done.map_err(|p| problem(format!("The backup did not restore. {}", p.what), AGAIN))?;

    let (table, row) = m.kind.words();
    say(&format!("Comparing {table}s and {row}s"));
    let mut session = scratch.target(&m.database, left()).session("dumpsure-restore")?;
    if m.kind == Kind::Redis {
        same(session.version()?)?;
    }
    let back = session.tables()?;
    if m.row_counts != "exact" {
        let keys: i64 = back.iter().map(|t| t.rows).sum();
        return Ok(format!("Redis loaded all of it, {}. The count could not be compared, because it holds a new type of value.", count(keys, row)));
    }
    let differences = compare(m.kind, &m.tables, &back);
    if !differences.is_empty() {
        let more = differences.len().saturating_sub(3);
        let mut text = differences.into_iter().take(3).collect::<Vec<_>>().join(" ");
        if more > 0 {
            text += &format!(" And {} with problems.", count(more as i64, &format!("more {table}")));
        }
        return Err(problem(format!("The restored copy is not complete. {text}"), AGAIN));
    }
    let rows: i64 = m.tables.iter().map(|t| t.rows).sum();
    let mut note = format!("{} and {} match.", count(m.tables.len() as i64, table), count(rows, row));

    if let Some(f) = fresh {
        let check = "Check that your app is still saving data, and that this is the right database.";
        let name = format!("{}.{}", f.table, f.column);
        let newest = session.newest(&f.schema, &f.table, &f.column).map_err(|p| {
            problem(
                format!("The backup restored, but {name} could not be checked for new data. {}", p.what),
                "Open Change on the main page and pick the table again.",
            )
        })?;
        let Some(at) = newest else {
            return Err(problem(format!("The backup restored, but {name} has no dates in it."), check));
        };
        let hours = (b.started - at).max(0) / 3600;
        if hours >= f.hours {
            return Err(problem(
                format!("The backup restored, but its data is old: the newest {name} was {} before the backup.", age(hours)),
                check,
            ));
        }
        note += &format!(" Newest {name}: {} before the backup.", age(hours));
    }
    Ok(note)
}

fn age(hours: i64) -> String {
    match hours {
        0 => "less than an hour".into(),
        1..=47 => count(hours, "hour"),
        _ => count(hours / 24, "day"),
    }
}

/// What is missing or different after restoring, in plain words.
fn compare(kind: Kind, before: &[Table], after: &[Table]) -> Vec<String> {
    let (table, row) = kind.words();
    let found: BTreeMap<_, _> = after.iter().map(|t| ((&t.schema, &t.name), t.rows)).collect();
    before
        .iter()
        .filter_map(|t| match found.get(&(&t.schema, &t.name)) {
            None => Some(format!("The {table} {} is missing.", t.label())),
            Some(n) if *n != t.rows => {
                Some(format!("The {table} {} has {}, but should have {}.", t.label(), count(*n, row), count(t.rows, row)))
            }
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(name: &str, rows: i64) -> Table {
        Table { schema: "public".into(), name: name.into(), rows }
    }

    #[test]
    fn finds_every_difference() {
        assert!(compare(Kind::Postgresql, &[t("a", 1)], &[t("a", 1), t("extra", 9)]).is_empty());
        let d = compare(Kind::Postgresql, &[t("a", 1), t("b", 2), t("c", 3)], &[t("a", 1), t("b", 1)]);
        assert_eq!(d, ["The table public.b has 1 row, but should have 2 rows.", "The table public.c is missing."]);
    }

    #[test]
    fn ages() {
        assert_eq!((age(0), age(1), age(50)), ("less than an hour".into(), "1 hour".into(), "2 days".into()));
    }
}
