//! Talks to PostgreSQL inside its own container through `docker exec`.
//! Nothing here can change the database: every session is read-only.

use crate::util::{problem, tool, Problem, Res};
use serde::{Deserialize, Serialize};
use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    thread::JoinHandle,
};

/// Reads the password from the first line of input, so it never appears in
/// process arguments, `docker inspect` or our logs. Also finds the right user.
const WRAP: &str = r#"IFS= read -r p; [ -n "$p" ] && export PGPASSWORD="$p"; unset p
[ -n "$PGUSER" ] || export PGUSER="${POSTGRES_USER:-${POSTGRESQL_USERNAME:-postgres}}"
exec "$@""#;

const PSQL: [&str; 7] = ["psql", "-XqAtw", "-v", "ON_ERROR_STOP=1", "-v", "VERBOSITY=terse", "-f-"];

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Table {
    pub schema: String,
    pub name: String,
    pub rows: i64,
}

/// Marks the temporary containers and volumes of restore tests. Its value says
/// which Dumpsure made them. Nothing without it is ever removed.
pub const LABEL: &str = "dumpsure.restore-test";

pub struct Container {
    pub image_id: String,
    pub id: String,
    pub name: String,
    pub image: String,
}

#[derive(Clone)]
pub struct Target {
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
        Err(explain(&String::from_utf8_lossy(&out.stderr), "Docker"))
    }
}

/// Running containers that offer PostgreSQL's port. Looks, but does not connect.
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
        .filter(|l| l.contains("\"5432/tcp\""))
        .filter_map(|l| {
            let mut p = l.split('|');
            let c = Container {
                id: p.next()?.into(),
                name: p.next()?.trim_start_matches('/').into(),
                image: p.next()?.into(),
                image_id: p.next()?.into(),
            };
            // Our own temporary databases are not something to back up.
            p.next()?.is_empty().then_some(c)
        })
        .collect();
    found.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(found)
}

pub fn container(name: &str) -> Res<Container> {
    let wanted = containers()?;
    wanted.into_iter().find(|c| c.name == name || (name.len() >= 12 && c.id.starts_with(name))).ok_or_else(|| {
        problem(
            format!("No running PostgreSQL container is called \"{name}\"."),
            "Start the container if it is stopped, then try again.",
        )
    })
}

impl Target {
    /// A command run inside the container. `timeout` ends it if it hangs, and it
    /// ends with us if we are killed.
    fn command(&self, app: &str, program: &[&str], read_only: bool) -> Command {
        let mut c = tool("docker", self.limit);
        c.args(["exec", "-i"]);
        c.args(["-e", &format!("PGDATABASE={}", self.database)]);
        c.args(["-e", &format!("PGUSER={}", self.user.as_deref().unwrap_or(""))]);
        c.args(["-e", &format!("PGAPPNAME={app}")]);
        if read_only {
            c.args(["-e", "PGOPTIONS=-c default_transaction_read_only=on"]);
        }
        c.args([&self.container, "sh", "-c", WRAP, "sh"]).args(program);
        c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        c
    }

    fn start(&self, app: &str, program: &[&str]) -> Res<Running> {
        self.launch(app, program, true)
    }

    fn launch(&self, app: &str, program: &[&str], read_only: bool) -> Res<Running> {
        let mut child = self.command(app, program, read_only).spawn().map_err(|e| {
            problem(format!("Could not start Docker: {e}."), "Check that Docker is installed and running.")
        })?;
        let mut input = child.stdin.take().expect("piped");
        let mut err = child.stderr.take().expect("piped");
        let errors = std::thread::spawn(move || {
            let mut all = Vec::new();
            let mut buf = [0u8; 4096];
            // Keep reading so the program never blocks, but remember only the start.
            while let Ok(n @ 1..) = err.read(&mut buf) {
                if all.len() < 16_384 {
                    all.extend_from_slice(&buf[..n]);
                }
            }
            String::from_utf8_lossy(&all).into_owned()
        });
        // A failed write shows up as a failed command, with a better message.
        let _ = writeln!(input, "{}", self.password.as_deref().unwrap_or(""));
        Ok(Running { input: Some(input), output: child.stdout.take(), child, errors: Some(errors), name: self.name.clone() })
    }

