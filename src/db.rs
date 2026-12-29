//! What Dumpsure needs from every type of database, and which type is which.

use crate::{
    backup::Manifest,
    docker::{Running, Scratch, Target},
    mongo, mysql, postgres, redis,
    util::{count, problem, size, Problem, Res},
};
use serde::{Deserialize, Serialize};
use std::io::Read;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// Also what backups made before other types existed are.
    #[default]
    Postgresql,
    Mysql,
    Mariadb,
    Mongodb,
    Redis,
    /// A folder or a Docker volume.
    Files,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Table {
    /// Empty where a database has no schemas.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub schema: String,
    pub name: String,
    pub rows: i64,
}

impl Table {
    pub fn label(&self) -> String {
        if self.schema.is_empty() { self.name.clone() } else { format!("{}.{}", self.schema, self.name) }
    }
}

impl Kind {
    /// The type of a container, from the ports its image offers.
    pub fn of(ports: &str, image: &str) -> Option<Kind> {
        if ports.contains("\"5432/tcp\"") {
            Some(Kind::Postgresql)
        } else if ports.contains("\"3306/tcp\"") {
            Some(if image.to_lowercase().contains("maria") { Kind::Mariadb } else { Kind::Mysql })
        } else if ports.contains("\"27017/tcp\"") {
            Some(Kind::Mongodb)
        } else if ports.contains("\"6379/tcp\"") {
            Some(Kind::Redis)
        } else {
            None
        }
    }

    /// MySQL and MariaDB are only told apart for certain by what they answer.
    pub fn exactly(self, version: &str) -> Kind {
        match self {
            Kind::Postgresql | Kind::Mongodb | Kind::Redis | Kind::Files => self,
            _ if version.contains("MariaDB") => Kind::Mariadb,
            _ => Kind::Mysql,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::Postgresql => "PostgreSQL",
            Kind::Mysql => "MySQL",
            Kind::Mariadb => "MariaDB",
            Kind::Mongodb => "MongoDB",
            Kind::Redis => "Redis",
            Kind::Files => "Files",
        }
    }

    /// As kept in the history.
    pub fn id(self) -> &'static str {
        match self {
            Kind::Postgresql => "postgresql",
            Kind::Mysql => "mysql",
            Kind::Mariadb => "mariadb",
            Kind::Mongodb => "mongodb",
            Kind::Redis => "redis",
            Kind::Files => "files",
        }
    }

    pub fn from_id(id: &str) -> Kind {
        [Kind::Mysql, Kind::Mariadb, Kind::Mongodb, Kind::Redis, Kind::Files].into_iter().find(|k| k.id() == id).unwrap_or_default()
    }

    /// The end of a backup's file name.
    pub fn ending(self) -> &'static str {
        match self {
            Kind::Postgresql => ".dump",
            Kind::Mongodb => ".archive.gz",
            Kind::Redis => ".rdb.gz",
            Kind::Files => ".tar.gz",
            _ => ".sql.gz",
        }
    }

    /// The database to connect to when only looking around.
    pub fn lobby(self) -> &'static str {
        if self == Kind::Postgresql { "postgres" } else { "" }
    }

    /// The part of a version that has to match for a fair restore test.
    pub fn series(self, version: &str) -> String {
        let parts = if self == Kind::Postgresql { 1 } else { 2 };
        let mut numbers = version.split(|c: char| !c.is_ascii_digit()).take(parts);
        let mut out = numbers.next().unwrap_or("").to_string();
        for n in numbers {
            out += ".";
            out += n;
        }
        out
    }

    /// The name of the folder that keeps the backups of one container.
    pub fn shelf(self, container: &str) -> String {
        match container {
            crate::files::VOLUME => "volumes".into(),
            crate::files::FOLDER => "folders".into(),
            name => crate::util::safe_name(name),
        }
    }

    /// What a backup holds, in words. For files, `rows` is their size in bytes.
    pub fn holds(self, tables: i64, rows: i64) -> [String; 2] {
        let (table, row) = self.words();
        [count(tables, table), if self == Kind::Files { size(rows as u64) } else { count(rows, row) }]
    }

    /// What this type calls its tables and rows.
    pub fn words(self) -> (&'static str, &'static str) {
        match self {
            Kind::Mongodb => ("collection", "document"),
            Kind::Redis => ("database", "key"),
            Kind::Files => ("file", "byte"),
            _ => ("table", "row"),
        }
    }

    /// The official image of a version.
    pub fn image(self, version: &str) -> String {
        let name = match self {
            Kind::Postgresql => "postgres",
            Kind::Mysql => "mysql",
            Kind::Mariadb => "mariadb",
            Kind::Mongodb => "mongo",
            Kind::Redis if version.contains("Valkey") => "valkey/valkey",
            Kind::Redis => "redis",
            Kind::Files => "files",
        };
        format!("{name}:{}", self.series(version))
    }
}

