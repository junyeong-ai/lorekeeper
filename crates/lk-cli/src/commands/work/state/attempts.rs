use super::*;
use crate::commands::work::host::{DamagedHold, HoldIdentity, HostAnswers};
#[cfg(unix)]
use crate::commands::work::host::{HeldRequest, HoldScope, PendingHold};

/// The most session timeouts a record written before timeouts became unanswered failures
/// could count.
const LEGACY_TIMEOUT_LIMIT: usize = 2;
const MAX_HOLD_REASON_BYTES: usize = 256;

fn storage_bound(nodes: &[Node]) -> miette::Result<usize> {
    nodes
        .len()
        .checked_add(1)
        .and_then(|count| count.checked_mul(1024))
        .ok_or_else(|| fail("inspection attempt storage bound overflow"))
}

/// The host configuration (execution profile) that served an invocation, and when the
/// host ended it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HostEnd {
    pub profile: String,
    pub at: jiff::Timestamp,
    /// How many consecutive probes of this held request, this one included, ended without an
    /// answer; it spaces the next probe (`work::host::probe_backoff`). Zero for a failure that
    /// was no probe.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub probe_failures: u32,
    /// How many times in a row this request, held for diagnosis (an unusable reply, a
    /// declined request, or a failure after its host answered others), was asked again once that
    /// hold came due and held again; it spaces the next re-judgment (`work::rejudgment::interval`).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub rejudgments: u32,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// Why a host turned an invocation away before any model read it, from the status it ended with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum HostRefusal {
    /// The host could not connect to its provider.
    Connection,
    /// The host holds no login the provider accepts.
    SignIn,
    /// The provider, or a gateway before it, does not admit the account or this request.
    Access,
    /// The provider does not serve the selected model to the account.
    Model,
}

impl HostRefusal {
    /// Whether the host would refuse any other request alike. A gateway may deny access to one
    /// request for what it holds, so that refusal alone says nothing about the next.
    pub(crate) fn covers_every_request(self) -> bool {
        match self {
            Self::Connection | Self::SignIn | Self::Model => true,
            Self::Access => false,
        }
    }
}

impl std::fmt::Display for HostRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Connection => "the host cannot connect to its provider",
            Self::SignIn => "the host is not signed in",
            Self::Access => "the provider or a gateway denied access (HTTP 403)",
            Self::Model => "the provider does not serve the selected model (HTTP 404)",
        })
    }
}

/// How a host invocation failed, and which host ended it when. Failures recorded before the
/// host was kept have none.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum InvocationFailure {
    TimedOut {
        engine: lk_core::execution::AgentEngine,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<HostEnd>,
    },
    Exited {
        engine: lk_core::execution::AgentEngine,
        code: i32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<HostEnd>,
    },
    /// Ended because the host was refused.
    Refused {
        engine: lk_core::execution::AgentEngine,
        refusal: HostRefusal,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<HostEnd>,
    },
    /// Ended because the model or its provider's safeguards declined this request: an answer to it,
    /// which says nothing against the host.
    Declined {
        engine: lk_core::execution::AgentEngine,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<HostEnd>,
    },
    /// Ended by a signal Lore did not send.
    Signaled {
        engine: lk_core::execution::AgentEngine,
        signal: i32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<HostEnd>,
    },
    InvalidResponse {
        engine: lk_core::execution::AgentEngine,
        revision: String,
        bytes: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<HostEnd>,
    },
    MissingResponse {
        engine: lk_core::execution::AgentEngine,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<HostEnd>,
    },
}

impl InvocationFailure {
    pub(crate) fn validate(&self) -> miette::Result<()> {
        match self {
            Self::Exited { code, .. } if !(1..=255).contains(code) => {
                Err(fail("invalid invocation exit code"))
            }
            Self::Signaled { signal, .. } if *signal < 1 => Err(fail("invalid invocation signal")),
            Self::InvalidResponse { revision, .. } => require_id(revision),
            _ => Ok(()),
        }
    }

    /// Whether the host ended without any answer, as distinct from answering with an unusable
    /// one or declining the request.
    pub(crate) fn is_unanswered(&self) -> bool {
        !matches!(self, Self::InvalidResponse { .. } | Self::Declined { .. })
    }

    pub(crate) fn engine(&self) -> lk_core::execution::AgentEngine {
        match self {
            Self::TimedOut { engine, .. }
            | Self::Exited { engine, .. }
            | Self::Refused { engine, .. }
            | Self::Declined { engine, .. }
            | Self::Signaled { engine, .. }
            | Self::InvalidResponse { engine, .. }
            | Self::MissingResponse { engine, .. } => *engine,
        }
    }

    /// Why the host was refused, if it was.
    pub(crate) fn refusal(&self) -> Option<HostRefusal> {
        match self {
            Self::Refused { refusal, .. } => Some(*refusal),
            _ => None,
        }
    }

