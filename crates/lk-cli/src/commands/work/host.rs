//! Whether a request whose invocation ended without an answer is still held.
//!
//! An unanswered failure (an exit, a timeout or a missing result) cannot tell a host fault from
//! a request the host cannot serve, unless the host was refused as it would be for any request:
//! such a failure never counts against its request. Its hold therefore lasts only until the
//! host configuration that served it (its execution profile) answers a later request: that
//! answer shows the host serves requests, so the held request is retried once. Failing again
//! after that answer exhausts it until an explicit retry. While no answer comes, a run with no
//! admissible work releases the latest pending hold as the probe an operator would send; a
//! probe that fails again only renews its hold. A probe goes to the profile its stage routes to
//! now: when that is another profile and it answers, the requests the failed host held are
//! served there, so they are released too, and one that then fails is a first failure of the
//! host that served it. A hold recorded before its host was kept follows any answer of its
//! engine.

use std::collections::BTreeMap;
use std::path::Path;

use jiff::Timestamp;
use lk_core::execution::AgentEngine;
use miette::IntoDiagnostic;
use serde::{Deserialize, Serialize};

use super::state::{HostEnd, HostRefusal, InvocationFailure};

/// One target's hold record that does not read as its store writes it. It holds only that
/// target's request, named with the record, until an operator repairs or removes the record:
/// reading it as no hold would ask a request a model held, and failing the run would stop
/// every other target. Local I/O stays a fault.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::commands) struct DamagedHold {
    pub path: std::path::PathBuf,
    pub detail: String,
}

impl DamagedHold {
    pub fn report(path: &Path, error: impl std::fmt::Display) -> miette::Report {
        miette::Report::new(Self {
            path: path.to_path_buf(),
            detail: error.to_string(),
        })
    }

    /// The text of the hold record at `path` from the bytes read for it, which a store with a
    /// bound reads to at most one byte past `max_bytes`: bytes past that bound, or that are not
    /// UTF-8, are a record its store never writes.
    pub fn text(path: &Path, bytes: Vec<u8>, max_bytes: Option<usize>) -> miette::Result<String> {
        if max_bytes.is_some_and(|max_bytes| bytes.len() > max_bytes) {
            return Err(Self::report(path, "the record exceeds its storage bound"));
        }
        String::from_utf8(bytes).map_err(|_| Self::report(path, "the record is not UTF-8 text"))
    }

    /// The hold `error` reports, when it is a damaged hold record.
    pub fn reason(error: &miette::Report) -> Option<String> {
        error.downcast_ref::<Self>().map(ToString::to_string)
    }
}

/// The damaged hold records a retention pass kept rather than removed, each named with its path
/// and why it does not read as its store writes it. Removing one would decide what it held
/// from bytes no reader can trust, and failing the pass would keep every healthy record past
/// its retention, so each waits for an operator while the pass goes on.
#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::commands) struct DamagedRecords(Vec<DamagedHold>);

impl DamagedRecords {
    /// Keeps the record `error` reports as damaged; any other error passes on.
    pub fn keep(&mut self, error: miette::Report) -> miette::Result<()> {
        match error.downcast::<DamagedHold>() {
            Ok(damaged) => {
                self.0.push(damaged);
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    pub fn push(&mut self, damaged: DamagedHold) {
        self.0.push(damaged);
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = &DamagedHold> {
        self.0.iter()
    }
}

/// The text of the target's hold record at `relative`, or `None` while it is absent. An entry
/// there that is not a regular file (a directory, a link, a device), bytes past `max_bytes` and
/// bytes that are not UTF-8 are a record its store never writes (`DamagedHold`); anything else
/// fails only as I/O. The entry is judged before anything resolves through it and opened without
/// following a link. Its store must be a real directory in the vault, since a store reached
/// through an alias would let a retirement remove a file elsewhere under the record's name.
pub(in crate::commands) fn read_record(
    root: &Path,
    relative: &Path,
    max_bytes: Option<usize>,
) -> miette::Result<Option<String>> {
    use std::io::Read;

    let store = relative
        .parent()
        .filter(|store| !store.as_os_str().is_empty())
        .ok_or_else(|| miette::miette!("hold record {} has no store", relative.display()))?;
    let directory = lk_vault::page_path(root, store).into_diagnostic()?;
    match lk_core::fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            return Err(miette::miette!(
                "hold store {} must be a direct directory",
                store.display()
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).into_diagnostic(),
    }
    let absolute = root.join(relative);
    match lk_core::fs::symlink_metadata(&absolute) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            return Err(DamagedHold::report(
                relative,
                "the record is not a regular file",
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).into_diagnostic(),
    }
    let mut file = match lk_core::fs::open_regular_file(&absolute) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).into_diagnostic(),
    };
    let mut bytes = Vec::new();
    match max_bytes {
        Some(max_bytes) => file.take(max_bytes as u64 + 1).read_to_end(&mut bytes),
        None => file.read_to_end(&mut bytes),
    }
    .into_diagnostic()?;
    DamagedHold::text(relative, bytes, max_bytes).map(Some)
}

/// What the publication answering a hold record's request does with the record at its path.
pub(in crate::commands) enum Retirement {
    /// No record stands there.
    Absent,
    /// The record's exact text, which the publication removes as it stands: a hold keeps back
    /// calls, never a deterministic publication, so a record that does not decode as its store
    /// writes it is removed all the same.
    Remove(String),
    /// An entry the journal, which guards text, cannot remove (a directory, a link, bytes that
    /// are not UTF-8). It stays for an operator, holding only what its path names, and the
    /// publication goes on.
    Damaged,
}

/// How the publication answering its request retires the hold record at `path`.
pub(in crate::commands) fn retired_record(root: &Path, path: &Path) -> miette::Result<Retirement> {
    match read_record(root, path, None) {
        Ok(Some(raw)) => Ok(Retirement::Remove(raw)),
        Ok(None) => Ok(Retirement::Absent),
        Err(error) if DamagedHold::reason(&error).is_some() => Ok(Retirement::Damaged),
        Err(error) => Err(error),
    }
}

impl std::fmt::Display for DamagedHold {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "hold record {} cannot be read ({}); its request stays held until the record is repaired or removed",
            self.path.display(),
            self.detail
        )
    }
}

impl std::error::Error for DamagedHold {}
impl miette::Diagnostic for DamagedHold {}

const PATH: &str = ".lorekeeper/queue/host-answers.json";
const SCHEMA: &str = "host-answers-v1";
/// The ledger keeps an answer per engine, the latest answers of at most `MAX_PROFILES`
/// profiles and as many replaced profiles under fixed-length keys (about 100 bytes each), and
/// one probe, whose identity names at most a vault path. Whatever configurations share the
/// vault, that stays well inside this bound; a ledger beyond it is refused before it is
/// written, never left for later reads to reject.
const MAX_BYTES: usize = 65_536;
/// The profiles whose latest answer the ledger keeps, most recent first. Several
/// configurations may share one vault, so no run's configuration decides which to keep.
const MAX_PROFILES: usize = 256;

