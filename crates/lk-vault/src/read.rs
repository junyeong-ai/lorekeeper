use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant, SystemTime};

use crate::VaultError;

#[cfg(unix)]
mod shared;

/// Exact bytes and vault-relative owner checked in the current verification phase.
/// The owner is an address, preserving distinct hard links rather than inode identity.
#[derive(Debug)]
pub struct VerifiedFileRevision {
    pub owner: PathBuf,
    pub file_revision: String,
}

/// Cooperative cancellation between synchronous read operations. A pending kernel
/// operation must return before the next check; cancellation never yields a partial capture.
#[derive(Clone, Debug, Default)]
pub struct ReadControl {
    cancelled: Option<Arc<AtomicBool>>,
    page_texts: Option<Arc<Kept<PageText>>>,
    file_bytes: Option<Arc<Kept<Vec<u8>>>>,
    derived: Option<Arc<Mutex<Derivations>>>,
    #[cfg(unix)]
    remote: Option<Arc<shared::Client>>,
}

/// The latest value of each type derived from what a control read.
type Derivations = HashMap<TypeId, Arc<dyn Any + Send + Sync>>;

/// Page bytes with a slot for a traversal's parsed representation when retained locally.
pub(crate) struct PageText {
    pub(crate) text: Arc<str>,
    pub(crate) parsed: Mutex<Option<crate::search::ParsedPage>>,
}

impl PageText {
    fn from_bytes(bytes: Vec<u8>) -> Result<Arc<Self>, VaultError> {
        Ok(Arc::new(Self {
            text: utf8(bytes)?.into(),
            parsed: Mutex::default(),
        }))
    }
}

impl AsRef<[u8]> for PageText {
    fn as_ref(&self) -> &[u8] {
        self.text.as_bytes()
    }
}

impl ReadControl {
    pub fn new(cancelled: Arc<AtomicBool>) -> Self {
        Self {
            cancelled: Some(cancelled),
            ..Self::default()
        }
    }

    /// Let this control's discovery traversals and planning reads reuse what an earlier read
    /// of an unchanged file returned, and what a traversal parsed from a kept page text. Clones
    /// share the reuse; guarded publication reads never consult it.
    pub fn with_page_reuse(mut self) -> Self {
        self.page_texts = Some(Arc::new(Kept::new(UNSETTLED, PAGE_BUDGET)));
        self.file_bytes = Some(Arc::new(Kept::new(UNSETTLED, FILE_BUDGET)));
        self.derived = Some(Arc::default());
        self
    }

    /// Start with empty stores while retaining the supervisor's cancellation flag.
    pub fn reset_reuse(&mut self) {
        *self = self.fresh().with_page_reuse();
    }

    /// Drop the owned turn's contents while retaining cancellation supervision.
    pub fn clear_reuse(&mut self) {
        *self = self.fresh();
    }

