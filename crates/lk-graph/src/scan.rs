//! Vault scan: walk markdown files and build [`ScannedPage`] records.
//!
//! The pure domain logic — slug normalization, frontmatter parsing, and markdown-link
//! extraction/resolution — lives in `lk-core` (`slugify`, `frontmatter::parse_page`,
//! `link`). This module keeps only the I/O concerns: filesystem walking (walkdir +
//! rayon) and assembling [`ScannedPage`]s.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use globset::{Glob, GlobSet, GlobSetBuilder};
use lk_core::config::{GraphConfig, VaultDirs};
use lk_core::frontmatter::{self, Frontmatter};
use lk_core::link;
use lk_core::vault_path::{DOCUMENTS_SUBDIR, EXPLORATIONS_SUBDIR, is_under, path_slug};
use rayon::prelude::*;
use walkdir::WalkDir;

use crate::GraphError;

/// A scanned vault page: its lossless address id, vault-relative path, display title, and its outgoing
/// links (deduped by address, first-appearance order).
///
/// Resolution happens at scan time: each internal markdown-link destination is resolved
/// against the page's own location ([`link::resolve_dest`]), so every downstream consumer is a
/// plain lookup with no second resolution to disagree about.
#[derive(Debug, Clone, Default)]
pub struct ScannedPage {
    pub rss_evidence: bool,
    pub id: String,
    pub path: PathBuf,
    pub title: String,
    /// What the page's `type` frontmatter declares it to be, where it declares one.
    pub format: Option<String>,
    pub outgoing: Vec<Link>,
    pub revision: Option<String>,
    pub read_error: Option<PageReadError>,
}

/// A failed content read, retained separately from the page's address and parsed metadata.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct PageReadError {
    pub kind: std::io::ErrorKind,
    pub message: String,
}

impl ScannedPage {
    pub fn require_readable(&self) -> Result<(), GraphError> {
        match &self.read_error {
            Some(error) => Err(GraphError::UnreadablePage {
                path: self.path.clone(),
                error: error.clone(),
            }),
            None => Ok(()),
        }
    }
}

/// One resolved link, carried as both of the things a consumer asks it for.
///
/// The two are not interchangeable, and conflating them answers the wrong question. `dest` is
/// an ADDRESS — the destination as the page named it — and only a path can answer "is there a
/// file there". `id` is the page id that address belongs to, which is the graph's node key.
/// Slugifying a path is lossy, so `Bad_Name.md` and `bad-name.md` share an id while only one of
/// them is a file: checking existence by id reports a link to the other one sound.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Link {
    pub dest: String,
    /// `None` when the destination is not a vault address at all — it escapes the root. Such a
    /// link addresses no page, so it must not carry one: `path_slug` DROPS `..` segments, so
    /// `../../../wiki/concepts/kubernetes.md` would fold onto the real concept's id and be
    /// credited as a citation of it, exempt it from orphan detection, and add a graph edge —
    /// while `broken` reported the same link dead.
    pub id: Option<String>,
}

impl Link {
    /// A link to a vault-relative address. The id is DERIVED, so the pair cannot drift.
    pub fn to(dest: &str) -> Self {
        Self {
            id: Some(page_id(Path::new(dest))),
            dest: dest.to_owned(),
        }
    }

    /// A destination that leaves the vault: an address, and no page.
    pub fn outside(dest: &str) -> Self {
        Self {
            id: None,
            dest: dest.to_owned(),
        }
    }
}

/// Walk the vault at `root` and parse every markdown file it holds.
///
/// The walk is the WHOLE vault, always. Which pages are analysed, and whose links are checked,
/// are questions about the result — [`VaultViews`] answers them by filtering — because a walk
/// that had already dropped a page cannot tell "not there" from "not looked at", in whichever
/// direction a caller happens to resolve it.
pub fn scan_vault(root: &Path, follow_links: bool) -> Result<Arc<VaultPages>, GraphError> {
    scan_vault_controlled(root, follow_links, &lk_vault::ReadControl::default())
}

/// [`scan_vault`] under a caller's cancellation. Pages are read with
/// [`lk_vault::ReadControl::page_text`], so under a control that keeps page texts a page that
/// keeps its stamp is not opened again, and while every page keeps its text and its owner the
/// answer is the previous scan itself, with what was derived from it. A caller publishing from
/// the scan guards current bytes.
pub fn scan_vault_controlled(
    root: &Path,
    follow_links: bool,
    read: &lk_vault::ReadControl,
) -> Result<Arc<VaultPages>, GraphError> {
    scan_pages(root, follow_links, read, |path| Ok(read.page_text(path)?.0))
}

/// The pages of one scan, by id, and what they establish together, derived once for every
/// evaluation of that scan.
#[derive(Debug)]
pub struct VaultPages {
    root: PathBuf,
    follow_links: bool,
    pages: Vec<ScannedPage>,
    files: BTreeMap<PathBuf, PageFile>,
    /// The linked addresses that are no scanned page's.
    unscanned: OnceLock<Vec<String>>,
    subjects: Mutex<Option<(VaultDirs, Arc<SubjectKinds>)>>,
    relations: Mutex<Option<Arc<PageRelations>>>,
}

/// The audit subjects among the pages, by address.
pub(crate) type SubjectKinds = BTreeMap<PathBuf, lk_core::config::AuditSubjectKind>;

/// What a scan read at one page's address.
#[derive(Debug)]
struct PageFile {
    /// The address of the file it reaches, shared by its symlink spellings but not by distinct
    /// hard-link entries.
    owner: PathBuf,
    /// The bytes its page was parsed from; an unreadable entry has none.
    text: Option<Arc<str>>,
    revision: Option<String>,
    page: usize,
}

impl std::ops::Deref for VaultPages {
    type Target = [ScannedPage];

    fn deref(&self) -> &[ScannedPage] {
        &self.pages
    }
}

impl VaultPages {
    fn build(root: &Path, follow_links: bool, mut entries: Vec<(ScannedPage, PageFile)>) -> Self {
        entries.sort_by(|a, b| a.0.id.cmp(&b.0.id));
        let mut files = BTreeMap::new();
        let mut pages = Vec::with_capacity(entries.len());
        for (page, file) in entries {
            files.insert(
                page.path.clone(),
                PageFile {
                    page: pages.len(),
                    ..file
                },
            );
            pages.push(page);
        }
        Self {
            root: root.to_path_buf(),
            follow_links,
            pages,
            files,
            unscanned: OnceLock::new(),
            subjects: Mutex::new(None),
            relations: Mutex::new(None),
        }
    }

    /// The pages a fixture states, at the addresses it wrote.
    #[cfg(test)]
    pub(crate) fn stated(root: &Path, pages: &[ScannedPage]) -> Self {
        let vault = lk_vault::VaultRoot::new(root).unwrap();
        let entries = pages
            .iter()
            .map(|page| {
                let file = PageFile {
                    owner: vault.owner(&page.path).unwrap(),
                    text: None,
                    revision: None,
                    page: 0,
                };
                (page.clone(), file)
            })
            .collect();
        Self::build(root, false, entries)
    }

    /// The page whose id is exactly `id`.
    pub(crate) fn by_id(&self, id: &str) -> Option<&ScannedPage> {
        self.pages
            .binary_search_by(|page| page.id.as_str().cmp(id))
            .ok()
            .map(|index| &self.pages[index])
    }

    /// The page at exactly `path`.
    pub(crate) fn at(&self, path: &Path) -> Option<&ScannedPage> {
        self.files.get(path).map(|file| &self.pages[file.page])
    }

    /// Exact revisions of the bytes each page was parsed from. An unreadable entry remains in
    /// the existence universe, with no invented content revision.
    pub(crate) fn file_revisions(&self) -> BTreeMap<PathBuf, Option<String>> {
        self.files
            .iter()
            .map(|(path, file)| (path.clone(), file.revision.clone()))
            .collect()
    }

    /// The audit subjects among these pages under `dirs`.
    pub(crate) fn subjects(&self, dirs: &VaultDirs) -> Arc<SubjectKinds> {
        let mut kept = self.subjects.lock().unwrap_or_else(PoisonError::into_inner);
        match kept.as_ref().filter(|(kept, _)| kept == dirs) {
            Some((_, subjects)) => subjects.clone(),
            None => {
                let subjects = Arc::new(crate::audit::subject_kinds(self, dirs));
                *kept = Some((dirs.clone(), subjects.clone()));
                subjects
            }
        }
    }

    /// What these pages establish together under `dirs`. Everything the pages do not show is
    /// observed now, and only a difference there derives the rest again.
    pub(crate) fn relations(&self, dirs: &VaultDirs) -> Result<Arc<PageRelations>, GraphError> {
        let surroundings = Surroundings::observe(self, dirs)?;
        let mut kept = self
            .relations
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(relations) = kept
            .as_ref()
            .filter(|kept| kept.dirs == *dirs && kept.surroundings == surroundings)
        {
            return Ok(relations.clone());
        }
        let relations = Arc::new(PageRelations {
            existence: Arc::new(VaultExistence::resolve(self, dirs, &surroundings)),
            dirs: dirs.clone(),
            surroundings,
            citations: Mutex::new(None),
        });
        *kept = Some(relations.clone());
        Ok(relations)
    }

    /// Which addresses reach these pages, resolved against the filesystem that holds them: a
    /// Linux case miss never becomes evidence of a page.
    pub fn existence(&self, dirs: &VaultDirs) -> Result<Arc<VaultExistence>, GraphError> {
        Ok(self.relations(dirs)?.existence.clone())
    }

    fn unscanned(&self) -> &[String] {
        self.unscanned.get_or_init(|| {
            let scanned = self
                .pages
                .iter()
                .map(|page| address(&page.path))
                .collect::<HashSet<_>>();
            self.pages
                .iter()
                .flat_map(|page| &page.outgoing)
                .filter(|link| link.id.is_some() && !scanned.contains(&link.dest))
                .map(|link| link.dest.as_str())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .map(str::to_owned)
                .collect()
        })
    }
}

/// What the pages of one scan establish together under one directory layout.
#[derive(Debug)]
pub(crate) struct PageRelations {
    dirs: VaultDirs,
    surroundings: Surroundings,
    pub existence: Arc<VaultExistence>,
    citations: Mutex<Option<Arc<crate::backlinks::CitationLinks>>>,
}