    /// Whether any other request would have failed alike, so this one is not at fault.
    pub(crate) fn is_host_wide(&self) -> bool {
        self.refusal()
            .is_some_and(HostRefusal::covers_every_request)
    }

    /// The host that ended the failed invocation and when, if that was recorded.
    pub(crate) fn host(&self) -> Option<&HostEnd> {
        match self {
            Self::TimedOut { host, .. }
            | Self::Exited { host, .. }
            | Self::Refused { host, .. }
            | Self::Declined { host, .. }
            | Self::Signaled { host, .. }
            | Self::InvalidResponse { host, .. }
            | Self::MissingResponse { host, .. } => host.as_ref(),
        }
    }

    pub(crate) fn host_mut(&mut self) -> Option<&mut HostEnd> {
        match self {
            Self::TimedOut { host, .. }
            | Self::Exited { host, .. }
            | Self::Refused { host, .. }
            | Self::Declined { host, .. }
            | Self::Signaled { host, .. }
            | Self::InvalidResponse { host, .. }
            | Self::MissingResponse { host, .. } => host.as_mut(),
        }
    }
}

impl std::fmt::Display for InvocationFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TimedOut { .. } => f.write_str("native invocation reached its session timeout"),
            Self::Exited { code, .. } => write!(
                f,
                "native invocation exited with status {code}; no provider cause was classified"
            ),
            Self::Refused { refusal, .. } => {
                write!(f, "native invocation was refused: {refusal}")
            }
            Self::Declined { .. } => {
                f.write_str("the model or its provider's safeguards declined this request")
            }
            Self::Signaled { signal, .. } => write!(
                f,
                "native invocation was ended by signal {signal}, which Lore did not send"
            ),
            Self::InvalidResponse { .. } => {
                f.write_str("native invocation returned an unusable response")
            }
            Self::MissingResponse { .. } => {
                f.write_str("native invocation returned no required response")
            }
        }
    }
}

#[cfg(unix)]
pub(crate) enum AttemptUpdate {
    Failed(InvocationFailure),
    Hold(String),
    Retry,
}

#[derive(Serialize)]
pub(super) struct InspectionAttempts {
    schema: Schema,
    work_id: String,
    entries: BTreeMap<String, Attempt>,
}