    /// Retain cancellation supervision for reads that must consult the file itself.
    pub fn fresh(&self) -> Self {
        Self {
            cancelled: self.cancelled.clone(),
            ..Self::default()
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    pub fn check(&self) -> Result<(), VaultError> {
        if self.is_cancelled() {
            Err(VaultError::Cancelled)
        } else {
            Ok(())
        }
    }

    /// The `T` a traversal last derived under this control, when it keeps reuse. The traversal
    /// compares it with what it reads now before answering from it: nothing here expires.
    pub fn derived<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        let derived = self.derived.as_ref()?.lock().ok()?;
        derived.get(&TypeId::of::<T>())?.clone().downcast().ok()
    }

    /// Keep `value` for the next traversal deriving a `T`.
    pub fn keep_derived<T: Any + Send + Sync>(&self, value: Arc<T>) {
        if let Some(Ok(mut derived)) = self.derived.as_ref().map(|derived| derived.lock()) {
            derived.insert(TypeId::of::<T>(), value);
        }
    }

    pub fn read_to_string(&self, path: &Path) -> Result<String, VaultError> {
        let file = self.open(path)?;
        let mut bytes = Vec::new();
        self.read_into(file, &mut bytes)?;
        utf8(bytes)
    }

    fn open(&self, path: &Path) -> Result<std::fs::File, VaultError> {
        self.check()?;
        #[cfg(test)]
        TEST_FILE_OPENS.with(|opens| opens.set(opens.get() + 1));
        let file = std::fs::File::open(path);
        self.check()?;
        Ok(file?)
    }

    fn read_into(
        &self,
        mut reader: impl std::io::Read,
        bytes: &mut Vec<u8>,
    ) -> Result<(), VaultError> {
        let mut buffer = [0; 65536];
        loop {
            self.check()?;
            let result = reader.read(&mut buffer);
            self.check()?;
            let size = match result {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            self.check()?;
            if size == 0 {
                return Ok(());
            }
            bytes.extend_from_slice(&buffer[..size]);
        }
    }

    /// The whole content of the file `stamp` describes, or `None` when the file opened at
    /// `path` is no longer that file or does not hold exactly its stamp's length.
    fn read_stamped(&self, path: &Path, stamp: FileStamp) -> Result<Option<Vec<u8>>, VaultError> {
        let file = self.open(path)?;
        if FileStamp::of_file(&file) != Some(stamp) {
            return Ok(None);
        }
        self.read_exactly(file, stamp.length)
    }

    /// Exactly `length` bytes from `reader`, or `None` when it holds more or fewer. Reads at
    /// most one byte past `length`, so a file that grows while it is read is never held.
    fn read_exactly(
        &self,
        reader: impl std::io::Read,
        length: u64,
    ) -> Result<Option<Vec<u8>>, VaultError> {
        let capacity = usize::try_from(length).map_err(std::io::Error::other)?;
        let mut bytes = Vec::with_capacity(capacity.saturating_add(1));
        self.read_into(reader.take(length.saturating_add(1)), &mut bytes)?;
        Ok((bytes.len() == capacity).then_some(bytes))
    }

    /// Reuse that keeps even files written moments before their read, so tests can exercise
    /// reuse without waiting out the settling window.
    #[cfg(any(test, feature = "test-util"))]
    pub fn with_immediate_page_reuse(mut self) -> Self {
        self.page_texts = Some(Arc::new(Kept::new(Duration::ZERO, PAGE_BUDGET)));
        self.file_bytes = Some(Arc::new(Kept::new(Duration::ZERO, FILE_BUDGET)));
        self.derived = Some(Arc::default());
        self
    }

    /// Seed bytes at the on-disk stamp so a fixture can exercise reads of stale cache entries.
    #[cfg(all(unix, any(test, feature = "test-util")))]
    pub fn with_kept_file_fixture(mut self, path: &Path, bytes: Vec<u8>) -> Self {
        let stamp = FileStamp::of(path).expect("fixture file must exist");
        assert_eq!(stamp.length, bytes.len() as u64);
        assert!(bytes.len() <= FILE_BUDGET);
        let mut kept = Kept::new(Duration::ZERO, FILE_BUDGET);
        let entries = kept.entries.get_mut().expect("new fixture store");
        entries.bytes = bytes.len();
        entries
            .contents
            .insert(path.to_path_buf(), (stamp, Arc::new(bytes)));
        self.file_bytes = Some(Arc::new(kept));
        self
    }

    /// How many page texts this control keeps: a read that bypassed reuse keeps none.
    #[cfg(any(test, feature = "test-util"))]
    pub fn kept_page_count(&self) -> usize {
        self.page_texts.as_ref().map_or(0, |kept| {
            kept.entries
                .lock()
                .map_or(0, |entries| entries.contents.len())
        })
    }

    /// A page's complete text for discovery or work selection, and whether an earlier read
    /// supplied it: the kept text when this control keeps the page, otherwise a read of the
    /// current file. Callers that guard publication or record evidence read with
    /// `read_to_string`.
    pub fn page_text(&self, path: &Path) -> Result<(Arc<str>, bool), VaultError> {
        match self.kept_page_text(path)? {
            Some(kept) => Ok(kept),
            None => Ok((self.read_to_string(path)?.into(), false)),
        }
    }

    /// A page's complete text when this control keeps it: an earlier read while the file keeps
    /// its stamp, or a whole read it keeps now. `None` when it would not keep the page, having
    /// read nothing, or when the page changed while it was read, so a caller needing less than
    /// the whole page reads only that from the current file.
    pub(crate) fn kept_page_text(
        &self,
        path: &Path,
    ) -> Result<Option<(Arc<str>, bool)>, VaultError> {
        Ok(self
            .kept_page(path)?
            .map(|(page, reused)| (page.text.clone(), reused)))
    }

    /// The kept text of a page, as `kept_page_text`, with the slot for the page parsed from it.
    pub(crate) fn kept_page(
        &self,
        path: &Path,
    ) -> Result<Option<(Arc<PageText>, bool)>, VaultError> {
        #[cfg(unix)]
        if let Some(remote) = &self.remote {
            return remote.read(self, path, shared::Kind::Page, PageText::from_bytes);
        }
        self.kept(self.page_texts.as_deref(), path, PageText::from_bytes)
    }

    /// The complete bytes of a file other than a page, such as a pending queue file, when this
    /// control keeps it: an earlier read while the file keeps its stamp, or a whole read it
    /// keeps now. `None` when it would not keep the file, having read nothing, or when the file
    /// changed while it was read, so the caller reads the current file incrementally rather
    /// than holding it whole. Kept apart from page texts so large files never displace pages.
    pub fn kept_file_bytes(&self, path: &Path) -> Result<Option<Arc<Vec<u8>>>, VaultError> {
        #[cfg(unix)]
        if let Some(remote) = &self.remote {
            return remote
                .read(self, path, shared::Kind::File, |bytes| Ok(Arc::new(bytes)))
                .map(|kept| kept.map(|(bytes, _)| bytes));
        }
        self.kept(self.file_bytes.as_deref(), path, |bytes| {
            Ok(Arc::new(bytes))
        })
        .map(|kept| kept.map(|(bytes, _)| bytes))
    }

    /// Reads `path` whole only when its stamp, taken first, is settled and its length fits the
    /// budget, and only up to that length from the file the stamp describes, so nothing larger
    /// than the budget is ever held for a file that cannot be kept. Content is returned only
    /// when the path still carries that stamp after the read; a file replaced meanwhile is left
    /// to the caller's read of the current file.
    fn kept<T: ?Sized + AsRef<[u8]>>(
        &self,
        kept: Option<&Kept<T>>,
        path: &Path,
        content: impl FnOnce(Vec<u8>) -> Result<Arc<T>, VaultError>,
    ) -> Result<Option<(Arc<T>, bool)>, VaultError> {
        let Some(kept) = kept else {
            return Ok(None);
        };
        loop {
            self.check()?;
            let Some(stamp) = FileStamp::of(path) else {
                return Ok(None);
            };
            match kept.admit(path, stamp) {
                Admission::Hit(content) => return Ok(Some((content, true))),
                Admission::Pending(deadline) => kept.wait_for_fill(path, stamp, deadline),
                Admission::Bypass => return Ok(None),
                Admission::Fill(fill) => {
                    let Some(bytes) = self.read_stamped(path, stamp)? else {
                        return Ok(None);
                    };
                    let content = content(bytes)?;
                    if FileStamp::of(path) != Some(stamp) {
                        return Ok(None);
                    }
                    fill.publish(content.clone());
                    return Ok(Some((content, false)));
                }
            }
        }
    }
}

/// File contents keyed by path. An entry is reused only while the file keeps the device,
/// inode, size and modification and status-change times it had when read. A file
/// modified within `UNSETTLED` before its read is never kept: a later write in the same
/// timestamp tick could leave every stamp field unchanged.
///
/// Kept contents total at most `budget` bytes. Once it is full, further files are read on
/// every pass rather than evicting others: passes read the same files in the same order,
/// so evicting the oldest entry would discard each file just before it is needed again,
/// while refusing admission keeps reuse for the files that fit.
struct Kept<T: ?Sized> {
    unsettled: Duration,
    fill_timeout: Duration,
    budget: usize,
    entries: Mutex<Entries<T>>,
    completed: Condvar,
}

type FillKey = (PathBuf, FileStamp);

#[derive(Clone, Copy, PartialEq, Eq)]
enum FillDeadline {
    Reading(Instant),
    #[cfg(unix)]
    Uploading(Instant),
}

impl FillDeadline {
    fn at(self) -> Instant {
        match self {
            Self::Reading(deadline) => deadline,
            #[cfg(unix)]
            Self::Uploading(deadline) => deadline,
        }
    }

    fn is_expired_read(self, now: Instant) -> bool {
        matches!(self, Self::Reading(deadline) if deadline <= now)
    }
}

struct Reservation {
    deadline: FillDeadline,
    length: usize,
}

struct Entries<T: ?Sized> {
    contents: HashMap<PathBuf, (FileStamp, Arc<T>)>,
    bytes: usize,
    filling: HashMap<FillKey, Reservation>,
}

impl<T: ?Sized> std::fmt::Debug for Kept<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (files, bytes) = self
            .entries
            .lock()
            .map_or((0, 0), |entries| (entries.contents.len(), entries.bytes));
        f.debug_struct("Kept")
            .field("files", &files)
            .field("bytes", &bytes)
            .finish()
    }
}

