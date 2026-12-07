//! When a request its host answered without a usable result is asked again unattended. An
//! answer that held its request (a needs-action, an unusable reply, a refusal, a request that
//! failed again after its host answered others) is one judgment of that request, and a model
//! may judge it otherwise later; an operator's retry still asks it at once.
//!
//! Operational holds keep their failure time in their own record (`HostEnd`). Semantic holds
//! keep theirs in one ledger, `.lorekeeper/queue/rejudgments.json`, so no hold record changes
//! its format and a hold that has no record of its own (a source observation whose blockers
//! keep its screening back) is timed the same way. The ledger is operational state written
//! after the hold it times publishes: a hold it has no time for (recorded before the ledger,
//! dropped beyond its bound, or published just before a failed write) is due at once, which
//! costs one call and never holds a request longer. A ledger that cannot be read keeps every
//! hold it times standing and is never written over, so its damage holds back only requests
//! already held, never work without a hold.

use std::collections::BTreeMap;
use std::path::Path;

use jiff::{SignedDuration, Timestamp};
use miette::IntoDiagnostic;
use serde::{Deserialize, Serialize};

const PATH: &str = ".lorekeeper/queue/rejudgments.json";
const SCHEMA: &str = "semantic-rejudgments-v1";
/// Holds the ledger times; beyond this the earliest held are dropped, and are due at once.
const MAX_HOLDS: usize = 4096;
const MAX_BYTES: usize = 1 << 20;

/// How long a request held for the `rejudgments + 1`th consecutive time stands before it is
/// asked again: a day, then two, four, and a week from then on. A request held for its own
/// sake therefore costs at most one call per interval.
pub(in crate::commands) fn interval(rejudgments: u32) -> SignedDuration {
    const DAYS: [i64; 4] = [1, 2, 4, 7];
    let days = DAYS
        [usize::try_from(rejudgments).map_or(DAYS.len() - 1, |index| index.min(DAYS.len() - 1))];
    SignedDuration::from_hours(24 * days)
}

/// When a hold recorded at `held_at` after `rejudgments` earlier re-judgments is asked again.
pub(in crate::commands) fn due(held_at: Timestamp, rejudgments: u32) -> Timestamp {
    held_at
        .checked_add(interval(rejudgments))
        .unwrap_or(Timestamp::MAX)
}

/// When a standing semantic hold is asked again. Holds of one ledger are all timed or all
/// unreadable, so the earliest of them is their minimum.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Rejudgment {
    At(Timestamp),
    /// Once the ledger, unreadable for this reason, is repaired.
    Unreadable(String),
}

impl std::fmt::Display for Rejudgment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::At(due) => write!(f, "asked again automatically after {due}"),
            Self::Unreadable(error) => write!(
                f,
                "not asked again automatically while {PATH} cannot be read ({error}); removing it asks each held request again once"
            ),
        }
    }
}

/// A semantic hold as the ledger names it: the store holding it and the exact request it
/// holds, digested so the ledger's size never depends on what a request holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::commands) struct HoldKey(String);

impl HoldKey {
    pub(in crate::commands) fn new(store: &str, request: &[&str]) -> Self {
        let identity = serde_json::to_vec(&(store, request)).expect("strings serialize");
        Self(lk_core::rss_original::digest(&identity))
    }
}

/// A hold a plan records, timed in the ledger once that plan publishes.
#[must_use = "record the hold once its plan publishes"]
pub(crate) struct HoldRecord {
    key: HoldKey,
    renewed: bool,
}

impl HoldRecord {
    /// `renewed` says the store held the same request before this record replaces it.
    pub(in crate::commands) fn new(key: HoldKey, renewed: bool) -> Self {
        Self { key, renewed }
    }

