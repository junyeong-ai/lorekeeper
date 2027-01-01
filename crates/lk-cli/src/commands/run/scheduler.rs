use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use miette::IntoDiagnostic;
use serde::{Deserialize, Serialize};

const CURSOR: &str = ".lorekeeper/execution-cursor.json";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Stage {
    Queue,
    Audit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TurnBinding {
    pub target: String,
    pub identity: String,
}

struct AdmittedTurn {
    binding: TurnBinding,
    remaining: usize,
}

pub(super) struct AdmittedTurns {
    max_consecutive_calls: usize,
    turns: Vec<AdmittedTurn>,
}

impl AdmittedTurns {
    pub fn new(max_consecutive_calls: usize) -> Self {
        Self {
            max_consecutive_calls,
            turns: Vec::new(),
        }
    }

    /// Admit exact bindings only after their ordered fair turns have been reserved.
    pub fn admit(&mut self, bindings: &[TurnBinding]) -> miette::Result<()> {
        if self.max_consecutive_calls == 0 || bindings.is_empty() {
            return Err(miette::miette!(
                "turn admission requires a positive call allowance and reserved bindings"
            ));
        }
        let mut targets = self
            .turns
            .iter()
            .map(|turn| turn.binding.target.as_str())
            .collect::<BTreeSet<_>>();
        for binding in bindings {
            if binding.target.is_empty()
                || binding.identity.is_empty()
                || !targets.insert(&binding.target)
            {
                return Err(miette::miette!(
                    "turn admission requires distinct targets and exact phase identities"
                ));
            }
        }
        self.turns
            .extend(bindings.iter().cloned().map(|binding| AdmittedTurn {
                binding,
                remaining: self.max_consecutive_calls,
            }));
        Ok(())
    }

    pub fn remaining(&self, binding: &TurnBinding) -> usize {
        self.turns
            .iter()
            .find(|turn| turn.binding == *binding)
            .map_or(0, |turn| turn.remaining)
    }

    pub fn remaining_bindings(&self) -> impl Iterator<Item = &TurnBinding> {
        self.turns.iter().map(|turn| &turn.binding)
    }

    /// Charge the actual invocation attempts, including repeated bindings in a wave. A turn
    /// whose allowance is spent ends, so its target can be admitted again in its fair order.
    pub fn charge(&mut self, bindings: &[TurnBinding]) -> miette::Result<()> {
        let charges = self.charges(bindings)?;
        for (index, count) in charges {
            self.turns[index].remaining -= count;
        }
        self.turns.retain(|turn| turn.remaining != 0);
        Ok(())
    }

    fn charges(&self, bindings: &[TurnBinding]) -> miette::Result<Vec<(usize, usize)>> {
        if bindings.is_empty() {
            return Err(miette::miette!(
                "a turn continuation requires invocation bindings"
            ));
        }
        let mut charges = std::collections::BTreeMap::new();
        for binding in bindings {
            let index = self
                .turns
                .iter()
                .position(|turn| turn.binding == *binding)
                .ok_or_else(|| {
                    miette::miette!("turn continuation does not match an admitted target and phase")
                })?;
            let count = charges.entry(index).or_insert(0usize);
            *count += 1;
            if *count > self.turns[index].remaining {
                return Err(miette::miette!(
                    "turn continuation exceeds its remaining call allowance"
                ));
            }
        }
        Ok(charges.into_iter().collect())
    }

    pub fn clear_binding(&mut self, binding: &TurnBinding) {
        self.turns.retain(|turn| turn.binding != *binding);
    }

    pub fn clear(&mut self) {
        self.turns.clear();
    }
}

/// The targets a turn may name. Dated pages come first, because their readers open them on their
/// day. The cursor goes round the standing targets alone, so the dated pages each day brings
/// never send it back.
#[derive(Clone, Default)]
pub(super) struct Candidates {
    dated: BTreeSet<String>,
    standing: BTreeSet<String>,
}

impl Candidates {
    pub fn standing(targets: BTreeSet<String>) -> Self {
        Self {
            dated: BTreeSet::new(),
            standing: targets,
        }
    }

    pub fn insert(&mut self, target: String, dated: bool) {
        if dated {
            self.dated.insert(target);
        } else {
            self.standing.insert(target);
        }
    }

    pub fn remove(&mut self, target: &str) {
        self.dated.remove(target);
        self.standing.remove(target);
    }

    pub fn retain(mut self, keep: impl Fn(&String) -> bool) -> Self {
        self.dated.retain(&keep);
        self.standing.retain(&keep);
        self
    }

    pub fn contains(&self, target: &str) -> bool {
        self.dated.contains(target) || self.standing.contains(target)
    }

    pub fn is_empty(&self) -> bool {
        self.dated.is_empty() && self.standing.is_empty()
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Cursor {
    queue: Option<String>,
    audit: Option<String>,
}

fn load(root: &Path) -> miette::Result<(Option<String>, Cursor)> {
    let full = lk_vault::page_path(root, Path::new(CURSOR)).into_diagnostic()?;
    let before = match std::fs::read_to_string(full) {
        Ok(raw) => Some(raw),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(miette::miette!("execution cursor: {error}")),
    };
    let cursor = before
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .into_diagnostic()?
        .unwrap_or_default();
    Ok((before, cursor))
}

fn ordered(cursor: &Cursor, stage: Stage, candidates: &Candidates) -> Vec<String> {
    let next = match stage {
        Stage::Queue => &cursor.queue,
        Stage::Audit => &cursor.audit,
    };
    let standing = &candidates.standing;
    let mut values = standing.iter().cloned().collect::<Vec<_>>();
    if let Some(start) = next
        .as_ref()
        .and_then(|next| standing.range(next.clone()..).next())
    {
        let index = values.binary_search(start).expect("candidate exists");
        values.rotate_left(index);
    }
    candidates.dated.iter().cloned().chain(values).collect()
}

pub(super) fn order(
    root: &Path,
    stage: Stage,
    candidates: &Candidates,
) -> miette::Result<Vec<String>> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    Ok(ordered(&load(root)?.1, stage, candidates))
}

#[cfg(test)]
pub(super) fn reserve(
    root: &Path,
    stage: Stage,
    candidates: &Candidates,
    expected: &[String],
) -> miette::Result<()> {
    if expected.is_empty() {
        return Ok(());
    }
    let session = lk_vault::MutationSession::acquire(root).into_diagnostic()?;
    reserve_in_session(&session, stage, candidates, expected)
}

pub(super) fn reserve_in_session(
    session: &lk_vault::MutationSession,
    stage: Stage,
    candidates: &Candidates,
    expected: &[String],
) -> miette::Result<()> {
    if expected.is_empty() {
        return Ok(());
    }
    let (before, cursor) = load(session.root())?;
    let order = ordered(&cursor, stage, candidates);
    if order.is_empty()
        || expected
            .iter()
            .zip(order.iter().cycle())
            .any(|(expected, actual)| expected != actual)
    {
        return Err(miette::miette!(
            "execution turn changed during preparation; unfinished work retained"
        ));
    }
    let passed = expected
        .iter()
        .filter(|target| candidates.standing.contains(*target))
        .count();
    if passed == 0 {
        return Ok(());
    }
    let standing = &order[candidates.dated.len()..];
    let next = standing[passed % standing.len()].clone();
    advance(session, stage, before, cursor, next)
}

/// Passes the cursor over `sent`, the targets one wave took among `candidates`, to the first
/// standing target the wave left: one it could not take keeps its turn.
pub(super) fn pass_in_session(
    session: &lk_vault::MutationSession,
    stage: Stage,
    candidates: &Candidates,
    sent: &[String],
) -> miette::Result<()> {
    if !sent
        .iter()
        .any(|target| candidates.standing.contains(target))
    {
        return Ok(());
    }
    let (before, cursor) = load(session.root())?;
    let order = ordered(&cursor, stage, candidates);
    let standing = &order[candidates.dated.len()..];
    let next = standing
        .iter()
        .find(|target| !sent.contains(target))
        .unwrap_or(&standing[0])
        .clone();
    advance(session, stage, before, cursor, next)
}

fn advance(
    session: &lk_vault::MutationSession,
    stage: Stage,
    before: Option<String>,
    mut cursor: Cursor,
    next: String,
) -> miette::Result<()> {
    match stage {
        Stage::Queue => cursor.queue = Some(next),
        Stage::Audit => cursor.audit = Some(next),
    }
    let mut mutation = lk_vault::MutationPlan::default();
    mutation
        .publish_expected(
            session.root(),
            PathBuf::from(CURSOR),
            before,
            serde_json::to_string(&cursor).into_diagnostic()?,
        )
        .into_diagnostic()?;
    session
        .apply(mutation)
        .map_err(crate::commands::typed_error)
}

/// Reserve one round-robin turn before starting its external worker. A cancelled
/// worker keeps its work but does not monopolize the next resumed run.
#[cfg(test)]
pub(super) fn select(
    root: &Path,
    stage: Stage,
    candidates: &Candidates,
) -> miette::Result<Option<String>> {
    if candidates.is_empty() {
        return Ok(None);
    }
    let session = lk_vault::MutationSession::acquire(root).into_diagnostic()?;
    select_in_session(&session, stage, candidates)
}

#[cfg(test)]
fn select_in_session(
    session: &lk_vault::MutationSession,
    stage: Stage,
    candidates: &Candidates,
) -> miette::Result<Option<String>> {
    if candidates.is_empty() {
        return Ok(None);
    }
    let selected = order(session.root(), stage, candidates)?
        .into_iter()
        .next()
        .expect("nonempty candidates");
    reserve_in_session(session, stage, candidates, std::slice::from_ref(&selected))?;
    Ok(Some(selected))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding(target: &str, identity: &str) -> TurnBinding {
        TurnBinding {
            target: target.into(),
            identity: identity.into(),
        }
    }

    fn standing<const N: usize>(targets: [&str; N]) -> Candidates {
        Candidates::standing(targets.map(String::from).into())
    }

    #[test]
    fn admitted_turns_charge_attempts_only_and_require_exact_target_and_phase() {
        let selected = binding("a", "evidence:work-1");
        let mut turns = AdmittedTurns::new(2);
        assert!(turns.charges(std::slice::from_ref(&selected)).is_err());
        turns.admit(std::slice::from_ref(&selected)).unwrap();
        assert_eq!(
            turns.remaining(&selected),
            2,
            "admission is not a host attempt"
        );
        for changed in [
            binding("a", "evidence:work-2"),
            binding("a", "screening:work-1"),
            binding("b", "evidence:work-1"),
        ] {
            assert_eq!(turns.remaining(&changed), 0);
            assert!(turns.charges(std::slice::from_ref(&changed)).is_err());
            assert!(turns.charge(&[changed]).is_err());
            assert_eq!(turns.remaining(&selected), 2);
        }
        for remaining in [1, 0] {
            assert!(turns.charges(std::slice::from_ref(&selected)).is_ok());
            turns.charge(std::slice::from_ref(&selected)).unwrap();
            assert_eq!(turns.remaining(&selected), remaining);
        }
        assert!(turns.charges(std::slice::from_ref(&selected)).is_err());
        assert!(turns.charge(std::slice::from_ref(&selected)).is_err());
        assert!(turns.remaining_bindings().next().is_none());
    }

    #[test]
    fn admitted_wave_preserves_first_reservation_order_and_counts_repeated_work() {
        let z = binding("z", "evidence:z");
        let a = binding("a", "source:a");
        let m = binding("m", "evidence:m");
        let mut turns = AdmittedTurns::new(3);
        turns.admit(&[z.clone(), a.clone()]).unwrap();
        turns.admit(std::slice::from_ref(&m)).unwrap();
        assert_eq!(
            turns.remaining_bindings().cloned().collect::<Vec<_>>(),
            [z.clone(), a.clone(), m.clone()]
        );
        let wave = [a.clone(), z.clone(), a.clone()];
        assert!(turns.charges(&wave).is_ok());
        turns.charge(&wave).unwrap();
        assert_eq!(turns.remaining(&z), 2);
        assert_eq!(turns.remaining(&a), 1);
        assert_eq!(turns.remaining(&m), 3);
        turns.charge(&[z.clone(), z]).unwrap();
        assert_eq!(
            turns.remaining_bindings().cloned().collect::<Vec<_>>(),
            [a, m]
        );
    }

    #[test]
    fn refused_wave_and_duplicate_admission_never_partially_consume_or_reset_turns() {
        let a = binding("a", "evidence:a");
        let b = binding("b", "evidence:b");
        let mut turns = AdmittedTurns::new(2);
        turns.admit(std::slice::from_ref(&a)).unwrap();
        assert!(turns.admit(&[b.clone(), b.clone()]).is_err());
        assert_eq!(turns.remaining(&b), 0);
        assert!(turns.admit(&[b.clone(), a.clone()]).is_err());
        assert_eq!(turns.remaining(&b), 0);
        turns.charge(std::slice::from_ref(&a)).unwrap();
        assert!(turns.admit(std::slice::from_ref(&a)).is_err());
        assert!(turns.admit(&[binding("a", "another-phase")]).is_err());
        assert_eq!(turns.remaining(&a), 1);
        turns.admit(std::slice::from_ref(&b)).unwrap();
        for wave in [
            vec![b.clone(), a.clone(), a.clone()],
            vec![b.clone(), binding("a", "wrong-phase")],
        ] {
            assert!(turns.charges(&wave).is_err());
            assert!(turns.charge(&wave).is_err());
            assert_eq!(turns.remaining(&a), 1);
            assert_eq!(turns.remaining(&b), 2);
        }
        assert_eq!(
            turns.remaining_bindings().cloned().collect::<Vec<_>>(),
            [a, b]
        );
    }

    #[test]
    fn clearing_requires_exact_binding_and_new_runtime_has_no_continuation() {
        let a = binding("a", "evidence:a");
        let b = binding("b", "evidence:b");
        let mut turns = AdmittedTurns::new(2);
        turns.admit(&[a.clone(), b.clone()]).unwrap();
        turns.charge(std::slice::from_ref(&b)).unwrap();
        turns.clear_binding(&binding("a", "another-phase"));
        assert_eq!(turns.remaining(&a), 2);
        turns.clear_binding(&a);
        assert_eq!(turns.remaining(&a), 0);
        assert_eq!(turns.remaining(&b), 1);
        assert_eq!(turns.remaining_bindings().collect::<Vec<_>>(), [&b]);
        let restarted = AdmittedTurns::new(2);
        assert!(restarted.charges(std::slice::from_ref(&b)).is_err());
        turns.clear();
        assert!(turns.remaining_bindings().next().is_none());
        assert!(turns.charges(std::slice::from_ref(&b)).is_err());
    }

    #[test]
    fn empty_admission_zero_allowance_and_empty_attempts_refuse() {
        let a = binding("a", "evidence:a");
        assert!(
            AdmittedTurns::new(0)
                .admit(std::slice::from_ref(&a))
                .is_err()
        );
        let mut turns = AdmittedTurns::new(2);
        for invalid in [
            Vec::new(),
            vec![binding("", "identity")],
            vec![binding("a", "")],
        ] {
            assert!(turns.admit(&invalid).is_err());
        }
        turns.admit(std::slice::from_ref(&a)).unwrap();
        assert!(turns.charges(&[]).is_err());
        assert!(turns.charge(&[]).is_err());
        assert_eq!(turns.remaining(&a), 2);
    }

    #[test]
    fn turns_survive_restarts_and_removed_targets_without_sharing_queue_and_audit_order() {
        let root = tempfile::tempdir().unwrap();
        let candidates = standing(["a", "b"]);
        assert_eq!(
            select(root.path(), Stage::Queue, &candidates)
                .unwrap()
                .as_deref(),
            Some("a")
        );
        assert_eq!(
            select(root.path(), Stage::Audit, &candidates)
                .unwrap()
                .as_deref(),
            Some("a")
        );
        assert_eq!(
            select(root.path(), Stage::Queue, &candidates)
                .unwrap()
                .as_deref(),
            Some("b")
        );
        let changed = standing(["c", "d"]);
        assert_eq!(
            select(root.path(), Stage::Queue, &changed)
                .unwrap()
                .as_deref(),
            Some("c")
        );
        assert_eq!(
            select(root.path(), Stage::Queue, &changed)
                .unwrap()
                .as_deref(),
            Some("d")
        );
        assert_eq!(
            select(root.path(), Stage::Queue, &changed)
                .unwrap()
                .as_deref(),
            Some("c")
        );
    }

    #[test]
    fn invalid_state_is_not_reset_and_empty_selection_writes_nothing() {
        let root = tempfile::tempdir().unwrap();
        assert!(
            select(root.path(), Stage::Queue, &Candidates::default())
                .unwrap()
                .is_none()
        );
        assert!(!root.path().join(".lorekeeper").exists());
        std::fs::create_dir(root.path().join(".lorekeeper")).unwrap();
        std::fs::write(root.path().join(CURSOR), "invalid").unwrap();
        assert!(select(root.path(), Stage::Queue, &standing(["a"])).is_err());
        assert_eq!(
            std::fs::read_to_string(root.path().join(CURSOR)).unwrap(),
            "invalid"
        );
    }

    #[test]
    fn new_arrivals_do_not_displace_the_already_reserved_next_target() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            select(root.path(), Stage::Queue, &standing(["a", "z"]))
                .unwrap()
                .as_deref(),
            Some("a")
        );
        let expanded = standing(["a", "m", "z"]);
        assert_eq!(
            select(root.path(), Stage::Queue, &expanded)
                .unwrap()
                .as_deref(),
            Some("z")
        );
        assert_eq!(
            select(root.path(), Stage::Queue, &expanded)
                .unwrap()
                .as_deref(),
            Some("a")
        );
    }

    #[test]
    fn planning_order_is_read_only_and_legacy_next_target_keeps_lower_bound_meaning() {
        let root = tempfile::tempdir().unwrap();
        let keys = standing(["a", "m", "z"]);
        assert_eq!(
            order(root.path(), Stage::Queue, &keys).unwrap(),
            ["a", "m", "z"]
        );
        assert!(!root.path().join(".lorekeeper").exists());
        std::fs::create_dir(root.path().join(".lorekeeper")).unwrap();
        let raw = "{\"queue\":\"k\",\"audit\":\"old\"}";
        std::fs::write(root.path().join(CURSOR), raw).unwrap();
        assert_eq!(
            order(root.path(), Stage::Queue, &keys).unwrap(),
            ["m", "z", "a"]
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join(CURSOR)).unwrap(),
            raw
        );
    }

    #[test]
    fn wrapped_batch_reserves_only_consecutive_actual_turns_and_rejects_stale_order() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join(".lorekeeper")).unwrap();
        std::fs::write(
            root.path().join(CURSOR),
            "{\"queue\":\"z\",\"audit\":\"keep\"}",
        )
        .unwrap();
        let keys = standing(["a", "m", "z"]);
        reserve(root.path(), Stage::Queue, &keys, &["z".into(), "a".into()]).unwrap();
        assert_eq!(
            order(root.path(), Stage::Queue, &keys).unwrap(),
            ["m", "z", "a"]
        );
        let before = std::fs::read_to_string(root.path().join(CURSOR)).unwrap();
        let cursor: Cursor = serde_json::from_str(&before).unwrap();
        assert_eq!(cursor.audit.as_deref(), Some("keep"));
        assert!(reserve(root.path(), Stage::Queue, &keys, &["z".into()]).is_err());
        assert!(reserve(root.path(), Stage::Queue, &keys, &["m".into(), "a".into()]).is_err());
        assert_eq!(
            std::fs::read_to_string(root.path().join(CURSOR)).unwrap(),
            before
        );
    }

    #[test]
    fn a_wave_leaves_the_cursor_at_the_first_standing_target_it_did_not_take() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join(".lorekeeper")).unwrap();
        let mut keys = standing(["a", "b", "c", "d"]);
        keys.insert("daily/1".into(), true);
        let pass = |sent: &[&str]| {
            let sent = sent
                .iter()
                .map(|target| (*target).into())
                .collect::<Vec<_>>();
            let session = lk_vault::MutationSession::acquire(root.path()).unwrap();
            pass_in_session(&session, Stage::Queue, &keys, &sent).unwrap();
            drop(session);
            order(root.path(), Stage::Queue, &keys).unwrap()
        };
        assert_eq!(pass(&["daily/1"]), ["daily/1", "a", "b", "c", "d"]);
        assert_eq!(pass(&["a", "c"]), ["daily/1", "b", "c", "d", "a"]);
        assert_eq!(pass(&["b", "c", "d", "a"]), ["daily/1", "b", "c", "d", "a"]);
    }

    #[test]
    fn dated_targets_come_first_each_day_and_leave_the_rotation_where_it_was() {
        let root = tempfile::tempdir().unwrap();
        let concepts = standing(["concepts/a", "concepts/m", "concepts/z"]);
        let on = |day: &str| {
            let mut candidates = concepts.clone();
            candidates.insert(format!("daily/{day}"), true);
            candidates
        };
        for (day, following) in [("1", "concepts/a"), ("2", "concepts/m")] {
            let day = on(day);
            let first = select(root.path(), Stage::Queue, &day).unwrap().unwrap();
            assert!(day.dated.contains(&first), "{first}");
            assert_eq!(
                select(root.path(), Stage::Queue, &concepts)
                    .unwrap()
                    .as_deref(),
                Some(following)
            );
        }
        assert_eq!(
            order(root.path(), Stage::Queue, &on("3")).unwrap(),
            ["daily/3", "concepts/z", "concepts/a", "concepts/m"]
        );
        let both = ["daily/3".to_owned(), "concepts/z".to_owned()];
        reserve(root.path(), Stage::Queue, &on("3"), &both).unwrap();
        assert_eq!(
            order(root.path(), Stage::Queue, &concepts).unwrap()[0],
            "concepts/a"
        );
    }
}