impl<T: ?Sized + AsRef<[u8]>> Kept<T> {
    fn new(unsettled: Duration, budget: usize) -> Self {
        Self {
            unsettled,
            fill_timeout: Duration::from_secs(30),
            budget,
            entries: Mutex::new(Entries {
                contents: HashMap::new(),
                bytes: 0,
                filling: HashMap::new(),
            }),
            completed: Condvar::new(),
        }
    }

    fn admit(&self, path: &Path, stamp: FileStamp) -> Admission<'_, T> {
        let Ok(mut entries) = self.entries.lock() else {
            return Admission::Bypass;
        };
        if let Some((saved, content)) = entries.contents.get(path)
            && *saved == stamp
        {
            return Admission::Hit(content.clone());
        }
        let now = Instant::now();
        let Entries { bytes, filling, .. } = &mut *entries;
        filling.retain(|_, reservation| {
            let active = !reservation.deadline.is_expired_read(now);
            if !active {
                *bytes -= reservation.length;
            }
            active
        });
        let key = (path.to_path_buf(), stamp);
        if let Some(reservation) = entries.filling.get(&key) {
            return if reservation.deadline.at() > now {
                Admission::Pending(reservation.deadline)
            } else {
                // A timed-out upload is still charged until its socket operation unwinds.
                Admission::Bypass
            };
        }
        if let Some((_, previous)) = entries.contents.remove(path) {
            entries.bytes -= (*previous).as_ref().len();
        }
        let Ok(length) = usize::try_from(stamp.length) else {
            return Admission::Bypass;
        };
        if !stamp.settled_before(SystemTime::now(), self.unsettled)
            || length > self.budget - entries.bytes
        {
            return Admission::Bypass;
        }
        entries.bytes += length;
        let deadline = FillDeadline::Reading(now + self.fill_timeout);
        entries
            .filling
            .insert(key.clone(), Reservation { deadline, length });
        Admission::Fill(Fill {
            kept: self,
            key,
            deadline,
            length,
            content: None,
        })
    }

    fn wait_for_fill(&self, path: &Path, stamp: FileStamp, deadline: FillDeadline) {
        let key = (path.to_path_buf(), stamp);
        if let Ok(entries) = self.entries.lock() {
            drop(self.completed.wait_timeout_while(
                entries,
                deadline.at().saturating_duration_since(Instant::now()),
                |entries| {
                    entries
                        .filling
                        .get(&key)
                        .is_some_and(|reservation| reservation.deadline == deadline)
                },
            ));
        }
    }
}