impl PageRelations {
    /// The file each address these pages hold or link reaches, and each guide's, including the
    /// missing ones. A linked address that leaves the vault is refused.
    pub fn resolutions(
        &self,
        pages: &VaultPages,
    ) -> Result<BTreeMap<PathBuf, Option<PathBuf>>, GraphError> {
        let Surroundings {
            root,
            guides,
            linked,
        } = &self.surroundings;
        let mut resolutions = lk_core::vault_path::RESERVED_WIKI_FILES
            .iter()
            .map(|name| {
                let path = Path::new(&self.dirs.wiki).join(name);
                let file = guides.get(&path).map(|owner| root.join(owner));
                (path, file)
            })
            .collect::<BTreeMap<_, _>>();
        for dest in pages.unscanned() {
            let file = linked.get(dest).map(|linked| linked.canonical.clone());
            if file.as_ref().is_some_and(|file| !file.starts_with(root)) {
                return Err(GraphError::Io(format!(
                    "page address escapes vault: {dest}"
                )));
            }
            resolutions.insert(PathBuf::from(dest), file);
        }
        resolutions.extend(
            pages
                .files
                .iter()
                .map(|(path, file)| (path.clone(), Some(root.join(&file.owner)))),
        );
        Ok(resolutions)
    }

    pub fn citations(
        &self,
        pages: &VaultPages,
    ) -> Result<Arc<crate::backlinks::CitationLinks>, GraphError> {
        let mut kept = self
            .citations
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(citations) = kept.as_ref() {
            return Ok(citations.clone());
        }
        let citations = Arc::new(crate::backlinks::CitationLinks::build(
            pages,
            &pages.root,
            &self.dirs,
            &self.existence,
        )?);
        *kept = Some(citations.clone());
        Ok(citations)
    }
}

/// What the filesystem answers about addresses no scan of pages settles.
#[derive(Debug, PartialEq, Eq)]
struct Surroundings {
    /// The canonical vault root, which the files below are under unless a link leaves the vault.
    root: PathBuf,
    /// The owner of each guide file that exists. Guide names are addresses, not slugs: a
    /// differently named page is reserved only when it actually reaches one of these files.
    guides: BTreeMap<PathBuf, PathBuf>,
    /// Each linked address that is no page's but reaches a file.
    linked: BTreeMap<String, LinkedFile>,
}

#[derive(Debug, PartialEq, Eq)]
struct LinkedFile {
    canonical: PathBuf,
    /// A retained original, verified.
    is_archive: bool,
}

impl Surroundings {
    fn observe(pages: &VaultPages, dirs: &VaultDirs) -> Result<Self, GraphError> {
        let root = &pages.root;
        let mut guides = BTreeMap::new();
        for name in lk_core::vault_path::RESERVED_WIKI_FILES {
            let path = Path::new(&dirs.wiki).join(name);
            if let Some(owner) = lk_vault::find_page_owner(root, &path)? {
                guides.insert(path, owner);
            }
        }
        let mut linked = BTreeMap::new();
        for dest in pages.unscanned() {
            let path = Path::new(dest);
            let is_archive = lk_vault::is_archived_evidence(root, path)?
                || lk_vault::is_manual_original(root, path)?;
            match lk_core::fs::canonicalize(root.join(path)) {
                Ok(canonical) => {
                    linked.insert(
                        dest.clone(),
                        LinkedFile {
                            canonical,
                            is_archive,
                        },
                    );
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(lk_vault::VaultError::from(error).into()),
            }
        }
        Ok(Self {
            root: lk_core::fs::canonicalize(root).map_err(lk_vault::VaultError::from)?,
            guides,
            linked,
        })
    }

    /// The vault address of the file another spelling reaches.
    fn owner<'a>(&self, linked: &'a LinkedFile) -> Option<&'a Path> {
        linked.canonical.strip_prefix(&self.root).ok()
    }
}

/// A walk's failure: an entry a writer removed while the vault was enumerated, or a traversal that
/// cannot be completed.
fn walk_failure(root: &Path, failure: &walkdir::Error) -> GraphError {
    let removed = failure
        .path()
        .and_then(|path| path.strip_prefix(root).ok())
        .filter(|relative| !relative.as_os_str().is_empty())
        .zip(failure.io_error())
        .map(|(relative, error)| {
            lk_vault::page_read_failure(root, relative, std::io::Error::from(error.kind()))
        });
    match removed {
        Some(removed @ lk_vault::VaultError::PageRemoved(_)) => GraphError::from(removed),
        _ => GraphError::Io(format!("incomplete vault traversal: {failure}")),
    }
}

/// A page file a walk found.
struct ListedPage {
    path: PathBuf,
    relative: PathBuf,
    owner: PathBuf,
}

fn list_page_files(
    root: &Path,
    follow_links: bool,
    read: &lk_vault::ReadControl,
) -> Result<Vec<ListedPage>, GraphError> {
    read.check().map_err(GraphError::from)?;
    if !lk_core::fs::exists(root) {
        return Err(GraphError::ScanDirNotFound(root.to_path_buf()));
    }

    // Dot-directories are never knowledge: `.obsidian` is the app's own config, `.trash` is
    // where Obsidian puts a DELETED page — resolving a link to one would report a deleted
    // page as present — and `.lorekeeper` is this tool's state.
    let walker = WalkDir::new(root)
        .follow_links(follow_links)
        .into_iter()
        .filter_entry(|entry| {
            entry.depth() == 0
                || !entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with('.'))
        });

    let vault = lk_vault::VaultRoot::new(root)
        .map_err(|e| GraphError::Io(format!("invalid vault root {}: {e}", root.display())))?;
    let mut files = Vec::new();
    // The owner of each directory above the current entry: a walk visits a directory before
    // what it holds, and only a symlink reaches an address other than its own below its
    // directory's.
    let mut directories = vec![PathBuf::new()];
    for entry in walker {
        read.check().map_err(GraphError::from)?;
        let entry = match entry {
            Ok(e) => e,
            Err(e) => return Err(walk_failure(root, &e)),
        };
        if entry.depth() == 0 {
            continue;
        }
        let path = entry.path();
        let is_directory = entry.file_type().is_dir();
        if !is_directory && path.extension().is_none_or(|ext| ext != "md") {
            continue;
        }
        let relative = path.strip_prefix(root).unwrap_or(path);
        directories.truncate(entry.depth());
        let owner = if entry.path_is_symlink() {
            vault.owner(relative).map_err(|e| {
                GraphError::Io(format!("invalid vault address {}: {e}", path.display()))
            })?
        } else {
            directories[entry.depth() - 1].join(entry.file_name())
        };
        if is_directory {
            directories.push(owner);
            continue;
        }
        // A symlinked page is a page: it is readable at exactly this address, and a link to it
        // resolves in every editor. `follow_links` decides whether the walk descends symlinked
        // directories, which is a separate question.
        if !entry.file_type().is_file() && !lk_core::fs::is_file(path) {
            continue;
        }
        if relative.to_str().is_none() {
            return Err(GraphError::Io(format!(
                "page address is not UTF-8 and cannot be represented losslessly: {}",
                path.display()
            )));
        }
        files.push(ListedPage {
            path: path.to_path_buf(),
            relative: relative.to_path_buf(),
            owner,
        });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));

    Ok(files)
}

/// The state of every page file a scan would read (`lk_vault::settled_file_states`), so a caller
/// can tell an unchanged vault without reading it.
#[cfg(unix)]
pub fn settled_page_states(
    root: &Path,
    follow_links: bool,
    read: &lk_vault::ReadControl,
) -> Result<Option<String>, GraphError> {
    let files = list_page_files(root, follow_links, read)?
        .into_iter()
        .map(|file| file.path)
        .collect::<Vec<_>>();
    Ok(lk_vault::settled_file_states(&files))
}

fn scan_pages(
    root: &Path,
    follow_links: bool,
    read: &lk_vault::ReadControl,
    page_text: impl Fn(&Path) -> Result<Arc<str>, lk_vault::VaultError> + Sync,
) -> Result<Arc<VaultPages>, GraphError> {
    let files = list_page_files(root, follow_links, read)?;
    let previous = read
        .derived::<VaultPages>()
        .filter(|kept| kept.root == root && kept.follow_links == follow_links);
    // A page that cannot be READ still EXISTS, and its id comes from the path rather than from
    // anything inside it — so it yields a page with no title and no links rather than vanishing.
    // Dropping it would make a link to a real file on disk read as broken, and leave it out of
    // every count of what the vault holds.
    let texts = files
        .par_iter()
        .map(|file| {
            read.check().map_err(GraphError::from)?;
            match page_text(&file.path) {
                Ok(text) => Ok(Ok(text)),
                Err(lk_vault::VaultError::Cancelled) => Err(GraphError::Cancelled),
                Err(lk_vault::VaultError::Io(error)) => {
                    // A page removed since it was enumerated invalidates this scan: a write derived
                    // without it would miss what it holds once it is back.
                    match lk_vault::page_read_failure(root, &file.relative, error) {
                        lk_vault::VaultError::Io(error) => Ok(Err(PageReadError {
                            kind: error.kind(),
                            message: error.to_string(),
                        })),
                        removed => Err(GraphError::from(removed)),
                    }
                }
                Err(error) => Err(GraphError::from(error)),
            }
        })
        .collect::<Result<Vec<_>, GraphError>>()?;
    let known = files
        .iter()
        .zip(&texts)
        .map(|(file, text)| {
            previous
                .as_deref()
                .and_then(|kept| kept.unchanged(file, text))
        })
        .collect::<Vec<_>>();
    if let Some(previous) = &previous
        && previous.pages.len() == files.len()
        && known.iter().all(Option::is_some)
    {
        return Ok(previous.clone());
    }
    let entries = files
        .into_par_iter()
        .zip(texts)
        .zip(known)
        .map(|((file, text), known)| {
            read.check().map_err(GraphError::from)?;
            let (page, revision) = match (known, &text) {
                (Some((page, revision)), _) => (page.clone(), revision.clone()),
                (None, Ok(text)) => (
                    parse_content(&file.path, root, text),
                    Some(lk_core::concept::file_revision(text)),
                ),
                (None, Err(error)) => (unreadable_page(&file, error.clone()), None),
            };
            Ok((
                page,
                PageFile {
                    owner: file.owner,
                    text: text.ok(),
                    revision,
                    page: 0,
                },
            ))
        })
        .collect::<Result<Vec<_>, GraphError>>()?;
    read.check().map_err(GraphError::from)?;
    let pages = Arc::new(VaultPages::build(root, follow_links, entries));
    read.keep_derived(pages.clone());
    Ok(pages)
}

