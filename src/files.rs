//! Backs up a folder or a Docker volume as a normal .tar.gz file.
//!
//! The copying is done by this same program, started once more. For a volume it
//! runs inside a container made from an empty image, where the volume is
//! read-only and there is no network. SQLite files are copied through SQLite
//! itself, because a plain copy of one in use can lose data.

use crate::{
    db::Kind,
    docker::{docker, spawn, Container, Running, LABEL},
    util::{count, hex, problem, tool, Problem, Res},
};
use rusqlite::{backup::StepResult, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs::{self, File, Metadata},
    io::{self, Read, Write},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// Where files live, in place of a container's name. Docker allows no spaces in those.
pub const VOLUME: &str = "a Docker volume";
pub const FOLDER: &str = "a folder";
const EMPTY: &str = "dumpsure-empty:1";
/// Files that give away a database server, whose files change together.
const SERVERS: [(&str, &str); 3] = [("postmaster.pid", "a running PostgreSQL"), ("ibdata1", "MySQL or MariaDB"), ("WiredTiger", "MongoDB")];
const SIDES: [&str; 3] = ["-wal", "-shm", "-journal"];

/// What a copy holds. The digest covers every name, owner, right and byte.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct Contents {
    pub files: i64,
    pub bytes: u64,
    pub digest: String,
    /// How many of the files are SQLite databases.
    pub sqlite: i64,
    /// The largest of those.
    #[serde(default)]
    pub largest_sqlite: u64,
    /// Files that were rewritten while they were being copied.
    #[serde(default)]
    pub changed: i64,
    /// The first file with a problem, in words.
    #[serde(default)]
    pub note: Option<String>,
}

/// The stand-in for a container, if the name means files.
pub fn source(name: &str) -> Option<Container> {
    let name = [VOLUME, FOLDER].into_iter().find(|n| *n == name)?;
    Some(Container { kind: Kind::Files, image_id: String::new(), id: String::new(), name: name.into(), image: String::new() })
}

pub struct Volume {
    pub name: String,
    /// Running containers that use it.
    pub used_by: Vec<String>,
    /// The database that keeps its data here, if any.
    pub database: Option<String>,
}

/// Volumes with a name of their own.
pub fn volumes() -> Res<Vec<Volume>> {
    let ids = docker(&["ps", "-q", "--no-trunc"])?;
    let mut args = vec!["inspect", "--type", "container", "--format",
        "{{.Name}}|{{.Config.Image}}|{{json .Config.ExposedPorts}}|{{range .Mounts}}{{if eq .Type \"volume\"}}{{.Name}} {{end}}{{end}}"];
    args.extend(ids.split_whitespace());
    // A container may disappear in between. Then only this extra information is missing.
    let users = if ids.trim().is_empty() { String::new() } else { docker(&args).unwrap_or_default() };
    let all = docker(&["volume", "ls", "--format", &format!("{{{{.Name}}}}|{{{{.Label \"{LABEL}\"}}}}")])?;
    let mut out: Vec<Volume> = all.lines().filter_map(|l| l.split_once('|')).filter(|(name, ours)| {
        ours.is_empty() && !(name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit()))
    }).map(|(name, _)| {
        let mut v = Volume { name: name.into(), used_by: vec![], database: None };
        for line in users.lines() {
            let mut p = line.split('|');
            let (Some(user), Some(image), Some(ports), Some(mounts)) = (p.next(), p.next(), p.next(), p.next()) else { continue };
            if mounts.split(' ').any(|m| m == name) {
                let user = user.trim_start_matches('/');
                if Kind::of(ports, image).is_some() {
                    v.database = Some(user.into());
                }
                v.used_by.push(user.into());
            }
        }
        v
    }).collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Makes sure that this can be backed up, and returns its exact name.