#[derive(Serialize)]
enum Schema {
    #[serde(rename = "inspection-attempts-v2")]
    V2,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
enum Attempt {
    /// Session timeouts counted before a timeout became an unanswered failure; read, never
    /// written. Its engine and time were not kept, so any recorded answer releases it.
    Timeout {
        request_revision: String,
        count: usize,
    },
    Failed {
        canonical_revision: String,
        request_revision: String,
        failure: InvocationFailure,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        exhausted: bool,
    },
    Held {
        canonical_revision: String,
        reason: String,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Timeout {
    request_revision: String,
    count: usize,
}

#[derive(Deserialize)]
#[serde(tag = "schema", deny_unknown_fields)]
enum StoredAttempts {
    #[serde(rename = "inspection-timeouts-v1")]
    Timeouts {
        work_id: String,
        #[serde(deserialize_with = "crate::commands::work::receipt::unique_entries")]
        entries: BTreeMap<String, Timeout>,
    },
    #[serde(rename = "inspection-attempts-v2")]
    Attempts {
        work_id: String,
        #[serde(deserialize_with = "crate::commands::work::receipt::unique_entries")]
        entries: BTreeMap<String, Attempt>,
    },
}

pub(super) fn path(work: &Work) -> miette::Result<PathBuf> {
    work_path(&work.plan.id, "inspection-timeouts.json")
}

impl Attempt {
    /// The failure of an unanswered hold a probe may release, as one exact selector for the
    /// probe scan, admission and request preparation: an unexhausted unanswered failure, or
    /// `None` within for a legacy timeout, which kept nothing of it.
    fn pending_hold(&self) -> Option<Option<&InvocationFailure>> {
        match self {
            Self::Failed {
                failure,
                exhausted: false,
                ..
            } if failure.is_unanswered() => Some(Some(failure)),
            Self::Timeout { .. } => Some(None),
            _ => None,
        }
    }
}

impl InspectionAttempts {
    #[cfg(unix)]
    fn new(work_id: String) -> Self {
        Self {
            schema: Schema::V2,
            work_id,
            entries: BTreeMap::new(),
        }
    }

    pub(super) fn decode(raw: &str, work: &Work, nodes: &[Node]) -> miette::Result<Self> {
        if raw.len() > storage_bound(nodes)? {
            return Err(fail("inspection attempts exceed their storage bound"));
        }
        let stored: StoredAttempts = super::super::receipt::decode(raw).map_err(fail)?;
        let value = match stored {
            StoredAttempts::Timeouts { work_id, entries } => Self {
                schema: Schema::V2,
                work_id,
                entries: entries
                    .into_iter()
                    .map(|(id, timeout)| {
                        (
                            id,
                            Attempt::Timeout {
                                request_revision: timeout.request_revision,
                                count: timeout.count,
                            },
                        )
                    })
                    .collect(),
            },
            StoredAttempts::Attempts { work_id, entries } => Self {
                schema: Schema::V2,
                work_id,
                entries,
            },
        };
        if value.work_id != work.plan.id {
            return Err(fail("invalid inspection attempt identity"));
        }
        for (id, entry) in &value.entries {
            if !nodes.iter().any(|node| &node.id == id) {
                return Err(fail("inspection attempt names an unknown node"));
            }
            match entry {
                Attempt::Timeout {
                    request_revision,
                    count,
                } => {
                    require_id(request_revision)?;
                    if *count == 0 || *count > LEGACY_TIMEOUT_LIMIT {
                        return Err(fail("invalid inspection timeout count"));
                    }
                }
                Attempt::Failed {
                    canonical_revision,
                    request_revision,
                    failure,
                    ..
                } => {
                    require_id(canonical_revision)?;
                    require_id(request_revision)?;
                    failure.validate()?;
                }
                Attempt::Held {
                    canonical_revision,
                    reason,
                } => {
                    require_id(canonical_revision)?;
                    validate_reason(reason)?;
                }
            }
        }
        Ok(value)
    }

    pub(super) fn load(root: &Path, work: &Work, nodes: &[Node]) -> miette::Result<Option<Self>> {
        let path = path(work)?;
        read_hold(root, &path)?
            .map(|raw| {
                Self::decode(&raw, work, nodes).map_err(|error| DamagedHold::report(&path, error))
            })
            .transpose()
    }

    pub(super) fn has_node(&self, id: &str) -> bool {
        self.entries.contains_key(id)
    }

    /// Retires the retained attempts of `retired`, which the observations now replaced had
    /// settled, so the requests that ask those nodes again start with no failure of their own.
    #[cfg(unix)]
    pub(super) fn plan_retire(
        work: &Work,
        root: &Path,
        nodes: &[Node],
        retired: &[&str],
        mutation: &mut MutationPlan,
    ) -> miette::Result<()> {
        let path = path(work)?;
        let Some(before) = read_optional(root, &path)? else {
            return Ok(());
        };
        let mut attempts = Self::decode(&before, work, nodes)?;
        let held = attempts.entries.len();
        attempts
            .entries
            .retain(|node, _| !retired.contains(&node.as_str()));
        if attempts.entries.len() == held {
            return Ok(());
        }
        let after = encoded(&attempts)?;
        mutation
            .publish_expected(root, path, Some(before), after)
            .map_err(fail)
    }

    /// The node whose unanswered failure is the vault's released probe, if this Work holds it.
    pub(super) fn released_probe(&self, answers: &HostAnswers) -> Option<&str> {
        self.entries.iter().find_map(|(id, entry)| {
            let host = entry.pending_hold()?.and_then(InvocationFailure::host);
            answers
                .is_probe(
                    &HoldIdentity::Inspection {
                        work_id: self.work_id.clone(),
                        node_id: id.clone(),
                    },
                    host.map(|host| host.at),
                )
                .then_some(id.as_str())
        })
    }

    pub(super) fn reason(
        &self,
        request: &Value,
        contract: &str,
        answers: &HostAnswers,
    ) -> miette::Result<Option<String>> {
        let id = request["node_id"]
            .as_str()
            .ok_or_else(|| fail("inspection has no node"))?;
        let Some(entry) = self.entries.get(id) else {
            return Ok(None);
        };
        let retry = format!("lore work retry {} {id}", self.work_id);
        if let Attempt::Failed {
            canonical_revision,
            failure,
            exhausted,
            ..
        } = entry
        {
            if *canonical_revision != revision(request)? {
                return Ok(None);
            }
            let identity = HoldIdentity::Inspection {
                work_id: self.work_id.clone(),
                node_id: id.into(),
            };
            return Ok(answers
                .standing(&identity, failure, *exhausted)
                .reason(failure, &retry));
        }
        Ok(match entry {
            Attempt::Timeout {
                request_revision, ..
            } if *request_revision == inspection::request_revision(request, contract)?
                && answers.holds_legacy(&HoldIdentity::Inspection {
                    work_id: self.work_id.clone(),
                    node_id: id.into(),
                }) =>
            {
                Some(format!(
                    "native invocation reached its session timeout; retried automatically once a host answers another request; {retry} retries it now"
                ))
            }
            Attempt::Held {
                canonical_revision,
                reason,
            } if *canonical_revision == revision(request)? => {
                Some(format!("{reason}; diagnose the host, then use {retry}"))
            }
            _ => None,
        })
    }
}

/// The ready nodes a Work may send now: only its released probe when that is one of them, so
/// the probe is sent exactly, and its siblings' holds, which await that probe's answer, neither
/// hold the Work back nor are sent beside it.
pub(super) fn probe_first<'a>(
    ready: &'a [String],
    attempts: Option<&InspectionAttempts>,
    answers: &HostAnswers,
) -> &'a [String] {
    attempts
        .and_then(|attempts| attempts.released_probe(answers))
        .and_then(|probe| ready.iter().position(|id| id == probe))
        .map_or(ready, |at| std::slice::from_ref(&ready[at]))
}

/// Every pending unanswered inspection hold, for choosing a probe.
#[cfg(unix)]
pub(in crate::commands) fn pending_holds(root: &Path) -> miette::Result<Vec<PendingHold>> {
    let mut holds = Vec::new();
    for directory in
        crate::commands::work::host::store_entries(root, Path::new(".lorekeeper/work"))?
    {
        let Some(work_id) = directory
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| require_id(name).is_ok())
        else {
            continue;
        };
        // A damaged record (bytes that are not UTF-8, one that does not decode, or one naming a
        // node by no valid id) holds its own target, which planning reports; it names no pending
        // failure to probe. Legacy timeout counts, in either schema, are pending holds that kept
        // neither engine nor time.
        let raw = match read_hold(root, &work_path(work_id, "inspection-timeouts.json")?) {
            Ok(Some(raw)) => raw,
            Ok(None) => continue,
            Err(error) if DamagedHold::reason(&error).is_some() => continue,
            Err(error) => return Err(error),
        };
        let Ok(stored) = super::super::receipt::decode::<StoredAttempts>(&raw) else {
            continue;
        };
        let pending = match stored {
            StoredAttempts::Timeouts { entries, .. } => entries
                .into_keys()
                .map(|node_id| (node_id, None))
                .collect::<Vec<_>>(),
            StoredAttempts::Attempts { entries, .. } => entries
                .into_iter()
                .filter_map(|(node_id, entry)| {
                    let failure = entry.pending_hold()?.cloned();
                    Some((node_id, failure))
                })
                .collect(),
        };
        if pending.is_empty()
            || pending
                .iter()
                .any(|(node_id, ..)| require_id(node_id).is_err())
        {
            continue;
        }
        // A published or consumed Work sends no further request, as when its frontier was
        // assessed in place of a held reduction, so nothing its attempts await will come.
        if read_optional(root, &work_path(work_id, "publication.json")?)?.is_some()
            || read_optional(root, &work_path(work_id, "consumption.json")?)?.is_some()
        {
            continue;
        }
        let Some(plan) = read_optional(root, &work_path(work_id, "plan.json")?)? else {
            continue;
        };
        let plan = lk_core::json::decode_object(plan.as_bytes()).map_err(fail)?;
        let subject = &plan["context"]["subject"];
        let scope = match (
            subject["kind"].as_str(),
            subject["task_id"].as_str(),
            subject["cache_hash"].as_str(),
            subject["path"].as_str(),
            subject["file_revision"].as_str(),
        ) {
            (Some("queue"), Some(task_id), Some(cache_hash), _, _) => HoldScope::Queue {
                task_id: task_id.into(),
                cache_hash: cache_hash.into(),
            },
            (Some("audit"), _, _, Some(path), Some(file_revision)) => HoldScope::Audit {
                path: path.into(),
                subject_revision: file_revision.into(),
            },
            _ => continue,
        };
        let compacted = super::compaction::replaced_outputs(root, work_id)?;
        // A Work whose re-observations cannot be read holds its target, which planning reports.
        let reobserved = match super::reobservation::replaced_outputs(root, work_id) {
            Err(error) if DamagedHold::reason(&error).is_some() => continue,
            reobserved => reobserved?,
        };
        for (node_id, failure) in pending {
            // A node whose observation is recorded settled its request, whichever host
            // answered it; its retained attempt releases nothing. An observation a compaction
            // or a re-observation replaces answers it no longer.
            if let Some(raw) = read_optional(root, &super::output_path(work_id, &node_id)?)? {
                let stored: StoredOutput = serde_json::from_str(&raw).map_err(fail)?;
                let revision = Some(&stored.output_revision);
                if compacted.get(&node_id) != revision && reobserved.get(&node_id) != revision {
                    continue;
                }
            }
            holds.push(PendingHold {
                identity: HoldIdentity::Inspection {
                    work_id: work_id.into(),
                    node_id: node_id.clone(),
                },
                engine: failure.as_ref().map(InvocationFailure::engine),
                scope: scope.clone(),
                host: failure.as_ref().and_then(InvocationFailure::host).cloned(),
                refusal: failure.as_ref().and_then(InvocationFailure::refusal),
                request: HeldRequest::Node {
                    work_id: work_id.into(),
                    node_id,
                },
            });
        }
    }
    Ok(holds)
}

