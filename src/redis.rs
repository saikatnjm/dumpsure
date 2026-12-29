//! Talks to Redis inside its own container through `docker exec`. A backup is
//! a snapshot, taken the way a replica takes one: a single moment, and nothing
//! changes. It always holds every key, because Redis cannot copy less.

use crate::{
    db::{answer, feed, Table},
    docker::{explain, Running, Scratch, Target},
    util::{problem, Res},
};
use std::{collections::BTreeMap, io::{self, Read}};

/// In place of a database's name.
pub const ALL: &str = "all keys";

const WRAP: &str = r#"IFS= read -r p
if [ -z "$p" ]; then
  p="${REDIS_PASSWORD:-$VALKEY_PASSWORD}"; f="${REDIS_PASSWORD_FILE:-$VALKEY_PASSWORD_FILE}"
  [ -n "$p" ] || [ -z "$f" ] || p="$(cat "$f")"
fi
[ -z "$p" ] || export REDISCLI_AUTH="$p"
unset p
[ -z "$DUMPSURE_USER" ] || set -- --user "$DUMPSURE_USER" "$@"
exec "$(command -v redis-cli || command -v valkey-cli || echo redis-cli)" "$@""#;

/// Loads a snapshot. As the replica of nobody, so keys that expired since the
/// backup are kept and can be counted.
const LOAD: &str = r#"read -r p; mkdir -p /data; cat > /data/dump.rdb || exit 1
s="$(command -v redis-server || command -v valkey-server)"; c="$(command -v redis-cli || command -v valkey-cli)"
# The image starts the server with its add-ons. This container is locked down already, and has no right to do more.
export SKIP_DROP_PRIVS=1
$(command -v docker-entrypoint.sh) "${s##*/}" --dir /data --dbfilename dump.rdb --save "" --appendonly no --databases "$1" \
  --replicaof 127.0.0.1 1 --bind 127.0.0.1 --logfile /data/log --daemonize yes >&2 || exit 1
until [ "$("$c" ping 2>/dev/null)" = PONG ]; do
  if grep -qs "^oom_kill [1-9]" /sys/fs/cgroup/memory.events; then echo "It needs more memory than the test allows." >&2; exit 1; fi
  # Nobody clears away a dead process here, but a dead one has no command line.
  grep -qsa "^${s##*/}" /proc/[0-9]*/cmdline || { grep " # " /data/log | tail -1 | sed "s/.* # //" >&2; exit 1; }
  sleep 0.2
done"#;

fn start(t: &Target, app: &str, program: &[&str]) -> Res<Running> {
    let env = [format!("DUMPSURE_USER={}", t.user.as_deref().unwrap_or("")), format!("DUMPSURE_RUN={app}")];
    t.launch(&env, WRAP, program)
}

pub struct Session {
    target: Target,
    app: String,
    info: String,
}

pub fn session(t: &Target, app: &str) -> Res<Session> {
    let info = answer(start(t, app, &["info"])?)?;
    if !info.contains("redis_version:") {
        // Redis answers with an error, but its client still ends well.
        return Err(explain(&info, &t.name, Some(t.kind)));
    }
    Ok(Session { target: t.clone(), app: app.into(), info })
}