enum Admission<'a, T: ?Sized> {
    Hit(Arc<T>),
    Pending(FillDeadline),
    Bypass,
    Fill(Fill<'a, T>),
}

struct Fill<'a, T: ?Sized> {
    kept: &'a Kept<T>,
    key: FillKey,
    deadline: FillDeadline,
    length: usize,
    content: Option<Arc<T>>,
}

impl<T: ?Sized + AsRef<[u8]>> Fill<'_, T> {
    #[cfg(unix)]
    fn begin_upload(&mut self, timeout: Duration) -> Option<Instant> {
        let mut entries = self.kept.entries.lock().ok()?;
        let reservation = entries.filling.get_mut(&self.key)?;
        let now = Instant::now();
        if reservation.deadline != self.deadline
            || !matches!(self.deadline, FillDeadline::Reading(deadline) if deadline > now)
        {
            return None;
        }
        let deadline = now + timeout;
        self.deadline = FillDeadline::Uploading(deadline);
        reservation.deadline = self.deadline;
        Some(deadline)
    }

    fn publish(mut self, content: Arc<T>) {
        debug_assert_eq!((*content).as_ref().len(), self.length);
        self.content = Some(content);
    }
}

impl<T: ?Sized> Drop for Fill<'_, T> {
    fn drop(&mut self) {
        if let Ok(mut entries) = self.kept.entries.lock()
            && entries
                .filling
                .get(&self.key)
                .is_some_and(|reservation| reservation.deadline == self.deadline)
        {
            entries.filling.remove(&self.key);
            let (path, stamp) = &self.key;
            if let Some(content) = self.content.take()
                && !self.deadline.is_expired_read(Instant::now())
                && !entries.contents.contains_key(path)
            {
                entries.contents.insert(path.clone(), (*stamp, content));
            } else {
                entries.bytes -= self.length;
            }
        }
        self.kept.completed.notify_all();
    }
}

