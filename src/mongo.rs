//! Talks to MongoDB inside its own container through `docker exec`. Nothing
//! here can change the live database: the questions only read, and so does
//! mongodump.
//!
//! mongodump copies one collection after another, so they can be moments apart.
//! The counts are the ones it reports itself, held against the live database.

use crate::{
    db::{answer, feed, Table},
    docker::{Running, Scratch, Target},
    util::{count, problem, Res},
};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::json;
use std::{collections::BTreeMap, io::Read};

/// Takes the password from the first line of input. Without one, it uses what
/// the container itself was set up with, which never leaves the container.
/// The shell gets a home of its own in memory: it would send usage statistics
/// and leave files behind otherwise.
const WRAP: &str = r#"IFS= read -r p; u="$DUMPSURE_USER"; job="$1"; shift
if [ -z "$p" ]; then
  r="$MONGO_INITDB_ROOT_USERNAME"; [ -n "$r" ] || [ -z "$MONGO_INITDB_ROOT_USERNAME_FILE" ] || r="$(cat "$MONGO_INITDB_ROOT_USERNAME_FILE")"
  [ -n "$u" ] || u="$r"
  if [ -n "$u" ] && [ "$u" = "$r" ]; then
    p="$MONGO_INITDB_ROOT_PASSWORD"; [ -n "$p" ] || [ -z "$MONGO_INITDB_ROOT_PASSWORD_FILE" ] || p="$(cat "$MONGO_INITDB_ROOT_PASSWORD_FILE")"
  fi
fi
case "$job" in
load) exec mongorestore "$@";;
dump)
  home="$1"; shift
  [ -n "$u" ] || exec mongodump "$@"
  printf '%s\n' "$p" | mongodump --username "$u" --authenticationDatabase "$home" "$@";;
ask)
  command -v mongosh >/dev/null || { echo "mongosh is missing" >&2; exit 1; }
  h="$(mktemp -d /dev/shm/dumpsure.XXXXXX 2>/dev/null || mktemp -d)" || exit 1
  trap 'rm -rf "$h"' EXIT; trap 'exit 1' HUP INT TERM
  mkdir -p "$h/.mongodb/mongosh"; echo '{"enableTelemetry":false,"disableLogging":true}' > "$h/.mongodb/mongosh/config"
  HOME="$h" DUMPSURE_USER="$u" DUMPSURE_PASS="$p" mongosh --quiet --norc --nodb --eval "$1" </dev/null;;
esac"#;

/// Settings of the temporary database.
pub const SMALL: [&str; 2] = ["--wiredTigerCacheSizeGB", "0.25"];

/// Logs in, first as a user of the whole server, then as one of this database only.
const LOGIN: &str = r"const s=connect('mongodb://127.0.0.1:27017/?directConnection=true&readPreference=primaryPreferred'),d=s.getSiblingDB(A.db),{DUMPSURE_USER:u,DUMPSURE_PASS:p}=process.env;
let home='admin';
if(u){try{s.getSiblingDB(home).auth(u,p)}catch(e){if(!A.db||A.db===home)throw e;home=A.db;d.auth(u,p)}}
const all=()=>{const l=d.getCollectionInfos(),has=new Set(l.map(i=>i.name));return l.filter(i=>i.type==='collection'?!i.name.startsWith('system.')||i.name.startsWith('system.buckets.'):i.type==='timeseries'&&!has.has('system.buckets.'+i.name)).map(i=>i.name).sort()};
const say=x=>print('@@'+JSON.stringify(x));
";

fn start(t: &Target, app: &str, program: &[&str]) -> Res<Running> {
    let env = [format!("DUMPSURE_USER={}", t.user.as_deref().unwrap_or("")), format!("DUMPSURE_RUN={app}")];
    t.launch(&env, WRAP, program)
}

#[derive(Deserialize)]
struct Overview {
    version: String,
    size: f64,
    home: String,
}

pub struct Session {
    target: Target,
    app: String,
    seen: Overview,
}

pub fn session(t: &Target, app: &str) -> Res<Session> {
    let size = if t.database.is_empty() { "0" } else { "(x=>Number(x.storageSize)+Number(x.indexSize))(d.stats())" };
    let seen = ask(t, app, json!({}), &format!("say({{version:s.version(),size:{size},home}})"))?;
    Ok(Session { target: t.clone(), app: app.into(), seen })
}

/// Runs one small script. `with` is what it can use as `A`.
fn ask<T: DeserializeOwned>(t: &Target, app: &str, mut with: serde_json::Value, script: &str) -> Res<T> {
    with["db"] = if t.database.is_empty() { "admin".into() } else { t.database.clone().into() };
    let text = answer(start(t, app, &["ask", &format!("const A={with};{LOGIN}{script}")])?)?;
    text.lines().find_map(|l| l.strip_prefix("@@")).and_then(|l| serde_json::from_str(l).ok()).ok_or_else(|| {
        problem(
            format!("MongoDB in {} gave an answer Dumpsure did not understand.", t.name),
            "Please report this, with the version of your MongoDB.",
        )
    })
}

fn tables(all: Vec<(String, i64)>) -> Vec<Table> {
    all.into_iter().map(|(name, rows)| Table { schema: String::new(), name, rows }).collect()
}

