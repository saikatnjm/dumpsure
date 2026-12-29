//! Looks once a day whether there is a newer Dumpsure. It only tells: updating is up to the user.

use crate::{alerts, store::Store, util::*};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const DAY: i64 = 86_400;
/// This address sends every visitor on to the page of the newest version, so its name is all we need.
const NEWEST: &str = "https://github.com/saikatnjm/dumpsure/releases/latest";

#[derive(Serialize, Deserialize, Default)]
struct Seen {
    checked: i64,
    latest: Option<String>,
}

fn seen(store: &Store) -> Res<Seen> {
    Ok(store.setting("update")?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default())
}

pub fn on(store: &Store) -> Res<bool> {
    Ok(store.setting("updates")?.as_deref() != Some("off"))
}

pub fn turn(store: &Store, on: bool) -> Res<()> {
    store.set("updates", (!on).then_some("off"))
}

fn numbers(version: &str) -> Option<[u32; 3]> {
    let all: Vec<u32> = version.split('.').map(|n| n.parse().ok()).collect::<Option<_>>()?;
    all.try_into().ok()
}

/// The version at the end of ".../releases/tag/v0.3.0". Anything else is not an answer.
fn version(address: &str) -> Option<String> {
    let [a, b, c] = numbers(address.trim().rsplit_once("/releases/tag/v")?.1)?;
    Some(format!("{a}.{b}.{c}"))
}

fn newer(latest: &str, than: &str) -> bool {
    numbers(latest) > numbers(than)
}

/// Asks in the background when a day has passed. Backups never wait for it.
pub fn look(store: &Store, data: &Path, t: i64) -> Res<()> {
    let old = seen(store)?;
    // A time in the future means that the clock was set back.
    let recent = old.checked <= t && t - old.checked < DAY;
    if recent || !on(store)? || store.setting("password")?.is_none() {
        return Ok(());
    }
    // Written down first: one that fails also waits until tomorrow.
    store.set_json("update", &Seen { checked: t, latest: old.latest })?;
    let data = PathBuf::from(data);
    std::thread::spawn(move || {
        let from = std::env::var("DUMPSURE_NEWEST").unwrap_or_else(|_| NEWEST.into());
        // No internet is nothing to worry anyone about.
        if let Some(latest) = alerts::leads_to(&from).ok().and_then(|a| version(&a)) {
            let _ = Store::open(&data).and_then(|s| s.set_json("update", &Seen { checked: t, latest: Some(latest) }));
        }
    });
    Ok(())
}

/// The newer version, if there is one, and whether the installer put this one here.
pub fn found(store: &Store) -> Res<Option<Value>> {
    if !on(store)? {
        return Ok(None);
    }
    let installed = std::env::current_exe().is_ok_and(|p| p == Path::new("/usr/local/bin/dumpsure"));
    let latest = seen(store)?.latest.filter(|l| newer(l, env!("CARGO_PKG_VERSION")));
    Ok(latest.map(|l| json!({"version": l, "installed": installed})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(version("https://github.com/a/b/releases/tag/v0.10.2\n").as_deref(), Some("0.10.2"));
        for odd in ["", "https://github.com/a/b/releases", "https://x/releases/tag/v1.2", "https://x/releases/tag/v1.2.3-beta", "https://x/releases/tag/v1.2.<b>"] {
            assert_eq!(version(odd), None, "{odd}");
        }
        assert!(newer("0.10.0", "0.9.9") && newer("1.0.0", "0.10.0"));
        assert!(!newer("0.2.0", "0.2.0") && !newer("0.1.9", "0.2.0"));
    }
}