pub fn check(container: &str, name: &str, keep_in: Option<&Path>) -> Res<String> {
    if container == VOLUME {
        let v = volumes()?.into_iter().find(|v| v.name == name).ok_or_else(|| {
            problem(format!("There is no Docker volume called \"{name}\"."), "Check its name with `docker volume ls`.")
        })?;
        if let Some(d) = v.database {
            return Err(problem(
                format!("\"{name}\" holds the live data of the database in {d}, and copying those files while it runs gives a broken backup."),
                format!("Add {d} as a database instead. That is safe while it runs."),
            ));
        }
        return Ok(v.name);
    }
    let path = Path::new(name.trim());
    if !path.is_absolute() {
        return Err(problem("The folder must be a full path.", "Start it with /, for example /srv/website."));
    }
    let real = path.canonicalize().map_err(|e| unreadable(path, &e))?;
    if !real.is_dir() {
        return Err(problem(format!("{} is not a folder.", real.display()), "Pick the folder that holds the file."));
    }
    if ["/", "/proc", "/sys", "/dev"].iter().any(|p| real == Path::new(p)) {
        return Err(problem(format!("{} cannot be backed up as a whole.", real.display()), "Pick the folder that holds your own files, such as /srv or /home."));
    }
    let empty = fs::read_dir(&real).map_err(|e| unreadable(&real, &e))?.next().is_none();
    if empty {
        return Err(nothing(name));
    }
    if keep_in.is_some_and(|k| k.starts_with(&real) || k.canonicalize().is_ok_and(|k| k.starts_with(&real))) {
        return Err(problem("The backups would be kept inside the folder that is being backed up.", "Keep them in another folder, best on another disk."));
    }
    real.to_str().map(String::from).ok_or_else(|| problem("The name of this folder has characters Dumpsure cannot keep.", "Rename the folder, or pick the one above it."))
}

pub fn nothing(name: &str) -> Problem {
    problem(
        format!("\"{name}\" has no files in it, so there is nothing to back up."),
        "Check that you picked the right one, and that its disk is connected. Your older backups are untouched.",
    )
}

fn unreadable(path: &Path, e: &io::Error) -> Problem {
    match e.kind() {
        io::ErrorKind::NotFound => problem(format!("{} is not there.", path.display()), "Check the name, and that its disk is connected."),
        io::ErrorKind::PermissionDenied => problem(
            format!("Dumpsure may not read {}.", path.display()),
            "Let the user who runs Dumpsure read it, or run Dumpsure as root.",
        ),
        _ => problem(format!("Could not read {}: {e}.", path.display()), "Check that the disk is connected and healthy, then try again."),
    }
}

/// The name of the temporary container of one job.
pub fn helper_name(owner: &str, job: &str, id: i64) -> String {
    format!("dumpsure-{job}-{}-{id}", &owner[..8])
}

/// Where this program is on disk, also after an update replaced it.
fn myself() -> Res<PathBuf> {
    let path = std::env::current_exe().unwrap_or_default();
    let name = path.to_string_lossy();
    let path = PathBuf::from(name.strip_suffix(" (deleted)").unwrap_or(&name));
    if path.is_file() { Ok(path) } else { Err(problem("Dumpsure could not find its own program file. It may have been moved.", "Restart Dumpsure, then try again.")) }
}