impl VaultPages {
    /// This scan's page and revision of `file`, when it read the same answer from the same owner.
    fn unchanged(
        &self,
        file: &ListedPage,
        text: &Result<Arc<str>, PageReadError>,
    ) -> Option<(&ScannedPage, &Option<String>)> {
        let kept = self.files.get(&file.relative)?;
        let page = &self.pages[kept.page];
        let same = kept.owner == file.owner
            && match (&kept.text, text) {
                (Some(kept), Ok(text)) => Arc::ptr_eq(kept, text) || kept == text,
                (None, Err(error)) => page.read_error.as_ref() == Some(error),
                _ => false,
            };
        same.then_some((page, &kept.revision))
    }
}

fn unreadable_page(file: &ListedPage, error: PageReadError) -> ScannedPage {
    ScannedPage {
        read_error: Some(error),
        rss_evidence: false,
        revision: None,
        id: page_id(&file.relative),
        path: file.relative.clone(),
        format: None,
        title: file
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("untitled")
            .to_owned(),
        outgoing: Vec::new(),
    }
}

/// ONE scan of the vault, partitioned into the three views that answer three different
/// questions. Conflating any two of them reports something false.
pub struct VaultViews {
    /// Every page in the vault. The existence universe, and the view the mutating commands
    /// repoint links across — a citation of a renamed or merged page lives wherever it was
    /// written.
    pub scanned: Arc<VaultPages>,
    pub existence: Arc<VaultExistence>,
    /// The pages this tool writes and manages: the analysis scope ∪ every page directory. A
    /// vault also holds the user's own folders, and a stray link in a hand-written note is
    /// neither this tool's output nor something it can repair.
    pub link_sources: Vec<ScannedPage>,
    /// The analysis scope — the graph's nodes and edges.
    pub pages: Vec<ScannedPage>,
}

impl VaultViews {
    /// `scope.exclude` and `scope.dirs` narrow the last two views only: an excluded page still
    /// exists, so it still resolves a link and still has its own links repointed by a rename.
    ///
    /// Pages are read with [`lk_vault::ReadControl::page_text`], so under a control that keeps
    /// page texts a command's later read of a page that keeps its stamp takes this text instead
    /// of opening the file again. A command publishing from these views guards the current bytes
    /// of every page it derives from when it commits.
    pub fn resolve(
        root: &Path,
        graph: &GraphConfig,
        dirs: &VaultDirs,
        read: &lk_vault::ReadControl,
    ) -> Result<Self, GraphError> {
        // A configured directory must name exactly one directory on disk. Absent is a typo —
        // silently yielding nothing lets analysis report an empty graph and
        // exit 0, and every analysis command agree the vault has no pages. Two spellings
        // answering to it is a vault split in half: the pages under one would be analysed while
        // navigation writes its guide under the other. Where the filesystem folds the
        // spellings, both names reach one directory and the vault genuinely works.
        for dir in &graph.scope.dirs {
            resolve_dir(root, dir)?;
        }

        let scanned = scan_vault_controlled(root, graph.scope.follow_links, read)?;
        let existence = scanned.existence(dirs)?;
        let excluded = Excludes::compile(&graph.scope.exclude)?;

        let managed = page_dirs(dirs);
        let in_scope = |page: &ScannedPage, scope: &[PathBuf]| {
            scope.iter().any(|dir| is_under(&page.id, dir))
                && !excluded.matches(&page.path)
                && !states_intent(page)
        };

        Ok(Self {
            link_sources: scanned
                .iter()
                .filter(|p| in_scope(p, &graph.scope.dirs) || in_scope(p, &managed))
                .cloned()
                .collect(),
            pages: scanned
                .iter()
                .filter(|p| in_scope(p, &graph.scope.dirs))
                .cloned()
                .collect(),
            scanned,
            existence,
        })
    }
}

/// Whether a page asserts INTENT rather than knowledge.
///
/// The task board is the one managed page that is forward-looking, and it SHRINKS: a line is
/// removed when the box is ticked. Both properties break what the link views are for. As a
/// citation source it would make a concept's evidence appear when a to-do was written down and
/// disappear when it was finished — against the rule that concept links only ever accumulate,
/// and it would spend an LLM session rewriting that concept's synthesis on each move. As a
/// checked link source it would fail the nightly `graph lint` for naming a page that does not
/// exist yet, which on a realized-only vault is exactly what a task about tomorrow does.
///
/// Recognised by what the page DECLARES, not by where it sits: the board's file name is
/// configurable, and this crate resolves its own configuration without reading `personal`.
/// The page still EXISTS — a link TO it resolves — it is only never read as evidence.
pub(crate) fn states_intent(page: &ScannedPage) -> bool {
    page.format.as_deref() == Some(lk_core::vault_path::TASK_BOARD_FORMAT)
}

/// Whether this scanned page is real citation evidence, rather than a concept or board.
/// Shares the source eligibility used by backlink reconciliation.
pub fn is_citation_origin(
    page: &ScannedPage,
    dirs: &VaultDirs,
    existence: &VaultExistence,
) -> bool {
    is_valid_source(&page.path, dirs) && !states_intent(page) && !existence.is_reserved(&page.id)
}

/// The directory a configured vault-relative path names, matched segment by segment under the
/// same folding that decides scope membership — so a configured `wiki` finds a `Wiki/` on disk
/// whether or not the filesystem folds the spelling for us.
fn resolve_dir(root: &Path, dir: &Path) -> Result<PathBuf, GraphError> {
    let mut at = root.to_path_buf();
    for segment in dir.components() {
        let Component::Normal(segment) = segment else {
            continue;
        };
        let name = segment.to_string_lossy();
        // The configured path resolving IS the answer, and nothing beside it can make it
        // ambiguous: reads and writes both go to this directory, so the vault works. Asking a
        // further question here is what made an empty `.daily` — a directory the scan refuses to
        // look inside — remove the whole `daily/` tree from the checked set, and `graph broken`
        // report 0 on a vault with dead links.
        let exact = at.join(&*name);
        if lk_core::fs::is_dir(&exact) {
            at = exact;
            continue;
        }
        // It does not resolve, so the analysis would be empty. A directory the FILESYSTEM would
        // call the same name is worth naming — that is a vault split in half, pages under one
        // spelling and navigation written under the other. Anything else is a typo.
        let siblings: Vec<String> = std::fs::read_dir(&at)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| lk_core::fs::is_dir(entry.path()))
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        return match match_segment(&siblings, &name) {
            SegmentMatch::None => Err(GraphError::ScanDirNotFound(root.join(dir))),
            SegmentMatch::One(found) | SegmentMatch::Ambiguous(found, _) => {
                Err(GraphError::DirSpelling {
                    configured: dir.to_path_buf(),
                    on_disk: PathBuf::from(found),
                })
            }
        };
    }
    Ok(at)
}

/// Which directory a configured name reaches when the configured path itself does not resolve.
///
/// Pure, so the rule can be tested where the filesystem cannot say it: the cases that matter
/// only arise where two spellings stay apart, which the development machine folds.
///
/// Compared with [`lk_core::fs::names_fold_together`] — case and Unicode normalization, the
/// union of what the filesystems this ships to collapse. NOT `slugify`, which is the CONCEPT
/// name rule: it folds every run of non-alphanumerics too, so it called `daily_`, `daily-` and
/// `.daily` spellings of `daily` — names no filesystem confuses.
#[derive(Debug, PartialEq, Eq)]
enum SegmentMatch {
    None,
    One(String),
    Ambiguous(String, String),
}

fn match_segment(siblings: &[String], want: &str) -> SegmentMatch {
    let mut folded = siblings
        .iter()
        .filter(|s| lk_core::fs::names_fold_together(s, want));
    match (folded.next(), folded.next()) {
        (None, _) => SegmentMatch::None,
        (Some(one), None) => SegmentMatch::One(one.clone()),
        (Some(a), Some(b)) => SegmentMatch::Ambiguous(a.clone(), b.clone()),
    }
}

/// Every vault-relative page directory that exists on disk — anything this tool writes a page
/// into. Missing directories are skipped so a partially-populated vault doesn't error out.
fn page_dirs(dirs: &VaultDirs) -> Vec<PathBuf> {
    // Every one of them, unconditionally. Membership is decided by `under` over page ids, so a
    // directory the vault has not created yet simply matches nothing — while a filesystem check
    // here could DROP a directory that does exist, and dropping `daily` takes every link written
    // on a daily page out of the checked set without saying so.
    [&dirs.wiki, &dirs.daily, &dirs.personal, &dirs.synthesis]
        .iter()
        .map(|s| PathBuf::from(s.as_str()))
        .collect()
}

#[cfg(test)]
fn parse_file(path: &Path, root: &Path) -> Result<ScannedPage, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    Ok(parse_content(path, root, &raw))
}

pub(crate) fn parse_content(path: &Path, root: &Path, raw: &str) -> ScannedPage {
    // A page's links live in its BODY, so the body comes from the page's own delimiters and a
    // frontmatter that does not parse costs only the title. Taking the whole page as unreadable
    // instead loses every link it wrote: a broken one goes unreported, and each page it cited
    // reads as an orphan. That the frontmatter is unparseable is a defect in its own right, and
    // `lore doctor` is what reports it — the scan's question is what the page points at.
    let parts = frontmatter::split_page(raw);
    let parsed = frontmatter::parse_page(raw).ok();
    let format = parsed
        .as_ref()
        .and_then(|page| page.frontmatter.get("type"))
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    let title = parsed
        .as_ref()
        .and_then(|page| frontmatter_title(&page.frontmatter))
        .or_else(|| extract_first_heading(&parts.body))
        .unwrap_or_else(|| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("untitled")
                .to_owned()
        });

    let rel = path.strip_prefix(root).unwrap_or(path);

    let mut outgoing = Vec::new();
    let mut seen = HashSet::new();
    for dest in link::extract_dests(&parts.body) {
        // Only `.md` destinations address knowledge pages; a link to any other file
        // (an attachment) is not a graph edge.
        if !Path::new(&dest).extension().is_some_and(|ext| ext == "md") {
            continue;
        }
        // Escapes the vault root: keep the destination as written — it names no file in the
        // vault, so it is reported broken rather than dropped, and it carries no page id.
        let link = match link::resolve_dest(rel, &dest) {
            Some(resolved) => Link::to(&address(&resolved)),
            None => Link::outside(&dest),
        };
        // Deduped by ADDRESS, not by id: two dead spellings of one id are two broken links,
        // and each names its own repair.
        if !link.dest.is_empty() && seen.insert(link.dest.clone()) {
            outgoing.push(link);
        }
    }

    ScannedPage {
        rss_evidence: parsed.as_ref().is_some_and(|p| {
            p.frontmatter
                .get(lk_core::rss_evidence::CONCEPT_EVIDENCE_FIELD)
                .is_some()
        }),
        revision: parsed.as_ref().map(lk_core::concept::source_revision),
        id: page_id(rel),
        path: rel.to_path_buf(),
        format,
        title,
        outgoing,
        read_error: None,
    }
}