fn validate_reason(reason: &str) -> miette::Result<()> {
    nonblank(reason)?;
    if serde_json::to_vec(reason).map_err(fail)?.len() > MAX_HOLD_REASON_BYTES {
        return Err(fail(
            "inspection hold reason exceeds its compact JSON allowance",
        ));
    }
    Ok(())
}

impl Work {
    /// Plans one operational attempt record for an exact ready inspection and returns the hold
    /// reason it leaves, if any.
    #[cfg(unix)]
    pub fn plan_inspection_attempt(
        &self,
        root: &Path,
        resources: &[SemanticResource],
        request: &Value,
        contract: &str,
        update: AttemptUpdate,
    ) -> miette::Result<(MutationPlan, Option<String>)> {
        let evaluated = self.evaluate(root, resources)?;
        let node = evaluated
            .nodes
            .iter()
            .find(|node| request["node_id"].as_str() == Some(node.id.as_str()))
            .ok_or_else(|| fail("inspection attempt names an unknown node"))?;
        if !evaluated.ready.contains(&node.id)
            || self
                .node_request(node, &evaluated)
                .map_err(NodeInputError::report)?
                != *request
        {
            return Err(fail(
                "inspection attempt requires its exact unfinished ready request",
            ));
        }
        let path = path(self)?;
        let before = read_optional(root, &path)?;
        let mut attempts = match &before {
            Some(raw) => InspectionAttempts::decode(raw, self, &evaluated.nodes)?,
            None => InspectionAttempts::new(self.plan.id.clone()),
        };
        let request_revision = inspection::request_revision(request, contract)?;
        let canonical_revision = revision(request)?;
        let answers = HostAnswers::load(root)?;
        let current = attempts.entries.get(&node.id);
        let holds = !matches!(update, AttemptUpdate::Retry);
        let held = match update {
            AttemptUpdate::Retry => {
                let retryable = match current {
                    Some(Attempt::Timeout {
                        request_revision: previous,
                        ..
                    }) => previous == &request_revision,
                    Some(
                        Attempt::Failed {
                            canonical_revision: previous,
                            ..
                        }
                        | Attempt::Held {
                            canonical_revision: previous,
                            ..
                        },
                    ) => previous == &canonical_revision,
                    None => false,
                };
                if !retryable {
                    return Err(fail("inspection has no current failed invocation or hold"));
                }
                attempts.entries.remove(&node.id);
                None
            }
            AttemptUpdate::Failed(mut failure) => {
                failure.validate()?;
                // A hold another writer placed while the host ran keeps the request as it is.
                if let Some(held) = attempts.reason(request, contract, &answers)? {
                    return Ok((MutationPlan::default(), Some(held)));
                }
                let exhausted = match current {
                    Some(Attempt::Failed {
                        canonical_revision: previous,
                        request_revision: previous_request,
                        failure: prior,
                        exhausted,
                    }) if *previous == canonical_revision
                        && *previous_request == request_revision =>
                    {
                        answers.settle(&mut failure, Some((prior, *exhausted)))
                    }
                    Some(Attempt::Timeout {
                        request_revision: previous,
                        ..
                    }) if *previous == request_revision => answers.settle_legacy(&mut failure),
                    _ => false,
                };
                attempts.entries.insert(
                    node.id.clone(),
                    Attempt::Failed {
                        canonical_revision,
                        request_revision,
                        failure,
                        exhausted,
                    },
                );
                attempts.reason(request, contract, &answers)?
            }
            AttemptUpdate::Hold(reason) => {
                validate_reason(&reason)?;
                if attempts.reason(request, contract, &answers)?.is_some() {
                    return Err(fail("inspection already has a current operational hold"));
                }
                attempts.entries.insert(
                    node.id.clone(),
                    Attempt::Held {
                        canonical_revision,
                        reason,
                    },
                );
                attempts.reason(request, contract, &answers)?
            }
        };
        let after = encoded(&attempts)?;
        if after.len() > storage_bound(&evaluated.nodes)? {
            return Err(fail("inspection attempts exceed their storage bound"));
        }
        let mut mutation = MutationPlan::default();
        let output = output_path(&self.plan.id, &node.id)?;
        if !evaluated.raw.contains_key(&output) {
            mutation.require_absent(output);
        }
        if evaluated.refinements.is_none() {
            mutation.require_absent(refinement::path(self)?);
        }
        if holds {
            self.plan_held_compaction(root, node, request, &evaluated, &mut mutation)?;
        }
        for (path, raw) in evaluated.raw {
            mutation.require_pinned(path, raw);
        }
        mutation
            .publish_expected(root, path, before, after)
            .map_err(fail)?;
        Ok((mutation, held))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::tests::{context, limits, resources};
    use super::*;

    #[test]
    fn operational_holds_survive_contract_changes_without_authorizing_refinement() {
        for update in [
            AttemptUpdate::Failed(InvocationFailure::Exited {
                engine: lk_core::execution::AgentEngine::Codex,
                code: 1,
                host: Some(crate::commands::work::state::HostEnd {
                    profile: "codex".into(),
                    at: jiff::Timestamp::now(),
                    probe_failures: 0,
                    rejudgments: 0,
                }),
            }),
            AttemptUpdate::Hold("Review the failed host before another invocation.".into()),
        ] {
            let root = tempfile::tempdir().unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            let source = resources();
            let work =
                Work::create(&session, &source, "subject", context("subject"), limits()).unwrap();
            let request = work
                .prepare_inspection(root.path(), &source)
                .unwrap()
                .1
                .unwrap();
            let (plan, held) = work
                .plan_inspection_attempt(root.path(), &source, &request, "old-contract", update)
                .unwrap();
            assert!(held.is_some());
            session.apply(plan).unwrap();
            for contract in ["old-contract", "new-contract"] {
                assert!(
                    work.load_inspection_hold(root.path(), &request, contract)
                        .unwrap()
                        .is_some()
                );
            }
            for path in ["inspection-actions.json", "inspection-refinements.json"] {
                assert!(
                    read_optional(root.path(), &work_path(&work.plan.id, path).unwrap())
                        .unwrap()
                        .is_none()
                );
            }
            let mut different = request.clone();
            different["context"]["different"] = json!(true);
            assert!(
                work.load_inspection_hold(root.path(), &different, "new-contract")
                    .unwrap()
                    .is_none()
            );
            assert!(
                work.plan_inspection_attempt(
                    root.path(),
                    &source,
                    &different,
                    "new-contract",
                    AttemptUpdate::Retry
                )
                .is_err()
            );
            let (plan, _) = work
                .plan_inspection_attempt(
                    root.path(),
                    &source,
                    &request,
                    "new-contract",
                    AttemptUpdate::Retry,
                )
                .unwrap();
            session.apply(plan).unwrap();
            assert!(
                work.load_inspection_hold(root.path(), &request, "new-contract")
                    .unwrap()
                    .is_none()
            );
            assert_eq!(work.progress(root.path(), &source).unwrap().completed, 0);
        }
    }

    #[test]
    fn an_unanswered_failure_is_retried_once_after_its_host_answers() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = resources();
        let work =
            Work::create(&session, &source, "subject", context("subject"), limits()).unwrap();
        let request = work
            .prepare_inspection(root.path(), &source)
            .unwrap()
            .1
            .unwrap();
        let fail_under = |contract: &str| {
            let (plan, _) = work
                .plan_inspection_attempt(
                    root.path(),
                    &source,
                    &request,
                    contract,
                    AttemptUpdate::Failed(InvocationFailure::Exited {
                        engine: lk_core::execution::AgentEngine::Codex,
                        code: 1,
                        host: Some(crate::commands::work::state::HostEnd {
                            profile: "codex".into(),
                            at: jiff::Timestamp::now(),
                            probe_failures: 0,
                            rejudgments: 0,
                        }),
                    }),
                )
                .unwrap();
            session.apply(plan).unwrap();
        };
        let fail_again = || fail_under("contract");
        let hold = || {
            work.load_inspection_hold(root.path(), &request, "contract")
                .unwrap()
        };
        let answer = || {
            std::thread::sleep(std::time::Duration::from_millis(2));
            crate::commands::work::host::record_answer(
                root.path(),
                lk_core::execution::AgentEngine::Codex,
                "codex",
                None,
                jiff::Timestamp::now(),
            )
            .unwrap();
        };
        fail_again();
        assert!(
            hold()
                .unwrap()
                .contains("retried automatically once the codex host answers")
        );
        crate::commands::work::host::record_answer(
            root.path(),
            lk_core::execution::AgentEngine::ClaudeCode,
            "claude",
            None,
            jiff::Timestamp::now(),
        )
        .unwrap();
        assert!(hold().is_some(), "another host's answer proves nothing");
        answer();
        assert_eq!(hold(), None);
        fail_again();
        let exhausted = hold().unwrap();
        assert!(
            exhausted.contains("again after the host answered; asked again automatically after")
        );
        answer();
        assert_eq!(hold(), Some(exhausted));
        let (plan, _) = work
            .plan_inspection_attempt(
                root.path(),
                &source,
                &request,
                "contract",
                AttemptUpdate::Retry,
            )
            .unwrap();
        session.apply(plan).unwrap();
        assert_eq!(hold(), None);
        fail_again();
        assert!(
            hold().unwrap().contains("retried automatically"),
            "an explicit retry starts a fresh judgment"
        );
        answer();
        assert_eq!(hold(), None);
        fail_under("changed-contract");
        assert!(
            hold().unwrap().contains("retried automatically"),
            "a request under a changed contract is a fresh judgment, not the released retry"
        );
    }