/// Starts this program in an empty container of its own, with one volume at /data.
fn helper(owner: &str, name: &str, mounts: &[String], caps: &[&str], job: &[&str], limit: u64) -> Res<Running> {
    if docker(&["image", "inspect", EMPTY]).is_err() {
        let mut c = tool("docker", 60);
        c.args(["import", "--change", "LABEL dumpsure.empty=1", "-", EMPTY]);
        let mut run = spawn(c, "Docker", Kind::Files)?;
        // An archive with nothing in it: 0 bytes, nothing is downloaded.
        if let Some(mut i) = run.input.take() {
            let _ = io::copy(&mut io::repeat(0).take(10_240), &mut i);
        }
        // Docker answers with the image's id, and fails if nobody listens.
        if let Some(mut o) = run.output.take() {
            let _ = io::copy(&mut o, &mut io::sink());
        }
        run.finish()?;
    }
    let me = myself()?;
    let mut c = tool("docker", limit);
    c.args(["run", "-i", "--pull", "never", "--name", name, "--label", &format!("{LABEL}={owner}"), "--network", "none", "--read-only", "--user", "0:0",
        "--cpus", "1", "--memory", "256m", "--memory-swap", "256m", "--pids-limit", "64", "--security-opt", "no-new-privileges",
        "--log-driver", "none", "--cap-drop", "ALL"]);
    for cap in caps {
        c.args(["--cap-add", cap]);
    }
    for m in mounts {
        c.args(["-v", m]);
    }
    c.args(["-v", &format!("{}:/dumpsure:ro", me.display())]);
    if !cfg!(target_feature = "crt-static") {
        // Only for builds that need the system's own libraries.
        for lib in ["/lib", "/lib64", "/usr/lib"] {
            if Path::new(lib).exists() {
                c.args(["-v", &format!("{lib}:{lib}:ro")]);
            }
        }
    }
    c.args([EMPTY, "/dumpsure", "inside"]).args(job);
    spawn(c, "the temporary container", Kind::Files)
}

/// Where a job on the live files works. `work` is an empty folder, or for a
/// volume the name of a temporary volume, to put safe SQLite copies in.
pub struct Job<'a> {
    pub container: &'a str,
    pub name: &'a str,
    pub owner: &'a str,
    pub id: i64,
    pub limit: u64,
}

impl Job<'_> {
    pub fn start(&self, what: &str, work: &Path) -> Res<Running> {
        let mut run = if self.container == VOLUME {
            let name = helper_name(self.owner, what, self.id);
            docker(&["volume", "create", "--label", &format!("{LABEL}={}", self.owner), &name])?;
            let mounts = [format!("{}:/data:ro,nocopy", self.name), format!("{name}:/work")];
            helper(self.owner, &name, &mounts, &["DAC_READ_SEARCH", "DAC_OVERRIDE"], &[what, "/data", "/work"], self.limit)?
        } else {
            let me = myself()?;
            let mut c = tool(&me.to_string_lossy(), self.limit);
            c.args(["inside", what, self.name]).arg(work);
            spawn(c, self.name, Kind::Files)?
        };
        run.input = None;
        Ok(run)
    }

    /// Looks through the files without copying them.
    pub fn measure(&self, work: &Path) -> Res<Contents> {
        let mut run = self.start("measure", work)?;
        run.output = None;
        report(&run.said()?)
    }
}

/// Puts a backup into a new temporary volume and reads back what arrived.
pub fn unpack(owner: &str, id: i64, from: &mut impl Read, limit: u64) -> Res<Contents> {
    let name = helper_name(owner, "test", id);
    docker(&["volume", "create", "--label", &format!("{LABEL}={owner}"), &name])?;
    let mut run = helper(owner, &name, &[format!("{name}:/data")], &["CHOWN", "DAC_OVERRIDE", "FOWNER", "FSETID"], &["unpack", "/data"], limit)?;
    run.output = None;
    if let Some(mut i) = run.input.take() {
        // If it gives up early this write fails, and said() tells why.
        let _ = io::copy(from, &mut i);
    }
    report(&run.said()?)
}

/// The last line a job writes says what it saw.
pub fn report(text: &str) -> Res<Contents> {
    text.lines().last().and_then(|l| serde_json::from_str(l).ok()).ok_or_else(|| {
        problem("The copy ended before it was complete.", "Try again, and report this if it repeats.")
    })
}

// ---- What runs in the second process ----