fn frontmatter_title(fm: &Frontmatter) -> Option<String> {
    fm.get("title")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .filter(|s| !s.is_empty())
}

fn extract_first_heading(body: &str) -> Option<String> {
    for line in body.lines() {
        let trimmed = line.trim();
        if let Some(heading) = trimmed.strip_prefix("# ") {
            return Some(heading.trim().to_owned());
        }
    }
    None
}

/// Every page on disk, for the integrity checks that must reason about the vault rather than
/// the analysis scope (`graph.scope.dirs`): a `wiki/` concept linking a `daily/` page is not a
/// broken link, and a concept linked only from `daily/` is not an orphan.
///
/// Built from a scan of the vault ROOT, so "absent" means absent from the vault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultExistence {
    exact_ids: HashMap<String, String>,
    /// Each page's owner: the address of the file it reaches, shared by its symlink spellings
    /// but not by distinct hard-link entries.
    owners: HashMap<String, PathBuf>,
    archives: HashSet<String>,
    /// Requested alias -> actual scanned address, verified on this filesystem.
    aliases: HashMap<String, String>,
    knowledge: HashSet<String>,
    /// Exact guide IDs plus only aliases verified to reach the same runtime files.
    reserved: HashSet<String>,
    linked: HashSet<String>,
}

impl VaultExistence {
    /// Pure construction establishes only exact addresses, never filesystem aliases.
    pub fn build(pages: &[ScannedPage], dirs: &VaultDirs) -> Self {
        let reserved: HashSet<_> = reserved_page_ids(Path::new(&dirs.wiki))
            .into_iter()
            .collect();
        let mut existence = Self {
            exact_ids: pages
                .iter()
                .map(|page| (address(&page.path), page.id.clone()))
                .collect(),
            owners: pages
                .iter()
                .map(|page| (page.id.clone(), page.path.clone()))
                .collect(),
            aliases: HashMap::new(),
            archives: HashSet::new(),
            knowledge: pages
                .iter()
                .filter(|page| !reserved.contains(&page.id))
                .map(|page| page.id.clone())
                .collect(),
            linked: HashSet::new(),
            reserved,
        };
        existence.refresh_linked(pages);
        existence
    }

    /// [`Self::build`] with each page's verified owner and what the filesystem answers beyond
    /// the pages.
    fn resolve(pages: &VaultPages, dirs: &VaultDirs, surroundings: &Surroundings) -> Self {
        let mut existence = Self::build(pages, dirs);
        let guides = surroundings.guides.values().collect::<HashSet<_>>();
        let mut spellings = surroundings
            .linked
            .values()
            .filter_map(|linked| surroundings.owner(linked))
            .map(|owner| (owner, BTreeSet::new()))
            .collect::<HashMap<_, _>>();
        for (path, file) in &pages.files {
            let id = &pages.pages[file.page].id;
            existence.owners.insert(id.clone(), file.owner.clone());
            if guides.contains(&file.owner) {
                existence.reserved.insert(id.clone());
                existence.knowledge.remove(id);
            }
            if let Some(spellings) = spellings.get_mut(file.owner.as_path()) {
                spellings.insert(path.clone());
            }
        }
        for (dest, linked) in &surroundings.linked {
            if linked.is_archive {
                existence.archives.insert(dest.clone());
            } else if let Some(owner) = surroundings.owner(linked)
                && let Some(actual) = lk_vault::known_address(owner, &spellings[owner])
            {
                existence.aliases.insert(dest.clone(), address(&actual));
            }
        }
        existence.refresh_linked(pages);
        existence
    }

    fn refresh_linked(&mut self, pages: &[ScannedPage]) {
        self.linked = pages
            .iter()
            .filter(|page| !self.is_reserved(&page.id))
            .flat_map(|page| {
                page.outgoing.iter().filter_map(|link| {
                    let id = self.reached(link)?;
                    (id != page.id && self.is_knowledge(id)).then(|| id.to_owned())
                })
            })
            .collect();
    }

    /// The owner of the page `id`, from the file its address reached when this was built.
    pub fn owner(&self, id: &str) -> Option<&Path> {
        self.owners.get(id).map(PathBuf::as_path)
    }

    pub fn is_reserved(&self, id: &str) -> bool {
        self.reserved.contains(id)
    }

    pub fn is_resolvable(&self, dest: &str) -> bool {
        self.exact_ids.contains_key(dest)
            || self.aliases.contains_key(dest)
            || self.archives.contains(dest)
    }

    /// An exact existing address is never another file's respelling.
    pub fn respelled<'a>(&'a self, dest: &str) -> Option<&'a str> {
        if self.exact_ids.contains_key(dest) {
            return None;
        }
        self.aliases.get(dest).map(String::as_str)
    }

    pub fn reached<'a>(&'a self, link: &Link) -> Option<&'a str> {
        self.exact_ids
            .get(&link.dest)
            .or_else(|| {
                self.aliases
                    .get(&link.dest)
                    .and_then(|actual| self.exact_ids.get(actual))
            })
            .map(String::as_str)
    }

    /// Whether a resolved link target addresses a KNOWLEDGE page — the question orphan
    /// connectivity asks, where reaching a generated guide is not knowledge connectivity.
    pub fn is_knowledge(&self, target: &str) -> bool {
        self.knowledge.contains(target)
    }

    /// Whether `page_id` is the resolved target of a link from another page.
    pub fn is_linked(&self, page_id: &str) -> bool {
        self.linked.contains(page_id)
    }
}

/// True iff this vault-relative path can act as a citation *source* — an event,
/// work-log, synthesis, document, or exploration page where a concept appearance is
/// meaningful provenance. Concept-to-concept links and navigation pages are excluded:
/// cross-references between concepts are curated structure (`## Related`), not activity.
/// Single-sourced here as THE definition of "a real source" — `backlinks` (what fills
/// `## Sources`) resolves citations through it.
pub(crate) fn is_valid_source(path: &Path, dirs: &VaultDirs) -> bool {
    let id = path_slug(path);
    let wiki = Path::new(&dirs.wiki);
    [
        Path::new(&dirs.daily).to_path_buf(),
        Path::new(&dirs.personal).to_path_buf(),
        Path::new(&dirs.synthesis).to_path_buf(),
        wiki.join(DOCUMENTS_SUBDIR),
        wiki.join(EXPLORATIONS_SUBDIR),
    ]
    .iter()
    .any(|dir| is_under(&id, dir))
}

/// Page ids of the generated entry/schema guides under `wiki_dir`, e.g.
/// `wiki/index` and `wiki/AGENTS`. Graph analysis follows the same reserved
/// addresses as [`lk_core::vault_path::RESERVED_WIKI_FILES`].
fn reserved_page_ids(wiki_dir: &Path) -> Vec<String> {
    lk_core::vault_path::RESERVED_WIKI_FILES
        .iter()
        .map(|name| page_id(&wiki_dir.join(name)))
        .collect()
}

/// A lossless textual page key. Slug normalization is deliberately not identity.
pub fn page_id(path: &Path) -> String {
    address(&path.with_extension(""))
}

fn address(path: &Path) -> String {
    path.to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/")
}

/// A vault-relative path as one comparable address: separators normalized to `/`, and the text
/// to Unicode NFC.
///
/// The spelling IS the address — a link resolves to a file only if the path it names is the one
/// on disk — but two byte sequences can spell the same name. A composed and a decomposed Hangul
/// filename look identical, address the same file on every filesystem that stores either, and
/// differ as strings; HFS+ decomposed on write, APFS keeps what it is given, and a sync tool
/// can hand a vault both. Comparing without normalizing would report every link into such a
/// directory broken, which is Unicode canonical equivalence being ignored rather than a defect
/// in the vault. Both sides of every comparison come through here, so they cannot disagree.
pub fn rel_str(rel: &Path) -> String {
    use unicode_normalization::UnicodeNormalization;
    address(rel).nfc().collect()
}

/// Two files whose paths slugify to ONE page id.
///
/// The id is the graph's node key, so only one of them can hold the node: the other's edges are
/// attributed to its twin, and it is absent from every list derived from the node map while
/// still counted in the totals. `wiki/documents/A B.md` beside `wiki/documents/a-b.md` is enough
/// — no exotic filesystem needed — which is why this is reported rather than resolved: which of
/// the two the tool should keep is not its call to make.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AddressCollision {
    pub id: String,
    pub paths: Vec<String>,
}

pub fn address_collisions(pages: &[ScannedPage]) -> Vec<AddressCollision> {
    let mut by_id: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for page in pages {
        by_id
            .entry(path_slug(&page.path))
            .or_default()
            .push(address(&page.path));
    }
    by_id
        .into_iter()
        .filter(|(_, paths)| paths.len() > 1)
        .map(|(id, mut paths)| {
            paths.sort();
            AddressCollision {
                id: id.to_owned(),
                paths,
            }
        })
        .collect()
}

/// The `graph.scope.exclude` globs as a predicate over a vault-relative path.
///
/// Exclusion narrows the ANALYSIS — which pages are graph nodes — not the vault. An excluded
/// page still exists, so a link to it resolves; its existence is not the exclusion's business.
/// Integrity commands therefore scan without the globs and apply this to the node set.
pub struct Excludes(GlobSet);

impl Excludes {
    pub fn compile(patterns: &[String]) -> Result<Self, GraphError> {
        build_exclude_set(patterns).map(Self)
    }