/// A profile name as the ledger keys it: a fixed-length digest, so the ledger's size never
/// depends on how long a configuration names its profiles.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub(in crate::commands) struct ProfileKey(String);

impl ProfileKey {
    pub(in crate::commands) fn from_profile(profile: &str) -> Self {
        Self(lk_core::rss_original::digest(profile.as_bytes()))
    }
}

impl TryFrom<String> for ProfileKey {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if lk_core::rss_original::is_valid_digest(&value) {
            Ok(Self(value))
        } else {
            Err("a host answer profile key must be a digest".into())
        }
    }
}

impl From<ProfileKey> for String {
    fn from(key: ProfileKey) -> Self {
        key.0
    }
}

/// The host a failure ended on, as the ledger compares it: its profile's key and the time.
fn host_key(host: Option<&HostEnd>) -> Option<(ProfileKey, Timestamp)> {
    host.map(|host| (ProfileKey::from_profile(&host.profile), host.at))
}

/// The host and time of the failure a probe released.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProbeHost {
    profile: ProfileKey,
    at: Timestamp,
}

/// The retained hold an unanswered failure created, named by the store that keeps it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "store", rename_all = "kebab-case", deny_unknown_fields)]
pub(in crate::commands) enum HoldIdentity {
    Inspection { work_id: String, node_id: String },
    Generation { task_id: String, cache_hash: String },
    Screening { task_id: String, cache_hash: String },
    Preparation { key: super::preparation::Key },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Probe {
    identity: HoldIdentity,
    /// `None` for a legacy hold that kept no engine, released by any answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    engine: Option<AgentEngine>,
    /// The host and time of the failure released, so a renewed failure is no longer the probe.
    host: Option<ProbeHost>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    schema: String,
    answers: BTreeMap<AgentEngine, Timestamp>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    profiles: BTreeMap<ProfileKey, Timestamp>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    replaced: BTreeMap<ProfileKey, Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    probe: Option<Probe>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    recovery_due: std::collections::BTreeSet<ProbeScope>,
}

/// The latest answer each host configuration and each engine gave, the one pending hold
/// released as a probe, and the drains whose next run owes recovery the first turn.
#[derive(Debug, Default)]
pub(in crate::commands) struct HostAnswers {
    answers: BTreeMap<AgentEngine, Timestamp>,
    profiles: BTreeMap<ProfileKey, Timestamp>,
    /// When another profile last answered a request each of these profiles held.
    replaced: BTreeMap<ProfileKey, Timestamp>,
    probe: Option<Probe>,
    #[cfg(unix)]
    recovery_due: std::collections::BTreeSet<ProbeScope>,
    /// When the ledger was read, which decides whether a hold held for diagnosis came due.
    now: Timestamp,
}

/// The hosts a run has invoked: the profiles it reached, and their engines for holds that
/// kept no profile.
#[cfg(unix)]
#[derive(Debug, Default)]
pub(in crate::commands) struct InvokedHosts {
    engines: std::collections::BTreeSet<AgentEngine>,
    profiles: std::collections::BTreeSet<ProfileKey>,
}

#[cfg(unix)]
impl InvokedHosts {
    pub(in crate::commands) fn insert(&mut self, engine: AgentEngine, profile: &str) {
        self.engines.insert(engine);
        self.profiles.insert(ProfileKey::from_profile(profile));
    }

    /// Counts the host a released probe's hold failed on as invoked once the probe is sent,
    /// whichever profile its stage routed to: that profile, else (a legacy hold that kept none)
    /// its engine.
    pub(in crate::commands) fn insert_probed(&mut self, hold: &PendingHold) {
        match host_key(hold.host.as_ref()) {
            Some((profile, _)) => {
                self.profiles.insert(profile);
            }
            None => self.engines.extend(hold.engine),
        }
    }

    /// Whether this run already invoked the host a hold failed on.
    pub(in crate::commands) fn reached(
        &self,
        engine: Option<AgentEngine>,
        host: Option<&HostEnd>,
    ) -> bool {
        self.reached_profile(engine, host_key(host).map(|(key, _)| key).as_ref())
    }

    /// Whether this run already invoked the host of `profile`, else of `engine`, else (a
    /// legacy hold that kept neither) any host.
    pub(in crate::commands) fn reached_profile(
        &self,
        engine: Option<AgentEngine>,
        profile: Option<&ProfileKey>,
    ) -> bool {
        match (profile, engine) {
            (Some(profile), _) => self.profiles.contains(profile),
            (None, Some(engine)) => self.engines.contains(&engine),
            (None, None) => !self.engines.is_empty(),
        }
    }
}

/// What a retained invocation failure means for its request now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::commands) enum Standing {
    /// The engine answered after the failure, or the hold is this run's probe.
    Released,
    /// No answer yet shows the host serves requests; the request is retried once one does.
    AwaitingAnswer,
    /// The host answered and the request failed again, or the host answered it unusably or
    /// declined it.
    NeedsDiagnosis { repeated: bool },
}

impl Standing {
    /// The hold reason a report names, or `None` once the request may be sent again.
    pub(in crate::commands) fn reason(
        self,
        failure: &InvocationFailure,
        retry: &str,
    ) -> Option<String> {
        match self {
            Self::Released => None,
            Self::AwaitingAnswer => Some(format!(
                "{failure}; retried automatically once the {} host answers another request{}; {retry} retries it now",
                failure
                    .host()
                    .map_or(failure.engine().as_str(), |host| host.profile.as_str()),
                next_probe(failure.host()).map_or_else(String::new, |next| format!(
                    ", or probed again no earlier than {next} after {} failed probe(s)",
                    failure.host().map_or(0, |host| host.probe_failures)
                ))
            )),
            Self::NeedsDiagnosis { repeated: true } => Some(format!(
                "{failure} again after the host answered; asked again automatically after {}, or diagnose the request, then use {retry}",
                next_rejudgment(failure.host())
            )),
            Self::NeedsDiagnosis { repeated: false } => Some(format!(
                "{failure}; asked again automatically after {}; {retry} asks it now",
                next_rejudgment(failure.host())
            )),
        }
    }
}

/// How long a hold whose last `probe_failures` consecutive probes ended without an answer
/// waits before it may be probed again: five minutes, doubling per further failed probe, at
/// most a day. A request whose wrapper always fails after the provider served it would
/// otherwise spend one call every scheduled run, indefinitely. There is no terminal cutoff: an
/// outage of several days must not exhaust holds that only await their host.
pub(in crate::commands) fn probe_backoff(probe_failures: u32) -> jiff::SignedDuration {
    const FIRST_MINUTES: i64 = 5;
    const MAX_MINUTES: i64 = 24 * 60;
    let doublings = probe_failures.saturating_sub(1).min(16);
    jiff::SignedDuration::from_mins((FIRST_MINUTES << doublings).min(MAX_MINUTES))
}