fn utf8(bytes: Vec<u8>) -> Result<String, VaultError> {
    String::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error).into())
}

const UNSETTLED: Duration = Duration::from_secs(2);

/// Twice an 8,400-page vault's 59 MiB of Markdown.
const PAGE_BUDGET: usize = 128 << 20;

/// Three times the 84 MB pending queue of a vault holding 1,300 tasks.
const FILE_BUDGET: usize = 256 << 20;

/// The address of each of `files` with the stamp its file carries, without opening one. `None`
/// when a file has no stamp or changed within `UNSETTLED`, since a later write could then leave
/// the same stamps.
#[cfg(unix)]
pub fn settled_file_states(files: &[PathBuf]) -> Option<String> {
    let now = SystemTime::now();
    let states = files
        .iter()
        .map(|path| {
            FileStamp::of(path)
                .filter(|stamp| stamp.settled_before(now, UNSETTLED))
                .map(|stamp| (path, stamp))
        })
        .collect::<Option<Vec<_>>>()?;
    let states = serde_json::to_string(&states).ok()?;
    Some(lk_core::concept::file_revision(&states))
}

/// The status-change time cannot be set by `utimes`, so it bounds the last write even
/// when the modification time was rewound.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(unix, derive(serde::Serialize, serde::Deserialize))]
struct FileStamp {
    device: u64,
    inode: u64,
    length: u64,
    modified: i128,
    changed: i128,
}

impl FileStamp {
    fn of(path: &Path) -> Option<Self> {
        Self::from_metadata(&lk_core::fs::metadata(path).ok()?)
    }

    fn of_file(file: &std::fs::File) -> Option<Self> {
        Self::from_metadata(&lk_core::fs::file_metadata(file).ok()?)
    }

    #[cfg(unix)]
    fn from_metadata(metadata: &std::fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let nanos =
            |seconds: i64, nanos: i64| i128::from(seconds) * 1_000_000_000 + i128::from(nanos);
        Some(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            length: metadata.len(),
            modified: nanos(metadata.mtime(), metadata.mtime_nsec()),
            changed: nanos(metadata.ctime(), metadata.ctime_nsec()),
        })
    }

    #[cfg(not(unix))]
    fn from_metadata(_metadata: &std::fs::Metadata) -> Option<Self> {
        None
    }

    fn settled_before(self, read_started: SystemTime, unsettled: Duration) -> bool {
        let nanos = match read_started.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(duration) => duration.as_nanos() as i128,
            Err(error) => -(error.duration().as_nanos() as i128),
        };
        self.modified.max(self.changed) < nanos - unsettled.as_nanos() as i128
    }
}

