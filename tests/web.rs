//! The web page's login and "Back up now", against a real throwaway container.
//! Run with: cargo test -- --ignored

mod common;

use common::*;
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    thread::sleep,
    time::{Duration, Instant},
};

#[test]
#[ignore = "needs Docker and the postgres:15 image"]
fn login_and_back_up() {
    let s = &mut Site::new("web");
    let password = made_up("db");

    // Nothing is visible or possible before logging in.
    assert_eq!(s.get("/api/me").1, json!({"setup": true, "in": false}));
    for p in ["/api/status", "/api/containers", "/api/settings", "/api/activity", "/api/download/1"] {
        assert_eq!(s.get(p).0, 401);
    }
    for p in ["/api/settings/plan", "/api/settings/bucket", "/api/settings/alerts", "/api/settings/alerts/test", "/api/test", "/api/columns", "/api/fresh", "/api/backup", "/api/databases", "/api/databases/remove", "/api/find", "/api/logout"] {
        assert_eq!(s.post(p, json!({"id": 1, "container": "x"})).0, 401, "{p}");
    }
    let me = made_up("page");
    says(&s.post("/api/setup", json!({"code": "aaaa-aaaa-aaaa", "password": me})), 400, "setup code is not right");
    says(&s.post("/api/setup", json!({"code": s.code, "password": "short"})), 400, "too short");
    assert_eq!(s.post("/api/setup", json!({"code": s.code, "password": me})).0, 200);
    fs::write(s.dir.join("known"), "").unwrap();
    says(&s.post("/api/setup", json!({"code": s.code, "password": me})), 400, "already set");
    let jar = fs::read_to_string(s.dir.join("jar")).unwrap();
    assert!(jar.contains("#HttpOnly_"), "scripts can read the login cookie");
    let (_, head) = s.curl("/", None, &["-D", "-"]);
    assert!(head.contains("default-src 'none'") && head.contains("frame-ancestors 'none'"));

    // Another website cannot press our buttons, even while the user is logged in.
    let (code, _) = s.curl("/api/backup", None, &["--data-raw", "{\"id\":1}"]);
    assert_eq!(code, 403);

    // Adding a database: every mistake is caught before anything is saved.
    s.wait_for_database();
    s.sql("postgres", "create database shop");
    s.sql("shop", "create table t as select g a, md5(g::text) b, now()-g*interval '1 hour' made from generate_series(1,3000) g");
    let to = s.dir.join("to");
    let form = |db: &str, folder: &str, pw: Value| json!({"container": s.db, "database": db, "folder": folder, "user": null, "password": pw});
    let folder = to.to_str().unwrap();
    says(&s.post("/api/find", json!({"container": s.db})), 400, "refused the user name or password");
    says(&s.post("/api/databases", form("shop", folder, json!("wrong"))), 400, "refused the user name or password");
    says(&s.post("/api/databases", form("shop", "relative", json!(password))), 400, "full path");
    says(&s.post("/api/databases", form("nosuch", folder, json!(password))), 400, "does not exist");
    says(&s.post("/api/databases", form("shop", "/proc/nope", json!(password))), 400, "/proc/nope");
    assert_eq!(s.get("/api/status").1["databases"], json!([]));
    let (_, found) = s.post("/api/find", json!({"container": s.db, "password": password}));
    assert_eq!(found["databases"], json!(["shop"]), "the empty one is offered");
    says(&s.post("/api/databases", form("postgres", folder, json!(password))), 400, "has no tables");
    assert_eq!(s.get("/api/status").1["databases"], json!([]));
    let (code, added) = s.post("/api/databases", form("shop", folder, json!(password)));
    assert_eq!(code, 200, "{added}");
    let id = added["id"].clone();
    // Saving again without a password keeps the old one.
    assert_eq!(s.post("/api/databases", form("shop", folder, Value::Null)).1["id"], id);
    let d = s.first();
    assert!(d["good"].is_null() && d["problem"].is_null(), "{d}");

    // Back up now.
    assert_eq!(s.post("/api/backup", json!({"id": id})).0, 200);
    assert!(!s.first()["step"].is_null());
    let d = s.settled();
    assert_eq!(d["good"]["rows"], "3,000 rows", "{d}");
    assert!(d["problem"].is_null());
    let file = PathBuf::from(d["good"]["file"].as_str().unwrap());
    assert!(file.starts_with(&to) && file.exists());
    says(&s.post("/api/backup", json!({"id": 999})), 400, "no longer in the list");

    // Test now: proven only after a real restore.
    assert!(d["proven"].is_null());
    assert_eq!(s.post("/api/test", json!({"id": id})).0, 200);
    assert_eq!(s.first()["testing"], true);
    let d = s.settled();
    assert!(d["proven"]["note"].as_str().unwrap().contains("1 table and 3,000 rows match"), "{d}");
    assert_eq!(d["proven"]["latest"], true);

    // Fresh data: fine within a week, and reported once the newest row is too old.
    let (_, c) = s.post("/api/columns", json!({"id": id}));
    assert_eq!(c["columns"], json!([["public", "t", "made"]]));
    let fresh = json!({"schema": "public", "table": "t", "column": "made", "hours": 24});
    assert_eq!(s.post("/api/fresh", json!({"id": id, "fresh": fresh})).0, 200);
    s.post("/api/test", json!({"id": id}));
    let d = s.settled();
    assert!(d["proven"]["note"].as_str().unwrap().contains("Newest t.made: 1 hour before"), "{d}");
    s.sql("shop", "delete from t where a<=100; insert into t select g, 'x', now()-interval '9 days' from generate_series(1,100) g");
    s.post("/api/backup", json!({"id": id}));
    let d = s.settled();
    assert_eq!(d["proven"]["latest"], false, "a newer backup is not proven yet: {d}");
    s.post("/api/test", json!({"id": id}));
    let d = s.settled();
    assert!(d["proven"].is_null() && d["problem"]["what"].as_str().unwrap().contains("its data is old"), "{d}");
    assert_eq!(s.post("/api/fresh", json!({"id": id, "fresh": null})).0, 200);
    s.post("/api/test", json!({"id": id}));
    let d = s.settled();
    assert!(d["problem"].is_null() && d["proven"]["latest"] == true, "{d}");
    let older = file;
    let file = PathBuf::from(d["good"]["file"].as_str().unwrap());

    // One changed byte, same size: only a test can tell. The screen must then stop
    // calling this backup good, and point to the older one that was proven.
    let bytes = fs::read(&file).unwrap();
    let mut flipped = bytes.clone();
    flipped[bytes.len() / 2] ^= 1;
    fs::write(&file, &flipped).unwrap();
    assert_eq!(d["good"]["doubt"], false);
    s.post("/api/test", json!({"id": id}));
    let d = s.settled();
    assert!(d["problem"]["what"].as_str().unwrap().contains("checksum"), "{d}");
    assert_eq!(d["good"]["doubt"], true);
    assert_eq!(d["safe"]["file"], older.to_str().unwrap());
    fs::write(&file, &bytes).unwrap();
    s.post("/api/test", json!({"id": id}));
    assert_eq!(s.settled()["proven"]["latest"], true);

    // Secrets: private file, and nowhere else.
    let data = s.dir.join("data");
    assert_eq!(fs::metadata(data.join("secrets.json")).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::metadata(data.join("dumpsure.db")).unwrap().permissions().mode() & 0o777, 0o600);
    let kept = String::from_utf8_lossy(&fs::read(data.join("dumpsure.db")).unwrap()).into_owned();
    let cookie = jar.split_whitespace().last().unwrap();
    for secret in [password.as_str(), me.as_str(), cookie] {
        assert!(!kept.contains(secret), "a secret is in the history file");
        assert!(!s.get("/api/status").1.to_string().contains(secret));
    }

    // A backup that is gone or changed never looks fine.
    let whole = fs::read(&file).unwrap();
    fs::write(&file, &whole[..whole.len() / 2]).unwrap();
    let d = s.first();
    assert!(d["good"].is_null() && d["problem"]["what"].as_str().unwrap().contains("damaged"), "{d}");
    fs::remove_file(&file).unwrap();
    let d = s.first();
    assert!(d["good"].is_null() && d["problem"]["what"].as_str().unwrap().contains("gone"), "{d}");
    fs::write(&file, &whole).unwrap();
    assert!(s.first()["problem"].is_null());

    // Killed during a backup: still logged in afterwards, and told the truth.
    s.sql("shop", "create table big as select md5(random()::text)||md5(random()::text)||md5(random()::text) a from generate_series(1,250000)");
    s.post("/api/backup", json!({"id": id}));
    let end = Instant::now() + Duration::from_secs(30);
    while s.first()["step"] != "Copying the database" {
        assert!(Instant::now() < end);
        sleep(Duration::from_millis(10));
    }
    s.stop();
    s.start();
    let d = s.first();
    assert!(d["problem"]["what"].as_str().unwrap().contains("interrupted"), "{d}");
    assert_eq!(d["good"]["rows"], "3,000 rows");
    assert_eq!(fs::read_dir(file.parent().unwrap()).unwrap().count(), 6, "leftover files");

    // A stopped database shows up on the screen, and the good backup stays.
    docker(&["kill", &s.db]);
    s.post("/api/backup", json!({"id": id}));
    let d = s.settled();
    assert!(d["problem"]["what"].as_str().unwrap().contains("No running database container"), "{d}");
    assert_eq!(d["problem"]["test"], false, "the page would offer the wrong button");
    assert!(!d["good"].is_null());

    // A folder works the same way, and mistakes are caught before saving.
    let site = s.dir.join("website");
    fs::create_dir_all(&site).unwrap();
    let files = |path: &str, to: &str| json!({"container": "a folder", "database": path, "folder": to});
    let path = site.to_str().unwrap();
    says(&s.post("/api/databases", files("website", folder)), 400, "full path");
    says(&s.post("/api/databases", files(path, folder)), 400, "has no files in it");
    fs::write(site.join("index.html"), "hello").unwrap();
    says(&s.post("/api/databases", files(path, site.join("in").to_str().unwrap())), 400, "inside the folder that is being backed up");
    says(&s.post("/api/databases", json!({"container": "a Docker volume", "database": "ds-no-such", "folder": folder})), 400, "There is no Docker volume");
    let (code, added) = s.post("/api/databases", files(&format!("{path}/"), folder));
    assert_eq!(code, 200, "{added}");
    let one = |s: &Site| {
        let end = Instant::now() + Duration::from_secs(60);
        loop {
            let d = s.get("/api/status").1["databases"].as_array().unwrap().iter().find(|d| d["id"] == added["id"]).unwrap().clone();
            if d["step"].is_null() {
                return d;
            }
            assert!(Instant::now() < end, "{d}");
            sleep(Duration::from_millis(100));
        }
    };
    assert_eq!(s.post("/api/backup", json!({"id": added["id"]})).0, 200);
    let d = one(s);
    assert_eq!((&d["type"], &d["database"], &d["good"]["tables"], &d["good"]["rows"]), (&json!("Files"), &json!(path), &json!("1 file"), &json!("5 bytes")), "{d}");
    assert_eq!(s.post("/api/test", json!({"id": added["id"]})).0, 200);
    let d = one(s);
    assert!(d["proven"]["note"].as_str().is_some_and(|n| n.starts_with("1 file matches")), "{d}");
    assert_eq!(s.post("/api/databases/remove", json!({"id": added["id"]})).0, 200);

    // Removing keeps the files. Logging out ends the session. Guessing is slowed down.
    assert_eq!(s.post("/api/databases/remove", json!({"id": id})).0, 200);
    assert!(file.exists());
    assert!(!fs::read_to_string(data.join("secrets.json")).unwrap().contains(&password));
    fs::copy(s.dir.join("jar"), s.dir.join("old")).unwrap();
    assert_eq!(s.post("/api/logout", json!({})).0, 200);
    fs::copy(s.dir.join("old"), s.dir.join("jar")).unwrap();
    assert_eq!(s.get("/api/status").0, 401, "an old cookie still works after logging out");
    for _ in 0..5 {
        says(&s.post("/api/login", json!({"password": "guess"})), 400, "not right");
    }
    says(&s.post("/api/login", json!({"password": me})), 400, "Too many wrong tries");
}