/// When a request held for diagnosis after failing on `host` is asked again. A hold that kept
/// no host is due at once, as such a legacy hold follows any answer.
pub(in crate::commands) fn next_rejudgment(host: Option<&HostEnd>) -> Timestamp {
    host.map_or(Timestamp::MIN, |host| {
        super::rejudgment::due(host.at, host.rejudgments)
    })
}

/// When a hold that failed on `host` may next be probed, if a failed probe spaced it.
pub(in crate::commands) fn next_probe(host: Option<&HostEnd>) -> Option<Timestamp> {
    host.filter(|host| host.probe_failures > 0)
        .and_then(|host| host.at.checked_add(probe_backoff(host.probe_failures)).ok())
}

/// What a pending hold's request belongs to, which decides whether a probe can still reach it.
#[cfg(unix)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::commands) enum HoldScope {
    /// A current queue task.
    Queue { task_id: String, cache_hash: String },
    /// An audit subject at the revision the held request read.
    Audit {
        path: String,
        subject_revision: String,
    },
}

#[cfg(unix)]
impl HoldScope {
    /// The drain that reaches this hold.
    pub(in crate::commands) fn drain(&self) -> ProbeScope {
        match self {
            Self::Queue { .. } => ProbeScope::Queue,
            Self::Audit { .. } => ProbeScope::Audit,
        }
    }

    /// Whether the held request still applies. `queue` is the pending queue one probe
    /// selection loaded, read at most once for all of its holds.
    fn is_current(
        &self,
        root: &Path,
        queue: &mut Option<crate::commands::queue::PendingTasks>,
        read: &lk_vault::ReadControl,
    ) -> miette::Result<bool> {
        read.check().into_diagnostic()?;
        match self {
            Self::Queue {
                task_id,
                cache_hash,
            } => {
                let pending = match queue {
                    Some(pending) => pending,
                    None => queue.insert(crate::commands::queue::PendingTasks::load_controlled(
                        root, read,
                    )?),
                };
                match pending.current_controlled(root, task_id, read) {
                    Ok(task) => Ok(task.cache_hash == *cache_hash),
                    Err(error)
                        if error
                            .downcast_ref::<crate::commands::queue::TaskNotCurrent>()
                            .is_some() =>
                    {
                        Ok(false)
                    }
                    Err(error) => Err(error),
                }
            }
            Self::Audit {
                path,
                subject_revision,
            } => {
                let absolute = lk_vault::page_path(root, Path::new(path)).into_diagnostic()?;
                match std::fs::read_to_string(absolute) {
                    Ok(text) => Ok(lk_core::concept::file_revision(&text) == *subject_revision),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
                    Err(error) => Err(error).into_diagnostic(),
                }
            }
        }
    }
}

/// Which pending holds an operation can probe: the queue drain reaches queue tasks, the
/// knowledge audit reaches audit subjects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(in crate::commands) enum ProbeScope {
    Queue,
    Audit,
}

/// A pending hold that a probe may release.
#[cfg(unix)]
#[derive(Clone, Debug)]
pub(in crate::commands) struct PendingHold {
    pub identity: HoldIdentity,
    /// The engine that failed; `None` for a legacy timeout that kept none.
    pub engine: Option<AgentEngine>,
    pub scope: HoldScope,
    /// The host that ended the failed request, if it was recorded.
    pub host: Option<HostEnd>,
    pub refusal: Option<HostRefusal>,
    pub request: HeldRequest,
}

/// The request a pending hold keeps back, as its drain prepares requests: a probe's turn is
/// spent only on this request.
#[cfg(unix)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::commands) enum HeldRequest {
    /// An inspection or reduction of a Work.
    Node { work_id: String, node_id: String },
    /// A Work's bounded finalizer: a queue result or an audit assessment. Every changed
    /// observation of that Work supersedes its hold (`plan_supersede`), so a standing hold read
    /// the Work's current completion and the Work names the request.
    Finalization { work_id: String },
    /// A queue task's selected whole-input result.
    Selected,
    /// A queue task's candidate screening packet.
    Screening,
    /// A queue task's extraction discovery.
    Discovery,
    /// A queue task's whole-input section.
    Section,
    /// An audit subject's discovery, screening or whole assessment, sent at that stage.
    Subject {
        stage: lk_core::execution::ExecutionStage,
    },
}

#[cfg(unix)]
impl PendingHold {
    /// Whether `other` is this hold as one capture of the pending holds listed it: the same
    /// held input, failed when the same host ended. A renewed failure is a different hold.
    pub(in crate::commands) fn is_same_hold(&self, other: &Self) -> bool {
        self.identity == other.identity
            && self.host.as_ref().map(|host| host.at) == other.host.as_ref().map(|host| host.at)
    }
}

