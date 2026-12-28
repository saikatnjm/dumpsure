mod alerts;
mod backup;
mod db;
mod docker;
mod files;
mod mongo;
mod mysql;
mod place;
mod plan;
mod postgres;
mod redis;
mod restore;
mod store;
mod util;
mod web;

use std::{path::PathBuf, process::ExitCode, time::Instant};
use store::Store;
use util::{count, file_problem, iso, problem, size, Problem, Res};

const HELP: &str = "\
Dumpsure: simple backups for databases, Docker volumes and folders

  dumpsure find                          show database containers
  dumpsure find <container>              show the databases inside one
  dumpsure backup <container> <database> --to <folder>
                                         back up one database now
                                         (<folder> can be s3://bucket/folder, once
                                         the bucket is set up on the web page)
  dumpsure test <container> <database>   restore the last backup into a temporary
                                         database and check every table
                                         (for Redis, the database is \"all keys\")
  dumpsure backup volume <name> --to <folder>
  dumpsure backup folder <path> --to <folder>
                                         back up files; test them the same way
  dumpsure list                          show recent backups
  dumpsure serve                         start the web page
  dumpsure reset-password                forget the web page's password

Options
  --user <name>            database user (default: the container's own)
  --password-file <file>   file holding the password, if one is needed
  --keep-free <MB>         free disk space to always leave (default: 100)
  --max-minutes <n>        give up on a backup or test after this long (default: 360)
  --listen <address>       where the web page answers (default: 127.0.0.1:7432)
  --data <folder>          where Dumpsure keeps its history
";

struct Args {
    words: Vec<String>,
    to: Option<PathBuf>,
    user: Option<String>,
    password: Option<String>,
    keep_free: u64,
    limit: u64,
    data: PathBuf,
    listen: String,
}

fn usage(what: String) -> Problem {
    problem(what, "Run `dumpsure help` to see how to use it.")
}

fn default_data() -> PathBuf {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return "/var/lib/dumpsure".into();
    }
    var("XDG_DATA_HOME")
        .or_else(|| var("HOME").map(|h| h.join(".local/share")))
        .unwrap_or_else(|| ".".into())
        .join("dumpsure")
}

fn parse() -> Res<Args> {
    let mut a = Args {
        words: vec![], to: None, user: None, password: None,
        keep_free: 100_000_000, limit: 360 * 60, data: default_data(), listen: "127.0.0.1:7432".into(),
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        if !arg.starts_with("--") {
            a.words.push(arg);
            continue;
        }
        if arg == "--help" {
            a.words = vec!["help".into()];
            return Ok(a);
        }
        if arg == "--version" {
            a.words = vec!["version".into()];
            return Ok(a);
        }
        let known = ["--to", "--user", "--password-file", "--keep-free", "--max-minutes", "--data", "--listen"];
        if !known.contains(&arg.as_str()) {
            return Err(usage(format!("There is no option called {arg}.")));
        }
        let v = it.next().ok_or_else(|| usage(format!("{arg} needs a value.")))?;
        let number = |v: &str| v.parse::<u64>().map_err(|_| usage(format!("{arg} needs a whole number, not \"{v}\".")));
        match arg.as_str() {
            "--to" => a.to = Some(v.into()),
            "--user" => a.user = Some(v),
            "--listen" => a.listen = v,
            "--data" => a.data = v.into(),
            "--keep-free" => a.keep_free = number(&v)?.saturating_mul(1_000_000),
            "--max-minutes" => {
                let m: f64 = v.parse().map_err(|_| usage(format!("{arg} needs a number, not \"{v}\".")))?;
                a.limit = (m * 60.0).max(5.0) as u64;
            }
            _ => {
                let p = PathBuf::from(v);
                let text = std::fs::read_to_string(&p).map_err(|e| file_problem("read", &p, &e))?;
                a.password = Some(text.lines().next().unwrap_or("").to_string());
            }
        }
    }
    Ok(a)
}

fn open(a: &Args) -> Res<(Store, Option<store::Lock>)> {
    let s = Store::open(&a.data)?;
    let lock = s.lock()?;
    if lock.is_some() {
        backup::recover(&s)?;
    }
    Ok((s, lock))
}

/// "volume" and "folder" stand in the place of a container's name.
fn place_of(word: &str) -> &str {
    match word {
        "volume" => files::VOLUME,
        "folder" => files::FOLDER,
        name => name,
    }
}

fn go(start: Instant) -> Res<()> {
    // Not for people: this program starts itself to copy and unpack files.
    let raw: Vec<_> = std::env::args_os().skip(1).collect();
    if raw.first().is_some_and(|w| w == "inside") {
        let words: Vec<&str> = raw[1..].iter().filter_map(|w| w.to_str()).collect();
        return files::inside(&words);
    }
    let a = parse()?;
    let words: Vec<&str> = a.words.iter().map(String::as_str).collect();
    match words[..] {
        [] | ["help"] => print!("{HELP}"),
        ["version"] => println!("dumpsure {}", env!("CARGO_PKG_VERSION")),
        ["find"] => {
            let all = docker::containers()?;
            if all.is_empty() {
                println!("No running PostgreSQL, MySQL or MariaDB containers were found.");
            }
            for c in all {
                println!("{}  ({}, {})", c.name, c.kind.name(), c.image);
            }
        }
        ["find", name] => {
            let c = docker::container(name)?;
            let t = docker::Target {
                kind: c.kind, container: c.id, name: c.name, database: c.kind.lobby().into(),
                user: a.user, password: a.password, limit: 30,
            };
            for d in t.session("dumpsure-find")?.databases()? {
                println!("{d}");
            }
        }
        ["backup", container, database] => {
            let folder = a.to.clone().ok_or_else(|| usage("Where should the backup go? Add --to <folder>.".into()))?;
            let (s, lock) = open(&a)?;
            if lock.is_none() {
                return Err(problem("Another backup or test is already running.", "Wait for it to finish, then try again."));
            }
            let database = if files::source(place_of(container)).is_some() {
                let to = std::path::absolute(&folder).unwrap_or_else(|_| folder.clone());
                files::check(place_of(container), database, Some(&to))?
            } else {
                database.to_string()
            };
            let o = backup::Options {
                container: place_of(container).into(), database, folder,
                user: a.user, password: a.password, keep_free: a.keep_free, limit: a.limit,
            };
            let b = backup::run(&s, &o, &mut |step| println!("{step}..."))?;
            let [tables, rows] = b.kind.holds(b.tables, b.rows);
            println!("\nBacked up {}: {tables}, {rows}, {} saved", b.database, size(b.size as u64));
            println!("{}", b.file);
            if let Some(w) = b.warning {
                println!("\nWarning: {w}");
            }
            println!("\nNot restore-tested yet. To test it: dumpsure test {container} {}", b.database);
        }
        ["test", container, database] => {
            let (s, lock) = open(&a)?;
            if lock.is_none() {
                return Err(problem("A backup or test is already running.", "Wait for it to finish, then try again."));
            }
            let o = restore::Options { container: place_of(container).into(), database: database.into(), keep_free: a.keep_free, limit: a.limit };
            let t = restore::run(&s, &o, &mut |step| println!("{step}..."))?;
            println!("\nThis backup restores. {}", t.note.unwrap_or_default());
            println!("Backup from {}, tested in {}.", iso(t.backup_started), count((t.finished - t.started).max(1), "second"));
        }
        ["list"] => {
            let (s, _lock) = open(&a)?;
            let all = s.recent()?;
            if all.is_empty() {
                println!("No backups yet.");
            }
            for b in all {
                let state = match b.status.as_str() {
                    "ok" if b.removed > 0 => "removed, because it was old".into(),
                    "ok" => {
                        let tested = match s.test_of(b.id)? {
                            Some(t) if t.status == "ok" => "restore test passed",
                            Some(_) => "RESTORE TEST FAILED",
                            None => "not tested",
                        };
                        format!("saved, {}, {}, {tested}", size(b.size as u64), b.kind.holds(b.tables, b.rows).join(", "))
                    }
                    "running" => "running now".into(),
                    other => format!("{}: {}", other.to_uppercase(), b.error.as_deref().unwrap_or("").lines().next().unwrap_or("")),
                };
                if b.kind == db::Kind::Files {
                    println!("{}  {} ({})  {state}", iso(b.started), b.database, b.container);
                } else {
                    println!("{}  {}/{}  {state}", iso(b.started), b.container, b.database);
                }
            }
        }
        ["serve"] => {
            let (s, lock) = open(&a)?;
            drop(lock);
            web::serve(s, &a.data, &a.listen, a.keep_free, a.limit, start)?;
        }
        ["reset-password"] => {
            let s = Store::open(&a.data)?;
            let code = web::new_setup_code(&s)?;
            println!("The password was removed. Open the web page and enter this setup code: {code}");
        }
        _ => return Err(usage("That command was not understood.".into())),
    }
    Ok(())
}

fn main() -> ExitCode {
    let start = Instant::now();
    // SAFETY: umask cannot fail. Everything we create is private to this user.
    unsafe { libc::umask(0o077) };
    // Give big blocks, such as the 19 MB a password check needs, straight back to the system.
    #[cfg(target_env = "gnu")]
    // SAFETY: called before any other thread exists.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 128 * 1024);
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
    match go(start) {
        Ok(()) => ExitCode::SUCCESS,
        Err(p) => {
            eprintln!("\nProblem: {p}");
            ExitCode::FAILURE
        }
    }
}
