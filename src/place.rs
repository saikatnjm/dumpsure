//! Where backups are kept: a folder, or an S3-compatible bucket through rclone.
//! A bucket path looks like s3://bucket/folder/shop-db/shop_2026-12-28_0200.dump

use crate::{backup::with, store::Store, util::*};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

const PARTS: [&str; 3] = ["", ".sha256", ".json"];

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Bucket {
    /// Empty for Amazon itself.
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    pub prefix: String,
    pub key: String,
}

impl Bucket {
    pub fn path(&self) -> String {
        format!("s3://{}/{}", self.bucket, self.prefix).trim_end_matches('/').to_string()
    }

    /// Tidies what was typed, and refuses what cannot work.
    pub fn clean(mut self) -> Res<Bucket> {
        for f in [&mut self.endpoint, &mut self.region, &mut self.bucket, &mut self.prefix, &mut self.key] {
            *f = f.trim().trim_matches('/').to_string();
        }
        if self.bucket.is_empty() || !self.bucket.chars().all(|c| c.is_ascii_alphanumeric() || "-._".contains(c)) {
            return Err(problem("The bucket name is not right.", "Enter only its name, such as my-backups."));
        }
        if self.key.is_empty() {
            return Err(problem("The access key is missing.", "Copy it from your storage provider."));
        }
        if !self.prefix.chars().all(|c| c.is_ascii_alphanumeric() || "-._/ ".contains(c)) || self.prefix.contains("..") {
            return Err(problem("The folder name has letters that do not work in a bucket.", "Use plain letters, numbers, - and /."));
        }
        if !self.endpoint.is_empty() && !self.endpoint.starts_with("https://") && !self.endpoint.starts_with("http://") {
            self.endpoint = format!("https://{}", self.endpoint);
        }
        Ok(self)
    }
}

pub fn is_bucket(path: &str) -> bool {
    path.starts_with("s3://")
}

fn remote(path: &str) -> String {
    path.replacen("s3://", "ds:", 1)
}

/// Keys go in through the environment, never as arguments that other users could read.
fn rclone(b: &Bucket, secret: &str, limit: u64, args: &[&str]) -> Command {
    let mut c = tool("rclone", limit);
    c.args(args).args(["--retries", "2", "--low-level-retries", "3", "--contimeout", "15s", "--timeout", "60s"]);
    c.env("RCLONE_CONFIG", "").env("RCLONE_CONFIG_DS_TYPE", "s3");
    c.env("RCLONE_CONFIG_DS_PROVIDER", if b.endpoint.is_empty() { "AWS" } else { "Other" });
    c.env("RCLONE_CONFIG_DS_ENDPOINT", &b.endpoint).env("RCLONE_CONFIG_DS_REGION", &b.region);
    c.env("RCLONE_CONFIG_DS_ACCESS_KEY_ID", &b.key).env("RCLONE_CONFIG_DS_SECRET_ACCESS_KEY", secret);
    c.env("RCLONE_CONFIG_DS_NO_CHECK_BUCKET", "true").env("RCLONE_CONFIG_DS_ENV_AUTH", "false");
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    c
}

fn run(b: &Bucket, secret: &str, limit: u64, args: &[&str]) -> Res<String> {
    let out = rclone(b, secret, limit, args).output().map_err(|e| {
        problem(format!("Could not start rclone: {e}."), "Check that this computer is healthy, then try again.")
    })?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    Err(explain(out.status.code(), &String::from_utf8_lossy(&out.stderr), b))
}

fn explain(code: Option<i32>, text: &str, b: &Bucket) -> Problem {
    let has = |all: &[&str]| all.iter().any(|s| text.contains(s));
    let at = if b.endpoint.is_empty() { "Amazon S3" } else { &b.endpoint };
    if code == Some(127) {
        return problem("Saving to a bucket needs rclone, which is not installed.", "Install it (for example `sudo apt install rclone`), then try again.");
    }
    if has(&["NoSuchBucket", "directory not found"]) {
        return problem(format!("The bucket \"{}\" was not found at {at}.", b.bucket), "Create it first, or check its name and region.");
    }
    if has(&["InvalidAccessKeyId", "SignatureDoesNotMatch", "AccessDenied", "Forbidden", "StatusCode: 403", "StatusCode: 401"]) {
        return problem(format!("{at} refused the access key."), "Check the key and secret on the Storage page, and that they may read, write and delete in this bucket.");
    }
    if code == Some(124) || has(&["no such host", "connection refused", "i/o timeout", "deadline exceeded", "unreachable", "server misbehaving", "context canceled", "TLS handshake"]) {
        return problem(format!("The bucket could not be reached at {at}."), "Check the address and your internet connection, then try again.");
    }
    let last: String = text.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("no reason given").chars().take(300).collect();
    problem(format!("The bucket gave an error: {last}"), "Check the bucket on the Storage page, then try again.")
}

fn account(store: &Store) -> Res<(Bucket, String)> {
    let missing = || problem("No bucket is set up.", "Add your bucket on the Storage page.");
    Ok((store.bucket()?.ok_or_else(missing)?, store.secret("bucket")?.ok_or_else(missing)?))
}