impl HostAnswers {
    pub(in crate::commands) fn load(root: &Path) -> miette::Result<Self> {
        let path = lk_vault::page_path(root, Path::new(PATH)).into_diagnostic()?;
        let raw = match lk_core::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
                std::fs::read(&path).into_diagnostic()?
            }
            Ok(_) => {
                return Err(miette::miette!(
                    "host answers must be a direct regular file"
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self {
                    now: Timestamp::now(),
                    ..Self::default()
                });
            }
            Err(error) => return Err(error).into_diagnostic(),
        };
        if raw.len() > MAX_BYTES {
            return Err(miette::miette!("host answers exceed their storage bound"));
        }
        let value = lk_core::json::decode_object(&raw).into_diagnostic()?;
        let stored: Stored = serde_json::from_value(value)
            .map_err(|_| miette::miette!("invalid host answer fields"))?;
        if stored.schema != SCHEMA {
            return Err(miette::miette!("invalid host answer schema"));
        }
        Ok(Self {
            answers: stored.answers,
            profiles: stored.profiles,
            replaced: stored.replaced,
            probe: stored.probe,
            #[cfg(unix)]
            recovery_due: stored.recovery_due,
            now: Timestamp::now(),
        })
    }

    /// Whether any engine answered since answers were recorded, which releases a hold that
    /// kept neither its engine nor its time.
    pub(in crate::commands) fn has_answer(&self) -> bool {
        !self.answers.is_empty()
    }

    /// Whether the host a failure was recorded on answered after it ended; a failure that kept
    /// no host follows any answer of its engine, and a legacy one that kept no engine follows
    /// any answer. Admission, exhaustion and probing all match hosts through this.
    fn answered_since(
        &self,
        engine: Option<AgentEngine>,
        host: Option<(ProfileKey, Timestamp)>,
    ) -> bool {
        match (host, engine) {
            (Some((profile, at)), _) => self
                .profiles
                .get(&profile)
                .is_some_and(|answered| *answered > at),
            (None, Some(engine)) => self.answers.contains_key(&engine),
            (None, None) => self.has_answer(),
        }
    }

    /// Whether another profile answered a request held on the host a failure was recorded on,
    /// after that failure: its peers go where that request went.
    fn served_elsewhere_since(&self, host: Option<(ProfileKey, Timestamp)>) -> bool {
        host.is_some_and(|(profile, at)| {
            self.replaced
                .get(&profile)
                .is_some_and(|answered| *answered > at)
        })
    }

    /// Whether a failure on `host` holds its request no longer: its host answered since, or
    /// another profile answered a request that host held.
    #[cfg(unix)]
    fn is_released(
        &self,
        engine: Option<AgentEngine>,
        host: Option<(ProfileKey, Timestamp)>,
    ) -> bool {
        self.answered_since(engine, host.clone()) || self.served_elsewhere_since(host)
    }

    /// Whether `identity`, failed at `failed_at`, is the vault's released probe.
    pub(in crate::commands) fn is_probe(
        &self,
        identity: &HoldIdentity,
        failed_at: Option<Timestamp>,
    ) -> bool {
        self.probe.as_ref().is_some_and(|probe| {
            probe.identity == *identity && probe.host.as_ref().map(|host| host.at) == failed_at
        })
    }

    /// Whether a legacy timeout hold, which kept neither engine nor time, still holds: no host
    /// has answered and it is not the released probe.
    pub(in crate::commands) fn holds_legacy(&self, identity: &HoldIdentity) -> bool {
        !self.answered_since(None, None) && !self.is_probe(identity, None)
    }

    pub(in crate::commands) fn standing(
        &self,
        identity: &HoldIdentity,
        failure: &InvocationFailure,
        exhausted: bool,
    ) -> Standing {
        if !failure.is_unanswered() || exhausted {
            return if self.now >= next_rejudgment(failure.host()) {
                Standing::Released
            } else {
                Standing::NeedsDiagnosis {
                    repeated: exhausted,
                }
            };
        }
        if self.is_probe(identity, failure.host().map(|host| host.at))
            || self.answered_since(Some(failure.engine()), host_key(failure.host()))
            || self.served_elsewhere_since(host_key(failure.host()))
        {
            Standing::Released
        } else {
            Standing::AwaitingAnswer
        }
    }

    /// Settles a new failure of a request against its `prior` hold and returns whether it
    /// exhausts the request: an unanswered failure after an answer of the prior hold's host
    /// released it. A failure while the prior hold still awaited an answer was its probe: it
    /// renews the hold, and `failure` records one more consecutive probe failure, which spaces
    /// the next probe (`probe_backoff`). A prior hold for diagnosis was asked again once its
    /// re-judgment came due: a failure that needs diagnosis again (unusable, or unanswered after
    /// an exhausted hold) records one more re-judgment, which spaces the next one. A prior hold
    /// released because another profile served its peers says nothing about the host that failed
    /// now, so that failure is a first one. A host-wide failure
    /// neither exhausts a request nor counts as an earlier failure of it.
    #[cfg(unix)]
    pub(in crate::commands) fn settle(
        &self,
        failure: &mut InvocationFailure,
        prior: Option<(&InvocationFailure, bool)>,
    ) -> bool {
        let Some((prior, prior_exhausted)) = prior else {
            return false;
        };
        if !prior.is_unanswered() || prior_exhausted {
            let exhausted = prior_exhausted && failure.is_unanswered() && !failure.is_host_wide();
            if (exhausted || !failure.is_unanswered())
                && let Some(host) = failure.host_mut()
            {
                host.rejudgments = prior
                    .host()
                    .map_or(0, |host| host.rejudgments)
                    .saturating_add(1);
            }
            return exhausted;
        }
        let released = self.answered_since(Some(prior.engine()), host_key(prior.host()));
        if !released && self.served_elsewhere_since(host_key(prior.host()))
            || released && prior.is_host_wide()
        {
            return false;
        }
        self.settle_renewal(failure, released, prior.host())
    }

    /// [`Self::settle`] after a legacy timeout hold, which kept neither engine nor time and
    /// is released by any answer.
    #[cfg(unix)]
    pub(in crate::commands) fn settle_legacy(&self, failure: &mut InvocationFailure) -> bool {
        let released = self.answered_since(None, None);
        self.settle_renewal(failure, released, None)
    }

    #[cfg(unix)]
    fn settle_renewal(
        &self,
        failure: &mut InvocationFailure,
        released: bool,
        prior: Option<&HostEnd>,
    ) -> bool {
        if !failure.is_unanswered() {
            return false;
        }
        if released {
            return !failure.is_host_wide();
        }
        let renewed = prior
            .map_or(0, |host| host.probe_failures)
            .saturating_add(1);
        if let Some(host) = failure.host_mut() {
            host.probe_failures = renewed;
        }
        false
    }

    /// The pending hold an earlier run released as this vault's probe, while it still stands
    /// released: the same request, failed at the same time (neither settled nor renewed since),
    /// whose host has not answered since. That run may have ended before sending it, so this
    /// run takes it as its drain's released probe; without such a hold the ledger's probe is
    /// stale.
    #[cfg(unix)]
    pub(in crate::commands) fn inherited_probe(
        &self,
        holds: Vec<PendingHold>,
    ) -> Option<PendingHold> {
        holds.into_iter().find(|hold| {
            self.is_probe(&hold.identity, hold.host.as_ref().map(|host| host.at))
                && !self.is_released(hold.engine, host_key(hold.host.as_ref()))
        })
    }

    /// Whether the ledger names a released probe.
    #[cfg(unix)]
    pub(in crate::commands) fn has_probe(&self) -> bool {
        self.probe.is_some()
    }

    /// The pending holds a probe may release for `scope`, latest failure first: their
    /// request is still current, their probe backoff has elapsed by `now`, their host has
    /// not answered since, and this run has not yet
    /// invoked that host.
    #[cfg(unix)]
    pub(in crate::commands) fn probe_candidates(
        &self,
        root: &Path,
        scope: ProbeScope,
        invoked: &InvokedHosts,
        holds: Vec<PendingHold>,
        read: &lk_vault::ReadControl,
        now: Timestamp,
    ) -> miette::Result<Vec<PendingHold>> {
        let mut candidates = Vec::new();
        let mut queue = None;
        for hold in holds {
            let reachable = matches!(
                (&hold.scope, scope),
                (HoldScope::Queue { .. }, ProbeScope::Queue)
                    | (HoldScope::Audit { .. }, ProbeScope::Audit)
            );
            if reachable
                && !invoked.reached(hold.engine, hold.host.as_ref())
                && !self.is_released(hold.engine, host_key(hold.host.as_ref()))
                && next_probe(hold.host.as_ref()).is_none_or(|next| next <= now)
                && hold.scope.is_current(root, &mut queue, read)?
            {
                candidates.push(hold);
            }
        }
        candidates.sort_by(|left, right| {
            let failed_at = |hold: &PendingHold| hold.host.as_ref().map(|host| host.at);
            failed_at(right).cmp(&failed_at(left)).then_with(|| {
                serde_json::to_string(&left.identity)
                    .ok()
                    .cmp(&serde_json::to_string(&right.identity).ok())
            })
        });
        Ok(candidates)
    }

    #[cfg(unix)]
    fn store(&self, root: &Path) -> miette::Result<()> {
        let path = lk_vault::writable_page_path(root, Path::new(PATH)).into_diagnostic()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).into_diagnostic()?;
        }
        let raw = serde_json::to_vec(&Stored {
            schema: SCHEMA.into(),
            answers: self.answers.clone(),
            profiles: self.profiles.clone(),
            replaced: self.replaced.clone(),
            probe: self.probe.clone(),
            recovery_due: self.recovery_due.clone(),
        })
        .into_diagnostic()?;
        if raw.len() > MAX_BYTES {
            return Err(miette::miette!(
                "host answers for {} profiles exceed their storage bound",
                self.profiles.len()
            ));
        }
        lk_core::fs::write_atomic(&path, &raw, None).into_diagnostic()
    }
}

