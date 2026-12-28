//! Everything that goes through Docker: finding database containers, running
//! programs inside them, and the temporary containers of restore tests.

use crate::{
    db::Kind,
    util::{problem, tool, Problem, Res},
};
use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    thread::JoinHandle,
};

/// Marks the temporary containers and volumes of restore tests. Its value says
/// which Dumpsure made them. Nothing without it is ever removed.
pub const LABEL: &str = "dumpsure.restore-test";

pub struct Container {
    pub kind: Kind,
    pub image_id: String,
    pub id: String,
    pub name: String,
    pub image: String,
}

#[derive(Clone)]
pub struct Target {
    pub kind: Kind,
    pub container: String,
    pub name: String,
    pub database: String,
    pub user: Option<String>,
    pub password: Option<String>,
    /// Stop waiting after this many seconds.
    pub limit: u64,
}

pub fn docker(args: &[&str]) -> Res<String> {
    let out = Command::new("timeout")
        .args(["-k", "5", "120", "docker"])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|_| problem("Docker was not found on this computer.", "Install Docker, then try again."))?;
    if out.status.code() == Some(127) {
        return Err(problem("Docker was not found on this computer.", "Install Docker, then try again."));
    }
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(explain(&String::from_utf8_lossy(&out.stderr), "Docker", None))
    }
}