impl Session {
    fn field(&self, name: &str) -> &str {
        self.info.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(':')).unwrap_or("").trim()
    }

    pub fn version(&mut self) -> Res<String> {
        // Valkey calls itself an old Redis too, for programs that only know Redis.
        Ok(match self.field("valkey_version") {
            "" => self.field("redis_version").into(),
            v => format!("{v} (Valkey)"),
        })
    }

    pub fn size(&mut self) -> Res<u64> {
        Ok(self.field("used_memory").parse().unwrap_or(0))
    }

    pub fn is_part_of_a_cluster(&self) -> bool {
        self.field("cluster_enabled") == "1"
    }

    /// Keys in each numbered database.
    pub fn tables(&mut self) -> Res<Vec<Table>> {
        Ok(self.info.lines().filter_map(|l| {
            let (db, rest) = l.strip_prefix("db")?.split_once(":keys=")?;
            db.parse::<u32>().ok()?;
            Some(Table { schema: String::new(), name: db.into(), rows: rest.split(',').next()?.trim().parse().ok()? })
        }).collect())
    }

    pub fn has_tables(&mut self) -> Res<bool> {
        Ok(!self.tables()?.is_empty())
    }

    pub fn databases(&mut self) -> Res<Vec<String>> {
        Ok(if self.has_tables()? { vec![ALL.into()] } else { vec![] })
    }

    pub fn dump(&self) -> Res<Running> {
        let mut r = start(&self.target, &self.app, &["--rdb", "-"])?;
        r.input = None;
        Ok(r)
    }
}

/// Redis marks the end of a snapshot with 40 extra bytes, and its client passes
/// them on when it writes to a pipe. This holds the last ones back.
#[derive(Default)]
pub struct Tail(Vec<u8>);

const MARK: usize = 40;

impl Tail {
    pub fn pass(&mut self, bytes: &[u8], mut to: impl FnMut(&[u8]) -> Res<()>) -> Res<()> {
        self.0.extend_from_slice(bytes);
        let sure = self.0.len().saturating_sub(MARK);
        to(&self.0[..sure])?;
        self.0.drain(..sure);
        Ok(())
    }

    /// What is left that belongs to the snapshot, judged by what the client said.
    pub fn end(self, said: &str) -> Vec<u8> {
        if said.contains("until EOF marker") { vec![] } else { self.0 }
    }
}

/// How many bytes the client says the snapshot has, if it does.
pub fn length(said: &str) -> Option<u64> {
    let number = |after: &str| said.split_once(after)?.1.split(' ').next()?.parse().ok();
    number("success after ").or_else(|| number("writing "))
}

pub fn restore(s: &Scratch, from: &mut impl Read, databases: u32, limit: u64) -> Res<()> {
    feed(s.target("", limit).launch(&[], LOAD, &[&databases.to_string()])?, from)
}