/// The entries of one hold store. A probe scans without holding the vault, so a store or
/// entry an explicit retry or retention removed meanwhile is simply gone.
#[cfg(unix)]
pub(in crate::commands) fn store_entries(
    root: &Path,
    directory: &Path,
) -> miette::Result<Vec<std::path::PathBuf>> {
    let absolute = lk_vault::page_path(root, directory).into_diagnostic()?;
    let gone = |error: &std::io::Error| error.kind() == std::io::ErrorKind::NotFound;
    match lk_core::fs::symlink_metadata(&absolute) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => {
            return Err(miette::miette!(
                "hold store {} must be a direct directory",
                directory.display()
            ));
        }
        Err(error) if gone(&error) => return Ok(Vec::new()),
        Err(error) => return Err(error).into_diagnostic(),
    }
    let entries = match std::fs::read_dir(&absolute) {
        Ok(entries) => entries,
        Err(error) if gone(&error) => return Ok(Vec::new()),
        Err(error) => return Err(error).into_diagnostic(),
    };
    let mut paths = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => paths.push(directory.join(entry.file_name())),
            Err(error) if gone(&error) => {}
            Err(error) => return Err(error).into_diagnostic(),
        }
    }
    Ok(paths)
}

/// Plans the removal of the finalizer hold that a changed observation of `work` supersedes:
/// the queue task's generation receipt or the audit subject's bounded assessment attempt bound
/// to this Work, whose request read a completion the Work has moved past (a reduction replaced
/// the frontier it read), so no route sends it again and a probe never releases it. A hold
/// another configuration's Work, or a whole assessment, left stays.
#[cfg(unix)]
pub(in crate::commands) fn plan_supersede(
    root: &Path,
    work: &super::Work,
    plan: &mut lk_vault::MutationPlan,
) -> miette::Result<()> {
    match serde_json::from_value(work.context["subject"].clone()).into_diagnostic()? {
        super::Subject::Queue {
            task_id,
            cache_hash,
            ..
        } => super::generation::rejection::plan_supersede(
            root,
            &task_id,
            &cache_hash,
            &work.plan.id,
            plan,
        ),
        super::Subject::Audit { path, .. } => {
            super::preparation::plan_supersede(root, &path, &work.plan.id, plan)
        }
    }
}

/// How many answerless calls take a host configuration to be out. A run that meets them
/// consecutively sends that configuration no further call and defers its work; requests it holds
/// between runs are reported as an outage. One failure is usually its own request's and is held
/// or replanned while the run continues; a repeat points at a fault shared by every request,
/// which further calls would only spend.
#[cfg(unix)]
pub(in crate::commands) const HOST_FAILURE_LIMIT: usize = 2;

/// A host configuration that has answered nothing since requests began failing on it: a retired
/// model, an expired login, an exhausted plan. What an operator repairs is the host, not the
/// requests.
#[cfg(unix)]
#[derive(Debug, Serialize)]
pub(in crate::commands) struct Outage {
    pub profile: String,
    /// The host's last answer, if the vault recorded one.
    pub answered_at: Option<Timestamp>,
    /// Why the host refused the request that failed last, if it did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refusal: Option<HostRefusal>,
    /// When the host first refused a request as it would any other: one such failure is an
    /// outage.
    #[serde(skip)]
    refused_at: Option<Timestamp>,
    /// When each request it holds last failed, oldest first.
    #[serde(rename = "failed_at")]
    pub failures: Vec<Timestamp>,
}

#[cfg(unix)]
impl Outage {
    /// Whether this outage already stood before `moment`.
    pub(in crate::commands) fn stood_before(&self, moment: Timestamp) -> bool {
        self.refused_at.is_some_and(|at| at < moment)
            || self.failures.iter().filter(|at| **at < moment).count() >= HOST_FAILURE_LIMIT
    }

    /// The outage as an operator reads it, in the vault's `zone`.
    pub(in crate::commands) fn summary(&self, zone: &jiff::tz::TimeZone) -> String {
        let since = self.answered_at.map_or_else(
            || "has never answered".to_owned(),
            |at| {
                format!(
                    "has not answered since {}",
                    at.to_zoned_datetime(zone.clone()).strftime("%F %H:%M")
                )
            },
        );
        let refusal = self
            .refusal
            .map_or_else(String::new, |refusal| format!(" · {refusal}"));
        format!(
            "{} {since}{refusal} · {} request(s) held",
            self.profile,
            self.failures.len()
        )
    }
}

/// The host configurations out now, by profile: no answer has released the requests each holds,
/// which are at least `HOST_FAILURE_LIMIT` or include one the host refused as it would any other.
#[cfg(unix)]
pub(in crate::commands) fn outages(root: &Path) -> miette::Result<Vec<Outage>> {
    let answers = HostAnswers::load(root)?;
    let mut failures = BTreeMap::<String, Vec<(Timestamp, Option<HostRefusal>)>>::new();
    for hold in pending_holds(root)? {
        if let Some(host) = &hold.host
            && !answers.is_released(hold.engine, host_key(Some(host)))
        {
            failures
                .entry(host.profile.clone())
                .or_default()
                .push((host.at, hold.refusal));
        }
    }
    Ok(failures
        .into_iter()
        .filter_map(|(profile, mut failures)| {
            failures.sort_by_key(|(at, _)| *at);
            let refused_at = failures
                .iter()
                .find(|(_, refusal)| refusal.is_some_and(HostRefusal::covers_every_request))
                .map(|(at, _)| *at);
            (refused_at.is_some() || failures.len() >= HOST_FAILURE_LIMIT).then(|| Outage {
                answered_at: answers
                    .profiles
                    .get(&ProfileKey::from_profile(&profile))
                    .copied(),
                profile,
                refusal: failures.last().and_then(|(_, refusal)| *refusal),
                refused_at,
                failures: failures.into_iter().map(|(at, _)| at).collect(),
            })
        })
        .collect())
}

/// Every pending unanswered hold of every store, for choosing a probe.
#[cfg(unix)]
pub(in crate::commands) fn pending_holds(root: &Path) -> miette::Result<Vec<PendingHold>> {
    let mut holds = super::state::pending_inspection_holds(root)?;
    holds.extend(super::generation::rejection::pending_holds(root)?);
    holds.extend(super::selection::rejection::pending_holds(root)?);
    holds.extend(super::preparation::pending_holds(root)?);
    Ok(holds)
}