    /// Starts pg_dump on an exported snapshot.
    pub fn dump(&self, app: &str, snapshot: &str) -> Res<Running> {
        let snap = format!("--snapshot={snapshot}");
        let mut r = self.start(app, &["pg_dump", "-w", "-Fc", "--lock-wait-timeout=60s", &snap])?;
        r.input = None;
        Ok(r)
    }

    pub fn session(&self, app: &str) -> Res<Session> {
        let mut run = self.start(app, &PSQL)?;
        let lines = BufReader::new(run.output.take().expect("piped"));
        let mut s = Session { run, lines };
        s.send("set standard_conforming_strings=on; set statement_timeout=0; set lock_timeout='60s'; set idle_in_transaction_session_timeout=0;");
        Ok(s)
    }

    /// Ends sessions left behind by one of our own runs, and only those.
    pub fn end_sessions(&self, app: &str) {
        let me = Target { limit: 20, ..self.clone() };
        if let Ok(mut s) = me.session("dumpsure-cleanup") {
            let _ = s.ask(&format!(
                "select count(pg_terminate_backend(pid)) from pg_stat_activity \
                 where application_name='{app}' and usename=current_user"
            ));
        }
    }
}

/// A temporary database for one restore test. It is the only thing Dumpsure can
/// write to: the value can only be made by creating a brand-new container.
pub struct Scratch {
    id: String,
}

impl Scratch {
    /// Starts an empty PostgreSQL with no network, no ports and tight limits.
    pub fn create(owner: &str, test: i64, image: &str, volumes: &[String]) -> Res<Scratch> {
        let label = format!("{LABEL}={owner}");
        let name = format!("dumpsure-test-{}-{test}", &owner[..8]);
        let mut args: Vec<String> = [
            "run", "-d", "--pull", "never", "--name", &name, "--label", &label,
            "--network", "none", "--cpus", "1", "--memory", "1g", "--memory-swap", "1g", "--pids-limit", "256",
            "--security-opt", "no-new-privileges", "--cap-drop", "ALL",
            "--cap-add", "CHOWN", "--cap-add", "DAC_OVERRIDE", "--cap-add", "FOWNER",
            "--cap-add", "SETGID", "--cap-add", "SETUID",
            "--log-driver", "json-file", "--log-opt", "max-size=1m",
            "--tmpfs", "/docker-entrypoint-initdb.d",
            "-e", "POSTGRES_HOST_AUTH_METHOD=trust",
        ]
        .map(String::from)
        .into();
        // Named, labelled volumes instead of anonymous ones, so cleaning up can
        // go by our label alone.
        for (i, path) in volumes.iter().enumerate() {
            let volume = format!("{name}-{i}");
            docker(&["volume", "create", "--label", &label, &volume])?;
            args.extend(["-v".into(), format!("{volume}:{path}")]);
        }
        args.push(image.into());
        // The copy is thrown away, so speed matters more than surviving a power cut.
        args.extend(["postgres", "-c", "fsync=off", "-c", "full_page_writes=off", "-c", "synchronous_commit=off",
            "-c", "autovacuum=off", "-c", "max_wal_size=256MB"].map(String::from));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        Ok(Scratch { id: docker(&args)?.trim().into() })
    }

    pub fn ready(&self) -> Res<bool> {
        if docker(&["inspect", "--type", "container", "--format", "{{.State.Status}}", &self.id])?.trim() == "exited" {
            let log = Command::new("docker").args(["logs", "--tail", "5", &self.id]).output();
            let log = log.map(|o| String::from_utf8_lossy(&o.stderr).into_owned()).unwrap_or_default();
            return Err(problem(
                format!("The temporary database did not start: {}", first_line(log.lines().last().unwrap_or(""))),
                "Check that this computer has enough free memory and disk space, then test again.",
            ));
        }
        // TCP opens only once the first-run setup is over.
        Ok(docker(&["exec", &self.id, "pg_isready", "-q", "-h", "127.0.0.1"]).is_ok())
    }

    pub fn target(&self, database: &str, limit: u64) -> Target {
        Target {
            container: self.id.clone(), name: "the temporary database".into(), database: database.into(),
            user: None, password: None, limit,
        }
    }

