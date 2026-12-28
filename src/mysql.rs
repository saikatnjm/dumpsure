//! Talks to MySQL and MariaDB inside their own container through `docker exec`.
//! Nothing here can change the live database: sessions are read-only, and the
//! dump program only reads.
//!
//! These databases cannot share one frozen moment between two programs, as
//! PostgreSQL can. So the rows are counted in the dump itself while it is made,
//! which is exact by nature, and then held against the live database.

use crate::{
    db::{feed, Table},
    docker::{Running, Scratch, Talk, Target},
    util::{count, problem, Problem, Res},
};
use std::{collections::BTreeMap, io::Read};

/// Takes the password from the first line of input. Without one, it uses what
/// the container itself was set up with, which never leaves the container.
const WRAP: &str = r#"IFS= read -r p; u="${DUMPSURE_USER:-root}"; job="$1"; shift
if [ -z "$p" ]; then
  if [ "$u" = root ]; then p="${MARIADB_ROOT_PASSWORD:-$MYSQL_ROOT_PASSWORD}"; f="${MARIADB_ROOT_PASSWORD_FILE:-$MYSQL_ROOT_PASSWORD_FILE}"
  elif [ "$u" = "${MARIADB_USER:-$MYSQL_USER}" ]; then p="${MARIADB_PASSWORD:-$MYSQL_PASSWORD}"; f="${MARIADB_PASSWORD_FILE:-$MYSQL_PASSWORD_FILE}"
  fi
  [ -n "$p" ] || [ -z "$f" ] || p="$(cat "$f")"
fi
[ -z "$p" ] || export MYSQL_PWD="$p"
unset p
pick() { if command -v "$1" >/dev/null 2>&1; then c="$1"; else c="$2"; fi; }
if [ "$job" = dump ]; then
  pick mariadb-dump mysqldump
  case "$("$c" --version)" in *MariaDB*) ;; *) set -- --set-gtid-purged=OFF "$@";; esac
else pick mariadb mysql; fi
exec "$c" --user="$u" --default-character-set=utf8mb4 "$@""#;

pub const OPEN: [&str; 2] = ["MYSQL_ALLOW_EMPTY_PASSWORD=1", "MARIADB_ALLOW_EMPTY_ROOT_PASSWORD=1"];

/// Settings of the temporary database. It is thrown away, so nothing guards
/// against a power cut, and restored events must not start changing the copy.
pub fn fast(letter_case: u8) -> Vec<String> {
    let mut all: Vec<String> = ["--skip-log-bin", "--innodb-flush-log-at-trx-commit=0", "--innodb-doublewrite=0", "--performance-schema=OFF",
        "--event-scheduler=OFF", "--max-allowed-packet=1G"].map(String::from).into();
    all.push(format!("--lower-case-table-names={letter_case}"));
    all
}

/// Tables that hold no rows of their own, so a dump has none of them either.
const HOLLOW: [&str; 5] = ["MRG_MYISAM", "FEDERATED", "BLACKHOLE", "CONNECT", "SPIDER"];

fn start(t: &Target, app: &str, program: &[&str]) -> Res<Running> {
    let env = [format!("DUMPSURE_USER={}", t.user.as_deref().unwrap_or("")), format!("DUMPSURE_RUN={app}")];
    t.launch(&env, WRAP, program)
}

pub fn dump(t: &Target, app: &str) -> Res<Running> {
    let mut r = start(t, app, &["dump", "--single-transaction", "--quick", "--routines", "--events", "--triggers", "--hex-blob",
        "--no-tablespaces", "--max-allowed-packet=1G", "--databases", "--", &t.database])?;
    r.input = None;
    Ok(r)
}

const CLIENT: [&str; 5] = ["client", "--batch", "--skip-column-names", "--unbuffered", "--skip-reconnect"];

pub fn session(t: &Target, app: &str) -> Res<Session> {
    let database = format!("--database={}", t.database);
    let mut program = CLIENT.to_vec();
    if !t.database.is_empty() {
        program.push(&database);
    }
    let mut s = Session(Talk::new(start(t, app, &program)?));
    s.0.send("set session wait_timeout=28800, lock_wait_timeout=60; set session transaction read only;");
    Ok(s)
}

