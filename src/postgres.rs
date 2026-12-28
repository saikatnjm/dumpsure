//! Talks to PostgreSQL inside its own container through `docker exec`.
//! Nothing here can change the database: every session is read-only.

use crate::{
    db::{feed, Table},
    docker::{Running, Scratch, Talk, Target},
    util::{problem, Problem, Res},
};
use serde::Deserialize;
use std::io::Read;

/// Takes the password from the first line of input and finds the right user.
const WRAP: &str = r#"IFS= read -r p; [ -n "$p" ] && export PGPASSWORD="$p"; unset p
[ -n "$PGUSER" ] || export PGUSER="${POSTGRES_USER:-${POSTGRESQL_USERNAME:-postgres}}"
exec "$@""#;

const PSQL: [&str; 7] = ["psql", "-XqAtw", "-v", "ON_ERROR_STOP=1", "-v", "VERBOSITY=terse", "-f-"];

/// Turns off everything that only guards against a power cut: the copy is thrown away.
pub const FAST: [&str; 11] = ["postgres", "-c", "fsync=off", "-c", "full_page_writes=off", "-c", "synchronous_commit=off",
    "-c", "autovacuum=off", "-c", "max_wal_size=256MB"];
pub const OPEN: [&str; 1] = ["POSTGRES_HOST_AUTH_METHOD=trust"];

fn start(t: &Target, app: &str, program: &[&str], read_only: bool) -> Res<Running> {
    let mut env = vec![
        format!("PGDATABASE={}", t.database),
        format!("PGUSER={}", t.user.as_deref().unwrap_or("")),
        format!("PGAPPNAME={app}"),
    ];
    if read_only {
        env.push("PGOPTIONS=-c default_transaction_read_only=on".into());
    }
    t.launch(&env, WRAP, program)
}

/// Starts pg_dump on an exported snapshot.
pub fn dump(t: &Target, app: &str, snapshot: &str) -> Res<Running> {
    let snap = format!("--snapshot={snapshot}");
    let mut r = start(t, app, &["pg_dump", "-w", "-Fc", "--lock-wait-timeout=60s", &snap], true)?;
    r.input = None;
    Ok(r)
}

pub fn session(t: &Target, app: &str) -> Res<Session> {
    let mut s = Session(Talk::new(start(t, app, &PSQL, true)?));
    s.0.send("set standard_conforming_strings=on; set statement_timeout=0; set lock_timeout='60s'; set idle_in_transaction_session_timeout=0;");
    Ok(s)
}

/// Ends sessions left behind by one of our own runs, and only those.
pub fn end_sessions(t: &Target, app: &str) {
    let me = Target { limit: 20, ..t.clone() };
    if let Ok(mut s) = session(&me, "dumpsure-cleanup") {
        let _ = s.ask(&format!(
            "select count(pg_terminate_backend(pid)) from pg_stat_activity \
             where application_name='{app}' and usename=current_user"
        ));
    }
}

/// TCP opens only once the first-run setup is over.
pub fn ready(s: &Scratch) -> bool {
    s.works(&["pg_isready", "-q", "-h", "127.0.0.1"])
}

/// Creates empty roles, because access rules in a backup can mention them.
pub fn create_roles(s: &Scratch, roles: &[String], limit: u64) -> Res<()> {
    if roles.is_empty() {
        return Ok(());
    }
    let list: Vec<String> = roles.iter().map(|r| literal(r)).collect();
    let run = start(&s.target("postgres", limit), "dumpsure-restore", &PSQL, false)?;
    let sql = format!(
        "select format('create role %I', r) from unnest(array[{}]::text[]) r \
         where not exists (select from pg_roles where rolname=r) \\gexec\n",
        list.join(",")
    );
    feed(run, &mut sql.as_bytes())
}

pub fn restore(s: &Scratch, dump: &mut impl Read, database: &str, limit: u64) -> Res<()> {
    let mut args = vec!["pg_restore", "-w", "--exit-on-error", "--no-owner", "--no-privileges", "--no-tablespaces", "-d", "postgres"];
    // Recreate the database with its own language settings. "postgres" is always there already.
    if database != "postgres" {
        args.push("-C");
    }
    feed(start(&s.target("postgres", limit), "dumpsure-restore", &args, false)?, dump)
}

fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// One psql session, asked one question at a time.
pub struct Session(Talk);

impl Session {
    /// Runs a query that answers with exactly one line.
    pub fn ask(&mut self, sql: &str) -> Res<String> {
        self.0.send(&format!("{sql};"));
        self.0.line()
    }

    pub fn version(&mut self) -> Res<String> {
        self.ask("show server_version")
    }

    pub fn size(&mut self) -> Res<u64> {
        self.ask("select pg_database_size(current_database())")?.parse().map_err(|_| odd_answer("database size"))
    }

    /// Freezes one moment in time and returns the name pg_dump needs to see it too.
    pub fn snapshot(&mut self) -> Res<String> {
        self.0.send("begin isolation level repeatable read read only;");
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

fn odd_answer(got: &str) -> Problem {
    problem(
        format!("PostgreSQL gave an answer Dumpsure did not understand ({got})."),
        "Please report this, with your PostgreSQL version.",
    )
}