/// Records that the host configuration `profile` of `engine` answered a request when it
/// ended at `answered_at`. `replaced` is the profile that request was held on when that is
/// another one: the answer also releases its peers. Only a later answer advances a record, and
/// the ledger keeps the latest `MAX_PROFILES` of each kind, so renamed or removed profiles age
/// out without any configuration deciding for another sharing the vault. Runs hold the
/// workflow lease while they invoke hosts, so these writes do not race.
#[cfg(unix)]
pub(in crate::commands) fn record_answer(
    root: &Path,
    engine: AgentEngine,
    profile: &str,
    replaced: Option<&str>,
    answered_at: Timestamp,
) -> miette::Result<()> {
    fn advance<K: Ord>(answers: &mut BTreeMap<K, Timestamp>, key: K, at: Timestamp) -> bool {
        if answers.get(&key).is_some_and(|answered| *answered >= at) {
            return false;
        }
        answers.insert(key, at);
        true
    }
    fn advance_profile(
        answers: &mut BTreeMap<ProfileKey, Timestamp>,
        profile: &str,
        at: Timestamp,
    ) -> bool {
        let advanced = advance(answers, ProfileKey::from_profile(profile), at);
        while answers.len() > MAX_PROFILES {
            let oldest = answers
                .iter()
                .min_by_key(|(key, answered)| (**answered, (*key).clone()))
                .map(|(key, _)| key.clone())
                .expect("profiles beyond the bound");
            answers.remove(&oldest);
        }
        advanced
    }
    let mut answers = HostAnswers::load(root)?;
    let mut advanced = advance(&mut answers.answers, engine, answered_at);
    advanced |= advance_profile(&mut answers.profiles, profile, answered_at);
    if let Some(replaced) = replaced.filter(|replaced| *replaced != profile) {
        advanced |= advance_profile(&mut answers.replaced, replaced, answered_at);
    }
    if advanced {
        answers.store(root)?;
    }
    Ok(())
}

/// Records whether the next run of `scope`'s drain owes recovery its first turn: a run that
/// gave its turn to ordinary work while probe candidates waited owes it; a release pays it.
/// Alternating keeps either from taking every turn, even at one call per run.
#[cfg(unix)]
pub(in crate::commands) fn record_recovery_due(
    root: &Path,
    scope: ProbeScope,
    due: bool,
) -> miette::Result<()> {
    let mut answers = HostAnswers::load(root)?;
    let changed = if due {
        answers.recovery_due.insert(scope)
    } else {
        answers.recovery_due.remove(&scope)
    };
    if changed {
        answers.store(root)?;
    }
    Ok(())
}

impl HostAnswers {
    /// Whether `scope`'s drain owes recovery its first turn in this run.
    #[cfg(unix)]
    pub(in crate::commands) fn is_recovery_due(&self, scope: ProbeScope) -> bool {
        self.recovery_due.contains(&scope)
    }
}