/// Writes and removes a small file, to know that a bucket really works.
pub fn try_bucket(b: &Bucket, secret: &str) -> Res<()> {
    let at = remote(&format!("{}/.dumpsure-check-{}", b.path(), hex(&random::<8>())));
    let mut c = rclone(b, secret, 60, &["rcat", &at]);
    let failed = |e: std::io::Error| problem(format!("Could not start rclone: {e}."), "Try again.");
    let mut child = c.stdin(Stdio::piped()).spawn().map_err(failed)?;
    if let Some(mut i) = child.stdin.take() {
        let _ = i.write_all(b"ok");
    }
    let out = child.wait_with_output().map_err(failed)?;
    if !out.status.success() {
        return Err(explain(out.status.code(), &String::from_utf8_lossy(&out.stderr), b));
    }
    run(b, secret, 60, &["deletefile", &at]).map(|_| ())
}

/// None when nothing is there.
fn bucket_size(b: &Bucket, secret: &str, path: &str) -> Res<Option<u64>> {
    let (dir, name) = path.rsplit_once('/').unwrap_or((path, ""));
    let list = match run(b, secret, 120, &["lsjson", "--files-only", "--no-modtime", &remote(dir)]) {
        Ok(l) => l,
        // An empty folder does not exist in a bucket.
        Err(p) if p.what.contains("was not found") => return Ok(None),
        Err(p) => return Err(p),
    };
    let list: Vec<serde_json::Value> = serde_json::from_str(&list)
        .map_err(|_| problem("The bucket gave an answer Dumpsure did not understand.", "Try again."))?;
    Ok(list.iter().find(|f| f["Name"] == name).and_then(|f| f["Size"].as_u64()))
}

pub fn exists(store: &Store, path: &str) -> Res<bool> {
    if !is_bucket(path) {
        return Ok(Path::new(path).exists());
    }
    let (b, s) = account(store)?;
    Ok(bucket_size(&b, &s, path)?.is_some())
}

/// Uploads a finished backup. The dump goes last, so where there is a dump the rest is there too.
/// A bucket shows a file only once all of it has arrived.
pub fn upload(store: &Store, local: &Path, to: &str, limit: u64) -> Res<()> {
    let (b, s) = account(store)?;
    for extra in [".sha256", ".json", ""] {
        let (from, to) = (with(local, extra), format!("{to}{extra}"));
        run(&b, &s, limit, &["copyto", &from.to_string_lossy(), &remote(&to)])?;
    }
    let size = fs::metadata(local).map_err(|e| file_problem("read", local, &e))?.len();
    if bucket_size(&b, &s, to)? != Some(size) {
        return Err(problem("The backup did not arrive whole in the bucket.", "Back up again."));
    }
    Ok(())
}

/// Fetches a backup and its details from the bucket, to test what is really stored there.
pub fn download(store: &Store, from: &str, folder: &Path, limit: u64) -> Res<PathBuf> {
    let (b, s) = account(store)?;
    let local = folder.join(from.rsplit('/').next().unwrap_or("backup.dump"));
    for extra in ["", ".json"] {
        run(&b, &s, limit, &["copyto", &remote(&format!("{from}{extra}")), &with(&local, extra).to_string_lossy()])?;
        // rclone calls it a success when there was nothing to copy.
        if !with(&local, extra).exists() {
            return Err(problem("The backup is no longer in the bucket.", "Back up again, and check who else can delete files there."));
        }
    }
    Ok(local)
}

/// Removes one backup and the two small files beside it.
pub fn remove(store: &Store, path: &str) -> Res<()> {
    if !crate::db::is_backup(path) {
        return Err(problem("That is not a backup file.", "Nothing was removed."));
    }
    if is_bucket(path) {
        let (b, s) = account(store)?;
        for extra in PARTS {
            match run(&b, &s, 60, &["deletefile", &remote(&format!("{path}{extra}"))]) {
                Err(p) if !p.what.contains("was not found") && !p.what.contains("not found") => return Err(p),
                _ => {}
            }
        }
        return Ok(());
    }
    let path = Path::new(path);
    if !path.parent().is_some_and(Path::is_dir) {
        return Err(problem("The backup folder is not there.", "Connect its disk."));
    }
    for extra in PARTS {
        let p = with(path, extra);
        match fs::remove_file(&p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(file_problem("remove", &p, &e)),
            _ => {}
        }
    }
    Ok(())
}

/// Ends rclone when a download is given up halfway.
pub struct Stream(Child);

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.stdout.as_mut().map_or(Ok(0), |o| o.read(buf))
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.0.stdout = None;
        // SAFETY: the child has not been waited for, so its pid is still ours.
        unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
        let _ = self.0.wait();
    }
}

/// Opens a stored backup for downloading, with its size.
pub fn open(store: &Store, path: &str, limit: u64) -> Res<(Box<dyn Read + Send>, u64)> {
    let gone = || problem("The backup file is gone, or its disk is not connected.", "Connect the disk if you use one, or download another backup.");
    if is_bucket(path) {
        let (b, s) = account(store)?;
        let size = bucket_size(&b, &s, path)?.ok_or_else(gone)?;
        let mut c = rclone(&b, &s, limit, &["cat", &remote(path)]);
        let child = c.stderr(Stdio::null()).spawn().map_err(|e| problem(format!("Could not start rclone: {e}."), "Try again."))?;
        return Ok((Box::new(Stream(child)), size));
    }
    let f = fs::File::open(path).map_err(|_| gone())?;
    let size = f.metadata().map_err(|_| gone())?.len();
    Ok((Box::new(f), size))
}