/// Whether a file name looks like one of our backups.
pub fn is_backup(name: &str) -> bool {
    [Kind::Postgresql, Kind::Mysql, Kind::Mongodb, Kind::Redis, Kind::Files].iter().any(|k| name.ends_with(k.ending()))
}

pub enum Session {
    Pg(postgres::Session),
    My(mysql::Session),
    Mongo(mongo::Session),
    Redis(redis::Session),
}

macro_rules! each {
    ($s:expr, $x:ident => $go:expr) => {
        match $s {
            Session::Pg($x) => $go,
            Session::My($x) => $go,
            Session::Mongo($x) => $go,
            Session::Redis($x) => $go,
        }
    };
}

impl Session {
    pub fn version(&mut self) -> Res<String> {
        each!(self, s => s.version())
    }

    /// Roughly how much disk the live database uses.
    pub fn size(&mut self) -> Res<u64> {
        each!(self, s => s.size())
    }

    pub fn tables(&mut self) -> Res<Vec<Table>> {
        each!(self, s => s.tables())
    }

    /// Columns that hold a date or time: schema, table and column.
    pub fn time_columns(&mut self) -> Res<Vec<(String, String, String)>> {
        match self {
            Session::Pg(s) => s.time_columns(),
            Session::My(s) => s.time_columns(),
            Session::Mongo(s) => s.time_columns(),
            Session::Redis(_) => Ok(vec![]),
        }
    }

    /// The newest time in a column, or None if there is none.
    pub fn newest(&mut self, schema: &str, table: &str, column: &str) -> Res<Option<i64>> {
        match self {
            Session::Pg(s) => s.newest(schema, table, column),
            Session::My(s) => s.newest(table, column),
            Session::Mongo(s) => s.newest(table, column),
            Session::Redis(_) => Ok(None),
        }
    }

    pub fn has_tables(&mut self) -> Res<bool> {
        each!(self, s => s.has_tables())
    }

    pub fn databases(&mut self) -> Res<Vec<String>> {
        each!(self, s => s.databases())
    }
}

impl Target {
    pub fn session(&self, app: &str) -> Res<Session> {
        Ok(match self.kind {
            Kind::Postgresql => Session::Pg(postgres::session(self, app)?),
            Kind::Files => return Err(problem("Files have no dates to check.", "Pick a database instead.")),
            Kind::Mongodb => Session::Mongo(mongo::session(self, app)?),
            Kind::Redis => Session::Redis(redis::session(self, app)?),
            _ => Session::My(mysql::session(self, app)?),
        })
    }

    /// Ends what one of our own runs left behind inside the container, and only that.
    pub fn end_sessions(&self, app: &str) {
        match self.kind {
            Kind::Postgresql => postgres::end_sessions(self, app),
            // Its helper container is removed by its label.
            Kind::Files => {}
            _ => mysql::end_programs(self, app),
        }
    }
}