    #[test]
    fn legacy_timeouts_are_pending_until_any_answer_and_a_repeat_exhausts() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = resources();
        let mut audit = context("subject");
        audit["subject"] = json!({"kind": "audit", "path": "wiki/concepts/subject.md",
            "file_revision": "f".repeat(64), "input_revision": "e".repeat(64)});
        let work = Work::create(&session, &source, "subject", audit, limits()).unwrap();
        let nodes = work.nodes().unwrap();
        let request = work
            .prepare_inspection(root.path(), &source)
            .unwrap()
            .1
            .unwrap();
        let id = request["node_id"].as_str().unwrap();
        let value = json!({"schema":"inspection-timeouts-v1", "work_id":work.plan.id,
            "entries":{id:{"request_revision":inspection::request_revision(&request,"contract").unwrap(),"count":2}}});
        let raw = value.to_string();
        let path = root.path().join(path(&work).unwrap());
        std::fs::write(&path, &raw).unwrap();
        let hold = || {
            work.load_inspection_hold(root.path(), &request, "contract")
                .unwrap()
        };
        assert!(
            hold()
                .unwrap()
                .contains("retried automatically once a host answers"),
            "an exhausted legacy allowance is pending, not exhausted"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
        let duplicate = raw.replacen("\"count\":2", "\"count\":1,\"count\":2", 1);
        assert!(InspectionAttempts::decode(&duplicate, &work, &nodes).is_err());
        let mut foreign = value.clone();
        let entry = foreign["entries"]
            .as_object_mut()
            .unwrap()
            .remove(id)
            .unwrap();
        foreign["entries"]["../escape"] = entry;
        std::fs::write(&path, foreign.to_string()).unwrap();
        assert!(
            pending_holds(root.path()).unwrap().is_empty(),
            "a record naming no valid node holds its own target and leaves the scan nothing to probe"
        );
        std::fs::write(&path, &raw).unwrap();
        let publication = root
            .path()
            .join(work_path(&work.plan.id, "publication.json").unwrap());
        std::fs::write(&publication, "{}").unwrap();
        assert!(
            pending_holds(root.path()).unwrap().is_empty(),
            "a published Work awaits no request"
        );
        std::fs::remove_file(&publication).unwrap();
        let pending = pending_holds(root.path()).unwrap();
        assert_eq!(pending.len(), 1, "a probe scan reaches a legacy timeout");
        assert_eq!((pending[0].engine, pending[0].host.as_ref()), (None, None));
        crate::commands::work::host::record_probe(root.path(), Some(&pending[0])).unwrap();
        assert_eq!(hold(), None, "a released legacy probe is admitted");
        crate::commands::work::host::record_probe(root.path(), None).unwrap();
        assert!(hold().is_some());
        crate::commands::work::host::record_answer(
            root.path(),
            lk_core::execution::AgentEngine::ClaudeCode,
            "claude",
            None,
            jiff::Timestamp::now(),
        )
        .unwrap();
        assert_eq!(hold(), None, "any host's answer releases a legacy timeout");
        let (plan, held) = work
            .plan_inspection_attempt(
                root.path(),
                &source,
                &request,
                "contract",
                AttemptUpdate::Failed(InvocationFailure::TimedOut {
                    engine: lk_core::execution::AgentEngine::Codex,
                    host: Some(crate::commands::work::state::HostEnd {
                        profile: "codex".into(),
                        at: jiff::Timestamp::now(),
                        probe_failures: 0,
                        rejudgments: 0,
                    }),
                }),
            )
            .unwrap();
        session.apply(plan).unwrap();
        assert!(
            held.unwrap().contains("again after the host answered"),
            "a timeout after the release exhausts by the same host rule that released it"
        );
    }