/// `dumpsure inside <measure|pack|unpack> <folder> [work]`
pub fn inside(words: &[&str]) -> Res<()> {
    let contents = match words {
        ["measure", dir, _] => {
            let mut c = Contents::default();
            walk(Path::new(dir), Path::new(""), &mut |i| {
                if i.meta.is_file() {
                    c.files += 1;
                    c.bytes += i.meta.len();
                    if is_sqlite(&i.path) {
                        c.largest_sqlite = c.largest_sqlite.max(i.meta.len() + fs::metadata(side(&i.path, "-wal")).map_or(0, |m| m.len()));
                    }
                }
                Ok(())
            })?;
            c
        }
        ["pack", dir, work] => pack(Path::new(dir), Path::new(work), io::BufWriter::with_capacity(256 * 1024, io::stdout().lock()))?,
        ["unpack", dir] => {
            let mut a = tar::Archive::new(io::BufReader::with_capacity(256 * 1024, io::stdin().lock()));
            a.set_preserve_permissions(true);
            a.set_preserve_ownerships(true);
            a.unpack(dir).map_err(|e| {
                // The first message only names the file. The reason is below it.
                let mut why = e.to_string();
                let mut next = std::error::Error::source(&e);
                while let Some(n) = next {
                    why = format!("{why}: {n}");
                    next = n.source();
                }
                problem(format!("The archive could not be unpacked: {why}."), "Back up again, then test the new backup.")
            })?;
            read_back(Path::new(dir))?
        }
        _ => return Err(problem("That command was not understood.", "Run `dumpsure help` to see how to use it.")),
    };
    eprintln!("{}", serde_json::to_string(&contents).expect("plain data"));
    Ok(())
}

struct Item {
    path: PathBuf,
    /// Its name inside the backup.
    name: PathBuf,
    meta: Metadata,
}

/// Visits everything below a folder, always in the same order. The files that
/// SQLite keeps beside a database are left out: its copy already includes them.
fn walk(dir: &Path, name: &Path, visit: &mut dyn FnMut(&Item) -> Res<()>) -> Res<()> {
    let list = |e| unreadable(dir, &e);
    let mut all: Vec<OsString> = match fs::read_dir(dir) {
        // Removed since it was listed.
        Err(e) if e.kind() == io::ErrorKind::NotFound && !name.as_os_str().is_empty() => return Ok(()),
        r => r.map_err(list)?.map(|e| e.map(|e| e.file_name())).collect::<Result<_, _>>().map_err(list)?,
    };
    all.sort();
    let mut skip = BTreeSet::new();
    for n in all {
        if skip.contains(&n) {
            continue;
        }
        let path = dir.join(&n);
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(unreadable(&path, &e)),
        };
        if meta.is_file() && is_sqlite(&path) {
            skip.extend(SIDES.map(|s| side(Path::new(&n), s).into_os_string()));
        }
        let item = Item { name: name.join(&n), path, meta };
        visit(&item)?;
        if item.meta.is_dir() {
            walk(&item.path, &item.name, visit)?;
        }
    }
    Ok(())
}

fn side(path: &Path, end: &str) -> PathBuf {
    crate::backup::with(path, end)
}

fn is_sqlite(path: &Path) -> bool {
    let mut head = [0u8; 16];
    File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok() && &head == b"SQLite format 3\0"
}

/// Adds up what a copy holds.
#[derive(Default)]
struct Tally {
    hash: Sha256,
    out: Contents,
}

impl Tally {
    /// `what` is a file's checksum or a link's target.
    fn add(&mut self, name: &Path, meta: &Metadata, size: u64, what: &[u8]) {
        let (kind, time) = if meta.is_file() { ('f', meta.mtime()) } else if meta.is_dir() { ('d', 0) } else { ('l', 0) };
        // Rights of a link mean nothing, and differ between systems.
        let mode = if kind == 'l' { 0 } else { meta.mode() & 0o7777 };
        self.hash.update(format!("{kind} {mode:o} {} {} {size} {time} {} ", meta.uid(), meta.gid(), hex(what)));
        self.hash.update(name.as_os_str().as_bytes());
        self.hash.update([0]);
        if kind == 'f' {
            self.out.files += 1;
            self.out.bytes += size;
        }
    }

    fn finish(mut self) -> Contents {
        self.out.digest = hex(&self.hash.finalize());
        self.out
    }
}