/// Starts an empty database of the same type for a restore test.
pub fn scratch(m: &Manifest, owner: &str, test: i64, image: &str, volumes: &[String]) -> Res<Scratch> {
    let start = |memory, env: &[&str], program: &[String]| Scratch::create(m.kind, owner, test, image, volumes, memory, env, program);
    match m.kind {
        Kind::Postgresql => start(GB, &postgres::OPEN, &postgres::FAST.map(String::from)),
        Kind::Mongodb => start(GB, &[], &mongo::SMALL.map(String::from)),
        // Redis can only load a snapshot when it starts, so it starts later.
        Kind::Redis => start(redis::memory(m.database_bytes)?, &[], &["sleep".into(), "infinity".into()]),
        _ => start(GB, &mysql::OPEN, &mysql::fast(m.letter_case)),
    }
}

const GB: u64 = 1 << 30;

pub fn ready(s: &Scratch) -> Res<bool> {
    s.alive()?;
    Ok(match s.kind {
        Kind::Postgresql => postgres::ready(s),
        Kind::Mongodb => mongo::ready(s),
        Kind::Redis => true,
        _ => mysql::ready(s),
    })
}

pub fn restore(s: &Scratch, from: &mut impl Read, m: &Manifest, limit: u64) -> Res<()> {
    match s.kind {
        Kind::Postgresql => {
            postgres::create_roles(s, &m.roles, limit)?;
            postgres::restore(s, from, &m.database, limit)
        }
        Kind::Mongodb => mongo::restore(s, from, limit),
        Kind::Redis => {
            let last = m.tables.iter().filter_map(|t| t.name.parse::<u32>().ok()).max().unwrap_or(0);
            redis::restore(s, from, last.max(15) + 1, limit)
        }
        _ => mysql::restore(s, from, limit),
    }
}

/// Everything a short program writes.
pub fn answer(mut run: Running) -> Res<String> {
    let mut text = vec![];
    if let Some(mut o) = run.output.take() {
        let _ = o.read_to_end(&mut text);
    }
    run.finish()?;
    Ok(String::from_utf8_lossy(&text).into_owned())
}

/// Sends everything a reader has to a program and waits for its verdict.
pub fn feed(mut run: Running, from: &mut impl Read) -> Res<()> {
    if let Some(i) = run.input.as_mut() {
        // If the program gives up early this write fails, and finish() says why.
        let _ = std::io::copy(from, i);
    }
    run.finish()
}

pub fn no_tables(kind: Kind, container: &str, database: &str) -> Problem {
    let what = match kind {
        Kind::Redis => format!("Redis in {container} holds no keys"),
        _ => format!("The database \"{database}\" has no {}s", kind.words().0),
    };
    problem(
        format!("{what}, so there is nothing to back up."),
        format!("Check that you picked the right one. If it should have {}s, find out where they went; your older backups are untouched.", kind.words().0.replace("database", "key")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_and_versions() {
        assert_eq!(Kind::of("{\"3306/tcp\":{},\"33060/tcp\":{}}", "mysql:8.4"), Some(Kind::Mysql));
        assert_eq!(Kind::of("{\"33060/tcp\":{}}", "x"), None);
        assert_eq!(Kind::Mysql.exactly("11.8.10-MariaDB-ubu2404"), Kind::Mariadb);
        assert_eq!(Kind::Mariadb.image("11.8.10-MariaDB-ubu2404"), "mariadb:11.8");
        assert_eq!(Kind::Mysql.image("8.4.7"), "mysql:8.4");
        assert_eq!(Kind::Postgresql.image("15.19 (Debian 15.19-1.pgdg13+2)"), "postgres:15");
        assert_eq!(Kind::Redis.image("8.1.13 (Valkey)"), "valkey/valkey:8.1");
        assert_eq!(Kind::Postgresql.series("18beta1"), "18");
        for k in [Kind::Postgresql, Kind::Mysql, Kind::Mariadb, Kind::Mongodb, Kind::Redis, Kind::Files] {
            assert_eq!(Kind::from_id(k.id()), k);
            assert_eq!(serde_json::to_string(&k).unwrap(), format!("\"{}\"", k.id()));
        }
    }
}