    pub(in crate::commands) fn record(self, root: &Path) -> miette::Result<()> {
        Rejudgments::record(root, &self.key, self.renewed)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Held {
    held_at: Timestamp,
    #[serde(default, skip_serializing_if = "is_zero")]
    rejudgments: u32,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    schema: String,
    holds: BTreeMap<String, Held>,
}

enum Ledger {
    Read(BTreeMap<String, Held>),
    Unreadable(String),
}

/// The semantic holds' times, read once with the time they are judged at.
pub(in crate::commands) struct Rejudgments {
    ledger: Ledger,
    now: Timestamp,
}

impl Rejudgments {
    pub(in crate::commands) fn load(root: &Path) -> Self {
        Self::load_at(root, Timestamp::now())
    }

    fn load_at(root: &Path, now: Timestamp) -> Self {
        Self {
            ledger: match read(root) {
                Ok(holds) => Ledger::Read(holds),
                Err(error) => Ledger::Unreadable(error.to_string()),
            },
            now,
        }
    }

    /// When the hold `key` names is asked again, or `None` when it is due now: a hold the
    /// ledger has no time for is due at once.
    pub(in crate::commands) fn next(&self, key: &HoldKey) -> Option<Rejudgment> {
        match &self.ledger {
            Ledger::Read(holds) => holds
                .get(&key.0)
                .map(|held| due(held.held_at, held.rejudgments))
                .filter(|due| self.now < *due)
                .map(Rejudgment::At),
            Ledger::Unreadable(error) => Some(Rejudgment::Unreadable(error.clone())),
        }
    }

    /// Until when the hold `key` names stands by its recorded time: `None` once due, without a
    /// time, or under an unreadable ledger. A store refuses a different answer to a held request
    /// only before this time, since admission sends no request while its hold stands, so such an
    /// answer was asked by a writer that found the hold due.
    pub(in crate::commands) fn held_until(&self, key: &HoldKey) -> Option<Timestamp> {
        match self.next(key)? {
            Rejudgment::At(due) => Some(due),
            Rejudgment::Unreadable(_) => None,
        }
    }

    /// Whether the ledger keeps a time for the hold `key` names, due or not.
    pub(in crate::commands) fn has_time(&self, key: &HoldKey) -> bool {
        matches!(&self.ledger, Ledger::Read(holds) if holds.contains_key(&key.0))
    }

    /// `reason` while the hold `key` names stands, naming when it is asked again; `None` once
    /// it is due, so its request is asked again.
    pub(in crate::commands) fn standing(&self, key: &HoldKey, reason: String) -> Option<String> {
        self.next(key).map(|next| format!("{reason}; {next}"))
    }

    /// Records that the request `key` names was held now. `renewed` says its store held the
    /// same request before: a renewal once that hold came due counts one more re-judgment,
    /// which spaces the next; a renewal of a hold the ledger had no time for counts one. A
    /// first hold counts none, and a hold recorded again while it stands keeps its time.
    pub(in crate::commands) fn record(
        root: &Path,
        key: &HoldKey,
        renewed: bool,
    ) -> miette::Result<()> {
        Self::record_at(root, key, renewed, Timestamp::now())
    }

    fn record_at(root: &Path, key: &HoldKey, renewed: bool, now: Timestamp) -> miette::Result<()> {
        let ledger = Self::load_at(root, now);
        if renewed && ledger.next(key).is_some() {
            return Ok(());
        }
        // An unreadable ledger is left for its repair; every hold it times stands until then.
        let Ledger::Read(mut holds) = ledger.ledger else {
            return Ok(());
        };
        let rejudgments = if renewed {
            holds
                .get(&key.0)
                .map_or(1, |held| held.rejudgments.saturating_add(1))
        } else {
            0
        };
        holds.insert(
            key.0.clone(),
            Held {
                held_at: now,
                rejudgments,
            },
        );
        while holds.len() > MAX_HOLDS {
            let earliest = holds
                .iter()
                .min_by_key(|(_, held)| held.held_at)
                .map(|(key, _)| key.clone())
                .expect("a ledger beyond its bound holds entries");
            holds.remove(&earliest);
        }
        store(root, holds)
    }

    /// Forgets the time of the hold `key` names, which an explicit retry cleared: the hold
    /// recorded next for its request is timed afresh, even if that record is interrupted.
    pub(in crate::commands) fn forget(root: &Path, key: &HoldKey) -> miette::Result<()> {
        let Ledger::Read(mut holds) = Self::load(root).ledger else {
            return Ok(());
        };
        if holds.remove(&key.0).is_none() {
            return Ok(());
        }
        store(root, holds)
    }

    /// Moves the hold `key` names back by `elapsed`, as if it had been held that much earlier.
    #[cfg(test)]
    pub(in crate::commands) fn age(root: &Path, key: &HoldKey, elapsed: SignedDuration) {
        let mut holds = read(root).unwrap();
        let held = holds.get_mut(&key.0).unwrap();
        held.held_at = held.held_at.checked_sub(elapsed).unwrap();
        store(root, holds).unwrap();
    }
}

fn read(root: &Path) -> miette::Result<BTreeMap<String, Held>> {
    let path = lk_vault::page_path(root, Path::new(PATH)).into_diagnostic()?;
    let raw = match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
            std::fs::read(&path).into_diagnostic()?
        }
        Ok(_) => {
            return Err(miette::miette!(
                "semantic re-judgments must be a direct regular file"
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BTreeMap::new());
        }
        Err(error) => return Err(error).into_diagnostic(),
    };
    if raw.len() > MAX_BYTES {
        return Err(miette::miette!(
            "semantic re-judgments exceed their storage bound"
        ));
    }
    let value = lk_core::json::decode_object(&raw).into_diagnostic()?;
    let stored: Stored = serde_json::from_value(value)
        .map_err(|_| miette::miette!("invalid semantic re-judgment fields"))?;
    if stored.schema != SCHEMA
        || !stored
            .holds
            .keys()
            .all(|key| lk_core::rss_original::is_valid_digest(key))
    {
        return Err(miette::miette!("invalid semantic re-judgment schema"));
    }
    Ok(stored.holds)
}

fn store(root: &Path, holds: BTreeMap<String, Held>) -> miette::Result<()> {
    let path = lk_vault::writable_page_path(root, Path::new(PATH)).into_diagnostic()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).into_diagnostic()?;
    }
    let raw = serde_json::to_vec(&Stored {
        schema: SCHEMA.into(),
        holds,
    })
    .into_diagnostic()?;
    if raw.len() > MAX_BYTES {
        return Err(miette::miette!(
            "semantic re-judgments exceed their storage bound"
        ));
    }
    lk_core::fs::write_atomic(&path, &raw, None).into_diagnostic()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86_400;

    fn at(seconds: i64) -> Timestamp {
        Timestamp::from_second(seconds).unwrap()
    }

    #[test]
    fn a_held_request_is_asked_again_after_a_day_then_doubling_up_to_a_week() {
        let days = |rejudgments| interval(rejudgments).as_hours() / 24;
        assert_eq!((0..6).map(days).collect::<Vec<_>>(), [1, 2, 4, 7, 7, 7]);
        assert_eq!(days(u32::MAX), 7);
        assert_eq!(due(at(0), 1), at(2 * DAY));
        assert_eq!(due(Timestamp::MAX, 0), Timestamp::MAX);
    }

    #[test]
    fn a_semantic_hold_stands_until_due_and_each_renewal_holds_it_longer() {
        let root = tempfile::tempdir().unwrap();
        let key = HoldKey::new("store", &["work", "request"]);
        let ledger = |now| Rejudgments::load_at(root.path(), now);
        assert_eq!(
            ledger(at(0)).standing(&key, "held".into()),
            None,
            "a hold the ledger has no time for is due at once"
        );
        let record =
            |now, renewed| Rejudgments::record_at(root.path(), &key, renewed, now).unwrap();
        record(at(10), false);
        assert!(
            ledger(at(10 + DAY - 1))
                .standing(&key, "held".into())
                .unwrap()
                .starts_with("held; asked again automatically after")
        );
        assert_eq!(ledger(at(10 + DAY)).standing(&key, "held".into()), None);
        record(at(10 + DAY), true);
        assert_eq!(
            ledger(at(10 + DAY)).next(&key),
            Some(Rejudgment::At(at(10 + 3 * DAY)))
        );
        record(at(10 + DAY + 5), true);
        assert_eq!(
            ledger(at(10 + DAY)).next(&key),
            Some(Rejudgment::At(at(10 + 3 * DAY))),
            "a hold recorded again while it stands keeps its time"
        );
        record(at(10 + 3 * DAY), false);
        assert_eq!(
            ledger(at(10 + 3 * DAY)).next(&key),
            Some(Rejudgment::At(at(10 + 4 * DAY))),
            "a hold its store did not hold before starts afresh"
        );
        Rejudgments::forget(root.path(), &key).unwrap();
        assert!(!ledger(at(10 + 3 * DAY)).has_time(&key));
    }

    #[test]
    fn a_renewal_of_a_hold_the_ledger_had_no_time_for_counts_one_rejudgment() {
        let root = tempfile::tempdir().unwrap();
        let key = HoldKey::new("store", &["legacy"]);
        Rejudgments::record(root.path(), &key, true).unwrap();
        let Some(Rejudgment::At(next)) = Rejudgments::load(root.path()).next(&key) else {
            panic!("a renewal is timed");
        };
        assert!(next > Timestamp::now() + SignedDuration::from_hours(47));
    }

    #[test]
    fn a_ledger_beyond_its_bound_drops_its_earliest_holds() {
        let root = tempfile::tempdir().unwrap();
        let holds = (0..MAX_HOLDS)
            .map(|index| {
                (
                    HoldKey::new("store", &[&index.to_string()]).0,
                    Held {
                        held_at: at(i64::try_from(index).unwrap()),
                        rejudgments: 0,
                    },
                )
            })
            .collect();
        store(root.path(), holds).unwrap();
        Rejudgments::record(root.path(), &HoldKey::new("store", &["new"]), false).unwrap();
        let holds = read(root.path()).unwrap();
        assert_eq!(holds.len(), MAX_HOLDS);
        assert!(!holds.contains_key(&HoldKey::new("store", &["0"]).0));
        assert!(holds.contains_key(&HoldKey::new("store", &["new"]).0));
    }

    #[test]
    fn an_unreadable_ledger_keeps_every_hold_it_times_standing_and_is_left_for_repair() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(PATH);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"{\"schema\":").unwrap();
        let key = HoldKey::new("store", &["request"]);
        let reason = Rejudgments::load(root.path())
            .standing(&key, "held".into())
            .unwrap();
        assert!(
            reason.starts_with(&format!("held; not asked again automatically while {PATH}")),
            "{reason}"
        );
        assert_eq!(
            Rejudgments::load(root.path()).held_until(&key),
            None,
            "a store's answer to a request it was asked is not refused for the damage"
        );
        Rejudgments::record(root.path(), &key, false).unwrap();
        Rejudgments::forget(root.path(), &key).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"schema\":");
    }
}