/// Counts the keys of each database in a snapshot. None if it holds a type of
/// value that did not exist when this was written.
pub fn count(from: impl Read) -> io::Result<Option<BTreeMap<u64, i64>>> {
    let mut r = Snapshot(from, BTreeMap::new());
    let head: [u8; 9] = r.take()?;
    if !head.starts_with(b"REDIS") && !head.starts_with(b"VALKEY") {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let (mut db, mut found) = (0, BTreeMap::new());
    loop {
        let known = match r.byte()? {
            0xff => return Ok(Some(found)),
            0xfe => {
                db = r.len()?;
                true
            }
            0xfd => r.skip(4)?,
            0xfc => r.skip(8)?,
            0xfb => r.lens(2)?,
            0xfa => r.strings(2)?,
            0xf9 => r.skip(1)?,
            0xf8 => r.lens(1)?,
            0xf7 => r.lens(1)? && r.module()?,
            0xf5 => r.strings(1)?,
            0xf4 => r.lens(3)?,
            // Field names that many hashes share.
            0xf2 => {
                let (id, n) = (r.len()?, r.len()?);
                r.1.insert(id, n);
                r.strings(n)?
            }
            kind => {
                *found.entry(db).or_default() += 1;
                r.strings(1)? && r.value(kind)?
            }
        };
        if !known {
            return Ok(None);
        }
    }
}

/// Walks through a snapshot and keeps only how many names each set of shared
/// field names has. True means understood.
struct Snapshot<R>(R, BTreeMap<u64, u64>);

impl<R: Read> Snapshot<R> {
    fn take<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let mut b = [0; N];
        self.0.read_exact(&mut b).map(|()| b)
    }

    fn byte(&mut self) -> io::Result<u8> {
        self.take::<1>().map(|b| b[0])
    }

    fn skip(&mut self, n: u64) -> io::Result<bool> {
        if io::copy(&mut (&mut self.0).take(n), &mut io::sink())? == n { Ok(true) } else { Err(io::ErrorKind::UnexpectedEof.into()) }
    }

    /// A length, or the special way a short string is packed.
    fn length(&mut self) -> io::Result<Result<u64, u8>> {
        let b = self.byte()?;
        Ok(match (b >> 6, b) {
            (0, _) => Ok(u64::from(b)),
            (1, _) => Ok(u64::from(b & 63) << 8 | u64::from(self.byte()?)),
            (2, 0x80) => Ok(u32::from_be_bytes(self.take()?).into()),
            (2, 0x81) => Ok(u64::from_be_bytes(self.take()?)),
            (3, _) => Err(b & 63),
            _ => return Err(io::ErrorKind::InvalidData.into()),
        })
    }

    fn len(&mut self) -> io::Result<u64> {
        self.length()?.map_err(|_| io::ErrorKind::InvalidData.into())
    }

    fn lens(&mut self, n: u64) -> io::Result<bool> {
        for _ in 0..n {
            self.len()?;
        }
        Ok(true)
    }

    fn strings(&mut self, n: u64) -> io::Result<bool> {
        for _ in 0..n {
            let size = match self.length()? {
                Ok(n) => n,
                Err(packed @ 0..=2) => 1 << packed,
                Err(3) => {
                    let small = self.len()?;
                    self.len()?;
                    small
                }
                Err(_) => return Err(io::ErrorKind::InvalidData.into()),
            };
            self.skip(size)?;
        }
        Ok(true)
    }

    fn module(&mut self) -> io::Result<bool> {
        loop {
            match self.len()? {
                0 => return Ok(true),
                1 | 2 => self.lens(1)?,
                3 => self.skip(4)?,
                4 => self.skip(8)?,
                5 => self.strings(1)?,
                _ => return Ok(false),
            };
        }
    }

    fn value(&mut self, kind: u8) -> io::Result<bool> {
        match kind {
            0 | 9..=13 | 16 | 17 | 20 | 30 => self.strings(1),
            1 | 2 | 14 => {
                let n = self.len()?;
                self.strings(n)
            }
            3 => {
                for _ in 0..self.len()? {
                    self.strings(1)?;
                    let n = self.byte()?;
                    self.skip(if n >= 253 { 0 } else { n.into() })?;
                }
                Ok(true)
            }
            4 => {
                for _ in 0..self.len()? {
                    self.strings(2)?;
                }
                Ok(true)
            }
            5 => {
                for _ in 0..self.len()? {
                    self.strings(1)?;
                    self.skip(8)?;
                }
                Ok(true)
            }
            7 => Ok(self.lens(1)? && self.module()?),
            18 => {
                for _ in 0..self.len()? {
                    self.lens(1)?;
                    self.strings(1)?;
                }
                Ok(true)
            }
            15 | 19 | 21 | 27 => self.stream(kind),
            24 => {
                self.skip(8)?;
                for _ in 0..self.len()? {
                    self.lens(1)?;
                    self.strings(2)?;
                }
                Ok(true)
            }
            25 | 34 => Ok(self.skip(8)? && self.strings(1)?),
            // From here on, types of Redis 8. Each was checked against a real snapshot of 8.12.
            28 => {
                let n = self.len()?;
                if self.len()? == 1 {
                    self.lens(1)?;
                }
                for _ in 0..n {
                    self.lens(1)?;
                    match self.len()? {
                        0 | 3 => self.strings(1)?,
                        1 | 2 => self.skip(8)?,
                        _ => return Ok(false),
                    };
                }
                Ok(true)
            }
            32 => {
                let id = self.len()?;
                match self.1.get(&id).copied() {
                    Some(n) => self.strings(n),
                    None => Err(io::ErrorKind::InvalidData.into()),
                }
            }
            33 => Ok(self.lens(1)? && self.strings(1)?),
            35 => {
                self.skip(8)?;
                for _ in 0..self.len()? {
                    self.lens(1)?;
                    self.strings(1)?;
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn stream(&mut self, kind: u8) -> io::Result<bool> {
        for _ in 0..self.len()? {
            self.strings(2)?;
        }
        self.lens(if kind >= 19 { 8 } else { 3 })?;
        for _ in 0..self.len()? {
            self.strings(1)?;
            self.lens(if kind >= 19 { 3 } else { 2 })?;
            for _ in 0..self.len()? {
                self.skip(24)?;
                self.lens(1)?;
            }
            for _ in 0..self.len()? {
                self.strings(1)?;
                self.skip(if kind >= 21 { 16 } else { 8 })?;
                let waiting = self.len()?;
                self.skip(waiting.saturating_mul(16))?;
            }
            if kind >= 27 {
                let given_back = self.len()?;
                self.skip(given_back.saturating_mul(16))?;
            }
        }
        if kind >= 27 {
            // Remembers who sent what, so that nothing is added twice.
            self.lens(2)?;
            for _ in 0..self.len()? {
                self.strings(1)?;
                for _ in 0..self.len()? {
                    self.strings(1)?;
                    self.lens(2)?;
                }
            }
            self.lens(2)?;
        }
        Ok(true)
    }
}

/// Memory for the temporary Redis, which holds everything in it.
pub fn memory(data: u64) -> Res<u64> {
    let need = (data.saturating_mul(3) / 2 + 200_000_000).max(1 << 30);
    let free = std::fs::read_to_string("/proc/meminfo").ok().and_then(|t| {
        t.lines().find_map(|l| l.strip_prefix("MemAvailable:")?.trim().split(' ').next()?.parse::<u64>().ok())
    });
    // Up to 1 GB is what every restore test may use. Only more than that needs a look.
    if need > 1 << 30 && free.is_some_and(|f| f * 1024 < need + need / 4) {
        return Err(problem(
            "This computer has too little free memory to load this Redis backup for a test.",
            "Free some memory, then test again. The backup itself was not judged.",
        ));
    }
    Ok(need)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_keys_in_a_snapshot() {
        let mut s = b"REDIS0011\xfa\x03ver\xc0\x07\xfe\x00\xfb\x02\x01".to_vec();
        s.extend(b"\x00\x01a\x01b"); // a = "b"
        s.extend(b"\xfc12345678\x05\x01z\x01\x01m12345678"); // a sorted set that expires
        s.extend(b"\xfe\x43\x00\x01\x01l\x02\x01x\xc3\x02\x09zz"); // database 768, a list with a packed value
        let mut whole = s.clone();
        whole.extend(b"\xff12345678");
        assert_eq!(count(&whole[..]).unwrap(), Some([(0, 2), (768, 1)].into()));
        assert!(count(&s[..]).is_err(), "a cut snapshot was accepted");
        s.push(99);
        s.extend(b"\x01k");
        assert_eq!(count(&s[..]).unwrap(), None);
    }

    #[test]
    fn cuts_the_mark() {
        let said = "SYNC sent to master, writing bytes of bulk transfer until EOF marker to '-'\nTransfer finished with success after 220 bytes\n";
        let all: Vec<u8> = (0..=255).cycle().take(220 + MARK).collect();
        for piece in [1, 39, 41, 1000] {
            let (mut t, mut got) = (Tail::default(), vec![]);
            for p in all.chunks(piece) {
                t.pass(p, |b| { got.extend_from_slice(b); Ok(()) }).unwrap();
            }
            got.extend(t.end(said));
            assert_eq!(got, all[..220]);
        }
        assert_eq!(length(said), Some(220));
        assert_eq!(length("SYNC sent to master, writing 175 bytes to '-'\nTransfer finished with success.\n"), Some(175));
    }
}