/// Exactly `left` bytes of a file, with their checksum. One that became shorter
/// in the meantime is filled up, because its size is already written down.
struct Exact<'a> {
    file: &'a mut dyn Read,
    left: u64,
    hash: Sha256,
    short: bool,
}

impl Read for Exact<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let want = buf.len().min(usize::try_from(self.left).unwrap_or(usize::MAX));
        if want == 0 {
            return Ok(0);
        }
        let mut n = if self.short { 0 } else { self.file.read(&mut buf[..want])? };
        if n == 0 {
            self.short = true;
            buf[..want].fill(0);
            n = want;
        }
        self.left -= n as u64;
        self.hash.update(&buf[..n]);
        Ok(n)
    }
}

fn header(meta: &Metadata, kind: tar::EntryType, size: u64) -> tar::Header {
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(kind);
    h.set_mode(meta.mode() & 0o7777);
    h.set_uid(meta.uid().into());
    h.set_gid(meta.gid().into());
    h.set_mtime(u64::try_from(meta.mtime()).unwrap_or(0));
    h.set_size(size);
    h
}

/// A failed write means that nobody listens any more, so the words hardly matter.
fn lost(e: io::Error) -> Problem {
    problem(format!("The copy was cut short: {e}."), "Try again.")
}

fn pack(dir: &Path, work: &Path, out: impl Write) -> Res<Contents> {
    let mut tar = tar::Builder::new(out);
    let mut tally = Tally::default();
    let root = fs::metadata(dir).map_err(|e| unreadable(dir, &e))?;
    tar.append_data(&mut header(&root, tar::EntryType::Directory, 0), "./", io::empty()).map_err(lost)?;
    walk(dir, Path::new(""), &mut |i| {
        if i.meta.is_dir() {
            tar.append_data(&mut header(&i.meta, tar::EntryType::Directory, 0), &i.name, io::empty()).map_err(lost)?;
            tally.add(&i.name, &i.meta, 0, b"");
        } else if i.meta.is_symlink() {
            let Ok(to) = fs::read_link(&i.path) else { return Ok(()) };
            let to = to.as_os_str().as_bytes();
            let mut h = header(&i.meta, tar::EntryType::Symlink, 0);
            if h.set_link_name_literal(to).is_err() {
                // Too long for the normal place: tar's way is an entry of its own before it.
                let mut long = tar::Header::new_gnu();
                long.set_entry_type(tar::EntryType::GNULongLink);
                long.set_mode(0o644);
                long.set_size(to.len() as u64 + 1);
                tar.append_data(&mut long, "././@LongLink", to.chain(&[0u8][..])).map_err(lost)?;
                h.set_link_name_literal(&to[..99]).map_err(lost)?;
            }
            tar.append_data(&mut h, &i.name, io::empty()).map_err(lost)?;
            tally.add(&i.name, &i.meta, 0, to);
        } else if i.meta.is_file() {
            if let Some((_, server)) = SERVERS.iter().find(|(f, _)| i.path.file_name().is_some_and(|n| n == *f)) {
                let at = i.name.parent().filter(|p| !p.as_os_str().is_empty()).map_or("This".into(), |p| format!("The folder {}", p.display()));
                tally.out.changed += 1;
                tally.out.note.get_or_insert(format!("{at} holds the data of {server}, which is not safe to copy while it runs"));
            }
            let safe = if is_sqlite(&i.path) {
                tally.out.sqlite += 1;
                match copy_sqlite(&i.path, work) {
                    Ok(copy) => Some(copy),
                    Err(why) => {
                        tally.out.changed += 1;
                        tally.out.note.get_or_insert(format!("The SQLite database {} could not be copied safely ({why})", i.name.display()));
                        None
                    }
                }
            } else {
                None
            };
            add_file(&mut tar, &mut tally, i, safe.as_deref())?;
        }
        // Sockets, pipes and devices hold no data.
        Ok(())
    })?;
    tar.into_inner().and_then(|mut w| w.flush()).map_err(lost)?;
    Ok(tally.finish())
}