    /// Matched against the same form the scan uses: vault-relative, `/`-separated.
    pub fn matches(&self, rel: &Path) -> bool {
        self.0.is_match(address(rel).as_str())
    }
}

fn build_exclude_set(patterns: &[String]) -> Result<GlobSet, GraphError> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let glob = Glob::new(pattern)
            .map_err(|e| GraphError::InvalidExclude(pattern.clone(), e.to_string()))?;
        builder.add(glob);
    }
    builder
        .build()
        .map_err(|e| GraphError::InvalidExclude("<set>".to_string(), e.to_string()))
}

#[cfg(test)]
mod tests {
    /// Links as the ADDRESSES they name, which is what existence is asked about.
    fn dests(page: &ScannedPage) -> Vec<&str> {
        page.outgoing.iter().map(|l| l.dest.as_str()).collect()
    }

    /// A directory symlink, or `false` where the platform or filesystem refuses one. Windows
    /// needs a privilege most accounts lack, so the caller treats absence as "skip this case".
    fn symlink_dir(target: &std::path::Path, link: &std::path::Path) -> bool {
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(target, link);
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_dir(target, link);
        made.is_ok()
    }

    use super::*;
    use lk_core::vault_path::is_concept_page;

    #[cfg(unix)]
    #[test]
    fn literal_posix_backslashes_keep_distinct_graph_addresses() {
        let root = tempfile::tempdir().unwrap();
        let literal = r"wiki/documents/a\b.md";
        let nested = "wiki/documents/a/b.md";
        std::fs::create_dir_all(root.path().join("wiki/documents/a")).unwrap();
        std::fs::write(
            root.path().join(literal),
            "---\ntype: document\n---\n[Nested](a/b.md)\n",
        )
        .unwrap();
        std::fs::write(
            root.path().join(nested),
            "---\ntype: document\n---\n[Literal](../a%5Cb.md)\n",
        )
        .unwrap();
        let pages = scan_vault(root.path(), false).unwrap();
        assert_eq!(pages.len(), 2);
        assert_ne!(page_id(Path::new(literal)), page_id(Path::new(nested)));
        assert_eq!(page_id(Path::new(literal)), r"wiki/documents/a\b");
        assert_eq!(rel_str(Path::new(literal)), literal);
        assert!(address_collisions(&pages).is_empty());
        let existence = pages.existence(&VaultDirs::default()).unwrap();
        assert!(existence.is_resolvable(literal));
        assert!(existence.is_resolvable(nested));
        assert_eq!(
            existence.reached(&Link::to(literal)),
            Some(r"wiki/documents/a\b")
        );
        assert_eq!(
            existence.reached(&Link::to(nested)),
            Some("wiki/documents/a/b")
        );
        let excludes = Excludes::compile(&["wiki/documents/a/*.md".into()]).unwrap();
        assert!(!excludes.matches(Path::new(literal)));
        assert!(excludes.matches(Path::new(nested)));
    }

    #[test]
    fn pure_existence_never_infers_case_aliases_or_respells_exact_addresses() {
        let pages = vec![
            ScannedPage {
                read_error: None,
                rss_evidence: false,
                id: "wiki/lower".into(),
                path: "wiki/lower.md".into(),
                ..Default::default()
            },
            ScannedPage {
                read_error: None,
                rss_evidence: false,
                id: "wiki/Lower".into(),
                path: "wiki/Lower.md".into(),
                ..Default::default()
            },
        ];
        let existence = VaultExistence::build(&pages, &VaultDirs::default());
        assert!(!existence.is_resolvable("wiki/LOWER.md"));
        assert_eq!(existence.reached(&Link::to("wiki/LOWER.md")), None);
        assert_eq!(existence.respelled("wiki/lower.md"), None);
        assert_eq!(existence.respelled("wiki/Lower.md"), None);
        assert_eq!(
            existence.reached(&Link::to("wiki/Lower.md")),
            Some("wiki/Lower")
        );
    }

    #[test]
    fn preserved_manual_markdown_resolves_but_is_not_a_second_knowledge_origin() {
        use lk_core::manual_original::{
            ManualBundleCapture, ManualBundleManifest, ManualBundleMember, ORIGINAL_SCHEME,
            OriginalDigest,
        };
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let raw = b"# Raw original\n[Not a managed citation](missing.md)\n".to_vec();
        let capture = ManualBundleCapture {
            source_file: "/removed/inbox/n.md".into(),
            manifest: ManualBundleManifest {
                schema: ORIGINAL_SCHEME.into(),
                entry: "n.md".into(),
                members: vec![ManualBundleMember {
                    path: "n.md".into(),
                    bytes: raw.len(),
                    revision: OriginalDigest::of(&raw),
                }],
                unsupported: vec![],
            },
            contents: vec![
                lk_core::captured_file::CapturedFile::capture(raw.as_slice(), raw.len()).unwrap(),
            ],
        };
        let session = lk_vault::MutationSession::acquire(root).unwrap();
        let reference = lk_vault::publish_manual_original(&session, &capture).unwrap();
        drop(session);
        std::fs::create_dir_all(root.join("wiki")).unwrap();
        let original = reference.entry_vault_path().unwrap();
        std::fs::write(
            root.join("wiki/source.md"),
            format!("# Imported\n[Original](../{original})\n"),
        )
        .unwrap();
        let pages = scan_vault(root, false).unwrap();
        assert_eq!(pages.len(), 1);
        let dirs = VaultDirs::default();
        let existence = pages.existence(&dirs).unwrap();
        assert!(existence.is_resolvable(&original));
        assert!(!existence.is_knowledge(&page_id(Path::new(&original))));
        assert!(existence.reached(&Link::to(&original)).is_none());
        assert!(crate::graph::broken_links(&pages, &existence, &dirs).is_empty());
        std::fs::remove_file(root.join(&original)).unwrap();
        let existence = pages.existence(&dirs).unwrap();
        assert_eq!(
            crate::graph::broken_links(&pages, &existence, &dirs).len(),
            1
        );
    }

