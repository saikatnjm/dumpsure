//! When to back up and test, and which old backups to keep.

use crate::{
    place,
    store::Store,
    util::{local, now, problem, Res},
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// One simple plan for every database. Times are minutes after midnight, local time.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Plan {
    pub on: bool,
    pub backup_at: i32,
    /// 0 is Sunday.
    pub test_day: i32,
    pub test_at: i32,
    pub daily: usize,
    pub weekly: usize,
    pub monthly: usize,
    /// When this plan was saved. Earlier times are never counted as missed.
    #[serde(default)]
    pub since: i64,
}

impl Default for Plan {
    fn default() -> Self {
        Plan { on: true, backup_at: 120, test_day: 0, test_at: 180, daily: 7, weekly: 4, monthly: 6, since: 0 }
    }
}

impl Plan {
    pub fn check(&self) -> Res<()> {
        let time = |t: i32| (0..1440).contains(&t);
        if !time(self.backup_at) || !time(self.test_at) || !(0..7).contains(&self.test_day) {
            return Err(problem("That time is not possible.", "Pick a time and day from the lists."));
        }
        if !(1..=366).contains(&self.daily) || self.weekly > 520 || self.monthly > 1200 {
            return Err(problem("Those numbers of backups to keep are not possible.", "Keep between 1 and 366 daily backups."));
        }
        Ok(())
    }

    pub fn backup_slot(&self, now: i64, next: bool) -> i64 {
        slot(now, self.backup_at, None, next)
    }

    pub fn test_slot(&self, now: i64, next: bool) -> i64 {
        slot(now, self.test_at, Some(self.test_day), next)
    }
}

/// The latest planned moment up to `now`, or the first one after it.
fn slot(now: i64, minutes: i32, weekday: Option<i32>, next: bool) -> i64 {
    for days in 0..=8 {
        let mut tm = local(now);
        tm.tm_mday += if next { days } else { -days };
        (tm.tm_hour, tm.tm_min, tm.tm_sec, tm.tm_isdst) = (minutes / 60, minutes % 60, 0, -1);
        // SAFETY: tm is a valid value; mktime also corrects the date and weekday in it.
        let t = unsafe { libc::mktime(&mut tm) };
        if weekday.is_none_or(|d| d == tm.tm_wday) && (t > now) == next {
            return t;
        }
    }
    now
}

/// Picks the backups to remove from `all` (newest first): everything that is not the
/// newest of one of the last days, weeks or months we keep. Backups from the last
/// 24 hours always stay, so one made by hand before a risky change is safe.
fn too_old(now: i64, all: &[(i64, i64)], plan: &Plan, always: &HashSet<i64>) -> Vec<i64> {
    let mut keep: HashSet<i64> = always.clone();
    keep.extend(all.first().map(|b| b.0));
    keep.extend(all.iter().filter(|b| b.1 > now - 86_400).map(|b| b.0));
    let day = |t: i64| (t + local(t).tm_gmtoff).div_euclid(86_400);
    let month = |t: i64| i64::from(local(t).tm_year) * 12 + i64::from(local(t).tm_mon);
    // Day 0 was a Thursday, so adding 3 makes weeks start on Monday.
    let week = |t: i64| (day(t) + 3).div_euclid(7);
    let groups: [(usize, &dyn Fn(i64) -> i64); 3] = [(plan.daily, &day), (plan.weekly, &week), (plan.monthly, &month)];
    for (count, group) in groups {
        let mut seen = vec![];
        for (id, at) in all {
            let g = group(*at);
            if !seen.contains(&g) {
                if seen.len() == count {
                    break;
                }
                seen.push(g);
                keep.insert(*id);
            }
        }
    }
    all.iter().map(|b| b.0).filter(|id| !keep.contains(id)).collect()
}

/// Removes old backups. Does nothing unless the latest restore test passed and
/// the proven backup is still there, so proof is never traded for space.
pub fn tidy(store: &Store, container: &str, db: &str) -> Res<()> {
    let Some(plan) = store.plan()?.filter(|p| p.on) else { return Ok(()) };
    if store.last_verdict(container, db)?.is_none_or(|t| t.status != "ok") {
        return Ok(());
    }
    let Some(proven) = store.proven_other(container, db, -1)? else { return Ok(()) };
    if !place::exists(store, &proven.backup_file)? {
        return Ok(());
    }
    let all: Vec<(i64, i64)> = store.kept(container, db)?.iter().map(|b| (b.id, b.started)).collect();
    for id in too_old(now(), &all, &plan, &HashSet::from([proven.backup])) {
        // Noted first, so a backup being removed can never be shown as a good one.
        store.set_removed(id, 1)?;
    }
    for (id, file) in store.removing(container, db)? {
        // What cannot be removed now, such as on a disk that is not connected, is tried again next time.
        if place::remove(store, &file).is_ok() {
            store.set_removed(id, 2)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const DAY: i64 = 86_400;

    #[test]
    fn slots_are_on_time() {
        let now = 1_798_444_800; // 28 December 2026
        for minutes in [0, 120, 1439] {
            let (a, b) = (slot(now, minutes, None, false), slot(now, minutes, None, true));
            assert!(a <= now && b > now && b - a >= DAY - 3600 && b - a <= DAY + 3600);
            assert_eq!((local(a).tm_hour * 60 + local(a).tm_min, local(b).tm_sec), (minutes, 0));
        }
        for day in 0..7 {
            let (a, b) = (slot(now, 180, Some(day), false), slot(now, 180, Some(day), true));
            assert!(a <= now && b > now && now - a <= 7 * DAY + 3600 && b - now <= 7 * DAY + 3600);
            assert_eq!((local(a).tm_wday, local(b).tm_wday), (day, day));
        }
    }

    #[test]
    fn keeps_days_weeks_months_and_the_proven_one() {
        let now = 1_798_444_800;
        let all: Vec<(i64, i64)> = (0..400).map(|i| (i, now - i * DAY)).collect();
        let plan = Plan::default();
        let gone = too_old(now, &all, &plan, &HashSet::from([399]));
        let kept: Vec<i64> = (0..400).filter(|i| !gone.contains(i)).collect();
        assert_eq!(kept[..7], [0, 1, 2, 3, 4, 5, 6]);
        assert!(kept.contains(&399), "the proven backup was removed");
        assert!((13..=17).contains(&kept.len()), "{kept:?}");
        // Several on one day: only the newest stays. The newest of all always stays.
        let day = [(4, now), (3, now - 3600), (2, now - 2 * DAY), (1, now - 2 * DAY - 60)];
        assert_eq!(too_old(now, &day, &plan, &HashSet::new()), [1]);
        let none = Plan { daily: 1, weekly: 0, monthly: 0, ..plan };
        assert_eq!(too_old(now, &[(2, now), (1, now - 3 * DAY)], &none, &HashSet::new()), [1]);
    }
}