impl Session {
    fn ask<T: DeserializeOwned>(&self, with: serde_json::Value, script: &str) -> Res<T> {
        ask(&self.target, &self.app, with, script)
    }

    pub fn version(&mut self) -> Res<String> {
        Ok(self.seen.version.clone())
    }

    pub fn size(&mut self) -> Res<u64> {
        Ok(self.seen.size as u64)
    }

    /// Reads every collection to count it.
    pub fn tables(&mut self) -> Res<Vec<Table>> {
        self.ask(json!({}), "say(all().map(n=>[n,d.getCollection(n).countDocuments({})]))").map(tables)
    }

    /// The counts MongoDB keeps by itself. Quick, but not certain.
    pub fn quick_tables(&mut self) -> Res<Vec<Table>> {
        self.ask(json!({}), "say(all().map(n=>[n,d.getCollection(n).estimatedDocumentCount()]))").map(tables)
    }

    /// Dates in the newest document of each collection, as there is no fixed list of fields.
    pub fn time_columns(&mut self) -> Res<Vec<(String, String, String)>> {
        self.ask(json!({}), "say(all().filter(n=>!n.startsWith('system.')).flatMap(n=>{const x=d.getCollection(n).find().sort({_id:-1}).limit(1).toArray()[0]??{};return Object.keys(x).filter(k=>x[k] instanceof Date&&!/[.$]/.test(k)).map(k=>['',n,k])}))")
    }

    pub fn newest(&mut self, table: &str, column: &str) -> Res<Option<i64>> {
        self.ask(
            json!({"t": table, "c": column}),
            "const r=d.getCollection(A.t).aggregate([{$match:{[A.c]:{$type:'date'}}},{$group:{_id:null,m:{$max:'$'+A.c}}}]).toArray()[0];say(r?Math.floor(r.m.getTime()/1000):null)",
        )
    }

    pub fn has_tables(&mut self) -> Res<bool> {
        self.ask(json!({}), "say(all().length>0)")
    }

    pub fn databases(&mut self) -> Res<Vec<String>> {
        self.ask(json!({}), "say(s.getSiblingDB('admin').runCommand({listDatabases:1,nameOnly:true,authorizedDatabases:true}).databases.map(x=>x.name).filter(n=>!['admin','config','local'].includes(n)).sort())")
    }

    pub fn dump(&self) -> Res<Running> {
        let t = &self.target;
        let mut r = start(t, &self.app, &["dump", &self.seen.home, "--db", &t.database, "--archive"])?;
        r.input = None;
        Ok(r)
    }
}

/// The port opens when the database can answer.
pub fn ready(s: &Scratch) -> bool {
    s.works(&["bash", "-c", "</dev/tcp/127.0.0.1/27017"])
}

pub fn restore(s: &Scratch, from: &mut impl Read, limit: u64) -> Res<()> {
    feed(start(&s.target("", limit), "dumpsure-restore", &["load", "--archive", "--stopOnError", "--objcheck", "--quiet"])?, from)
}

/// What mongodump says it copied: "done dumping `shop.orders` (3000 documents)".
fn copied(said: &str, database: &str) -> BTreeMap<String, i64> {
    said.lines().filter_map(|l| {
        let (name, n) = l.split_once("done dumping ")?.1.trim_end().rsplit_once(" (")?;
        let name = name.strip_prefix('`').and_then(|n| n.strip_suffix('`')).unwrap_or(name);
        let name = name.strip_prefix(database)?.strip_prefix('.')?;
        Some((name.to_string(), n.split(' ').next()?.parse().ok()?))
    }).collect()
}

/// Holds what was copied against the live database, and returns what a restore should give.
pub fn check(live: &mut Session, before: &[Table], said: &str) -> Res<Vec<Table>> {
    let copied = copied(said, &live.target.database);
    let after: BTreeMap<String, i64> = live.quick_tables()?.into_iter().map(|t| (t.name, t.rows)).collect();
    for t in before.iter().filter(|t| after.get(&t.name) == Some(&t.rows)) {
        let got = copied.get(&t.name).copied();
        if got == Some(t.rows) {
            continue;
        }
        // It did not change, but the copy differs. Count for certain before saying so.
        let real: i64 = live.ask(json!({"t": t.name}), "say(d.getCollection(A.t).countDocuments({}))")?;
        if got.is_none() || real == t.rows {
            return Err(problem(
                format!("The copy of the collection {} holds {}, but the database has {}.", t.name, count(got.unwrap_or(0), "document"), count(real, "document")),
                "Back up again. If this repeats, please report it.",
            ));
        }
    }
    let known = |n: &String| after.contains_key(n) || before.iter().any(|t| t.name == *n);
    Ok(tables(copied.into_iter().filter(|(n, _)| known(n)).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_mongodump_says() {
        let said = "2026-12-28T11:50:24.342+0000\twriting `shop.a` to `archive on stdout`\n\
            2026-12-28T11:50:24.379+0000\tdone dumping `shop.a (b).c` (3000 documents)\n\
            2026-12-28T11:50:24.379+0000\tdone dumping shop.old (1 document)\n\
            2026-12-28T11:50:24.379+0000\tdone dumping `shopping.x` (5 documents)\n";
        assert_eq!(copied(said, "shop"), [("a (b).c".to_string(), 3000), ("old".to_string(), 1)].into());
    }
}