    #[test]
    fn archived_evidence_resolves_without_entering_the_knowledge_graph() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("wiki")).unwrap();
        std::fs::write(root.path().join("wiki/source.md"), "# Original evidence\n").unwrap();
        let evidence = lk_vault::archive_evidence(root.path(), &["wiki/source.md".into()]).unwrap();
        let archive = format!(".lorekeeper/evidence/{}.md", evidence.citations[0].revision);
        std::fs::remove_file(root.path().join("wiki/source.md")).unwrap();
        std::fs::create_dir_all(root.path().join(".trash")).unwrap();
        std::fs::write(root.path().join(".trash/deleted.md"), "# Deleted\n").unwrap();
        std::fs::write(root.path().join(".lorekeeper/private.md"), "# State\n").unwrap();
        std::fs::write(
            root.path().join("wiki/review.md"),
            format!("# Review\n[Evidence](../{archive})\n[Trash](../.trash/deleted.md)\n[State](../.lorekeeper/private.md)\n"),
        ).unwrap();
        let pages = scan_vault(root.path(), false).unwrap();
        assert_eq!(pages.len(), 1);
        let dirs = VaultDirs::default();
        let existence = pages.existence(&dirs).unwrap();
        assert!(existence.is_resolvable(&archive));
        assert_eq!(existence.reached(&Link::to(&archive)), None);
        assert!(!existence.is_knowledge(&page_id(Path::new(&archive))));
        assert!(!existence.is_linked("wiki/review"));
        let broken = crate::graph::broken_links(&pages, &existence, &dirs);
        assert_eq!(broken.len(), 2);
        assert!(broken.iter().all(|link| link.target != archive));

        std::fs::write(root.path().join(&archive), "# Tampered\n").unwrap();
        assert!(matches!(
            pages.existence(&dirs),
            Err(GraphError::Vault(lk_vault::VaultError::Frontmatter(_)))
        ));
        std::fs::remove_file(root.path().join(&archive)).unwrap();
        let existence = pages.existence(&dirs).unwrap();
        assert!(!existence.is_resolvable(&archive));
        assert_eq!(
            crate::graph::broken_links(&pages, &existence, &dirs).len(),
            3
        );
    }

    #[test]
    fn production_existence_checks_case_aliases_once_on_the_host_filesystem() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("wiki")).unwrap();
        std::fs::write(root.path().join("wiki/lower.md"), "# Lower\n").unwrap();
        std::fs::write(root.path().join("wiki/citer.md"), "[Lower](LOWER.md)\n").unwrap();
        let pages = scan_vault(root.path(), false).unwrap();
        let existence = pages.existence(&VaultDirs::default()).unwrap();
        let aliases = root.path().join("wiki/LOWER.md").is_file();
        assert_eq!(existence.is_resolvable("wiki/LOWER.md"), aliases);
        assert_eq!(
            existence.reached(&Link::to("wiki/LOWER.md")),
            aliases.then_some("wiki/lower")
        );
        assert_eq!(
            existence.respelled("wiki/LOWER.md"),
            aliases.then_some("wiki/lower.md")
        );
    }

    #[test]
    fn page_keys_keep_distinct_punctuation_and_exact_case() {
        assert_ne!(
            page_id(Path::new("wiki/a-b.md")),
            page_id(Path::new("wiki/a_b.md"))
        );
        let pages = vec![
            ScannedPage {
                read_error: None,
                rss_evidence: false,
                id: page_id(Path::new("wiki/a-b.md")),
                path: "wiki/a-b.md".into(),
                ..Default::default()
            },
            ScannedPage {
                read_error: None,
                rss_evidence: false,
                id: page_id(Path::new("wiki/a_b.md")),
                path: "wiki/a_b.md".into(),
                ..Default::default()
            },
        ];
        let existence = VaultExistence::build(&pages, &VaultDirs::default());
        assert_eq!(
            existence.reached(&Link::to("wiki/a-b.md")),
            Some("wiki/a-b")
        );
        assert_eq!(
            existence.reached(&Link::to("wiki/a_b.md")),
            Some("wiki/a_b")
        );
    }

    #[cfg(unix)]
    #[test]
    fn incomplete_directory_traversal_is_an_error() {
        let root = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(root.path(), root.path().join("loop")).unwrap();
        let error = scan_vault(root.path(), true).unwrap_err();
        assert!(error.to_string().contains("incomplete vault traversal"));
    }

    #[cfg(unix)]
    #[test]
    fn scan_accepts_internal_aliases_and_rejects_external_pages_and_directories() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("page.md"), "Internal page.").unwrap();
        std::fs::write(outside.path().join("page.md"), "External page.").unwrap();
        let alias = root.path().join("alias.md");
        std::os::unix::fs::symlink("page.md", &alias).unwrap();
        assert_eq!(scan_vault(root.path(), false).unwrap().len(), 2);
        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(outside.path().join("page.md"), &alias).unwrap();
        for follow in [false, true] {
            assert!(
                scan_vault(root.path(), follow)
                    .unwrap_err()
                    .to_string()
                    .contains("escapes vault")
            );
        }
        std::fs::remove_file(alias).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("external")).unwrap();
        assert_eq!(scan_vault(root.path(), false).unwrap().len(), 1);
        assert!(
            scan_vault(root.path(), true)
                .unwrap_err()
                .to_string()
                .contains("escapes vault")
        );
    }

    #[test]
    fn pure_existence_reserves_only_exact_guide_addresses() {
        let existence = VaultExistence::build(&[], &VaultDirs::default());
        let is_reserved = |id: &str| existence.is_reserved(id);
        assert!(is_reserved("wiki/index"));
        assert!(!is_reserved("wiki/log"));
        assert!(!is_reserved("wiki/map"));
        assert!(!is_reserved("wiki/catalog/0-0"));
        assert!(!is_reserved("wiki/catalogue/topic"));
        assert!(is_reserved("wiki/AGENTS"));
        assert!(!is_reserved("wiki/agents"));
        assert!(!is_reserved("wiki/index!"));
        assert!(!is_reserved("wiki/AGENTS!"));
        assert!(!is_reserved("wiki/index.v2"));
        // Real knowledge nodes are NOT reserved.
        assert!(!is_reserved("wiki/concepts/rag"));
        assert!(!is_reserved("wiki/documents/report"));
        // A concept whose slug merely contains "index" is not a meta page.
        assert!(!is_reserved("wiki/concepts/index-fund"));
    }

    /// `is_valid_source` is the single definition of what may cite a concept, and
    /// `backlinks-sync` derives every concept's sources section and `source_count` from
    /// exactly the pages it admits — wiping any entry not backed by an admitted one. So a
    /// page class dropped here does not merely go uncounted: its citations are erased from
    /// the concept pages that carry them, with nothing left recording that they existed.
    /// Each accepted root therefore needs its own case; covering one incidentally leaves the
    /// rest free to be narrowed silently.
    #[test]
    fn every_page_class_that_may_cite_a_concept_is_admitted() {
        let dirs = VaultDirs::default();
        for cites in [
            "daily/team-slack/2026-05-22.md",
            "me/work-log/2026-05-22.md",
            "synthesis/weekly/2026-W21.md",
            "wiki/documents/report.md",
            "wiki/explorations/why-rag.md",
        ] {
            assert!(
                is_valid_source(Path::new(cites), &dirs),
                "{cites} may cite a concept"
            );
        }
        // A concept's own links are curated structure, not provenance, and the meta pages
        // are generated FROM the graph — admitting either would cite from the output.
        for not_a_source in [
            "wiki/concepts/rag.md",
            "wiki/index.md",
            "wiki/log.md",
            "wiki/map.md",
            "wiki/AGENTS.md",
        ] {
            assert!(
                !is_valid_source(Path::new(not_a_source), &dirs),
                "{not_a_source} is not provenance"
            );
        }
    }

    #[test]
    fn an_unparseable_page_still_exists() {
        // Its id comes from the PATH, so nothing inside the file is needed to know it is there.
        // Dropping it would make a link to a real file on disk read as broken.
        let tmp = tempfile::TempDir::new().unwrap();
        let wiki = tmp.path().join("wiki");
        std::fs::create_dir_all(&wiki).unwrap();
        std::fs::write(wiki.join("good.md"), "---\nid: good\n---\n\n# Good\n").unwrap();
        std::fs::write(wiki.join("broken.md"), "---\nid: broken\ntitle: unclosed\n").unwrap();

        let pages = scan_vault(tmp.path(), false).unwrap();
        assert!(pages.iter().all(|page| page.read_error.is_none()));

        let ids: Vec<&str> = pages.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["wiki/broken", "wiki/good"]);
        let unparseable = pages.iter().find(|p| p.id == "wiki/broken").unwrap();
        assert!(
            unparseable.outgoing.is_empty(),
            "a page whose body did not parse contributes no links"
        );
    }

    #[test]
    fn a_failed_read_retains_its_address_and_same_read_diagnostic() {
        let root = tempfile::tempdir().unwrap();
        let path = PathBuf::from("wiki/documents/unreadable.md");
        std::fs::create_dir_all(root.path().join(path.parent().unwrap())).unwrap();
        std::fs::write(root.path().join(&path), [0xff]).unwrap();
        let scanned = scan_vault(root.path(), false).unwrap();
        let page = &scanned[0];
        assert_eq!(page.path, path);
        assert_eq!(page.id, "wiki/documents/unreadable");
        assert!(page.outgoing.is_empty());
        assert!(page.revision.is_none());
        assert_eq!(scanned.file_revisions()[&path], None);
        assert_eq!(
            page.read_error.as_ref().unwrap().kind,
            std::io::ErrorKind::InvalidData
        );
        assert!(
            matches!(page.require_readable(), Err(GraphError::UnreadablePage { path: failed, .. }) if failed == path)
        );
        let existence = scanned.existence(&VaultDirs::default()).unwrap();
        assert!(existence.is_resolvable("wiki/documents/unreadable.md"));
        assert_eq!(std::fs::read(root.path().join(path)).unwrap(), [0xff]);
    }

    #[cfg(unix)]
    #[test]
    fn a_rescan_derives_again_only_what_a_changed_page_owner_or_linked_file_touches() {
        let root = tempfile::tempdir().unwrap();
        let concepts = root.path().join("wiki/concepts");
        std::fs::create_dir_all(&concepts).unwrap();
        let topic = concepts.join("topic.md");
        std::fs::write(&topic, "# Topic\n").unwrap();
        std::fs::write(concepts.join("citer.md"), "[Hidden](../../.kept/a.md)\n").unwrap();
        let dirs = VaultDirs::default();
        let read = lk_vault::ReadControl::default().with_immediate_page_reuse();
        let scan = || scan_vault_controlled(root.path(), false, &read).unwrap();
        let first = scan();
        let relations = first.relations(&dirs).unwrap();
        assert!(Arc::ptr_eq(&first, &scan()));
        assert!(Arc::ptr_eq(&relations, &first.relations(&dirs).unwrap()));

        // A linked file that is no page appears without any page changing.
        std::os::unix::fs::symlink("wiki/concepts", root.path().join(".kept")).unwrap();
        std::fs::rename(&topic, concepts.join("a.md")).unwrap();
        let renamed = scan();
        assert!(!Arc::ptr_eq(&first, &renamed));
        let linked = Link::to(".kept/a.md");
        let reached = renamed.existence(&dirs).unwrap();
        assert_eq!(reached.reached(&linked), Some("wiki/concepts/a"));
        std::fs::remove_file(root.path().join(".kept")).unwrap();
        assert!(Arc::ptr_eq(&renamed, &scan()));
        assert_eq!(renamed.existence(&dirs).unwrap().reached(&linked), None);

        // A page link that reaches another entry of the same file has another owner.
        let page = concepts.join("link.md");
        std::os::unix::fs::symlink("a.md", &page).unwrap();
        std::fs::hard_link(concepts.join("a.md"), concepts.join("b.md")).unwrap();
        let before = scan();
        std::fs::remove_file(&page).unwrap();
        std::os::unix::fs::symlink("b.md", &page).unwrap();
        let owner = |pages: &VaultPages| {
            let existence = pages.existence(&dirs).unwrap();
            existence.owner("wiki/concepts/link").unwrap().to_path_buf()
        };
        assert_eq!(owner(&before), Path::new("wiki/concepts/a.md"));
        assert_eq!(owner(&scan()), Path::new("wiki/concepts/b.md"));

        std::fs::write(concepts.join("citer.md"), "[A](a.md)\n").unwrap();
        assert!(
            scan()
                .existence(&dirs)
                .unwrap()
                .is_linked("wiki/concepts/a")
        );
    }

    #[test]
    fn a_link_that_leaves_the_vault_addresses_no_page() {
        // `path_slug` DROPS `..` segments, so an escaping destination would fold onto whatever
        // real page its tail names: credited as a citation of it, exempting it from orphan
        // detection and adding a graph edge — while `broken` reported the same link dead.
        let tmp = tempfile::TempDir::new().unwrap();
        let daily = tmp.path().join("daily/src");
        std::fs::create_dir_all(&daily).unwrap();
        std::fs::create_dir_all(tmp.path().join("wiki/concepts")).unwrap();
        std::fs::write(tmp.path().join("wiki/concepts/kubernetes.md"), "# K8s\n").unwrap();
        std::fs::write(
            daily.join("2026-01-03.md"),
            "# Day\n\n[K8s](../../../wiki/concepts/kubernetes.md)\n",
        )
        .unwrap();

        let pages = scan_vault(tmp.path(), false).unwrap();
        let citer = pages
            .iter()
            .find(|p| p.id == "daily/src/2026-01-03")
            .unwrap();
        assert_eq!(citer.outgoing.len(), 1);
        assert_eq!(citer.outgoing[0].id, None, "it names no page in this vault");

        let existence = VaultExistence::build(&pages, &VaultDirs::default());
        assert!(!existence.is_resolvable(&citer.outgoing[0].dest));
        assert!(
            !existence.is_linked("wiki/concepts/kubernetes"),
            "a link that leaves the vault is not a link to the page it happens to name"
        );
    }

    #[test]
    fn a_folded_directory_spelling_is_the_same_directory_to_every_consumer() {
        // Scope membership folds the spelling; `is_concept_page`/`is_valid_source` must fold it
        // the same way, or the vault is analysed by one and invisible to the other —
        // `backlinks-sync` recognizing no concept page at all.
        let dirs = VaultDirs::default();
        assert!(is_concept_page(Path::new("Wiki/concepts/x.md"), &dirs));
        assert!(is_concept_page(Path::new("wiki/concepts/x.md"), &dirs));
        assert!(!is_concept_page(Path::new("wiki/documents/x.md"), &dirs));
        assert!(is_valid_source(Path::new("Daily/src/2026-01-01.md"), &dirs));
        assert!(is_valid_source(Path::new("Wiki/documents/x.md"), &dirs));
        assert!(!is_valid_source(Path::new("wiki/concepts/x.md"), &dirs));
    }

    #[test]
    fn only_a_name_a_filesystem_could_confuse_answers_for_another() {
        // The rule, tested where the filesystem cannot say it: this machine folds `wiki` onto
        // `Wiki`, so a vault holding both as SEPARATE directories cannot be built here.
        //
        // `slugify` was the wrong comparison and cost the most: it folds every run of
        // non-alphanumerics, so an empty `.daily` — a directory the scan refuses to look inside —
        // read as a rival spelling of the daily page dir, took `daily` out of the checked set,
        // and `graph broken` reported 0 on a vault with dead links.
        let dirs = |v: &[&str]| v.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();

        for imposter in [".daily", "daily_", "daily-", "_daily", "daily.md", "dai-ly"] {
            assert_eq!(
                match_segment(&dirs(&[imposter]), "daily"),
                SegmentMatch::None,
                "{imposter} is a different name to every filesystem"
            );
        }
        assert_eq!(
            match_segment(&dirs(&["Wiki", "daily"]), "wiki"),
            SegmentMatch::One("Wiki".into()),
            "case is folded by APFS and NTFS"
        );
        assert_eq!(
            match_segment(&dirs(&["Wiki", "WIKI"]), "wiki"),
            SegmentMatch::Ambiguous("Wiki".into(), "WIKI".into())
        );
        assert_eq!(match_segment(&dirs(&["daily"]), "wiki"), SegmentMatch::None);
        assert_eq!(match_segment(&dirs(&[]), "wiki"), SegmentMatch::None);
    }

    #[test]
    fn a_configured_directory_is_resolved_the_way_the_filesystem_answers() {
        // Where both spellings reach one directory the vault works and its pages are analysed;
        // where they are kept apart the vault is split and running is worse than refusing.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("Wiki/concepts")).unwrap();
        std::fs::write(tmp.path().join("Wiki/concepts/x.md"), "# X\n").unwrap();
        let folds = tmp.path().join("wiki").is_dir();

        let mut config = GraphConfig::default();
        config.scope.dirs = vec![PathBuf::from("wiki")];
        let resolved = VaultViews::resolve(
            tmp.path(),
            &config,
            &VaultDirs::default(),
            &lk_vault::ReadControl::default(),
        );

        if folds {
            let views = resolved.expect("one directory under two names");
            assert_eq!(
                views
                    .pages
                    .iter()
                    .map(|p| p.id.as_str())
                    .collect::<Vec<_>>(),
                vec!["Wiki/concepts/x"]
            );
        } else {
            assert!(
                matches!(resolved, Err(GraphError::DirSpelling { .. })),
                "two directories must be refused, naming the spelling on disk"
            );
        }
    }

    #[test]
    fn a_sibling_no_filesystem_confuses_leaves_the_page_dirs_alone() {
        // The regression this replaces: an empty `.daily` beside `daily/` dropped every page
        // under `daily/` from the set whose links are checked, silently.
        let tmp = tempfile::tempdir().unwrap();
        for dir in ["wiki/concepts", "daily/notes", ".daily", "daily_", "_daily"] {
            std::fs::create_dir_all(tmp.path().join(dir)).unwrap();
        }
        std::fs::write(
            tmp.path().join("daily/notes/2026-05-24.md"),
            "# Day\n\n[Ghost](../../wiki/concepts/ghost.md)\n",
        )
        .unwrap();

        let mut config = GraphConfig::default();
        config.scope.dirs = vec![PathBuf::from("wiki")];
        let views = VaultViews::resolve(
            tmp.path(),
            &config,
            &VaultDirs::default(),
            &lk_vault::ReadControl::default(),
        )
        .unwrap();
        assert!(
            views
                .link_sources
                .iter()
                .any(|p| p.id == "daily/notes/2026-05-24"),
            "the daily page is still this tool's to check"
        );
    }

    #[test]
    fn a_configured_scope_directory_that_is_not_there_is_an_error() {
        // Not an empty analysis: structural checks would report a clean empty graph and
        // exit 0, and every analysis command would agree the vault has no pages.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("wiki")).unwrap();
        let mut config = GraphConfig::default();
        config.scope.dirs = vec![PathBuf::from("wikii")];
        assert!(
            VaultViews::resolve(
                tmp.path(),
                &config,
                &VaultDirs::default(),
                &lk_vault::ReadControl::default(),
            )
            .is_err()
        );
    }

    #[test]
    fn two_files_whose_names_differ_only_by_normalization_are_an_address_collision() {
        // Distinct normalization spellings collide on filesystems that fold Unicode names.
        // Report that portability conflict even when the current filesystem keeps the files
        // separate. This diagnostic does not make one file resolve as the other.
        use unicode_normalization::UnicodeNormalization;
        let composed = "wiki/concepts/개념.md".to_string();
        let decomposed: String = composed.nfd().collect();
        assert_ne!(composed, decomposed, "the two spellings differ as bytes");

        let pages = vec![
            ScannedPage {
                read_error: None,
                rss_evidence: false,
                id: path_slug(Path::new(&composed)),
                path: PathBuf::from(&composed),
                ..ScannedPage::default()
            },
            ScannedPage {
                read_error: None,
                rss_evidence: false,
                id: path_slug(Path::new(&decomposed)),
                path: PathBuf::from(&decomposed),
                ..ScannedPage::default()
            },
        ];
        let collisions = address_collisions(&pages);
        assert_eq!(collisions.len(), 1, "one address, two files");
        assert_eq!(collisions[0].paths.len(), 2);
    }

    #[test]
    fn a_decomposed_filename_answers_a_composed_link_only_when_the_filesystem_does() {
        // A composed link can reach a decomposed filename on a normalization-folding volume.
        // On a volume that distinguishes their bytes the missing spelling is a broken link.
        let tmp = tempfile::TempDir::new().unwrap();
        let concepts = tmp.path().join("wiki/concepts");
        std::fs::create_dir_all(&concepts).unwrap();
        let decomposed: String = {
            use unicode_normalization::UnicodeNormalization;
            "개념".nfd().collect()
        };
        std::fs::write(concepts.join(format!("{decomposed}.md")), "# 개념\n").unwrap();
        std::fs::write(concepts.join("cites.md"), "# Cites\n\n[개념](개념.md)\n").unwrap();

        let pages = scan_vault(tmp.path(), false).unwrap();
        let existence = pages.existence(&VaultDirs::default()).unwrap();
        let citer = pages
            .iter()
            .find(|p| p.id == "wiki/concepts/cites")
            .unwrap();
        assert_eq!(
            existence.is_resolvable(&citer.outgoing[0].dest),
            tmp.path().join(&citer.outgoing[0].dest).is_file(),
            "Unicode aliases follow the actual filesystem, not a normalization guess"
        );
    }

    #[test]
    fn a_page_whose_frontmatter_does_not_parse_still_links_what_it_links() {
        // The frontmatter is a mapping `serde_yaml` refuses (`title: Notes: today`), which is
        // exactly what an agent's `Edit` on a marker line produces. Dropping the body's links
        // with it reports one broken link fewer and one orphan more, both silently.
        let tmp = tempfile::TempDir::new().unwrap();
        let daily = tmp.path().join("daily/notes");
        std::fs::create_dir_all(&daily).unwrap();
        std::fs::write(
            daily.join("2026-05-24.md"),
            "---\nid: n\ntitle: Notes: today\n---\n\n# Notes\n\n[Cited](../../wiki/c.md)\n",
        )
        .unwrap();

        let pages = scan_vault(tmp.path(), false).unwrap();
        let page = pages
            .iter()
            .find(|p| p.id == "daily/notes/2026-05-24")
            .unwrap();
        assert_eq!(dests(page), vec!["wiki/c.md"]);
        assert_eq!(
            page.title, "Notes",
            "the title falls back to the body heading"
        );
    }

    #[test]
    fn vault_existence_tracks_ids_and_linked() {
        let pages = vec![
            ScannedPage {
                read_error: None,
                rss_evidence: false,
                id: "daily/team-slack/2026-05-22".to_owned(),
                path: PathBuf::from("daily/team-slack/2026-05-22.md"),
                title: "t".to_owned(),
                format: None,
                outgoing: vec![Link::to("wiki/concepts/confluence-cloud.md")],
                revision: None,
            },
            ScannedPage {
                read_error: None,
                rss_evidence: false,
                id: "wiki/concepts/confluence-cloud".to_owned(),
                path: PathBuf::from("wiki/concepts/confluence-cloud.md"),
                title: "Confluence Cloud".to_owned(),
                revision: None,
                format: None,
                outgoing: vec![],
            },
        ];
        let ex = VaultExistence::build(&pages, &VaultDirs::default());
        assert!(ex.is_resolvable("daily/team-slack/2026-05-22.md"));
        assert!(ex.is_resolvable("wiki/concepts/confluence-cloud.md"));
        assert!(!ex.is_resolvable("nope.md"));
        // The daily page links the concept → its page id is a link target.
        assert!(ex.is_linked("wiki/concepts/confluence-cloud"));
        // The daily page itself is linked by nobody.
        assert!(!ex.is_linked("daily/team-slack/2026-05-22"));
    }

    /// The board asserts intent, not knowledge: it is forward-looking and it SHRINKS when a box
    /// is ticked. As a citation source a concept's evidence would appear when a to-do was
    /// written down and disappear when it was finished; as a checked link source the nightly
    /// lint would fail for naming a page that does not exist yet.
    #[test]
    fn a_page_stating_intent_is_neither_evidence_nor_a_checked_link_source() {
        let tmp = tempfile::tempdir().unwrap();
        let personal = tmp.path().join("me");
        std::fs::create_dir_all(&personal).unwrap();
        std::fs::write(
            personal.join("tasks.md"),
            "---\ntype: task-board\n---\n\n## Today\n\n             - [ ] plan [Alpha](../wiki/concepts/alpha.md) and [Beta](../wiki/concepts/beta.md)\n",
        )
        .unwrap();
        std::fs::create_dir_all(tmp.path().join("wiki/concepts")).unwrap();
        std::fs::write(
            tmp.path().join("wiki/concepts/alpha.md"),
            "---\ntype: concept\n---\n\n# Alpha\n",
        )
        .unwrap();

        let views = VaultViews::resolve(
            tmp.path(),
            &GraphConfig::default(),
            &VaultDirs::default(),
            &lk_vault::ReadControl::default(),
        )
        .expect("scan");

        assert!(
            views.scanned.iter().any(|p| p.id == "me/tasks"),
            "the page still exists, so a link TO it resolves"
        );
        assert!(
            !views.link_sources.iter().any(|p| p.id == "me/tasks"),
            "and it is read as neither evidence nor a link to check"
        );
        assert!(!views.pages.iter().any(|p| p.id == "me/tasks"));
    }

    #[test]
    fn network_references_are_not_vault_edges() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("source.md");
        std::fs::write(
            &path,
            "[Docs](//docs.example.org/guide.md) [Local](/wiki/topic.md)",
        )
        .unwrap();
        let page = parse_file(&path, root.path()).unwrap();
        assert_eq!(dests(&page), ["wiki/topic.md"]);
    }

    #[cfg(windows)]
    #[test]
    fn literal_uri_backslashes_never_create_an_edge_to_a_nested_page() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("source.md");
        std::fs::write(&path, "[Literal](concepts%5Ctopic.md)").unwrap();
        let page = parse_file(&path, root.path()).unwrap();
        assert_eq!(page.outgoing, [Link::outside(r"concepts\topic.md")]);
    }

    #[test]
    fn parse_file_resolves_links_against_page_location() {
        let tmp = tempfile::tempdir().unwrap();
        let daily = tmp.path().join("daily/x");
        std::fs::create_dir_all(&daily).unwrap();
        std::fs::write(
            daily.join("2026-05-22.md"),
            "---\ntitle: Day\n---\n\n# Day\n\n\
             [K](../../wiki/concepts/kubernetes.md) and again \
             [K](../../wiki/concepts/kubernetes.md), plus [ext](https://x.y/z.md).\n",
        )
        .unwrap();
        let page = parse_file(&daily.join("2026-05-22.md"), tmp.path()).unwrap();
        assert_eq!(page.id, "daily/x/2026-05-22");
        assert_eq!(page.title, "Day");
        // Both links resolve to the same page id and dedupe; the external is skipped.
        assert_eq!(dests(&page), vec!["wiki/concepts/kubernetes.md"]);
    }

    #[test]
    fn parse_file_skips_non_md_destinations() {
        let tmp = tempfile::tempdir().unwrap();
        let wiki = tmp.path().join("wiki");
        std::fs::create_dir_all(&wiki).unwrap();
        std::fs::write(
            wiki.join("a.md"),
            "[pdf](../files/report.pdf) and [page](concepts/b.md)\n",
        )
        .unwrap();
        let page = parse_file(&wiki.join("a.md"), tmp.path()).unwrap();
        assert_eq!(dests(&page), vec!["wiki/concepts/b.md"]);
    }

    #[test]
    fn parse_file_keeps_escaping_dest_as_broken_target() {
        let tmp = tempfile::tempdir().unwrap();
        let wiki = tmp.path().join("wiki");
        std::fs::create_dir_all(&wiki).unwrap();
        std::fs::write(wiki.join("a.md"), "[out](../../outside/x.md)\n").unwrap();
        let page = parse_file(&wiki.join("a.md"), tmp.path()).unwrap();
        // The destination escapes the vault root: kept as written, never resolvable.
        assert_eq!(dests(&page), vec!["../../outside/x.md"]);
    }

    #[test]
    fn title_falls_back_to_heading_then_stem() {
        let tmp = tempfile::tempdir().unwrap();
        let wiki = tmp.path().join("wiki");
        std::fs::create_dir_all(&wiki).unwrap();
        std::fs::write(wiki.join("h.md"), "# Just A Heading\n\nbody\n").unwrap();
        std::fs::write(wiki.join("s.md"), "no heading here\n").unwrap();
        let h = parse_file(&wiki.join("h.md"), tmp.path()).unwrap();
        let s = parse_file(&wiki.join("s.md"), tmp.path()).unwrap();
        assert_eq!(h.title, "Just A Heading");
        assert_eq!(s.title, "s");
    }

    /// Two scope directories that name ONE directory must yield each page once. The
    /// filesystem calls them the same directory for spellings the config sees as distinct —
    /// case on macOS, NFC against NFD on APFS, a `.` segment — and a page scanned twice is
    /// scanned under two prefixes, so one copy types as a concept page and the other as a
    /// page citing it. `backlinks-sync` then writes the concept's own curated
    /// cross-references into its sources, which is the one thing citation derivation must
    /// never do. A `.` segment will not stand in for the case here: Rust's `Path` equality
    /// already folds it, so the text dedup this replaced would pass such a case while still
    /// failing on the spellings that actually occur. A second name for one directory is the
    /// real shape, and a symlink is the portable way to make one.
    #[test]
    fn a_page_reachable_at_two_addresses_exists_at_both() {
        let tmp = tempfile::tempdir().unwrap();
        let wiki = tmp.path().join("wiki");
        std::fs::create_dir_all(&wiki).unwrap();
        std::fs::write(wiki.join("a.md"), "# A\n\n[b](b.md)\n").unwrap();
        std::fs::write(wiki.join("b.md"), "# B\n").unwrap();
        if !symlink_dir(&wiki, &tmp.path().join("notes")) {
            return;
        }

        // `follow_links` is the vault owner declaring that a symlink is part of the vault, so
        // both spellings are addresses a reader can open — and a link to either resolves.
        // Collapsing them onto one would make the other read as broken, and which of the two
        // survived would depend on readdir order.
        let pages = scan_vault(tmp.path(), true).unwrap();
        let ids: Vec<&str> = pages.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["notes/a", "notes/b", "wiki/a", "wiki/b"]);

        // Left alone, a symlink is not walked into, so the vault is what the walk finds.
        let pages = scan_vault(tmp.path(), false).unwrap();
        let ids: Vec<&str> = pages.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["wiki/a", "wiki/b"]);
    }

    #[test]
    fn the_views_narrow_what_is_analysed_and_never_what_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let wiki = tmp.path().join("wiki");
        std::fs::create_dir_all(&wiki).unwrap();
        std::fs::write(wiki.join("keep.md"), "# Keep\n").unwrap();
        std::fs::write(wiki.join("skip.md"), "# Skip\n").unwrap();
        std::fs::create_dir_all(tmp.path().join("private")).unwrap();
        std::fs::write(tmp.path().join("private/note.md"), "# Note\n").unwrap();

        let mut config = GraphConfig::default();
        config.scope.dirs = vec![PathBuf::from("wiki")];
        config.scope.exclude = vec!["wiki/skip.md".to_string()];
        let views = VaultViews::resolve(
            tmp.path(),
            &config,
            &VaultDirs::default(),
            &lk_vault::ReadControl::default(),
        )
        .unwrap();

        assert_eq!(
            views
                .pages
                .iter()
                .map(|p| p.id.as_str())
                .collect::<Vec<_>>(),
            vec!["wiki/keep"],
            "the analysis scope is narrowed by both settings"
        );
        for id in ["wiki/keep", "wiki/skip", "private/note"] {
            assert!(
                views.existence.is_resolvable(&format!("{id}.md")),
                "{id} exists whatever the analysis scope is"
            );
        }
        assert!(
            !views
                .link_sources
                .iter()
                .any(|p| p.id == "private/note" || p.id == "wiki/skip"),
            "neither a user's own folder nor an excluded page is this tool's to lint"
        );
    }

    #[test]
    fn a_vault_root_that_is_not_there_is_an_error() {
        assert!(scan_vault(Path::new("/nonexistent-vault-root"), false).is_err());
    }

    #[test]
    fn two_files_at_one_address_are_reported() {
        let pages = vec![
            ScannedPage {
                read_error: None,
                rss_evidence: false,
                id: "wiki/documents/a-b".to_owned(),
                path: PathBuf::from("wiki/documents/A B.md"),
                ..ScannedPage::default()
            },
            ScannedPage {
                read_error: None,
                rss_evidence: false,
                id: "wiki/documents/a-b".to_owned(),
                path: PathBuf::from("wiki/documents/a-b.md"),
                ..ScannedPage::default()
            },
            ScannedPage {
                read_error: None,
                rss_evidence: false,
                id: "wiki/documents/c".to_owned(),
                path: PathBuf::from("wiki/documents/c.md"),
                ..ScannedPage::default()
            },
        ];

        let collisions = address_collisions(&pages);
        assert_eq!(collisions.len(), 1);
        assert_eq!(collisions[0].id, "wiki/documents/a-b");
        assert_eq!(
            collisions[0].paths,
            vec!["wiki/documents/A B.md", "wiki/documents/a-b.md"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_page_removed_beneath_a_scan_invalidates_it_and_a_dangling_address_stays_a_failure() {
        let root = tempfile::tempdir().unwrap();
        let concepts = root.path().join("wiki/concepts");
        std::fs::create_dir_all(&concepts).unwrap();
        for name in ["kept.md", "removed.md"] {
            std::fs::write(concepts.join(name), "---\ntype: concept\n---\nA claim.\n").unwrap();
        }
        let removed = |failure: GraphError, page: &str| {
            assert!(
                matches!(
                    &failure,
                    GraphError::Vault(lk_vault::VaultError::PageRemoved(removed))
                        if removed == Path::new(page)
                ),
                "{failure}"
            );
        };
        let read = lk_vault::ReadControl::default();
        let scanned = scan_pages(root.path(), false, &read, |page| {
            let _ = std::fs::remove_file(concepts.join("removed.md"));
            Ok(read.read_to_string(page)?.into())
        });
        removed(scanned.err().unwrap(), "wiki/concepts/removed.md");
        // Enumerated after its directory was listed, and beneath a link whose destination left.
        let walked = |name: &str| {
            let failure = WalkDir::new(concepts.join(name))
                .into_iter()
                .next()
                .unwrap()
                .unwrap_err();
            walk_failure(root.path(), &failure)
        };
        removed(walked("removed.md"), "wiki/concepts/removed.md");
        std::os::unix::fs::symlink(root.path().join("gone"), concepts.join("alias")).unwrap();
        assert!(matches!(walked("alias/page.md"), GraphError::Io(_)));
    }
}