#[cfg(test)]
thread_local! {
    static TEST_FILE_OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controlled_reads_keep_complete_unicode_and_reject_invalid_or_cancelled_input() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("source.md");
        let raw = "Exact 한글 🦀\r\n".repeat(20000);
        std::fs::write(&path, &raw).unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let read = ReadControl::new(cancelled.clone());
        assert_eq!(read.read_to_string(&path).unwrap(), raw);
        std::fs::write(&path, [0xff]).unwrap();
        assert!(
            matches!(read.read_to_string(&path), Err(VaultError::Io(error)) if error.kind() == std::io::ErrorKind::InvalidData)
        );
        cancelled.store(true, Ordering::Relaxed);
        assert!(matches!(
            read.read_to_string(&path),
            Err(VaultError::Cancelled)
        ));
        assert!(matches!(
            read.read_to_string(&directory.path().join("absent")),
            Err(VaultError::Cancelled)
        ));
    }

    fn reusing(unsettled: Duration, budget: usize) -> ReadControl {
        ReadControl {
            cancelled: None,
            page_texts: Some(Arc::new(Kept::new(unsettled, budget))),
            file_bytes: Some(Arc::new(Kept::new(unsettled, budget))),
            ..ReadControl::default()
        }
    }

    #[cfg(unix)]
    #[test]
    fn page_texts_are_reused_only_while_the_file_keeps_its_stamp() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("page.md");
        std::fs::write(&path, "first").unwrap();
        let read = ReadControl::default().with_immediate_page_reuse();
        assert_eq!(read.page_text(&path).unwrap(), ("first".into(), false));
        assert_eq!(read.page_text(&path).unwrap(), ("first".into(), true));
        assert_eq!(
            read.kept_page_text(&path).unwrap(),
            Some(("first".into(), true))
        );

        std::fs::write(&path, "other").unwrap();
        assert_eq!(read.page_text(&path).unwrap(), ("other".into(), false));

        let replacement = directory.path().join("replacement.md");
        std::fs::write(&replacement, "moved").unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        assert_eq!(read.page_text(&path).unwrap(), ("moved".into(), false));

        std::fs::remove_file(&path).unwrap();
        assert!(read.kept_page_text(&path).unwrap().is_none());
        assert!(read.page_text(&path).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn recently_changed_pages_and_plain_controls_are_always_read() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("page.md");
        std::fs::write(&path, "fresh").unwrap();
        let read = reusing(Duration::from_secs(3600), PAGE_BUDGET);
        for _ in 0..2 {
            assert_eq!(read.page_text(&path).unwrap(), ("fresh".into(), false));
        }
        let plain = ReadControl::default();
        for _ in 0..2 {
            assert_eq!(plain.page_text(&path).unwrap(), ("fresh".into(), false));
        }
        assert!(plain.kept_page_text(&path).unwrap().is_none());

        let cancelled = Arc::new(AtomicBool::new(true));
        let read = ReadControl::new(cancelled).with_page_reuse();
        assert!(matches!(read.page_text(&path), Err(VaultError::Cancelled)));
    }

    #[cfg(unix)]
    #[test]
    fn whole_files_are_read_only_when_they_can_be_kept() {
        let directory = tempfile::tempdir().unwrap();
        let [queue, page, large] =
            ["pending.jsonl", "page.md", "large.jsonl"].map(|name| directory.path().join(name));
        std::fs::write(&queue, [b'1', b'2', 0xff, b'4', b'5', b'6']).unwrap();
        std::fs::write(&page, "abcd").unwrap();
        std::fs::write(&large, "1234567").unwrap();
        let read = reusing(Duration::ZERO, 6);
        let first = read.kept_file_bytes(&queue).unwrap().unwrap();
        assert_eq!(**first, [b'1', b'2', 0xff, b'4', b'5', b'6']);
        assert!(Arc::ptr_eq(
            &first,
            &read.kept_file_bytes(&queue).unwrap().unwrap()
        ));
        assert!(
            read.kept_file_bytes(&large).unwrap().is_none(),
            "a file over the budget is left to an incremental read"
        );
        assert_eq!(read.page_text(&page).unwrap(), ("abcd".into(), false));
        assert_eq!(
            read.page_text(&page).unwrap(),
            ("abcd".into(), true),
            "a full file budget leaves pages their own"
        );

        std::fs::write(&queue, "7").unwrap();
        assert_eq!(**read.kept_file_bytes(&queue).unwrap().unwrap(), *b"7");
        std::fs::remove_file(&queue).unwrap();
        assert!(read.kept_file_bytes(&queue).unwrap().is_none());

        let unsettled = reusing(Duration::from_secs(3600), PAGE_BUDGET);
        assert!(unsettled.kept_file_bytes(&large).unwrap().is_none());
        assert!(unsettled.kept_page_text(&page).unwrap().is_none());
        assert!(
            ReadControl::default()
                .kept_file_bytes(&large)
                .unwrap()
                .is_none()
        );
        assert!(
            ReadControl::default()
                .kept_page_text(&page)
                .unwrap()
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_stamped_read_never_holds_more_than_the_file_its_stamp_describes() {
        use std::io::Write;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("pending.jsonl");
        std::fs::write(&path, "12345").unwrap();
        let read = ReadControl::default();
        let stamp = FileStamp::of(&path).unwrap();
        assert_eq!(read.read_stamped(&path, stamp).unwrap().unwrap(), b"12345");

        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&[b'6'; 5883])
            .unwrap();
        assert_eq!(
            read.read_stamped(&path, stamp).unwrap(),
            None,
            "a file that grew after its stamp is left to the incremental path"
        );

        let replacement = directory.path().join("replacement.jsonl");
        std::fs::write(&replacement, "54321").unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        assert_eq!(read.read_stamped(&path, stamp).unwrap(), None);
    }

    #[test]
    fn an_exact_read_refuses_input_longer_or_shorter_than_its_length() {
        let read = ReadControl::default();
        assert_eq!(
            read.read_exactly(&b"12345"[..], 5).unwrap().as_deref(),
            Some(&b"12345"[..])
        );
        assert_eq!(read.read_exactly(&b"123456789"[..], 5).unwrap(), None);
        assert_eq!(read.read_exactly(&b"1234"[..], 5).unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_replaced_after_its_read_is_left_to_a_read_of_the_current_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("pending.jsonl");
        let replacement = directory.path().join("replacement.jsonl");
        std::fs::write(&path, "first").unwrap();
        let read = reusing(Duration::ZERO, PAGE_BUDGET);
        let replaced = read
            .kept(read.file_bytes.as_deref(), &path, |bytes| {
                std::fs::write(&replacement, "other").unwrap();
                std::fs::rename(&replacement, &path).unwrap();
                Ok(Arc::new(bytes))
            })
            .unwrap();
        assert!(
            replaced.is_none(),
            "the old file's bytes never stand in for the file now at the path"
        );
        assert_eq!(**read.kept_file_bytes(&path).unwrap().unwrap(), *b"other");
    }

    #[cfg(unix)]
    #[test]
    fn a_full_reuse_budget_keeps_earlier_pages_and_rereads_the_rest() {
        let directory = tempfile::tempdir().unwrap();
        let [first, second] = ["first.md", "second.md"].map(|name| directory.path().join(name));
        std::fs::write(&first, "1234").unwrap();
        std::fs::write(&second, "5678").unwrap();
        let read = reusing(Duration::ZERO, 6);
        assert_eq!(read.page_text(&first).unwrap(), ("1234".into(), false));
        for _ in 0..2 {
            assert_eq!(read.page_text(&second).unwrap(), ("5678".into(), false));
        }
        assert_eq!(read.page_text(&first).unwrap(), ("1234".into(), true));

        std::fs::write(&first, "1").unwrap();
        assert_eq!(read.page_text(&first).unwrap(), ("1".into(), false));
        assert_eq!(read.page_text(&second).unwrap(), ("5678".into(), false));
        assert_eq!(read.page_text(&second).unwrap(), ("5678".into(), true));
        assert_eq!(read.page_text(&first).unwrap(), ("1".into(), true));
    }
}
