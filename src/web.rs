//! The web page: login, status, "Back up now" and "Test now".

use crate::{
    alerts::{self, Channels},
    backup,
    db::{self, Kind},
    docker::{self, Target},
    files,
    place::{self, Bucket},
    plan::{self, Plan},
    restore,
    store::{Fresh, Protected, Store},
    update,
    util::*,
};
use argon2::{
    password_hash::{phc::PasswordHash, PasswordHasher, PasswordVerifier},
    Argon2,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::Read,
    path::{Path, PathBuf},
    sync::{mpsc, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use tiny_http::{Header, Method, Request, Response, Server};

const COOKIE: &str = "dumpsure_session";
const MONTH: i64 = 30 * 86_400;
const TRIES: u32 = 5;
const PAUSE: Duration = Duration::from_secs(30);

struct App {
    store: Mutex<Store>,
    data: PathBuf,
    /// Databases being worked on or waiting, with the current step in words.
    jobs: Mutex<BTreeMap<i64, (Job, String)>>,
    queue: Mutex<mpsc::Sender<(i64, Job)>>,
    guard: Mutex<Guard>,
    /// Wakes the scheduler, for example when there is an alert to send.
    wake: Mutex<mpsc::Sender<()>>,
    keep_free: u64,
    limit: u64,
    /// How long it took to get ready.
    started_in: Duration,
}

#[derive(Clone, Copy, PartialEq)]
enum Job {
    Backup,
    Test,
}

/// Slows down password guessing.
#[derive(Default)]
struct Guard {
    wrong: u32,
    until: Option<Instant>,
}

/// An answer: a status code and what to tell the page.
type Answer = (u16, Value);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn sha(text: &str) -> String {
    hex(&Sha256::digest(text))
}

fn sorry(p: &Problem) -> Answer {
    (400, json!({"what": p.what, "next": p.next}))
}

/// Bytes of memory this program holds right now.
fn memory() -> Option<u64> {
    let all = std::fs::read_to_string("/proc/self/status").ok()?;
    let kb = all.lines().find_map(|l| l.strip_prefix("VmRSS:"))?;
    Some(kb.trim().trim_end_matches(" kB").parse::<u64>().ok()? * 1024)
}

/// Forgets the password and every login, and returns the code to start again.
pub fn new_setup_code(store: &Store) -> Res<String> {
    // No letters or digits that look alike.
    const ABC: &[u8; 32] = b"abcdefghjkmnpqrstuvwxyz234567892";
    let raw: String = random::<12>().iter().map(|b| ABC[*b as usize % 32] as char).collect();
    store.set("password", None)?;
    store.end_session(None)?;
    store.set("setup", Some(&sha(&raw)))?;
    Ok(format!("{}-{}-{}", &raw[..4], &raw[4..8], &raw[8..]))
}

pub fn serve(store: Store, data: &Path, listen: &str, keep_free: u64, limit: u64, start: Instant) -> Res<()> {
    let server = Server::http(listen).map_err(|e| {
        problem(
            format!("Could not open the web page on {listen}: {e}."),
            "Another program may be using that port. Pick another one, for example --listen 127.0.0.1:7433.",
        )
    })?;
    if let Some(a) = server.server_addr().to_ip() {
        println!("Dumpsure is ready at http://{a}");
        if !a.ip().is_loopback() {
            println!("Careful: other computers can reach this page, and it is not encrypted. Put HTTPS in front of it.");
        }
    }
    if store.setting("password")?.is_none() {
        println!("First time here? Enter this setup code: {}", new_setup_code(&store)?);
    }
    if store.plan()?.is_none() {
        store.set_json("plan", &Plan { since: now(), ..Plan::default() })?;
    }
    let (send, receive) = mpsc::channel();
    let (wake, woken) = mpsc::channel();
    let app = App {
        store: Mutex::new(store),
        data: data.into(),
        jobs: Mutex::default(),
        queue: Mutex::new(send),
        guard: Mutex::default(),
        wake: Mutex::new(wake),
        keep_free,
        limit,
        started_in: start.elapsed(),
    };
    std::thread::scope(|s| {
        let (app, server) = (&app, &server);
        s.spawn(move || app.work(&receive));
        s.spawn(move || app.schedule(&woken));
        for _ in 0..3 {
            s.spawn(move || {
                for request in server.incoming_requests() {
                    app.answer(request, s);
                }
            });
        }
    });
    Ok(())
}

fn target(d: &Protected, c: docker::Container, password: Option<String>, limit: u64) -> Target {
    Target { kind: c.kind, container: c.id, name: c.name, database: d.database.clone(), user: d.user.clone(), password, limit }
}

impl App {
    /// Makes the backups and tests, one at a time.
    fn work(&self, queue: &mpsc::Receiver<(i64, Job)>) {
        for (id, job) in queue {
            if let Err(p) = self.run(id, job) {
                eprintln!("{p}");
            }
            lock(&self.jobs).remove(&id);
            let _ = lock(&self.wake).send(());
        }
    }

    /// Starts what is due, notices what was missed, and sends alerts.
    fn schedule(&self, woken: &mpsc::Receiver<()>) {
        let mut started = BTreeMap::new();
        // Awake without a break since this moment. A time planned before it was missed, not just late.
        let (mut awake, mut last) = (now(), now());
        loop {
            let t = now();
            // The clock jumped: the computer slept, or its time was corrected.
            if t - last > 300 || t < last {
                awake = t;
            }
            last = t;
            let wait = self.tick(t, awake, &mut started).unwrap_or_else(|p| {
                eprintln!("{p}");
                60
            });
            let _ = woken.recv_timeout(Duration::from_secs(wait));
            // Several wake-ups at once need only one look.
            while woken.try_recv().is_ok() {}
        }
    }

    fn tick(&self, t: i64, awake: i64, started: &mut BTreeMap<(i64, bool), i64>) -> Res<u64> {
        let store = Store::open(&self.data)?;
        let plan = store.plan()?.unwrap_or_default();
        if plan.on {
            // Cut short, for example by a restart in the middle: that one is done again.
            let done = |status: &str, at: i64| if status == "interrupted" { (0, true) } else { (at, false) };
            let (backup_due, test_due) = (plan.backup_slot(t, false), plan.test_slot(t, false));
            for d in store.databases()? {
                let from = d.added.max(plan.since);
                let mut due = |job: Job, slot: i64, (last, cut): (i64, bool)| -> Res<bool> {
                    let key = (d.id, job == Job::Test);
                    if slot < from || last >= slot || started.get(&key) == Some(&slot) {
                        return Ok(false);
                    }
                    if lock(&self.jobs).contains_key(&d.id) {
                        // Busy with this database. It gets its turn right after.
                        return Ok(true);
                    }
                    if slot + 300 < awake && !cut {
                        let (what, does) = if job == Job::Test { ("restore test", "tests") } else { ("backup", "backs up") };
                        store.alert(
                            "missed",
                            &format!("{}: a planned {what} was missed", d.label()),
                            &problem(
                                format!("The {what} of {} planned for {} did not run, because Dumpsure or this computer was off.", d.label(), iso(slot)),
                                format!("Nothing right now: Dumpsure {does} it now instead. If this repeats, pick a time when the computer is on."),
                            ),
                        )?;
                    }
                    started.insert(key, slot);
                    self.enqueue(d.id, job)?;
                    Ok(true)
                };
                let last = store.last_try(&d.container, &d.database)?.map_or((0, false), |b| done(&b.status, b.started));
                if due(Job::Backup, backup_due, last)? || store.last_good(&d.container, &d.database)?.is_none() {
                    continue;
                }
                due(Job::Test, test_due, store.last_test(&d.container, &d.database)?.map_or((0, false), |t| done(&t.status, t.started)))?;
            }
        }
        alerts::deliver(&store)?;
        update::look(&store, &self.data, t)?;
        let next = plan.backup_slot(t, true).min(plan.test_slot(t, true)) - t;
        Ok(if plan.on { next.clamp(1, 60) as u64 } else { 60 })
    }

    /// Trouble with old backups never spoils a new one. It is tried again after the next.
    fn tidy(&self, store: &Store, d: &Protected) {
        if let Err(p) = plan::tidy(store, &d.container, &d.database) {
            eprintln!("Old backups were not removed: {}", p.what);
        }
    }

    fn tell(&self, store: &Store, kind: &str, title: &str, p: &Problem) {
        if let Err(e) = store.alert(kind, title, p) {
            eprintln!("{e}");
        }
    }

    /// Pings the outside monitor when every database has a recent good backup.
    fn all_well(&self, store: &Store) -> Res<()> {
        for d in store.databases()? {
            let last = store.last_try(&d.container, &d.database)?;
            if !last.is_some_and(|b| b.status == "ok" && b.started > now() - 26 * 3600) {
                return Ok(());
            }
        }
        alerts::ping(store)
    }

    fn step(&self, id: i64, text: &str) {
        if let Some(j) = lock(&self.jobs).get_mut(&id) {
            j.1 = text.into();
        }
    }

    fn run(&self, id: i64, job: Job) -> Res<()> {
        let store = Store::open(&self.data)?;
        let _busy = loop {
            match store.lock()? {
                Some(l) => break l,
                None => {
                    self.step(id, "Waiting for another backup or test");
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
        };
        backup::recover(&store)?;
        let Some(d) = store.database(id)? else { return Ok(()) };
        if job == Job::Test {
            let o = restore::Options { container: d.container.clone(), database: d.database.clone(), keep_free: self.keep_free, limit: self.limit };
            restore::run(&store, &o, &mut |s| self.step(id, s))
                .inspect_err(|p| self.tell(&store, "test-failed", &format!("{}: the restore test failed", d.label()), p))?;
            self.tidy(&store, &d);
            return Ok(());
        }
        let before = store.last_try(&d.container, &d.database)?.map(|b| b.id);
        let result = store.secret(&d.id.to_string()).and_then(|password| {
            let o = backup::Options {
                container: d.container.clone(),
                database: d.database.clone(),
                folder: d.folder.clone().into(),
                user: d.user.clone(),
                password,
                keep_free: self.keep_free,
                limit: self.limit,
            };
            backup::run(&store, &o, &mut |s| self.step(id, s))
        });
        if let Err(p) = &result {
            // Some problems, like a stopped container, come before the backup is
            // noted down. They must show on the status screen too.
            if store.last_try(&d.container, &d.database)?.map(|b| b.id) == before {
                let row = store.begin(d.kind, &d.container, &d.database, d.user.as_deref(), Path::new(""), now())?;
                store.failed(row, "failed", now(), p)?;
            }
            self.tell(&store, "backup-failed", &format!("{} was not backed up", d.label()), p);
        }
        if let Some(w) = result?.warning {
            self.tell(&store, "warning", &format!("{}: please check this", d.label()), &problem(w, "Your older backups are kept."));
        }
        self.step(id, "Removing old backups");
        self.tidy(&store, &d);
        if let Err(p) = self.all_well(&store) {
            eprintln!("Outside monitor: {}", p.what);
        }
        Ok(())
    }

    /// Sends a stored backup to the browser, straight from its disk or bucket.
    fn download(&self, r: Request, id: &str) {
        let find = || -> Res<_> {
            let store = Store::open(&self.data)?;
            let b = id.parse().ok().map(|id| store.backup(id)).transpose()?.flatten();
            let b = b.filter(|b| b.status == "ok" && b.removed == 0).ok_or_else(|| problem("That backup is not there any more.", "Pick another one."))?;
            let (from, size) = place::open(&store, &b.file, self.limit)?;
            Ok((from, size, b.file.rsplit('/').next().unwrap_or("backup.dump").to_string()))
        };
        let _ = match find() {
            Ok((from, size, name)) => {
                let headers = [
                    ("Content-Type", "application/octet-stream".to_string()),
                    ("Content-Disposition", format!("attachment; filename=\"{name}\"")),
                    ("X-Content-Type-Options", "nosniff".into()),
                    ("Cache-Control", "no-store".into()),
                ];
                let headers = headers.iter().filter_map(|(k, v)| Header::from_bytes(*k, v.as_str()).ok()).collect();
                r.respond(Response::new(200.into(), headers, from, usize::try_from(size).ok(), None).with_chunked_threshold(usize::MAX))
            }
            Err(p) => r.respond(Response::from_string(p.to_string()).with_status_code(404)),
        };
    }

    fn inside(&self, r: &Request) -> Res<bool> {
        session_token(r).map_or(Ok(false), |t| lock(&self.store).has_session(&sha(&t), now()))
    }

    fn answer<'s>(&'s self, mut r: Request, scope: &'s std::thread::Scope<'s, '_>) {
        let path = r.url().split('?').next().unwrap_or("").to_string();
        if let Some(id) = path.strip_prefix("/api/download/") {
            if *r.method() == Method::Get && self.inside(&r).unwrap_or(false) {
                let id = id.to_string();
                // A slow download must not keep the page from answering.
                scope.spawn(move || self.download(r, &id));
                return;
            }
        }
        let page = match (r.method(), path.as_str()) {
            (Method::Get, "/") => Some(("text/html; charset=utf-8", include_str!("../web/index.html"))),
            (Method::Get, "/app.css") => Some(("text/css; charset=utf-8", include_str!("../web/app.css"))),
            (Method::Get, "/app.js") => Some(("text/javascript; charset=utf-8", include_str!("../web/app.js"))),
            (Method::Get, "/signature.js") => Some(("text/javascript; charset=utf-8", include_str!("../web/signature.js"))),
            (Method::Get, "/icon.svg") => Some(("image/svg+xml", include_str!("../web/icon.svg"))),
            _ => None,
        };
        let (code, kind, body, cookie) = match page {
            Some((kind, body)) => (200, kind, body.to_string(), None),
            None => {
                let mut cookie = None;
                let (code, v) = self.api(&mut r, &path, &mut cookie).unwrap_or_else(|p| sorry(&p));
                (code, "application/json", v.to_string(), cookie)
            }
        };
        let mut headers = vec![
            ("Content-Type", kind.to_string()),
            ("Cache-Control", "no-store".into()),
            ("X-Content-Type-Options", "nosniff".into()),
            ("Referrer-Policy", "no-referrer".into()),
            (
                "Content-Security-Policy",
                "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; connect-src 'self'; \
                 base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
                    .into(),
            ),
        ];
        if let Some(c) = cookie {
            let https = header(&r, "X-Forwarded-Proto").is_some_and(|p| p == "https");
            headers.push(("Set-Cookie", format!("{c}; Path=/; HttpOnly; SameSite=Strict{}", if https { "; Secure" } else { "" })));
        }
        let mut out = Response::from_string(body).with_status_code(code);
        for (k, v) in headers {
            if let Ok(h) = Header::from_bytes(k, v) {
                out.add_header(h);
            }
        }
        let _ = r.respond(out);
    }

    fn api(&self, r: &mut Request, path: &str, cookie: &mut Option<String>) -> Res<Answer> {
        let post = *r.method() == Method::Post;
        // Other websites cannot send this header, so they cannot act for the user.
        if post && header(r, "X-Dumpsure").is_none() {
            return Ok((403, json!({"what": "This request did not come from the Dumpsure page.", "next": "Reload the page and try again."})));
        }
        let mut body = String::new();
        if post {
            let read = r.as_reader().take(16_384).read_to_string(&mut body);
            read.map_err(|_| problem("The request could not be read.", "Try again."))?;
        }
        let token = session_token(r);
        let inside = self.inside(r)?;
        match (post, path) {
            (false, "/api/me") => {
                let fresh = lock(&self.store).setting("password")?.is_none();
                return Ok((200, json!({"setup": fresh, "in": inside})));
            }
            (true, "/api/setup") => return self.setup(&body, cookie),
            (true, "/api/login") => return self.login(&body, cookie),
            _ if !inside => return Ok((401, json!({"what": "You are logged out.", "next": "Log in again."}))),
            _ => {}
        }
        let ok = Ok((200, json!({})));
        match (post, path) {
            (true, "/api/logout") => {
                lock(&self.store).end_session(token.map(|t| sha(&t)).as_deref())?;
                *cookie = Some(format!("{COOKIE}=; Max-Age=0"));
                ok
            }
            (false, "/api/status") => self.status(),
            (false, "/api/settings") => self.settings(),
            (false, "/api/activity") => self.activity(),
            (true, "/api/settings/plan") => {
                let p = Plan { since: now(), ..parse(&body)? };
                p.check()?;
                lock(&self.store).set_json("plan", &p)?;
                let _ = lock(&self.wake).send(());
                ok
            }
            (true, "/api/settings/updates") => {
                #[derive(Deserialize)]
                struct F {
                    on: bool,
                }
                update::turn(&lock(&self.store), parse::<F>(&body)?.on)?;
                let _ = lock(&self.wake).send(());
                ok
            }
            (true, "/api/settings/bucket") => self.save_bucket(&body),
            (true, "/api/settings/alerts") => {
                let a = self.save_alerts(&body);
                let _ = lock(&self.wake).send(());
                a
            }
            (true, "/api/settings/alerts/test") => {
                let store = Store::open(&self.data)?;
                let text = format!("This is a test from Dumpsure on {}. If you can read it, alerts work.", alerts::here());
                alerts::send(&store, "Dumpsure: test alert", &text, "test", &mut 0)?;
                ok
            }
            (false, "/api/containers") => {
                let all: Vec<Value> = docker::containers()?.iter().map(|c| json!({"name": c.name, "image": c.image, "type": c.kind.name()})).collect();
                let volumes: Vec<Value> = files::volumes()?.iter().map(|v| json!({"name": v.name, "used_by": v.used_by, "database": v.database})).collect();
                Ok((200, json!({"containers": all, "volumes": volumes, "volume": files::VOLUME, "disk": files::FOLDER, "folder": default_folder(&self.data), "bucket": lock(&self.store).bucket()?.map(|b| b.path())})))
            }
            (true, "/api/find") => {
                let f: Form = parse(&body)?;
                let c = docker::container(&f.container)?;
                let d = Protected { id: 0, container: f.container, database: c.kind.lobby().into(), user: f.user, folder: String::new(), fresh: None, added: 0, kind: c.kind };
                let mut session = target(&d, c, f.password, 30).session("dumpsure-find")?;
                let mut names = session.databases()?;
                // This one comes with every PostgreSQL and is usually empty.
                if d.kind == Kind::Postgresql && !session.has_tables()? {
                    names.retain(|n| n != "postgres");
                }
                Ok((200, json!({"databases": names})))
            }
            (true, "/api/databases") => self.protect(parse(&body)?),
            (true, "/api/databases/remove") => {
                let id = parse::<Id>(&body)?.id;
                if lock(&self.jobs).contains_key(&id) {
                    return Err(problem("Dumpsure is busy with this backup right now.", "Wait for it to finish, then remove it."));
                }
                let store = lock(&self.store);
                store.unprotect(id)?;
                store.set_secret(&id.to_string(), None)?;
                ok
            }
            (true, "/api/backup") => {
                self.enqueue(parse::<Id>(&body)?.id, Job::Backup)?;
                ok
            }
            (true, "/api/test") => {
                self.enqueue(parse::<Id>(&body)?.id, Job::Test)?;
                ok
            }
            (true, "/api/columns") => {
                let id = parse::<Id>(&body)?.id;
                let (d, password) = {
                    let store = lock(&self.store);
                    (store.database(id)?.ok_or_else(gone)?, store.secret(&id.to_string())?)
                };
                let c = docker::container(&d.container)?;
                let all = target(&d, c, password, 30).session("dumpsure-find")?.time_columns()?;
                Ok((200, json!({"columns": all})))
            }
            (true, "/api/fresh") => {
                #[derive(Deserialize)]
                struct F {
                    id: i64,
                    fresh: Option<Fresh>,
                }
                let f: F = parse(&body)?;
                if f.fresh.as_ref().is_some_and(|f| !(1..=24 * 366).contains(&f.hours)) {
                    return Err(problem("That age is not possible.", "Pick one from the list."));
                }
                lock(&self.store).set_fresh(f.id, f.fresh.as_ref())?;
                ok
            }
            _ => Ok((404, json!({"what": "There is nothing here.", "next": "Go back to the main page."}))),
        }
    }

    /// Runs one check at a time, and pauses everyone after too many wrong tries.
    fn guarded(&self, check: impl FnOnce() -> Res<bool>, wrong: &str) -> Res<()> {
        let mut g = lock(&self.guard);
        if let Some(left) = g.until.and_then(|u| u.checked_duration_since(Instant::now())) {
            return Err(problem("Too many wrong tries.", format!("Wait {}, then try again.", count(left.as_secs() as i64 + 1, "second"))));
        }
        if check()? {
            *g = Guard::default();
            return Ok(());
        }
        g.wrong += 1;
        if g.wrong >= TRIES {
            *g = Guard { wrong: 0, until: Some(Instant::now() + PAUSE) };
        }
        Err(problem(wrong, "Check it and try again."))
    }

    fn setup(&self, body: &str, cookie: &mut Option<String>) -> Res<Answer> {
        #[derive(Deserialize)]
        struct F {
            code: String,
            password: String,
        }
        let f: F = parse(body)?;
        if f.password.chars().count() < 10 {
            return Err(problem("That password is too short.", "Use at least 10 characters."));
        }
        let code: String = f.code.to_lowercase().chars().filter(char::is_ascii_alphanumeric).collect();
        self.guarded(
            || {
                let store = lock(&self.store);
                if store.setting("password")?.is_some() {
                    return Err(problem("A password is already set.", "Reload the page and log in."));
                }
                if store.setting("setup")? != Some(sha(&code)) {
                    return Ok(false);
                }
                let hash = Argon2::default()
                    .hash_password(f.password.as_bytes())
                    .map_err(|e| problem(format!("The password could not be saved: {e}."), "Try again."))?;
                store.set("password", Some(&hash.to_string()))?;
                store.set("setup", None)?;
                Ok(true)
            },
            "That setup code is not right.",
        )?;
        self.enter(cookie)
    }

    fn login(&self, body: &str, cookie: &mut Option<String>) -> Res<Answer> {
        #[derive(Deserialize)]
        struct F {
            password: String,
        }
        let f: F = parse(body)?;
        let hash = lock(&self.store).setting("password")?;
        self.guarded(
            || {
                Ok(hash.as_deref().and_then(|h| PasswordHash::new(h).ok()).is_some_and(|h| {
                    Argon2::default().verify_password(f.password.as_bytes(), &h).is_ok()
                }))
            },
            "That password is not right.",
        )?;
        self.enter(cookie)
    }

    fn enter(&self, cookie: &mut Option<String>) -> Res<Answer> {
        let token = hex(&random::<32>());
        // Only a fingerprint is stored, so the history file cannot be used to log in.
        lock(&self.store).add_session(&sha(&token), now(), now() + MONTH)?;
        *cookie = Some(format!("{COOKIE}={token}; Max-Age={MONTH}"));
        Ok((200, json!({})))
    }

    fn enqueue(&self, id: i64, job: Job) -> Res<()> {
        if lock(&self.store).database(id)?.is_none() {
            return Err(gone());
        }
        let mut jobs = lock(&self.jobs);
        if let std::collections::btree_map::Entry::Vacant(e) = jobs.entry(id) {
            e.insert((job, "Waiting to start".into()));
            let _ = lock(&self.queue).send((id, job));
        }
        Ok(())
    }

    /// Saves a database only after proving that we can reach it and write its folder.
    fn protect(&self, f: Form) -> Res<Answer> {
        let bucket = if f.folder == "bucket" {
            Some(lock(&self.store).bucket()?.ok_or_else(|| problem("No bucket is set up yet.", "Add your bucket first."))?)
        } else {
            None
        };
        let folder = bucket.as_ref().map_or_else(|| PathBuf::from(f.folder.trim()), |b| b.path().into());
        if bucket.is_none() && !folder.is_absolute() {
            return Err(problem("The folder must be a full path.", format!("Start it with /, for example {}.", default_folder(&self.data))));
        }
        let c = docker::container(&f.container)?;
        let database = if c.kind == Kind::Files {
            files::check(&c.name, &f.database, bucket.is_none().then_some(folder.as_path()))?
        } else {
            f.database
        };
        let mut d = Protected { id: 0, container: c.name.clone(), database, user: f.user.filter(|u| !u.is_empty()), folder: folder.to_string_lossy().into_owned(), fresh: None, added: 0, kind: c.kind };
        let old = {
            let store = lock(&self.store);
            let old = store.databases()?.into_iter().find(|o| o.container == d.container && o.database == d.database);
            old.map(|o| store.secret(&o.id.to_string())).transpose()?.flatten()
        };
        // No password in the form means "keep the one you have".
        let password = f.password.filter(|p| !p.is_empty()).or(old);
        let known = lock(&self.store).databases()?.iter().any(|o| o.container == d.container && o.database == d.database);
        if c.kind != Kind::Files {
            let mut session = target(&d, c, password.clone(), 30).session("dumpsure-check")?;
            d.kind = d.kind.exactly(&session.version()?);
            if !session.has_tables()? && !known {
                return Err(db::no_tables(d.kind, &d.container, &d.database));
            }
        }
        if bucket.is_none() {
            std::fs::create_dir_all(&folder).map_err(|e| file_problem("create", &folder, &e))?;
            let probe = folder.join(format!(".dumpsure-{}", hex(&random::<8>())));
            std::fs::File::create_new(&probe).map_err(|e| file_problem("write to", &folder, &e))?;
            let _ = std::fs::remove_file(&probe);
        }

        let store = lock(&self.store);
        d.id = store.protect(d.kind, &d.container, &d.database, d.user.as_deref(), &d.folder)?;
        store.set_secret(&d.id.to_string(), password.as_deref())?;
        Ok((200, json!({"id": d.id})))
    }

    fn status(&self) -> Res<Answer> {
        // Jobs first: one that ends in between is then still shown as running, never as missing.
        let jobs = lock(&self.jobs).clone();
        let store = lock(&self.store);
        let mut out = vec![];
        for d in store.databases()? {
            let last = store.last_try(&d.container, &d.database)?;
            let good = store.last_good(&d.container, &d.database)?;
            let last_test = store.last_test(&d.container, &d.database)?;
            let verdict = store.last_verdict(&d.container, &d.database)?;
            let mut trouble = None;
            let mut say = |what: &str, next: &str| trouble = Some(json!({"what": what, "next": next, "test": false}));
            // Look at the file itself: a backup that is gone must not look fine.
            let kept = good.as_ref().map(|b| {
                // Asking a bucket on every look would be slow. The restore test fetches the real file.
                if place::is_bucket(&b.file) { Ok(true) } else { std::fs::metadata(&b.file).map(|m| m.len() as i64 == b.size) }
            });
            match (&last, &kept) {
                (Some(l), _) if l.status == "failed" || l.status == "interrupted" => {
                    let (what, next) = Problem::split(l.error.as_deref().unwrap_or("The last backup failed."));
                    say(what, next);
                }
                (_, Some(Err(_))) => say(
                    "The last backup file is gone, or its disk is not connected.",
                    "Connect the disk if you use one. Otherwise, back up again.",
                ),
                (_, Some(Ok(false))) => say("The last backup file was changed or damaged.", "Back up again to replace it."),
                _ => {
                    // A failed test stays on screen until a test passes.
                    if let Some(t) = verdict.as_ref().filter(|t| t.status == "failed") {
                        let (what, next) = Problem::split(t.error.as_deref().unwrap_or("The restore test failed."));
                        let newer = good.as_ref().is_some_and(|b| b.id > t.backup);
                        let next = if newer { "You have a newer backup since then. Press Test now to check it." } else { next };
                        trouble = Some(json!({"what": what, "next": next, "test": newer}));
                    }
                }
            }
            let interrupted = last_test.as_ref().is_some_and(|t| t.status == "interrupted");
            let warning = good.as_ref().and_then(|b| b.warning.clone()).or_else(|| {
                interrupted.then(|| "The last restore test was interrupted before it finished. Test again.".into())
            });
            let failed = verdict.as_ref().filter(|t| t.status == "failed").map(|t| t.backup);
            let safe = match failed {
                Some(id) => store.proven_other(&d.container, &d.database, id)?.filter(|t| there(&t.backup_file)),
                None => None,
            }
            .map(|t| json!({"id": t.backup, "backup_at": t.backup_started, "file": t.backup_file}));
            // Proof only counts while the proven file still exists.
            let proven = verdict.filter(|t| t.status == "ok" && there(&t.backup_file)).map(|t| json!({
                "at": t.finished, "took": count((t.finished - t.started).max(1), "second"), "note": t.note,
                "backup_at": t.backup_started, "latest": good.as_ref().is_some_and(|b| b.id == t.backup),
            }));
            out.push(json!({
                "id": d.id, "type": d.kind.name(), "container": d.container, "database": d.database, "user": d.user, "folder": d.folder,
                "fresh": d.fresh, "proven": proven, "safe": safe,
                "step": jobs.get(&d.id).map(|j| &j.1),
                "testing": jobs.get(&d.id).is_some_and(|j| j.0 == Job::Test),
                "problem": trouble,
                "warning": warning,
                "good": good.filter(|_| matches!(kept, Some(Ok(true)))).map(|b| json!({
                    // Never call a backup good once its own test has failed.
                    "doubt": failed == Some(b.id),
                    "id": b.id, "at": b.started, "size": size(b.size as u64),
                    "tables": b.kind.holds(b.tables, b.rows)[0], "rows": b.kind.holds(b.tables, b.rows)[1], "file": b.file,
                })),
            }));
        }
        let plan = store.plan()?.unwrap_or_default();
        let trouble = store.alert_trouble()?;
        Ok((200, json!({
            "now": now(), "databases": out,
            "next_backup": plan.on.then(|| plan.backup_slot(now(), true)),
            "next_test": plan.on.then(|| plan.test_slot(now(), true)),
            "alerts": store.channels()?.any(), "version": env!("CARGO_PKG_VERSION"), "update": update::found(&store)?,
            "alert_problem": trouble.as_deref().map(|t| {
                let (what, next) = Problem::split(t);
                json!({"what": what, "next": next})
            }),
        })))
    }

    /// What happened so far, and what is kept where.
    fn activity(&self) -> Res<Answer> {
        let store = lock(&self.store);
        let why = |e: &Option<String>| e.as_deref().map(|e| Problem::split(e).0.to_string());
        let (mut backups, mut places) = (vec![], BTreeMap::<String, (i64, i64)>::new());
        for b in store.history()? {
            let kept = b.status == "ok" && b.removed == 0;
            if kept {
                // <place>/<container>/<file>
                let place = b.file.rsplitn(3, '/').last().unwrap_or(&b.file);
                let p = places.entry(place.into()).or_default();
                *p = (p.0 + 1, p.1 + b.size);
            }
            backups.push(json!({
                "id": b.id, "type": b.kind.name(), "container": b.container, "database": b.database, "at": b.started, "status": b.status,
                "size": size(b.size as u64), "rows": b.kind.holds(b.tables, b.rows).join(", "), "removed": b.removed > 0,
                "there": kept && there(&b.file), "tested": store.test_of(b.id)?.map(|t| t.status == "ok"),
                "name": b.file.rsplit('/').next(), "sha256": b.sha256, "what": why(&b.error),
            }));
        }
        let tests: Vec<Value> = store.tests()?.into_iter().map(|(t, container, database)| json!({
            "container": container, "database": database, "at": t.finished, "status": t.status, "backup_at": t.backup_started,
            "took": count((t.finished - t.started).max(1), "second"), "note": t.note, "what": why(&t.error),
        })).collect();
        let mut versions = serde_json::Map::new();
        for d in store.databases()? {
            versions.insert(d.id.to_string(), store.last_good(&d.container, &d.database)?.and_then(|b| b.version).into());
        }
        let used: i64 = places.values().map(|p| p.1).sum();
        let places: Vec<Value> = places.into_iter().map(|(p, (n, s))| json!({"place": p, "count": n, "size": size(s as u64)})).collect();
        Ok((200, json!({"backups": backups, "tests": tests, "places": places, "used": size(used as u64), "versions": versions})))
    }

    fn settings(&self) -> Res<Answer> {
        let store = lock(&self.store);
        Ok((200, json!({
            "plan": store.plan()?.unwrap_or_default(), "alerts": store.channels()?, "smtp": store.secret("smtp")?.is_some(),
            "bucket": store.bucket()?, "version": env!("CARGO_PKG_VERSION"), "updates": update::on(&store)?,
            "program": std::env::current_exe().and_then(std::fs::metadata).map(|m| size(m.len())).ok(),
            "memory": memory().map(size), "started_in": format!("{:.2} s", self.started_in.as_secs_f32().max(0.01)),
        })))
    }

    fn save_alerts(&self, body: &str) -> Res<Answer> {
        // None means "keep what is saved". Empty means "remove it".
        #[derive(Deserialize)]
        struct F {
            #[serde(flatten)]
            channels: Channels,
            password: Option<String>,
            webhook_url: Option<String>,
            ping_url: Option<String>,
        }
        let f: F = parse(body)?;
        let store = lock(&self.store);
        let old = store.channels()?;
        let host = old.host;
        let mut c = Channels { webhook: old.webhook, ping: old.ping, ..f.channels }.clean()?;
        for (url, shown) in [(&f.webhook_url, &mut c.webhook), (&f.ping_url, &mut c.ping)] {
            if let Some(u) = url {
                *shown = if u.trim().is_empty() { String::new() } else { alerts::site(u.trim())? };
            }
        }
        for (key, url) in [("webhook", &f.webhook_url), ("ping", &f.ping_url)] {
            if let Some(u) = url {
                store.set_secret(key, Some(u.trim()).filter(|u| !u.is_empty()))?;
            }
        }
        if c.user.is_empty() {
            store.set_secret("smtp", None)?;
        } else if c.host != host && f.password.as_deref().unwrap_or("").is_empty() {
            // A saved password only ever goes to the server it was given for.
            return Err(problem("The mail server changed.", "Enter the password for the new one."));
        } else if let Some(p) = f.password.filter(|p| !p.is_empty()) {
            store.set_secret("smtp", Some(&p))?;
        }
        store.set_json("alerts", &c)?;
        store.retry_alerts()?;
        Ok((200, json!({})))
    }

    fn save_bucket(&self, body: &str) -> Res<Answer> {
        #[derive(Deserialize)]
        struct F {
            #[serde(flatten)]
            bucket: Bucket,
            secret: Option<String>,
        }
        let f: F = parse(body)?;
        let b = f.bucket.clean()?;
        let old = lock(&self.store).secret("bucket")?;
        let secret = f.secret.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).or(old)
            .ok_or_else(|| problem("The secret key is missing.", "Copy it from your storage provider."))?;
        place::try_bucket(&b, &secret)?;
        let store = lock(&self.store);
        store.set_secret("bucket", Some(&secret))?;
        store.set_json("bucket", &b)?;
        store.move_bucket(&b.path())?;
        Ok((200, json!({"path": b.path()})))
    }
}

/// A bucket is trusted to still have its files. A restore test finds out if not.
fn there(file: &str) -> bool {
    place::is_bucket(file) || Path::new(file).exists()
}

fn gone() -> Problem {
    problem("That is no longer in the list.", "Reload the page.")
}

#[derive(Deserialize)]
struct Id {
    id: i64,
}

#[derive(Deserialize)]
struct Form {
    container: String,
    #[serde(default)]
    database: String,
    #[serde(default)]
    folder: String,
    user: Option<String>,
    password: Option<String>,
}

fn parse<'a, T: Deserialize<'a>>(body: &'a str) -> Res<T> {
    serde_json::from_str(body).map_err(|_| problem("The page sent something Dumpsure did not understand.", "Reload the page and try again."))
}

fn default_folder(data: &Path) -> String {
    match std::env::var("HOME") {
        // SAFETY: geteuid has no preconditions.
        Ok(h) if h.starts_with('/') && unsafe { libc::geteuid() } != 0 && data != Path::new("/var/lib/dumpsure") => {
            format!("{h}/dumpsure-backups")
        }
        _ => "/var/backups/dumpsure".into(),
    }
}

fn header<'a>(r: &'a Request, name: &str) -> Option<&'a str> {
    r.headers().iter().find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name)).map(|h| h.value.as_str())
}

fn session_token(r: &Request) -> Option<String> {
    header(r, "Cookie")?.split(';').find_map(|c| {
        let (k, v) = c.trim().split_once('=')?;
        (k == COOKIE).then(|| v.to_string())
    })
}