/// Adds one file, or the safe copy that stands in for it.
fn add_file(tar: &mut tar::Builder<impl Write>, tally: &mut Tally, i: &Item, safe: Option<&Path>) -> Res<()> {
    for attempt in 0.. {
        let mut f = match File::open(safe.unwrap_or(&i.path)) {
            Ok(f) => f,
            // Removed since it was listed.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(unreadable(&i.path, &e)),
        };
        let broken = |e| unreadable(&i.path, &e);
        let before = f.metadata().map_err(broken)?;
        let size = before.len();
        // Grown is fine: logs do that, and what was there before is copied.
        let rewritten = |m: &Metadata| m.len() <= size && (m.mtime(), m.mtime_nsec(), m.len()) != (before.mtime(), before.mtime_nsec(), size);
        // Small files are read whole first, so one that changes can be read again.
        let small = if size <= 4_000_000 {
            let mut all = Vec::with_capacity(size as usize);
            (&mut f).take(size).read_to_end(&mut all).map_err(broken)?;
            if attempt < 3 && rewritten(&f.metadata().map_err(broken)?) {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            Some(all)
        } else {
            None
        };
        // The safe copy keeps the owner, rights and time of the original.
        let meta = if safe.is_some() { &i.meta } else { &before };
        let mut slice = small.as_deref();
        let from: &mut dyn Read = if let Some(s) = slice.as_mut() { s } else { &mut f };
        let mut exact = Exact { file: from, left: size, hash: Sha256::new(), short: false };
        tar.append_data(&mut header(meta, tar::EntryType::Regular, size), &i.name, &mut exact).map_err(lost)?;
        let (hash, short) = (exact.hash.finalize(), exact.short);
        if short || rewritten(&f.metadata().map_err(broken)?) {
            tally.out.changed += 1;
            tally.out.note.get_or_insert(format!("{} was changed while it was being copied", i.name.display()));
        }
        tally.add(&i.name, meta, size, &hash);
        return Ok(());
    }
    Ok(())
}

/// Reads everything below a folder again, and has SQLite check its databases.
fn read_back(dir: &Path) -> Res<Contents> {
    let mut tally = Tally::default();
    let mut sqlite = vec![];
    walk(dir, Path::new(""), &mut |i| {
        if i.meta.is_file() {
            let mut hash = Sha256::new();
            let mut f = File::open(&i.path).map_err(|e| unreadable(&i.path, &e))?;
            let size = io::copy(&mut f, &mut Sink(&mut hash)).map_err(|e| unreadable(&i.path, &e))?;
            tally.add(&i.name, &i.meta, size, &hash.finalize());
            if is_sqlite(&i.path) {
                sqlite.push((i.path.clone(), i.name.clone()));
            }
        } else if i.meta.is_symlink() {
            let to = fs::read_link(&i.path).map_err(|e| unreadable(&i.path, &e))?;
            tally.add(&i.name, &i.meta, 0, to.as_os_str().as_bytes());
        } else {
            tally.add(&i.name, &i.meta, 0, b"");
        }
        Ok(())
    })?;
    tally.out.sqlite = sqlite.len() as i64;
    for (path, name) in sqlite {
        if let Err(why) = Connection::open(&path).map_err(|e| e.to_string()).and_then(|c| healthy(&c)) {
            tally.out.note = Some(format!("The SQLite database {} is damaged: {why}", name.display()));
            break;
        }
    }
    Ok(tally.finish())
}

struct Sink<'a>(&'a mut Sha256);