/// Releases `hold` as this vault's probe, replacing any earlier probe, or withdraws the
/// probe when `hold` is `None`.
#[cfg(unix)]
pub(in crate::commands) fn record_probe(
    root: &Path,
    hold: Option<&PendingHold>,
) -> miette::Result<()> {
    let mut answers = HostAnswers::load(root)?;
    let probe = hold.map(|hold| Probe {
        identity: hold.identity.clone(),
        engine: hold.engine,
        host: hold.host.as_ref().map(|host| ProbeHost {
            profile: ProfileKey::from_profile(&host.profile),
            at: host.at,
        }),
    });
    if answers.probe == probe {
        return Ok(());
    }
    answers.probe = probe;
    answers.store(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: i64) -> Option<Timestamp> {
        Some(Timestamp::from_second(seconds).unwrap())
    }

    fn host(profile: &str, seconds: i64) -> Option<HostEnd> {
        Some(HostEnd {
            profile: profile.into(),
            at: at(seconds).unwrap(),
            probe_failures: 0,
            rejudgments: 0,
        })
    }

    fn exited(host: Option<HostEnd>) -> InvocationFailure {
        InvocationFailure::Exited {
            engine: AgentEngine::Codex,
            code: 1,
            host,
        }
    }

    fn identity() -> HoldIdentity {
        HoldIdentity::Generation {
            task_id: "task".into(),
            cache_hash: "a".repeat(32),
        }
    }

    #[test]
    fn an_unanswered_hold_waits_for_a_later_answer_of_its_own_host() {
        let mut answers = HostAnswers::default();
        let failed = exited(host("synthesis", 10));
        let standing = |answers: &HostAnswers| answers.standing(&identity(), &failed, false);
        assert_eq!(standing(&answers), Standing::AwaitingAnswer);
        answers.answers.insert(AgentEngine::Codex, at(20).unwrap());
        answers
            .profiles
            .insert(ProfileKey::from_profile("inspection"), at(20).unwrap());
        assert_eq!(
            standing(&answers),
            Standing::AwaitingAnswer,
            "another profile of the same engine is another host"
        );
        answers
            .profiles
            .insert(ProfileKey::from_profile("synthesis"), at(10).unwrap());
        assert_eq!(standing(&answers), Standing::AwaitingAnswer);
        answers
            .profiles
            .insert(ProfileKey::from_profile("synthesis"), at(11).unwrap());
        assert_eq!(standing(&answers), Standing::Released);
        assert!(
            Standing::AwaitingAnswer
                .reason(&failed, "retry")
                .unwrap()
                .contains("once the synthesis host answers")
        );
        assert_eq!(
            answers.standing(&identity(), &exited(None), false),
            Standing::Released,
            "a hold that kept no host follows any answer of its engine"
        );
        assert_eq!(
            answers.standing(&identity(), &failed, true),
            Standing::NeedsDiagnosis { repeated: true }
        );
        let unusable = InvocationFailure::InvalidResponse {
            engine: AgentEngine::Codex,
            revision: "a".repeat(64),
            bytes: 2,
            host: host("synthesis", 10),
        };
        assert_eq!(
            answers.standing(&identity(), &unusable, false),
            Standing::NeedsDiagnosis { repeated: false }
        );
    }

    #[cfg(unix)]
    #[test]
    fn another_profile_that_answers_a_held_request_releases_its_peers_without_exhausting_them() {
        let root = tempfile::tempdir().unwrap();
        let held = exited(host("retired", 10));
        record_answer(
            root.path(),
            AgentEngine::ClaudeCode,
            "current",
            None,
            at(20).unwrap(),
        )
        .unwrap();
        let answers = HostAnswers::load(root.path()).unwrap();
        assert_eq!(
            answers.standing(&identity(), &held, false),
            Standing::AwaitingAnswer,
            "an answer to a request the retired profile never held says nothing about its own"
        );
        record_answer(
            root.path(),
            AgentEngine::ClaudeCode,
            "current",
            Some("retired"),
            at(30).unwrap(),
        )
        .unwrap();
        let answers = HostAnswers::load(root.path()).unwrap();
        assert_eq!(
            answers.standing(&identity(), &held, false),
            Standing::Released
        );
        assert_eq!(
            answers.standing(&identity(), &exited(host("retired", 40)), false),
            Standing::AwaitingAnswer,
            "a later failure of the retired profile is held again"
        );
        let mut moved = exited(host("current", 50));
        assert!(!answers.settle(&mut moved, Some((&held, false))));
        assert_eq!(
            moved.host().unwrap().probe_failures,
            0,
            "its first failure on the current profile was no probe"
        );
        assert_eq!(
            answers.standing(&identity(), &moved, false),
            Standing::AwaitingAnswer
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_hold_for_diagnosis_is_asked_again_once_due_and_held_longer_each_time() {
        const DAY: i64 = 86_400;
        let unusable = |seconds| InvocationFailure::InvalidResponse {
            engine: AgentEngine::Codex,
            revision: "a".repeat(64),
            bytes: 2,
            host: host("synthesis", seconds),
        };
        let answers = |now| HostAnswers {
            now: at(now).unwrap(),
            ..HostAnswers::default()
        };
        let held = Standing::NeedsDiagnosis { repeated: false };
        let first = unusable(10);
        assert_eq!(
            answers(10 + DAY - 1).standing(&identity(), &first, false),
            held
        );
        assert_eq!(
            answers(10 + DAY).standing(&identity(), &first, false),
            Standing::Released
        );
        assert!(
            held.reason(&first, "retry")
                .unwrap()
                .contains("asked again automatically after 1970-01-02T00:00:10Z")
        );
        let mut again = unusable(10 + DAY);
        assert!(!answers(10 + DAY).settle(&mut again, Some((&first, false))));
        assert_eq!(again.host().unwrap().rejudgments, 1);
        assert_eq!(
            answers(10 + 3 * DAY - 1).standing(&identity(), &again, false),
            held
        );
        assert_eq!(
            answers(10 + 3 * DAY).standing(&identity(), &again, false),
            Standing::Released
        );

        let exhausted = exited(host("synthesis", 10));
        assert_eq!(
            answers(10 + DAY).standing(&identity(), &exhausted, true),
            Standing::Released
        );
        let mut repeat = exited(host("synthesis", 10 + DAY));
        assert!(
            answers(10 + DAY).settle(&mut repeat, Some((&exhausted, true))),
            "failing unanswered again after its re-judgment exhausts it again"
        );
        assert_eq!(repeat.host().unwrap().rejudgments, 1);
    }

    #[cfg(unix)]
    #[test]
    fn only_a_failure_after_an_answered_release_exhausts_and_a_probe_renews() {
        let mut answers = HostAnswers::default();
        let prior = exited(host("synthesis", 10));
        let repeat = exited(host("synthesis", 40));
        assert!(!answers.settle(&mut repeat.clone(), None));
        assert!(!answers.settle(&mut repeat.clone(), Some((&prior, false))));
        answers.probe = Some(Probe {
            identity: identity(),
            engine: Some(AgentEngine::Codex),
            host: Some(ProbeHost {
                profile: ProfileKey::from_profile("synthesis"),
                at: at(10).unwrap(),
            }),
        });
        let pending = |seconds| {
            vec![PendingHold {
                identity: identity(),
                engine: Some(AgentEngine::Codex),
                scope: HoldScope::Audit {
                    path: "wiki/concepts/subject.md".into(),
                    subject_revision: "0".repeat(32),
                },
                host: host("synthesis", seconds),
                refusal: None,
                request: HeldRequest::Finalization {
                    work_id: "w".repeat(64),
                },
            }]
        };
        assert_eq!(
            answers
                .inherited_probe(pending(10))
                .map(|hold| hold.identity),
            Some(identity()),
            "an unanswered released probe carries into the next run"
        );
        assert!(
            answers.inherited_probe(pending(30)).is_none(),
            "a renewed hold no longer carries its old release"
        );
        assert_eq!(
            answers.standing(&identity(), &prior, false),
            Standing::Released
        );
        assert_eq!(
            answers.standing(&identity(), &exited(host("synthesis", 30)), false),
            Standing::AwaitingAnswer,
            "a renewed failure is no longer the probe"
        );
        assert!(!answers.settle(&mut repeat.clone(), Some((&prior, false))));
        answers
            .profiles
            .insert(ProfileKey::from_profile("inspection"), at(20).unwrap());
        assert!(
            !answers.settle(&mut repeat.clone(), Some((&prior, false))),
            "another host's answer released nothing"
        );
        answers
            .profiles
            .insert(ProfileKey::from_profile("synthesis"), at(20).unwrap());
        assert!(
            answers.inherited_probe(pending(10)).is_none(),
            "an answer of the probe's host settles it"
        );
        assert!(answers.settle(&mut repeat.clone(), Some((&prior, false))));
        assert!(!answers.settle(
            &mut repeat.clone(),
            Some((&exited(host("synthesis", 30)), false))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn each_failed_probe_doubles_the_wait_before_the_next_from_five_minutes_to_a_day() {
        let minutes = |failures| probe_backoff(failures).as_mins();
        assert_eq!(
            [1, 2, 3, 4, 9, 64, u32::MAX].map(minutes),
            [5, 10, 20, 40, 1_280, 1_440, 1_440]
        );
        let answers = HostAnswers::default();
        let mut first = exited(host("synthesis", 10));
        assert!(!answers.settle(&mut first, None));
        assert_eq!(
            first.host().unwrap().probe_failures,
            0,
            "no probe preceded it"
        );
        let mut probed = exited(host("synthesis", 400));
        assert!(!answers.settle(&mut probed, Some((&first, false))));
        assert_eq!(probed.host().unwrap().probe_failures, 1);
        let mut again = exited(host("synthesis", 800));
        assert!(!answers.settle(&mut again, Some((&probed, false))));
        assert_eq!(again.host().unwrap().probe_failures, 2);
        assert_eq!(
            next_probe(again.host()),
            Some(Timestamp::from_second(800 + 10 * 60).unwrap())
        );
        let reason = answers
            .standing(&identity(), &again, false)
            .reason(&again, "lore work retry");
        assert!(
            reason.is_some_and(|reason| reason.contains("probed again no earlier than")),
            "the report names when the hold is next probed"
        );
    }

    /// A login that lapses and returns while a run goes on would otherwise postpone every request
    /// it met twice by a day.
    #[cfg(unix)]
    #[test]
    fn a_failure_that_is_host_wide_never_counts_against_its_request() {
        let mut answers = HostAnswers::default();
        answers
            .profiles
            .insert(ProfileKey::from_profile("synthesis"), at(20).unwrap());
        let refused = |refusal, seconds| InvocationFailure::Refused {
            engine: AgentEngine::ClaudeCode,
            refusal,
            host: host("synthesis", seconds),
        };
        let failed = |seconds| exited(host("synthesis", seconds));
        let settle = |mut failure: InvocationFailure, prior: InvocationFailure, exhausted| {
            answers.settle(&mut failure, Some((&prior, exhausted)))
        };
        let signed_out = |seconds| refused(HostRefusal::SignIn, seconds);
        assert!(!settle(signed_out(30), signed_out(10), false));
        assert!(!settle(signed_out(30), failed(10), false));
        assert!(!settle(signed_out(30), failed(10), true));
        assert!(
            !settle(failed(30), signed_out(10), false),
            "the first failure of the request's own"
        );
        assert!(settle(failed(30), failed(10), false));
        assert!(
            settle(
                refused(HostRefusal::Access, 30),
                refused(HostRefusal::Access, 10),
                false
            ),
            "a gateway may deny one request for what it holds"
        );
        let mut probed = signed_out(30);
        assert!(!answers.settle(&mut probed, Some((&signed_out(25), false))));
        assert_eq!(
            probed.host().unwrap().probe_failures,
            1,
            "a probe refused again still spaces the next one"
        );
    }

    #[cfg(unix)]
    #[test]
    fn probe_candidates_are_current_reachable_unreached_due_and_latest_first() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("wiki/concepts")).unwrap();
        std::fs::write(root.path().join("wiki/concepts/subject.md"), "Subject").unwrap();
        let current = lk_core::concept::file_revision("Subject");
        let hold = |node: &str, profile: &str, subject_revision: &str, seconds| PendingHold {
            identity: HoldIdentity::Inspection {
                work_id: "w".repeat(64),
                node_id: node.into(),
            },
            engine: Some(AgentEngine::Codex),
            scope: HoldScope::Audit {
                path: "wiki/concepts/subject.md".into(),
                subject_revision: subject_revision.into(),
            },
            host: host(profile, seconds),
            refusal: None,
            request: HeldRequest::Node {
                work_id: "w".repeat(64),
                node_id: "n".repeat(64),
            },
        };
        let candidates = |answers: &HostAnswers, scope, invoked: &InvokedHosts| {
            let holds = vec![
                hold("newer", "synthesis", &current, 20),
                hold("older", "inspection", &current, 10),
                hold("stale", "synthesis", "changed", 5),
                PendingHold {
                    host: Some(HostEnd {
                        profile: "spaced".into(),
                        at: at(900).unwrap(),
                        probe_failures: 1,
                        rejudgments: 0,
                    }),
                    ..hold("spaced", "spaced", &current, 900)
                },
            ];
            answers
                .probe_candidates(
                    root.path(),
                    scope,
                    invoked,
                    holds,
                    &lk_vault::ReadControl::default(),
                    at(1_000).unwrap(),
                )
                .unwrap()
                .into_iter()
                .map(|hold| match hold.identity {
                    HoldIdentity::Inspection { node_id, .. } => node_id,
                    _ => unreachable!(),
                })
                .collect::<Vec<_>>()
        };
        let mut answers = HostAnswers::default();
        let none = InvokedHosts::default();
        assert_eq!(
            candidates(&answers, ProbeScope::Audit, &none),
            ["newer", "older"]
        );
        assert!(
            candidates(&answers, ProbeScope::Queue, &none).is_empty(),
            "a queue drain cannot reach an audit subject"
        );
        let mut invoked = InvokedHosts::default();
        invoked.insert(AgentEngine::Codex, "inspection");
        assert_eq!(
            candidates(&answers, ProbeScope::Audit, &invoked),
            ["newer"],
            "a host this run already reached needs no probe; another profile still does"
        );
        answers
            .profiles
            .insert(ProfileKey::from_profile("synthesis"), at(30).unwrap());
        assert_eq!(candidates(&answers, ProbeScope::Audit, &none), ["older"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_hold_store_removed_during_a_scan_is_empty_but_an_aliased_one_refuses() {
        let root = tempfile::tempdir().unwrap();
        let store = Path::new(".lorekeeper/queue/generation-rejections");
        assert!(store_entries(root.path(), store).unwrap().is_empty());
        std::fs::create_dir_all(root.path().join(store)).unwrap();
        std::fs::write(root.path().join(store).join("receipt.json"), "{}").unwrap();
        assert_eq!(
            store_entries(root.path(), store).unwrap(),
            [store.join("receipt.json")]
        );
        let elsewhere = root.path().join("elsewhere");
        std::fs::rename(root.path().join(store), &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.path().join(store)).unwrap();
        assert!(store_entries(root.path(), store).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn the_ledger_keeps_the_most_recent_profiles_within_its_read_bound() {
        let root = tempfile::tempdir().unwrap();
        let long = "p".repeat(10_000);
        let names = (0..MAX_PROFILES + 40)
            .map(|index| format!("{long}-{index:04}"))
            .collect::<Vec<_>>();
        for (index, name) in names.iter().enumerate() {
            record_answer(
                root.path(),
                AgentEngine::Codex,
                name,
                None,
                at(100 + index as i64).unwrap(),
            )
            .expect("however long or many the profile names, the ledger stays bounded");
        }
        let raw = std::fs::read(root.path().join(PATH)).unwrap();
        assert!(raw.len() <= MAX_BYTES, "{}", raw.len());
        let loaded = HostAnswers::load(root.path()).unwrap();
        assert_eq!(loaded.profiles.len(), MAX_PROFILES);
        assert!(
            !loaded
                .profiles
                .contains_key(&ProfileKey::from_profile(&names[0])),
            "the least recently answering profile ages out"
        );
        assert!(
            loaded
                .profiles
                .contains_key(&ProfileKey::from_profile(names.last().unwrap())),
            "whichever configuration answered last keeps its evidence"
        );
        std::fs::write(
            root.path().join(PATH),
            br#"{"schema":"host-answers-v1","answers":{},"profiles":{"primary":"2026-01-01T00:00:00Z"}}"#,
        )
        .unwrap();
        assert!(
            HostAnswers::load(root.path()).is_err(),
            "a profile is stored only by its key"
        );
    }

    #[cfg(unix)]
    #[test]
    fn answers_persist_monotonically_and_refuse_unknown_state() {
        let root = tempfile::tempdir().unwrap();
        assert!(HostAnswers::load(root.path()).unwrap().answers.is_empty());
        record_answer(
            root.path(),
            AgentEngine::Codex,
            "synthesis",
            None,
            at(20).unwrap(),
        )
        .unwrap();
        record_answer(
            root.path(),
            AgentEngine::Codex,
            "synthesis",
            None,
            at(10).unwrap(),
        )
        .unwrap();
        let loaded = HostAnswers::load(root.path()).unwrap();
        assert_eq!(
            loaded.profiles[&ProfileKey::from_profile("synthesis")],
            at(20).unwrap(),
            "an answer settled later but given earlier never moves the record back"
        );
        assert_eq!(loaded.answers[&AgentEngine::Codex], at(20).unwrap());
        let path = root.path().join(PATH);
        std::fs::write(
            &path,
            br#"{"schema":"host-answers-v1","answers":{},"extra":1}"#,
        )
        .unwrap();
        assert!(HostAnswers::load(root.path()).is_err());
        std::fs::write(&path, br#"{"schema":"other","answers":{}}"#).unwrap();
        assert!(HostAnswers::load(root.path()).is_err());
    }
}