    /// Creates empty roles, because access rules in a backup can mention them.
    pub fn create_roles(&self, roles: &[String], limit: u64) -> Res<()> {
        if roles.is_empty() {
            return Ok(());
        }
        let list: Vec<String> = roles.iter().map(|r| literal(r)).collect();
        let mut run = self.target("postgres", limit).launch("dumpsure-restore", &PSQL, false)?;
        let sql = format!(
            "select format('create role %I', r) from unnest(array[{}]::text[]) r \
             where not exists (select from pg_roles where rolname=r) \\gexec\n",
            list.join(",")
        );
        if let Some(i) = run.input.as_mut() {
            let _ = i.write_all(sql.as_bytes());
        }
        run.finish()
    }

    pub fn restore(&self, dump: &mut impl Read, database: &str, limit: u64) -> Res<()> {
        let mut args = vec!["pg_restore", "-w", "--exit-on-error", "--no-owner", "--no-privileges", "--no-tablespaces", "-d", "postgres"];
        // Recreate the database with its own language settings. "postgres" is always there already.
        if database != "postgres" {
            args.push("-C");
        }
        let mut run = self.target("postgres", limit).launch("dumpsure-restore", &args, false)?;
        if let Some(i) = run.input.as_mut() {
            // If pg_restore gives up early this write fails, and finish() says why.
            let _ = std::io::copy(dump, i);
        }
        run.finish()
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

pub fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

pub struct Running {
    child: Child,
    input: Option<ChildStdin>,
    pub output: Option<ChildStdout>,
    errors: Option<JoinHandle<String>>,
    name: String,
}

impl Running {
    /// Waits for the end. Anything but a clean exit is a failure.
    pub fn finish(mut self) -> Res<()> {
        self.input = None;
        self.output = None;
        let status = self.child.wait();
        let text = self.errors.take().and_then(|t| t.join().ok()).unwrap_or_default();
        match status.map(|s| s.code()) {
            Ok(Some(0)) => Ok(()),
            Ok(Some(124 | 137)) if text.trim().is_empty() => Err(problem(
                format!("{} stopped answering, or its container was stopped.", self.name),
                "Check that the container is running, then try again.",
            )),
            _ => Err(explain(&text, &self.name)),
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

/// One psql session, asked one question at a time.
pub struct Session {
    run: Running,
    lines: BufReader<ChildStdout>,
}

impl Session {
    fn send(&mut self, sql: &str) {
        if let Some(i) = self.run.input.as_mut() {
            let _ = writeln!(i, "{sql}").and_then(|()| i.flush());
        }
    }

    /// Runs a query that answers with exactly one line.
    pub fn ask(&mut self, sql: &str) -> Res<String> {
        self.send(&format!("{sql};"));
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
        explain(&text, &self.run.name)
    }

    /// Freezes one moment in time and returns the name pg_dump needs to see it too.
    pub fn snapshot(&mut self) -> Res<String> {
        self.send("begin isolation level repeatable read read only;");
        self.ask("select pg_export_snapshot()")
    }

    /// Exact row counts of every table pg_dump will save. Tables that belong to
    /// an extension are left out: the extension itself recreates them.
    pub fn tables(&mut self) -> Res<Vec<Table>> {
        #[derive(Deserialize)]
        struct T {
            s: String,
            n: String,
            q: String,
        }
        let list = self.ask(&format!(
            "select coalesce(jsonb_agg(jsonb_build_object('s',n.nspname,'n',c.relname,\
             'q',format('%I.%I',n.nspname,c.relname)) order by n.nspname,c.relname),'[]') {OWN_TABLES}"
        ))?;
        let list: Vec<T> = serde_json::from_str(&list).map_err(|e| odd_answer(&e.to_string()))?;
        list.into_iter()
            .map(|t| {
                let rows = self.ask(&format!("select count(*) from only {}", t.q))?;
                let rows = rows.parse().map_err(|_| odd_answer(&rows))?;
                Ok(Table { schema: t.s, name: t.n, rows })
            })
            .collect()
    }

    /// Role names only, never their passwords.
    pub fn roles(&mut self) -> Res<Vec<String>> {
        let list = self.ask("select coalesce(jsonb_agg(rolname order by rolname),'[]') from pg_roles where rolname!~'^pg_'")?;
        serde_json::from_str(&list).map_err(|e| odd_answer(&e.to_string()))
    }

    /// Columns that hold a date or time.
    pub fn time_columns(&mut self) -> Res<Vec<(String, String, String)>> {
        let list = self.ask(
            "select coalesce(jsonb_agg(jsonb_build_array(n.nspname,c.relname,a.attname) order by n.nspname,c.relname,a.attnum),'[]') \
             from pg_attribute a join pg_class c on c.oid=a.attrelid join pg_namespace n on n.oid=c.relnamespace \
             where c.relkind in ('r','p') and not c.relispartition and a.attnum>0 and not a.attisdropped \
             and a.atttypid in ('timestamp'::regtype,'timestamptz'::regtype,'date'::regtype) \
             and n.nspname<>'information_schema' and n.nspname!~'^pg_'",
        )?;
        serde_json::from_str(&list).map_err(|e| odd_answer(&e.to_string()))
    }

    /// The newest time in a column, or None if there is none.
    pub fn newest(&mut self, schema: &str, table: &str, column: &str) -> Res<Option<i64>> {
        let sql = self.ask(&format!(
            "select to_json(format('select coalesce(extract(epoch from max(%I)::timestamptz)::bigint::text,''none'') from %I.%I',{},{},{}))",
            literal(column), literal(schema), literal(table)
        ))?;
        let sql: String = serde_json::from_str(&sql).map_err(|e| odd_answer(&e.to_string()))?;
        Ok(self.ask(&sql)?.parse().ok())
    }

    pub fn has_tables(&mut self) -> Res<bool> {
        Ok(self.ask(&format!("select exists(select {OWN_TABLES})"))? == "t")
    }

    pub fn databases(&mut self) -> Res<Vec<String>> {
        let list = self.ask(
            "select coalesce(jsonb_agg(datname order by datname),'[]') from pg_database \
             where not datistemplate and datallowconn",
        )?;
        serde_json::from_str(&list).map_err(|e| odd_answer(&e.to_string()))
    }
}

/// Tables people made, not those of PostgreSQL or its extensions.
const OWN_TABLES: &str = "from pg_class c join pg_namespace n on n.oid=c.relnamespace \
             where c.relkind in ('r','p') and c.relpersistence<>'t' \
             and n.nspname<>'information_schema' and n.nspname!~'^pg_' \
             and not exists (select from pg_depend d where d.classid='pg_class'::regclass \
             and d.objid=c.oid and d.deptype='e')";

pub fn no_tables(database: &str) -> Problem {
    problem(
        format!("The database \"{database}\" has no tables, so there is nothing to back up."),
        "Check that you picked the right database. If it should have tables, find out where they went; your older backups are untouched.",
    )
}

pub fn odd_answer(got: &str) -> Problem {
    problem(
        format!("PostgreSQL gave an answer Dumpsure did not understand ({got})."),
        "Please report this, with your PostgreSQL version.",
    )
}

/// Turns the usual Docker and PostgreSQL errors into plain words.
fn explain(text: &str, name: &str) -> Problem {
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
    if has("password authentication failed") || has("no password supplied") {
        return problem(
            format!("PostgreSQL in {name} refused the user name or password."),
            "Check the user name and password, then try again.",
        );
    }
    if has("is not running") || has("No such container") {
        return problem(format!("The container {name} is not running."), "Start it, then try again.");
    }
    if has("lock timeout") {
        return problem(
            format!("Another program kept a table in {name} locked for over a minute."),
            "Try again when long-running database changes have finished.",
        );
    }
    if has("permission denied for") || has("row-level security") {
        return problem(
            format!("The database user may not read everything in {name}: {}", first_line(text)),
            "Use the database owner or a superuser instead.",
        );
    }
    if has("does not exist") {
        return problem(
            format!("PostgreSQL in {name} said: {}.", first_line(text)),
            "Check the name of the database, and that it was not renamed or deleted.",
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

fn first_line(text: &str) -> String {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    // Keep PostgreSQL's own words, without the connection details before them.
    let said = ["FATAL:", "ERROR:"].iter().find_map(|k| line.split_once(k)).map_or(line, |(_, s)| s.trim());
    said.chars().take(300).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_are_plain_words() {
        let p = explain("psql: error: connection to server on socket \"/x\" failed: FATAL:  database \"shpo\" does not exist\n", "db");
        assert_eq!(p.what, "PostgreSQL in db said: database \"shpo\" does not exist.");
        assert_eq!(explain("", "db").what, "The connection to db ended early.");
    }
}