impl Write for Sink<'_> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.0.update(b);
        Ok(b.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn healthy(c: &Connection) -> Result<(), String> {
    match c.query_row("pragma integrity_check(1)", [], |r| r.get::<_, String>(0)) {
        Ok(s) if s == "ok" => Ok(()),
        Ok(s) => Err(s),
        // It uses an extension of its app, which only the app can check.
        Err(e) if e.to_string().contains("no such") || e.to_string().contains("unknown") => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// Copies a database that may be in use. Never writes beside the original.
fn copy_sqlite(from: &Path, work: &Path) -> Result<PathBuf, String> {
    let to = work.join("copy.db");
    let clear = || {
        for s in ["", "-wal", "-shm", "-journal"] {
            let _ = fs::remove_file(side(&to, s));
        }
    };
    let mut uri = "file:".to_string();
    for b in from.as_os_str().as_bytes() {
        match b {
            b'/' | b'.' | b'-' | b'_' | b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' => uri.push(*b as char),
            _ => uri += &format!("%{b:02x}"),
        }
    }
    // Without readonly_shm, SQLite would create a file beside the original.
    uri += "?mode=ro&readonly_shm=1";
    let online = || -> rusqlite::Result<bool> {
        let live = Connection::open_with_flags(&uri, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        let mut copy = Connection::open(&to)?;
        copy.execute_batch("pragma synchronous=off")?;
        let end = Instant::now() + Duration::from_secs(20);
        let b = rusqlite::backup::Backup::new(&live, &mut copy)?;
        // All in one go, so it is one single moment.
        while b.step(-1)? != StepResult::Done {
            if Instant::now() > end {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(true)
    };
    clear();
    if online().unwrap_or(false) {
        return Ok(to);
    }
    // For example after its app was killed: only a writer could tidy up, so do
    // that on a plain copy. SQLite's own check tells whether the copy is whole.
    let mut why = String::new();
    for _ in 0..3 {
        clear();
        let go = || -> Result<(), String> {
            for s in ["", "-wal", "-journal"] {
                match File::open(side(from, s)) {
                    Ok(mut f) => io::copy(&mut f, &mut File::create(side(&to, s)).map_err(|e| e.to_string())?).map(|_| ()).map_err(|e| e.to_string())?,
                    Err(e) if e.kind() == io::ErrorKind::NotFound && !s.is_empty() => {}
                    Err(e) => return Err(e.to_string()),
                }
            }
            let c = Connection::open(&to).map_err(|e| e.to_string())?;
            // Puts the side file into the main one, which is all that gets saved.
            let left: i64 = c.query_row("pragma wal_checkpoint(truncate)", [], |r| r.get(0)).map_err(|e| e.to_string())?;
            if left != 0 {
                return Err("its latest changes could not be read".into());
            }
            healthy(&c)
        };
        match go() {
            Ok(()) => return Ok(to),
            Err(e) => why = e,
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(why)
}

/// What is wrong after a restore, compared with what was backed up.
pub fn compare(before: &Contents, after: &Contents) -> Option<Problem> {
    let again = "Back up again, then test the new backup. Keep your older backups until one passes.";
    if after.files != before.files {
        return Some(problem(format!("The restored copy is not complete: {} came back, but {} were backed up.", count(after.files, "file"), count(before.files, "file")), again));
    }
    if after.digest != before.digest {
        return Some(problem("The restored files are not the same as the ones that were backed up.", again));
    }
    after.note.as_ref().map(|n| {
        problem(format!("Every file came back. {n}."), "The original is probably damaged too. Check it soon, and keep your older backups.")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ds-files-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("in")).unwrap();
        fs::create_dir_all(d.join("work")).unwrap();
        fs::create_dir_all(d.join("out")).unwrap();
        d
    }

    /// Packs in/ and unpacks it to out/. Returns both reports.
    fn round(d: &Path) -> (Contents, Contents) {
        let mut tar = vec![];
        let packed = pack(&d.join("in"), &d.join("work"), &mut tar).unwrap();
        let mut a = tar::Archive::new(&tar[..]);
        a.set_preserve_permissions(true);
        a.unpack(d.join("out")).unwrap();
        (packed, read_back(&d.join("out")).unwrap())
    }

    #[test]
    fn everything_comes_back_the_same() {
        let d = temp("same");
        let i = d.join("in");
        let long = "a long name ".repeat(12);
        fs::create_dir_all(i.join(&long).join("ভাষা")).unwrap();
        fs::write(i.join(&long).join("ভাষা").join(std::ffi::OsStr::from_bytes(b"bad\xff\nname")), "x").unwrap();
        fs::write(i.join("empty"), "").unwrap();
        fs::write(i.join("big"), vec![7u8; 5_000_001]).unwrap();
        fs::write(i.join("run.sh"), "#!/bin/sh").unwrap();
        fs::set_permissions(i.join("run.sh"), fs::Permissions::from_mode(0o4750)).unwrap();
        fs::create_dir(i.join("closed")).unwrap();
        fs::write(i.join("closed/in"), "x").unwrap();
        fs::set_permissions(i.join("closed"), fs::Permissions::from_mode(0o555)).unwrap();
        for (n, to) in [("dot", "./empty".to_string()), ("gone", "/not/there".into()), ("far", "x/".repeat(90))] {
            symlink(to, i.join(n)).unwrap();
        }
        let _socket = std::os::unix::net::UnixListener::bind(i.join("s")).unwrap();
        let (a, b) = round(&d);
        assert_eq!((a.files, a.changed), (5, 0));
        assert!(compare(&a, &b).is_none(), "{a:?} {b:?}");
        // One changed byte, or one changed right, is noticed.
        fs::set_permissions(d.join("out/empty"), fs::Permissions::from_mode(0o600)).unwrap();
        assert!(compare(&a, &read_back(&d.join("out")).unwrap()).is_some());
        for x in ["in", "out"] {
            fs::set_permissions(d.join(x).join("closed"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn data_of_a_database_server_is_noticed() {
        let d = temp("server");
        fs::create_dir(d.join("in/db")).unwrap();
        fs::write(d.join("in/db/WiredTiger"), "x").unwrap();
        let (a, _) = round(&d);
        assert_eq!(a.note.as_deref(), Some("The folder db holds the data of MongoDB, which is not safe to copy while it runs"));
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn sqlite_in_use_is_copied_whole() {
        for mode in ["wal", "delete"] {
            let d = temp(&format!("sqlite-{mode}"));
            let path = d.join("in/app 100%.db");
            let c = Connection::open(&path).unwrap();
            c.execute_batch(&format!("pragma journal_mode={mode}; create table t(a); insert into t values(1),(2),(3);")).unwrap();
            let names = || fs::read_dir(d.join("in")).unwrap().count();
            let before = names();
            let (a, b) = round(&d);
            assert_eq!(names(), before, "something was written beside the original");
            assert_eq!((a.files, a.sqlite, a.changed), (1, 1, 0), "{a:?}");
            assert!(compare(&a, &b).is_none(), "{a:?} {b:?}");
            let copy = Connection::open(d.join("out/app 100%.db")).unwrap();
            assert_eq!(copy.query_row("select count(*) from t", [], |r| r.get::<_, i64>(0)).unwrap(), 3);
            fs::remove_dir_all(d).unwrap();
        }
    }

    #[test]
    fn sqlite_left_by_a_killed_app_is_whole_too() {
        let d = temp("killed");
        let c = Connection::open(d.join("app.db")).unwrap();
        c.execute_batch("pragma journal_mode=wal; create table t(a); insert into t values(1),(2),(3);").unwrap();
        // As a killed app leaves it, with nobody to share the side file with.
        for s in ["", "-wal"] {
            fs::copy(d.join(format!("app.db{s}")), d.join(format!("in/app.db{s}"))).unwrap();
        }
        let (a, _) = round(&d);
        assert_eq!((a.files, a.changed), (1, 0), "{a:?}");
        assert!(!d.join("in/app.db-shm").exists(), "something was written beside the original");
        let copy = Connection::open(d.join("out/app.db")).unwrap();
        assert_eq!(copy.query_row("select count(*) from t", [], |r| r.get::<_, i64>(0)).unwrap(), 3);
        fs::remove_dir_all(d).unwrap();
    }
}