    #[test]
    fn timeout_storage_covers_the_declared_tree_independently_of_model_input_limits() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let mut source = resources();
        source[0].text = "Source evidence. ".repeat(10000);
        let work = Work::create(&session, &source, "large", context("large"), limits()).unwrap();
        let nodes = work.nodes().unwrap();
        let timeouts = InspectionAttempts {
            schema: Schema::V2,
            work_id: work.plan.id.clone(),
            entries: nodes
                .iter()
                .map(|node| {
                    (
                        node.id.clone(),
                        Attempt::Timeout {
                            request_revision: "a".repeat(64),
                            count: LEGACY_TIMEOUT_LIMIT,
                        },
                    )
                })
                .collect(),
        };
        let raw = encoded(&timeouts).unwrap();
        assert!(raw.len() > work.max_input_bytes);
        InspectionAttempts::decode(&raw, &work, &nodes).unwrap();
        let oversized = format!("{raw}{}", " ".repeat(storage_bound(&nodes).unwrap()));
        let error = InspectionAttempts::decode(&oversized, &work, &nodes)
            .err()
            .unwrap();
        assert!(error.to_string().contains("storage bound"));
    }

    #[test]
    fn timeouts_hold_their_exact_input_and_retry_preserves_semantic_holds() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = resources();
        let work =
            Work::create(&session, &source, "subject", context("subject"), limits()).unwrap();
        let request = work
            .prepare_inspection(root.path(), &source)
            .unwrap()
            .1
            .unwrap();
        let contract = "contract";
        let timed_out = || {
            AttemptUpdate::Failed(InvocationFailure::TimedOut {
                engine: lk_core::execution::AgentEngine::Codex,
                host: Some(crate::commands::work::state::HostEnd {
                    profile: "codex".into(),
                    at: jiff::Timestamp::now(),
                    probe_failures: 0,
                    rejudgments: 0,
                }),
            })
        };
        let (plan, held) = work
            .plan_inspection_attempt(root.path(), &source, &request, contract, timed_out())
            .unwrap();
        assert!(held.unwrap().contains("session timeout"));
        session.apply(plan).unwrap();
        let (plan, standing) = work
            .plan_inspection_attempt(root.path(), &source, &request, contract, timed_out())
            .unwrap();
        assert!(!plan.has_changes() && standing.unwrap().contains("session timeout"));
        assert!(
            work.load_inspection_hold(root.path(), &request, "different-contract")
                .unwrap()
                .is_some(),
            "the hold follows the exact input across contract changes"
        );
        let semantic = work
            .plan_inspection_action(
                root.path(),
                &source,
                &request,
                contract,
                "An explicit source decision is required.".into(),
            )
            .unwrap();
        session.apply(semantic).unwrap();
        let paid = read_optional(
            root.path(),
            &work_path(&work.plan.id, "inspection-actions.json").unwrap(),
        )
        .unwrap();
        let (retry, _) = work
            .plan_inspection_attempt(
                root.path(),
                &source,
                &request,
                contract,
                AttemptUpdate::Retry,
            )
            .unwrap();
        session.apply(retry).unwrap();
        assert_eq!(
            read_optional(
                root.path(),
                &work_path(&work.plan.id, "inspection-actions.json").unwrap()
            )
            .unwrap(),
            paid
        );
        assert_eq!(
            work.load_inspection_hold(root.path(), &request, contract)
                .unwrap()
                .as_deref(),
            Some("An explicit source decision is required.")
        );
        assert!(
            work.plan_inspection_attempt(
                root.path(),
                &source,
                &request,
                contract,
                AttemptUpdate::Retry
            )
            .is_err()
        );
        assert_eq!(work.progress(root.path(), &source).unwrap().completed, 0);
    }

    #[test]
    fn corrupt_timeout_records_refuse_without_becoming_an_empty_allowance() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let source = resources();
        let work =
            Work::create(&session, &source, "subject", context("subject"), limits()).unwrap();
        let request = work
            .prepare_inspection(root.path(), &source)
            .unwrap()
            .1
            .unwrap();
        let (plan, _) = work
            .plan_inspection_attempt(
                root.path(),
                &source,
                &request,
                "contract",
                AttemptUpdate::Failed(InvocationFailure::TimedOut {
                    engine: lk_core::execution::AgentEngine::Codex,
                    host: Some(crate::commands::work::state::HostEnd {
                        profile: "codex".into(),
                        at: jiff::Timestamp::now(),
                        probe_failures: 0,
                        rejudgments: 0,
                    }),
                }),
            )
            .unwrap();
        session.apply(plan).unwrap();
        let path = root.path().join(path(&work).unwrap());
        let raw = std::fs::read(&path).unwrap();
        for field in ["schema", "work_id", "failure", "node"] {
            let mut value: Value = serde_json::from_slice(&raw).unwrap();
            let node = request["node_id"].as_str().unwrap();
            match field {
                "schema" => value["schema"] = json!("unknown"),
                "work_id" => value["work_id"] = json!("f".repeat(64)),
                "failure" => value["entries"][node]["failure"]["kind"] = json!("unknown"),
                "node" => {
                    let entry = value["entries"]
                        .as_object_mut()
                        .unwrap()
                        .remove(node)
                        .unwrap();
                    value["entries"]["f".repeat(64)] = entry;
                }
                _ => unreachable!(),
            }
            let invalid = serde_json::to_vec(&value).unwrap();
            std::fs::write(&path, &invalid).unwrap();
            assert!(
                work.load_inspection_hold(root.path(), &request, "contract")
                    .is_err()
            );
            assert!(
                work.plan_inspection_attempt(
                    root.path(),
                    &source,
                    &request,
                    "contract",
                    AttemptUpdate::Retry
                )
                .is_err()
            );
            assert_eq!(std::fs::read(&path).unwrap(), invalid);
        }
    }
}
