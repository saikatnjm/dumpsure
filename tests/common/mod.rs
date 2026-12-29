//! A running Dumpsure web service with its own throwaway database container.
#![allow(dead_code)]

use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Read},
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

const LABEL: &str = "dumpsure.dev-test=1";

pub fn made_up(what: &str) -> String {
    format!("{what}-{:x}", std::process::id().wrapping_mul(2_654_435_761))
}

pub fn docker(args: &[&str]) -> String {
    let o = Command::new("docker").args(args).output().unwrap();
    assert!(o.status.success(), "docker {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

pub struct Site {
    pub dir: PathBuf,
    pub db: String,
    pub server: Option<Child>,
    pub url: String,
    pub code: Option<String>,
}

impl Drop for Site {
    fn drop(&mut self) {
        self.stop();
        let _ = Command::new("docker").args(["rm", "-fv", &self.db]).output();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Site {
    /// Starts a database that holds a small shop, and a fresh Dumpsure beside it.
    pub fn new(name: &str) -> Site {
        let name = format!("ds-{name}-{}", std::process::id());
        let dir = std::env::temp_dir().join(&name);
        fs::create_dir_all(&dir).unwrap();
        let mut s = Site { db: name, dir, server: None, url: String::new(), code: None };
        docker(&["run", "-d", "--name", &s.db, "--label", LABEL, "--network", "none", "--cpus", "1", "--memory", "512m",
            "-e", &format!("POSTGRES_PASSWORD={}", made_up("db")), "-e", "POSTGRES_INITDB_ARGS=--auth-local=scram-sha-256", "postgres:15"]);
        s.start();
        s
    }

    pub fn wait_for_database(&self) {
        let end = Instant::now() + Duration::from_secs(60);
        while !Command::new("docker").args(["exec", &self.db, "pg_isready", "-qh", "127.0.0.1"]).status().unwrap().success() {
            assert!(Instant::now() < end);
            sleep(Duration::from_millis(300));
        }
    }

    /// Logs in, makes the shop database and protects it. Returns its number.
    pub fn protect(&self, folder: &str) -> Value {
        assert_eq!(self.post("/api/setup", json!({"code": self.code, "password": made_up("page")})).0, 200);
        fs::write(self.dir.join("known"), "").unwrap();
        self.wait_for_database();
        self.sql("postgres", "create database shop");
        self.sql("shop", "create table t as select g a, md5(g::text) b from generate_series(1,3000) g");
        self.add(folder)
    }

    pub fn add(&self, folder: &str) -> Value {
        let (code, v) = self.post("/api/databases", json!({"container": self.db, "database": "shop", "folder": folder, "user": null, "password": made_up("db")}));
        assert_eq!(code, 200, "{v}");
        v["id"].clone()
    }

    pub fn run(&self, what: &str, id: &Value) -> Value {
        let (code, v) = self.post(&format!("/api/{what}"), json!({"id": id}));
        assert_eq!(code, 200, "{v}");
        self.settled()
    }

    pub fn history(&self) -> rusqlite::Connection {
        let c = rusqlite::Connection::open(self.dir.join("data/dumpsure.db")).unwrap();
        c.busy_timeout(Duration::from_secs(10)).unwrap();
        c
    }

    pub fn stop(&mut self) {
        if let Some(mut s) = self.server.take() {
            let _ = s.kill();
            let _ = s.wait();
        }
    }

    pub fn start(&mut self) {
        // rclone may be installed, or only fetched for these tests.
        let path = format!("{}/.cache/dumpsure-tools:{}", std::env::var("HOME").unwrap(), std::env::var("PATH").unwrap());
        let mut child = Command::new(env!("CARGO_BIN_EXE_dumpsure"))
            .env("PATH", path)
            // Tests never ask the real one.
            .env("DUMPSURE_NEWEST", "http://127.0.0.1:9/")
            .args(["serve", "--listen", "127.0.0.1:0", "--data"]).arg(self.dir.join("data"))
            .stdout(Stdio::piped()).spawn().unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        out.read_line(&mut line).unwrap();
        self.url = line.trim().rsplit(' ').next().unwrap().to_string();
        assert!(self.url.starts_with("http://127.0.0.1:"), "{line}");
        self.code = None;
        if !self.dir.join("known").exists() {
            line.clear();
            out.read_line(&mut line).unwrap();
            self.code = line.trim().rsplit(' ').next().map(Into::into);
        }
        std::thread::spawn(move || out.read_to_string(&mut String::new()));
        self.server = Some(child);
    }

    pub fn curl(&self, path: &str, body: Option<Value>, more: &[&str]) -> (u16, String) {
        let jar = self.dir.join("jar");
        let mut c = Command::new("curl");
        c.args(["-s", "-w", "\n%{http_code}", "-b"]).arg(&jar).arg("-c").arg(&jar).args(more);
        if let Some(b) = body {
            c.args(["-H", "X-Dumpsure: 1", "--data-raw", &b.to_string()]);
        }
        let o = c.arg(format!("{}{path}", self.url)).output().unwrap();
        let t = String::from_utf8_lossy(&o.stdout).into_owned();
        let (body, code) = t.rsplit_once('\n').unwrap();
        (code.parse().unwrap(), body.to_string())
    }

    pub fn get(&self, path: &str) -> (u16, Value) {
        let (c, b) = self.curl(path, None, &[]);
        (c, serde_json::from_str(&b).unwrap())
    }

    pub fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let (c, b) = self.curl(path, Some(body), &[]);
        (c, serde_json::from_str(&b).unwrap())
    }

    pub fn first(&self) -> Value {
        let (code, v) = self.get("/api/status");
        assert_eq!(code, 200, "{v}");
        v["databases"][0].clone()
    }

    pub fn settled(&self) -> Value {
        let end = Instant::now() + Duration::from_secs(40);
        loop {
            let d = self.first();
            if d["step"].is_null() {
                return d;
            }
            assert!(Instant::now() < end, "backup never ended: {d}");
            sleep(Duration::from_millis(50));
        }
    }

    pub fn sql(&self, db: &str, sql: &str) {
        docker(&["exec", "-e", &format!("PGPASSWORD={}", made_up("db")), &self.db, "psql", "-XqU", "postgres", "-v", "ON_ERROR_STOP=1", "-d", db, "-c", sql]);
    }
}

pub fn says(answer: &(u16, Value), code: u16, words: &str) {
    assert_eq!(answer.0, code, "{answer:?}");
    assert!(answer.1["what"].as_str().unwrap().contains(words), "{answer:?}");
    assert!(!answer.1["next"].as_str().unwrap().is_empty());
}