/// Running containers that offer the port of a database we know. Looks, but does not connect.
pub fn containers() -> Res<Vec<Container>> {
    // Docker reports an error when any listed container disappears before it is
    // looked at, which is normal on a busy server. A fresh list settles it.
    for _ in 0..20 {
        if let Ok(all) = look() {
            return Ok(all);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    look()
}

fn look() -> Res<Vec<Container>> {
    let ids = docker(&["ps", "-q", "--no-trunc"])?;
    let ids: Vec<&str> = ids.split_whitespace().collect();
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let mut args = vec![
        "inspect", "--type", "container", "--format",
        r#"{{.Id}}|{{.Name}}|{{.Config.Image}}|{{.Image}}|{{with index .Config.Labels "dumpsure.restore-test"}}{{.}}{{end}}|{{json .Config.ExposedPorts}}"#,
    ];
    args.extend(ids);
    let mut found: Vec<Container> = docker(&args)?
        .lines()
        .filter_map(|l| {
            let mut p = l.split('|');
            let (id, name, image, image_id) = (p.next()?, p.next()?, p.next()?, p.next()?);
            let c = Container {
                kind: Kind::of(l, image)?,
                id: id.into(),
                name: name.trim_start_matches('/').into(),
                image: image.into(),
                image_id: image_id.into(),
            };
            // Our own temporary databases are not something to back up.
            p.next()?.is_empty().then_some(c)
        })
        .collect();
    found.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(found)
}

pub fn container(name: &str) -> Res<Container> {
    if let Some(files) = crate::files::source(name) {
        return Ok(files);
    }
    let wanted = containers()?;
    wanted.into_iter().find(|c| c.name == name || (name.len() >= 12 && c.id.starts_with(name))).ok_or_else(|| {
        problem(
            format!("No running database container is called \"{name}\"."),
            "Start the container if it is stopped, then try again.",
        )
    })
}

impl Target {
    /// Runs a program inside the container. `timeout` ends it if it hangs, and
    /// it ends with us if we are killed. The first line it can read is the
    /// password, so that never appears in process arguments, `docker inspect` or our logs.
    pub fn launch(&self, env: &[String], wrap: &str, program: &[&str]) -> Res<Running> {
        let mut c = tool("docker", self.limit);
        c.args(["exec", "-i"]);
        for e in env {
            c.args(["-e", e]);
        }
        c.args([&self.container, "sh", "-c", wrap, "sh"]).args(program);
        let mut run = spawn(c, &self.name, self.kind)?;
        // A failed write shows up as a failed command, with a better message.
        if let Some(i) = run.input.as_mut() {
            let _ = writeln!(i, "{}", self.password.as_deref().unwrap_or(""));
        }
        Ok(run)
    }
}

/// Starts a program with its input, output and errors in our hands.
pub fn spawn(mut c: Command, name: &str, kind: Kind) -> Res<Running> {
    c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = c.spawn().map_err(|e| {
        problem(format!("Could not start a helper program: {e}."), "Check that Docker is installed and running.")
    })?;
    let input = child.stdin.take();
    let mut err = child.stderr.take().expect("piped");
    let errors = std::thread::spawn(move || {
        // MongoDB lists every collection here, with its count.
        let most = if kind == Kind::Mongodb { 16_000_000 } else { 16_384 };
        let mut all = Vec::new();
        let mut buf = [0u8; 4096];
        // Keep reading so the program never blocks, but remember only the start.
        while let Ok(n @ 1..) = err.read(&mut buf) {
            if all.len() < most {
                all.extend_from_slice(&buf[..n]);
            }
        }
        String::from_utf8_lossy(&all).into_owned()
    });
    Ok(Running { input, output: child.stdout.take(), child, errors: Some(errors), name: name.into(), kind })
}

/// An empty, isolated container for one restore test. It is the only thing Dumpsure
/// can write to: the value can only be made by creating a brand-new container.
pub struct Scratch {
    pub kind: Kind,
    id: String,
}

impl Scratch {
    #[allow(clippy::too_many_arguments)]
    /// Starts an empty database with no network, no ports and tight limits.
    pub fn create(kind: Kind, owner: &str, test: i64, image: &str, volumes: &[String], memory: u64, env: &[&str], program: &[String]) -> Res<Scratch> {
        let label = format!("{LABEL}={owner}");
        let name = format!("dumpsure-test-{}-{test}", &owner[..8]);
        let memory = memory.to_string();
        let mut args: Vec<String> = [
            "run", "-d", "--pull", "never", "--name", &name, "--label", &label,
            "--network", "none", "--cpus", "1", "--memory", &memory, "--memory-swap", &memory, "--pids-limit", "256",
            "--security-opt", "no-new-privileges", "--cap-drop", "ALL",
            "--cap-add", "CHOWN", "--cap-add", "DAC_OVERRIDE", "--cap-add", "FOWNER",
            "--cap-add", "SETGID", "--cap-add", "SETUID",
            "--log-driver", "json-file", "--log-opt", "max-size=1m",
            "--tmpfs", "/docker-entrypoint-initdb.d",
        ]
        .map(String::from)
        .into();
        for e in env {
            args.extend(["-e".into(), e.to_string()]);
        }
        // Named, labelled volumes instead of anonymous ones, so cleaning up can
        // go by our label alone.
        for (i, path) in volumes.iter().enumerate() {
            let volume = format!("{name}-{i}");
            docker(&["volume", "create", "--label", &label, &volume])?;
            args.extend(["-v".into(), format!("{volume}:{path}")]);
        }
        args.push(image.into());
        args.extend_from_slice(program);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        Ok(Scratch { kind, id: docker(&args)?.trim().into() })
    }

    /// Fails when the container has already ended.
    pub fn alive(&self) -> Res<()> {
        if docker(&["inspect", "--type", "container", "--format", "{{.State.Status}}", &self.id])?.trim() == "exited" {
            let log = Command::new("docker").args(["logs", "--tail", "5", &self.id]).output();
            let log = log.map(|o| String::from_utf8_lossy(&o.stderr).into_owned()).unwrap_or_default();
            return Err(problem(
                format!("The temporary database did not start: {}", first_line(log.lines().last().unwrap_or(""))),
                "Check that this computer has enough free memory and disk space, then test again.",
            ));
        }
        Ok(())
    }

    /// Whether a program inside the container ends well.
    pub fn works(&self, program: &[&str]) -> bool {
        docker(&[&["exec", self.id.as_str()], program].concat()).is_ok()
    }

    pub fn target(&self, database: &str, limit: u64) -> Target {
        Target {
            kind: self.kind, container: self.id.clone(), name: "the temporary database".into(), database: database.into(),
            user: None, password: None, limit,
        }
    }

    pub fn running(&self) -> bool {
        docker(&["inspect", "--type", "container", "--format", "{{.State.Running}}", &self.id]).is_ok_and(|s| s.trim() == "true")
    }

    pub fn kill(&self) {
        let _ = docker(&["kill", &self.id]);
    }
}

/// Removes everything restore tests of this Dumpsure left behind, and checks that it is gone.
pub fn remove_scratch(owner: &str) -> Res<()> {
    let filter = format!("label={LABEL}={owner}");
    let containers = || docker(&["ps", "-aq", "--no-trunc", "--filter", &filter]);
    let volumes = || docker(&["volume", "ls", "-q", "--filter", &filter]);
    for id in containers()?.split_whitespace() {
        let _ = docker(&["rm", "-f", "-v", id]);
    }
    for name in volumes()?.split_whitespace() {
        let _ = docker(&["volume", "rm", name]);
    }
    if containers()?.trim().is_empty() && volumes()?.trim().is_empty() {
        return Ok(());
    }
    Err(problem(
        "A temporary restore-test container could not be removed.",
        "Dumpsure tries again at the next start. Check that Docker is healthy.",
    ))
}

/// A program at work inside a container.
pub struct Running {
    child: Child,
    pub input: Option<ChildStdin>,
    pub output: Option<ChildStdout>,
    errors: Option<JoinHandle<String>>,
    name: String,
    kind: Kind,
}

impl Running {
    /// Waits for the end. Anything but a clean exit is a failure.
    pub fn finish(self) -> Res<()> {
        self.said().map(|_| ())
    }

    /// Like finish, and returns what the program wrote beside its output.
    pub fn said(mut self) -> Res<String> {
        self.input = None;
        self.output = None;
        let status = self.child.wait();
        let text = self.errors.take().and_then(|t| t.join().ok()).unwrap_or_default();
        match status.map(|s| s.code()) {
            Ok(Some(0)) => Ok(text),
            Ok(Some(124 | 137)) if text.trim().is_empty() => Err(problem(
                format!("{} stopped answering, or its container was stopped.", self.name),
                "Check that the container is running, then try again.",
            )),
            _ => Err(explain(&text, &self.name, Some(self.kind))),
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.input = None;
        self.output = None;
        if let Ok(None) = self.child.try_wait() {
            // SAFETY: the child has not been waited for, so its pid is still ours.
            unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
            let _ = self.child.wait();
        }
    }
}

/// A program that is asked one question at a time.
pub struct Talk {
    run: Running,
    lines: BufReader<ChildStdout>,
}

impl Talk {
    pub fn new(mut run: Running) -> Talk {
        let lines = BufReader::new(run.output.take().expect("piped"));
        Talk { run, lines }
    }

    pub fn send(&mut self, text: &str) {
        if let Some(i) = self.run.input.as_mut() {
            let _ = writeln!(i, "{text}").and_then(|()| i.flush());
        }
    }

    pub fn line(&mut self) -> Res<String> {
        let mut line = String::new();
        match self.lines.read_line(&mut line) {
            Ok(1..) if line.ends_with('\n') => Ok(line.trim_end_matches('\n').to_string()),
            _ => Err(self.why()),
        }
    }

    fn why(&mut self) -> Problem {
        self.run.input = None;
        let _ = self.run.child.wait();
        let text = self.run.errors.take().and_then(|t| t.join().ok()).unwrap_or_default();
        explain(&text, &self.run.name, Some(self.run.kind))
    }
}

/// Turns the usual errors into plain words.
pub fn explain(text: &str, name: &str, kind: Option<Kind>) -> Problem {
    let what = kind.map_or("Docker", Kind::name);
    // Our own program, working on files, already says it in plain words.
    if let Some((_, own)) = text.split_once("\nProblem: ").filter(|_| kind == Some(Kind::Files)) {
        let (what, next) = Problem::split(own.trim());
        return problem(what, next);
    }
    let has = |s: &str| text.contains(s);
    if has("permission denied while trying to connect to the") {
        return problem(
            "This user is not allowed to use Docker.",
            "Run Dumpsure as root, or as a user in the docker group.",
        );
    }
    if has("Cannot connect to the Docker daemon") || has("failed to connect to the docker API") {
        return problem("Docker is not running.", "Start Docker, then try again.");
    }
    if has("password authentication failed") || has("no password supplied") || (has("Access denied") && has("1045")) || ["AuthenticationFailed", "Authentication failed", "requires authentication", "NOAUTH", "WRONGPASS"].iter().any(|w| has(w)) {
        return problem(
            format!("{what} in {name} refused the user name or password."),
            "Check the user name and password, then try again.",
        );
    }
    if has("is not running") || has("No such container") {
        return problem(format!("The container {name} is not running."), "Start it, then try again.");
    }
    if has("lock timeout") || has("Lock wait timeout") {
        return problem(
            format!("Another program kept a table in {name} locked for over a minute."),
            "Try again when long-running database changes have finished.",
        );
    }
    if has("permission denied for") || has("row-level security") || has("Access denied") || has("command denied") || has("insufficent priv") || has("insufficient priv") || has("not authorized on") || has("NOPERM") {
        return problem(
            format!("The database user may not read everything in {name}: {}", first_line(text)),
            match kind {
                Some(Kind::Mysql | Kind::Mariadb) => "Use root instead, by leaving the user name empty.",
                Some(Kind::Mongodb) => "Use a user with the backup role, or the root user.",
                Some(Kind::Redis) => "Use a user that may run INFO, SYNC and PSYNC, or leave the user name empty.",
                _ => "Use the database owner or a superuser instead.",
            },
        );
    }
    if has("does not exist") || has("Unknown database") {
        return problem(
            format!("{what} in {name} said: {}.", first_line(text)),
            "Check the name of the database, and that it was not renamed or deleted.",
        );
    }
    if has("Table definition has changed") || has("dump:") && has("1146") {
        return problem(
            format!("A table in {name} was changed or removed while it was being copied."),
            "Back up again when the change to the database is finished.",
        );
    }
    if (has("connect to local") && has("2002")) || has("ECONNREFUSED") || has("Could not connect to Redis") {
        return problem(format!("{what} in {name} is not answering yet."), "Wait until it has started, then try again.");
    }
    if has("mongosh is missing") {
        return problem(
            format!("The MongoDB in {name} is too old for Dumpsure: it has no mongosh."),
            "Use the official image of MongoDB 5 or newer.",
        );
    }
    let said = first_line(text);
    problem(
        if said.is_empty() {
            format!("The connection to {name} ended early.")
        } else {
            format!("{name} said: {said}")
        },
        "Check that the container is running and healthy, then try again.",
    )
}

pub fn first_line(text: &str) -> String {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty() && !l.contains("[Warning]") && !l.contains("Deprecated program name")).unwrap_or("");
    // Keep the database's own words, without the connection details before them.
    let said = ["FATAL:", "ERROR:"].iter().find_map(|k| line.split_once(k)).map_or(line, |(_, s)| s.trim());
    said.chars().take(300).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_are_plain_words() {
        let p = explain("psql: error: connection to server on socket \"/x\" failed: FATAL:  database \"shpo\" does not exist\n", "db", Some(Kind::Postgresql));
        assert_eq!(p.what, "PostgreSQL in db said: database \"shpo\" does not exist.");
        assert_eq!(explain("", "db", None).what, "The connection to db ended early.");
    }
}