/// Ends programs of one of our own runs that are still going in the container.
/// They are known by a mark in their environment that only we set.
pub fn end_programs(t: &Target, app: &str) {
    let me = Target { limit: 20, password: None, ..t.clone() };
    let script = r#"for p in /proc/[0-9]*; do grep -qsz "^DUMPSURE_RUN=$1$" "$p/environ" && kill "${p#/proc/}"; done; true"#;
    if let Ok(r) = me.launch(&[], script, &[app]) {
        let _ = r.finish();
    }
}

/// TCP opens only once the first-run setup is over.
pub fn ready(s: &Scratch) -> bool {
    s.works(&["sh", "-c", "$(command -v mariadb || command -v mysql) -h127.0.0.1 -uroot -e 'select 1'"])
}

pub fn restore(s: &Scratch, from: &mut impl Read, limit: u64) -> Res<()> {
    let t = s.target("", limit);
    feed(start(&t, "dumpsure-restore", &["client", "--batch", "--max-allowed-packet=1G"])?, from)
}

fn quoted(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// Undoes the escapes of the client's --batch output.
fn plain(cell: &str) -> String {
    let mut out = String::with_capacity(cell.len());
    let mut chars = cell.chars();
    while let Some(c) = chars.next() {
        out.push(match c {
            '\\' => match chars.next() {
                Some('n') => '\n',
                Some('t') => '\t',
                Some('0') => '\0',
                Some(other) => other,
                None => '\\',
            },
            c => c,
        });
    }
    out
}

fn odd_answer(got: &str) -> Problem {
    problem(
        format!("The database gave an answer Dumpsure did not understand ({got})."),
        "Please report this, with the version of your MySQL or MariaDB.",
    )
}

pub struct Session(Talk);

const OWN_TABLES: &str = "from information_schema.tables where table_schema=database() and table_type in ('BASE TABLE','SYSTEM VERSIONED')";
const END: &str = "that\twas\tall";

impl Session {
    /// All rows of an answer.
    fn ask(&mut self, sql: &str) -> Res<Vec<Vec<String>>> {
        self.0.send(&format!("{sql};\nselect 'that','was','all';"));
        let mut rows = vec![];
        loop {
            let line = self.0.line()?;
            if line == END {
                return Ok(rows);
            }
            rows.push(line.split('\t').map(plain).collect());
        }
    }

    fn one(&mut self, sql: &str) -> Res<String> {
        self.ask(sql)?.into_iter().flatten().next().ok_or_else(|| odd_answer("nothing"))
    }

    fn number<T: std::str::FromStr>(&mut self, sql: &str) -> Res<T> {
        let got = self.one(sql)?;
        got.parse().map_err(|_| odd_answer(&got))
    }

    pub fn version(&mut self) -> Res<String> {
        self.one("select version()")
    }

    pub fn size(&mut self) -> Res<u64> {
        self.number("select cast(coalesce(sum(data_length+index_length),0) as unsigned) from information_schema.tables where table_schema=database()")
    }

    /// How the server treats upper and lower case in names. A copy has to do the same.
    pub fn letter_case(&mut self) -> Res<u8> {
        self.number("select @@global.lower_case_table_names")
    }

    /// False when this user may miss something: these databases simply hide
    /// tables and triggers from users who may not see them.
    pub fn sees_all(&mut self) -> Res<bool> {
        for right in ["SELECT", "TRIGGER"] {
            let n: i64 = self.number(&format!(
                "select (select count(*) from information_schema.user_privileges where privilege_type='{right}')+\
                 (select count(*) from information_schema.schema_privileges where privilege_type='{right}' and database() like table_schema)"
            ))?;
            if n == 0 {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Names and engines of the tables that hold rows.
    fn names(&mut self) -> Res<Vec<(String, String)>> {
        let all = self.ask(&format!("select table_name,coalesce(engine,'') {OWN_TABLES} order by table_name"))?;
        Ok(all.into_iter().filter_map(|mut r| {
            let engine = r.pop()?;
            let hollow = HOLLOW.iter().any(|h| engine.eq_ignore_ascii_case(h));
            r.pop().filter(|_| !hollow).map(|name| (name, engine))
        }).collect())
    }

    fn rows(&mut self, table: &str) -> Res<i64> {
        self.number(&format!("select count(*) from {}", quoted(table)))
    }

    /// Everything asked after this sees the same moment.
    fn freeze(&mut self) -> Res<()> {
        self.ask("commit; start transaction with consistent snapshot").map(|_| ())
    }

    /// Exact row counts, all at the moment this is asked.
    pub fn tables(&mut self) -> Res<Vec<Table>> {
        self.freeze()?;
        self.names()?.into_iter().map(|(name, _)| Ok(Table { schema: String::new(), rows: self.rows(&name)?, name })).collect()
    }

    pub fn time_columns(&mut self) -> Res<Vec<(String, String, String)>> {
        let all = self.ask(
            "select c.table_name,c.column_name from information_schema.columns c join information_schema.tables t \
             on t.table_schema=c.table_schema and t.table_name=c.table_name where c.table_schema=database() \
             and t.table_type in ('BASE TABLE','SYSTEM VERSIONED') and c.data_type in ('datetime','timestamp','date') \
             order by c.table_name,c.ordinal_position",
        )?;
        Ok(all.into_iter().filter_map(|r| {
            let mut r = r.into_iter();
            Some((String::new(), r.next()?, r.next()?))
        }).collect())
    }

    pub fn newest(&mut self, table: &str, column: &str) -> Res<Option<i64>> {
        let sql = format!("select coalesce(floor(unix_timestamp(max({}))),'none') from {}", quoted(column), quoted(table));
        Ok(self.one(&sql)?.parse().ok())
    }

    pub fn has_tables(&mut self) -> Res<bool> {
        Ok(self.number::<i64>(&format!("select count(*) {OWN_TABLES}"))? > 0)
    }

    pub fn databases(&mut self) -> Res<Vec<String>> {
        let own = ["information_schema", "performance_schema", "mysql", "sys"];
        let all = self.ask("select schema_name from information_schema.schemata order by schema_name")?;
        Ok(all.into_iter().flatten().filter(|n| !own.contains(&n.as_str())).collect())
    }
}

/// Holds what the dump contains against the live database. `before` was counted
/// just before the dump. Returns the tables to expect after a restore, and a
/// warning if a table changed that cannot be copied at one single moment.
pub fn check(live: &mut Session, before: &[Table], dumped: &Contents) -> Res<(Vec<Table>, Option<String>)> {
    if !dumped.last.starts_with(b"-- Dump completed") {
        return Err(problem("The copy ended before it was complete.", "Try again, and report this if it repeats."));
    }
    live.freeze()?;
    let known: BTreeMap<String, String> = live.names()?.into_iter().collect();
    let mut loose = vec![];
    // The database may have changed in the meantime, which is fine. A table that
    // did not change but was still copied differently is not.
    for t in before.iter().filter(|t| dumped.tables.get(&t.name) != Some(&t.rows)) {
        let Some(engine) = known.get(&t.name) else { continue };
        if live.rows(&t.name)? == t.rows {
            let got = dumped.tables.get(&t.name).copied().unwrap_or(0);
            return Err(problem(
                format!("The copy of the table {} holds {}, but the database has {}.", t.name, count(got, "row"), count(t.rows, "row")),
                "Back up again. If this repeats, please report it.",
            ));
        }
        if ["MyISAM", "Aria", "MEMORY", "CSV", "ARCHIVE"].iter().any(|e| engine.eq_ignore_ascii_case(e)) {
            loose.push(t.name.as_str());
        }
    }
    let warning = (!loose.is_empty()).then(|| format!(
        "{} changed while being copied, and its type ({}) cannot be copied at one single moment. Back up when your app is quiet, or change it to InnoDB.",
        loose[0], known[loose[0]]
    ));
    let real = |name: &String| known.contains_key(name) || before.iter().any(|t| t.name == *name);
    let tables = dumped.tables.iter().filter(|(name, _)| real(name));
    Ok((tables.map(|(name, rows)| Table { schema: String::new(), name: name.clone(), rows: *rows }).collect(), warning))
}

/// Reads a dump as it passes by, and counts the rows of every table in it.
#[derive(Default)]
pub struct Contents {
    pub tables: BTreeMap<String, i64>,
    /// The last line that was not empty.
    pub last: Vec<u8>,
    state: State,
    line: Vec<u8>,
    name: Vec<u8>,
    rows: i64,
    /// Inside a trigger or procedure, whose text can look just like data.
    code: bool,
}

#[derive(Default, Clone, Copy)]
enum State {
    #[default]
    Line,
    /// The rest of a line that is not interesting.
    Skip,
    /// A table name. True after a backtick, which may be the end or half of a pair.
    Name(bool),
    /// Between the table name and VALUES. True inside a quoted column name.
    Columns(bool),
    Values { depth: u32, quote: bool, escape: bool },
}

const INSERT: &[u8] = b"INSERT INTO `";
const CREATE: &[u8] = b"CREATE TABLE `";

impl Contents {
    pub fn read(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.state = match self.state {
                State::Line => match b {
                    b'\n' => {
                        self.end_of_line();
                        State::Line
                    }
                    _ => {
                        self.line.push(b);
                        if self.line == INSERT && !self.code {
                            self.name.clear();
                            State::Name(false)
                        } else if self.line.len() > 1000 {
                            // Everything we look for is shorter.
                            State::Skip
                        } else {
                            State::Line
                        }
                    }
                },
                State::Skip if b == b'\n' => {
                    self.end_of_line();
                    State::Line
                }
                State::Skip => State::Skip,
                State::Name(false) if b == b'`' => State::Name(true),
                State::Name(true) if b != b'`' => {
                    self.rows = 0;
                    State::Columns(false)
                }
                State::Name(_) => {
                    self.name.push(b);
                    State::Name(false)
                }
                State::Columns(quote) => match b {
                    b'`' => State::Columns(!quote),
                    b'V' if !quote => State::Values { depth: 0, quote: false, escape: false },
                    _ => State::Columns(quote),
                },
                State::Values { depth, quote: true, escape } => State::Values {
                    depth,
                    quote: escape || b != b'\'',
                    escape: !escape && b == b'\\',
                },
                State::Values { depth, .. } => match b {
                    b'\'' => State::Values { depth, quote: true, escape: false },
                    b'(' => {
                        self.rows += i64::from(depth == 0);
                        State::Values { depth: depth + 1, quote: false, escape: false }
                    }
                    b')' => State::Values { depth: depth.saturating_sub(1), quote: false, escape: false },
                    b';' if depth == 0 => {
                        *self.tables.entry(text(&self.name)).or_default() += self.rows;
                        State::Skip
                    }
                    _ => State::Values { depth, quote: false, escape: false },
                },
            };
        }
    }

    fn end_of_line(&mut self) {
        if let Some(delimiter) = self.line.strip_prefix(b"DELIMITER ") {
            self.code = delimiter != b";";
        } else if !self.code && self.line.starts_with(CREATE) {
            // `name` with every backtick in it doubled.
            let rest = &self.line[CREATE.len()..];
            let mut end = 0;
            while end < rest.len() && (rest[end] != b'`' || rest.get(end + 1) == Some(&b'`')) {
                end += if rest[end] == b'`' { 2 } else { 1 };
            }
            let name = text(&rest[..end.min(rest.len())]).replace("``", "`");
            self.tables.entry(name).or_default();
        }
        if !self.line.is_empty() {
            std::mem::swap(&mut self.last, &mut self.line);
        }
        self.line.clear();
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DUMP: &str = r"-- MySQL dump
CREATE TABLE `empty` (
  `a` int
);
CREATE TABLE `we``ird (x) VALUES` (
INSERT INTO `we``ird (x) VALUES` (`a (b`, `VALUES (`) VALUES (1,'it\'s; (a), \\'),(2,'x''(y');
INSERT INTO `we``ird (x) VALUES` VALUES
(3,'line\nINSERT INTO `empty` VALUES (1);'),
(4,_binary '\\');
DELIMITER ;;
CREATE TRIGGER t BEFORE INSERT ON `empty` FOR EACH ROW begin
INSERT INTO `empty` VALUES (5),(6);
end;;
DELIMITER ;
/*!50001 CREATE TABLE `view` (
-- Dump completed on 2026-12-28 10:04:53
";

    #[test]
    fn counts_rows_in_any_pieces() {
        for piece in [1, 2, 7, 100_000] {
            let mut c = Contents::default();
            DUMP.as_bytes().chunks(piece).for_each(|p| c.read(p));
            let got: Vec<_> = c.tables.iter().map(|(n, r)| (n.as_str(), *r)).collect();
            assert_eq!(got, [("empty", 0), ("we`ird (x) VALUES", 4)], "in pieces of {piece}");
            assert!(c.last.starts_with(b"-- Dump completed"));
        }
    }

    #[test]
    fn undoes_client_escapes() {
        assert_eq!(plain(r"a\tb\\n"), "a\tb\\n");
        assert_eq!(quoted("we`ird"), "`we``ird`");
    }
}
