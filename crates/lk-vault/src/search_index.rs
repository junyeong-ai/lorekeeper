use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap};
use std::path::{Path, PathBuf};

use aho_corasick::{Anchored, automaton::Automaton, nfa::noncontiguous::NFA};
use lk_core::config::VaultDirs;
use rusqlite::{Connection, OpenFlags, params};
use serde::Serialize;

use crate::search::{MatchProjection, Page, SearchOptions, SearchResult, fold_name, spacing_key};
use crate::{MutationSession, VaultError, VerifiedFileRevision};

pub(super) const INDEX_PATH: &str = ".lorekeeper/search.sqlite";
const VERSION: i32 = 33;

/// Opens the prepared index at `path` for reading. Write-ahead logging reads through a
/// shared-memory file SQLite creates beside the database; a clean close removes it, and a
/// directory or mount that refuses new files cannot create it again (`READONLY_DIRECTORY` on
/// a denied directory, `CANTOPEN` on a read-only mount or on Windows). With neither a log nor
/// a rollback journal beside it the database file holds every commit, so the index is then
/// read as immutable. A log may hold commits the file lacks and a journal may require
/// recovery, so with either present, as with any other failure, the error stands.
pub(super) fn open_read_only(path: &Path) -> Result<Connection, VaultError> {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    match connection.query_row("PRAGMA schema_version", [], |_| Ok(())) {
        Ok(()) => Ok(connection),
        Err(rusqlite::Error::SqliteFailure(failure, _))
            if (failure.extended_code.get() == rusqlite::ffi::SQLITE_READONLY_DIRECTORY
                || failure.code == rusqlite::ErrorCode::CannotOpen)
                && !lk_core::fs::try_exists(sidecar(path, "-wal"))?
                && !lk_core::fs::try_exists(sidecar(path, "-journal"))? =>
        {
            drop(connection);
            Ok(Connection::open_with_flags(
                format!("file:{}?immutable=1", uri_path(path)),
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
            )?)
        }
        Err(error) => Err(error.into()),
    }
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut sidecar = path.as_os_str().to_owned();
    sidecar.push(suffix);
    PathBuf::from(sidecar)
}

/// `path` as the path of a SQLite `file:` URI: every byte outside the unreserved set and the
/// separator is percent-encoded, so spaces, `?`, `#` and `%` keep their literal meaning.
fn uri_path(path: &Path) -> String {
    #[cfg(unix)]
    let bytes = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()).to_vec();
    #[cfg(not(unix))]
    let bytes = format!("/{}", path.to_string_lossy().replace('\\', "/")).into_bytes();
    bytes
        .iter()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                char::from(*byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

#[derive(Serialize)]
pub struct SearchSnapshot {
    pub snapshot: String,
    pub pages: usize,
    pub citations_available: bool,
    pub captured_at: jiff::Timestamp,
    pub verified_at: jiff::Timestamp,
}

/// Read the prepared capture without consulting source pages. The recorded verification
/// time describes the last full preparation, never the currency of external edits.
pub fn inspect_search_snapshot(
    root: &Path,
    dirs: &VaultDirs,
) -> Result<SearchSnapshot, VaultError> {
    let path = crate::page_path(root, Path::new(INDEX_PATH))?;
    let mut connection = open_read_only(&path)?;
    let transaction = connection.transaction()?;
    let expected: String =
        transaction.query_row("SELECT id FROM snapshot", [], |row| row.get(0))?;
    verify_snapshot(&transaction, root, dirs, &expected)?;
    read_snapshot(&transaction)
}

pub(super) fn read_snapshot(connection: &Connection) -> Result<SearchSnapshot, VaultError> {
    let (snapshot, pages, citations_available, captured_at, verified_at): (
        String,
        i64,
        bool,
        String,
        String,
    ) = connection.query_row(
        "SELECT id, pages, citations_available, captured_at, verified_at FROM snapshot",
        [],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        },
    )?;
    Ok(SearchSnapshot {
        snapshot,
        pages: usize::try_from(pages).map_err(|error| invalid(error.to_string()))?,
        citations_available,
        captured_at: captured_at
            .parse::<jiff::Timestamp>()
            .map_err(|error| invalid(error.to_string()))?,
        verified_at: verified_at
            .parse::<jiff::Timestamp>()
            .map_err(|error| invalid(error.to_string()))?,
    })
}

fn context(root: &Path, dirs: &VaultDirs) -> Result<String, VaultError> {
    Ok(format!(
        "{}\n{}",
        lk_core::fs::canonicalize(root)?.display(),
        serde_json::to_string(dirs)
            .map_err(|error| VaultError::Serialization(error.to_string()))?
    ))
}

fn invalid(message: impl Into<String>) -> VaultError {
    std::io::Error::other(message.into()).into()
}

/// Typed drift for a page the inventory read, so a refresh tells an external edit from
/// a failure. `None` is a page absent on that side.
fn page_changed(path: &Path, expected: Option<&str>, current: Option<&str>) -> VaultError {
    let state = |revision: Option<&str>| {
        revision.map_or(crate::CaptureFileState::Absent, |revision| {
            crate::CaptureFileState::Revision {
                revision: revision.into(),
            }
        })
    };
    Box::new(crate::CitationCaptureError::SearchPage {
        path: crate::CapturePath::build(path),
        expected: state(expected),
        current: state(current),
    })
    .into()
}

/// The page's current bytes, or its drift when an external editor removed it after the
/// inventory read it.
fn reread_page(root: &Path, path: &Path, expected: &str) -> Result<String, VaultError> {
    match std::fs::read_to_string(crate::page_path(root, path)?) {
        Ok(raw) if lk_core::concept::file_revision(&raw) == expected => Ok(raw),
        Ok(raw) => Err(page_changed(
            path,
            Some(expected),
            Some(&lk_core::concept::file_revision(&raw)),
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(page_changed(path, Some(expected), None))
        }
        Err(error) => Err(error.into()),
    }
}

/// Refresh a reconstructible search snapshot in one SQLite transaction. The source
/// files are read under the cooperating writer lock; external editors are not frozen.
/// This lexical-only entry point captures no graph evidence; citation queries refuse it.
pub fn prepare_search(
    session: &MutationSession,
    dirs: &VaultDirs,
) -> Result<SearchSnapshot, VaultError> {
    prepare_search_inner(session, dirs, None, &crate::ReadControl::default(), |_| {
        Ok(BTreeMap::new())
    })
}

/// Include graph-authoritative citations in the same snapshot transaction. The provider's
/// verifier checks both its complete captured graph inputs and the selected search file
/// revisions immediately before commit, including when the snapshot can be reused.
pub fn prepare_search_with_citations(
    session: &MutationSession,
    dirs: &VaultDirs,
    citations: &crate::ConceptCitationProjection,
    verify: impl FnOnce(&[(PathBuf, String)]) -> Result<(), VaultError>,
) -> Result<SearchSnapshot, VaultError> {
    prepare_search_inner(
        session,
        dirs,
        Some(citations),
        &crate::ReadControl::default(),
        |selected| {
            verify(selected)?;
            Ok(BTreeMap::new())
        },
    )
}

/// Share file revisions from the provider's final graph verification. The callback
/// must validate its complete capture again and return only revisions that validation
/// checked. Search still enumerates its full independent inventory, checks physical
/// owners and reads every selected file not covered by that verification. The inventory
/// and its reviews are read through `read`, so a control that kept the provider's capture
/// texts does not open those pages again.
pub fn prepare_search_with_verified_citations(
    session: &MutationSession,
    dirs: &VaultDirs,
    citations: &crate::ConceptCitationProjection,
    read: &crate::ReadControl,
    verify: impl FnOnce(
        &[(PathBuf, String)],
    ) -> Result<BTreeMap<PathBuf, VerifiedFileRevision>, VaultError>,
) -> Result<SearchSnapshot, VaultError> {
    prepare_search_inner(session, dirs, Some(citations), read, verify)
}

fn prepare_search_inner(
    session: &MutationSession,
    dirs: &VaultDirs,
    citations: Option<&crate::ConceptCitationProjection>,
    read: &crate::ReadControl,
    verify: impl FnOnce(
        &[(PathBuf, String)],
    ) -> Result<BTreeMap<PathBuf, VerifiedFileRevision>, VaultError>,
) -> Result<SearchSnapshot, VaultError> {
    let root = session.root();
    let mut pages = Vec::new();
    let mut authored_revisions = BTreeMap::new();
    let captured_concepts = citations
        .into_iter()
        .flat_map(|projection| &projection.concepts)
        .map(|concept| concept.path.as_path())
        .collect::<std::collections::BTreeSet<_>>();
    super::search::visit_pages_controlled(root, dirs, true, None, read, |mut page, _| {
        authored_revisions.insert(
            page.rel_path.clone(),
            lk_core::concept::source_revision(&page.page),
        );
        page.page = std::sync::Arc::new(lk_core::frontmatter::VaultPage {
            original: None,
            frontmatter: page.page.frontmatter.clone(),
            body: String::new(),
        });
        page.projection = None;
        page.citations_captured = captured_concepts.contains(page.rel_path.as_path());
        pages.push(page);
        Ok(())
    })?;
    super::search::attach_reviews(root, dirs, &mut pages, read)?;
    let provenance = crate::provenance_index::capture(root, dirs, &pages, &authored_revisions)?;
    // Body-search pagination retains traversal order; browse ties use PathBuf ordering.
    let mut ordered_paths = pages.iter().map(|page| &page.rel_path).collect::<Vec<_>>();
    ordered_paths.sort();
    let path_ranks = ordered_paths
        .into_iter()
        .enumerate()
        .map(|(rank, path)| (path, rank))
        .collect::<std::collections::BTreeMap<_, _>>();
    let context = context(root, dirs)?;
    let manifest = pages
        .iter()
        .map(|page| (&page.rel_path, &page.file_revision, &page.reviews))
        .collect::<Vec<_>>();
    let selected_revisions = pages
        .iter()
        .map(|page| (page.rel_path.clone(), page.file_revision.clone()))
        .collect::<Vec<_>>();
    let identity = serde_json::to_string(&(VERSION, &context, manifest, &provenance, citations))
        .map_err(|error| VaultError::Serialization(error.to_string()))?;
    let snapshot = lk_core::concept::file_revision(&identity);
    let path = crate::writable_page_path(root, Path::new(INDEX_PATH))?;
    let mut connection = Connection::open(path)?;
    // Readers hold one transaction across snapshot verification and traversal; write-ahead
    // logging lets a refresh commit beside them instead of waiting for them to finish.
    connection.pragma_update(None, "journal_mode", "WAL")?;
    let mut compatible = false;
    if connection.table_exists(Some("main"), "snapshot")? {
        let current: (String, String, i32) =
            connection.query_row("SELECT id, context, version FROM snapshot", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
        if current == (snapshot.clone(), context.clone(), VERSION) {
            let verified = verify(&selected_revisions)?;
            if citations.is_some() {
                verify_selected_capture(root, dirs, &selected_revisions, &verified, read)?;
            }
            connection.execute(
                "UPDATE snapshot SET verified_at = ?1",
                [jiff::Timestamp::now().to_string()],
            )?;
            return read_snapshot(&connection);
        }
        compatible = current.1 == context && current.2 == VERSION;
    }
    let transaction = connection.transaction()?;
    if !compatible {
        transaction.execute_batch("DROP TABLE IF EXISTS links;
        DROP TABLE IF EXISTS terms;
        DROP TABLE IF EXISTS stems;
        DROP TABLE IF EXISTS names;
        DROP TABLE IF EXISTS tags;
        DROP TABLE IF EXISTS browse_facets;
        DROP TABLE IF EXISTS page_reviews;
        DROP TABLE IF EXISTS pages;
        DROP TABLE IF EXISTS snapshot;
        CREATE TABLE snapshot (id TEXT NOT NULL, context TEXT NOT NULL, version INTEGER NOT NULL,
            citations_available INTEGER NOT NULL, pages INTEGER NOT NULL,
            captured_at TEXT NOT NULL, verified_at TEXT NOT NULL);
        CREATE TABLE pages (id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, title TEXT NOT NULL,
            aliases TEXT NOT NULL, concept INTEGER NOT NULL, knowledge INTEGER NOT NULL, body TEXT NOT NULL, metadata TEXT NOT NULL, intro TEXT NOT NULL,
            category TEXT NOT NULL, format TEXT NOT NULL, source_status TEXT NOT NULL, created_date TEXT, path_rank INTEGER NOT NULL,
            knowledge_status TEXT NOT NULL, summary TEXT NOT NULL, text TEXT NOT NULL, name_text TEXT NOT NULL, spacing_text TEXT NOT NULL, spacing_name_text TEXT NOT NULL,
            input_revision TEXT NOT NULL, traversal_rank INTEGER NOT NULL,
            repository TEXT, provider TEXT, namespace TEXT);
        CREATE INDEX pages_repository ON pages(repository, path_rank);
        CREATE INDEX pages_provider_namespace ON pages(provider, namespace, path_rank);
        CREATE INDEX browse_title ON pages(knowledge, title, path_rank);
        CREATE INDEX browse_created ON pages(knowledge, created_date DESC, path_rank);
        CREATE INDEX browse_all_title ON pages(title, path_rank);
        CREATE INDEX browse_all_created ON pages(created_date DESC, path_rank);
        CREATE VIRTUAL TABLE terms USING fts5(name_text, text, spacing_name_text, spacing_text, content='pages', content_rowid='id', tokenize='trigram case_sensitive 1');
        CREATE VIRTUAL TABLE stems USING fts5(stem, content='', contentless_delete=1, tokenize='ascii');
        CREATE TABLE names (page_id INTEGER NOT NULL, name TEXT NOT NULL, identity_key TEXT NOT NULL, key TEXT NOT NULL, spacing_key TEXT NOT NULL, PRIMARY KEY(page_id, name));
        CREATE INDEX names_identity ON names(identity_key, page_id);
        CREATE INDEX names_key ON names(key, page_id);
        CREATE INDEX names_spacing ON names(spacing_key, page_id);
        CREATE TABLE tags (page_id INTEGER NOT NULL, tag TEXT NOT NULL, PRIMARY KEY(page_id, tag));
        CREATE INDEX tags_tag ON tags(tag, page_id);
        CREATE TABLE browse_facets(include_sources INTEGER NOT NULL, kind TEXT NOT NULL,
            value TEXT NOT NULL, page_count INTEGER NOT NULL,
            PRIMARY KEY(include_sources, kind, value));
        CREATE TABLE page_reviews(path TEXT NOT NULL, ordinal INTEGER NOT NULL,
            state TEXT NOT NULL, payload TEXT NOT NULL, PRIMARY KEY(path, ordinal));
        CREATE INDEX review_states ON page_reviews(path, state);
        CREATE TABLE links (source TEXT NOT NULL, ordinal INTEGER NOT NULL,
            source_revision TEXT NOT NULL, line INTEGER NOT NULL, label TEXT NOT NULL,
            destination TEXT NOT NULL, target TEXT, context TEXT NOT NULL,
            context_truncated INTEGER NOT NULL, rss_evidence TEXT NOT NULL,
            PRIMARY KEY (source, ordinal));
        CREATE INDEX links_target ON links(target, source, ordinal);
        CREATE INDEX pages_traversal ON pages(traversal_rank);")?;
        // These projections have their own writers, but share this schema version.
        transaction.execute_batch(
            "DROP TABLE IF EXISTS provenance_documents;
            DROP TABLE IF EXISTS provenance_addresses;
            DROP TABLE IF EXISTS provenance_relations;
            DROP TABLE IF EXISTS provenance_issues;
            DROP TABLE IF EXISTS provenance_coverage;
            DROP TABLE IF EXISTS concept_citations;
            DROP TABLE IF EXISTS concept_evidence;",
        )?;
    }
    let mut stored = {
        let mut statement = transaction
            .prepare("SELECT path, id, input_revision, path_rank, traversal_rank FROM pages")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                (
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ),
            ))
        })?;
        rows.collect::<Result<BTreeMap<_, _>, _>>()?
    };
    let mut next_id = stored.values().map(|row| row.0).max().unwrap_or(-1);
    {
        let mut insert_page = transaction.prepare(
            "INSERT INTO pages VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25)",
        )?;
        let mut insert_terms =
            transaction.prepare("INSERT INTO terms(rowid, name_text, text, spacing_name_text, spacing_text) VALUES (?1, ?2, ?3, ?4, ?5)")?;
        let mut insert_stems =
            transaction.prepare("INSERT INTO stems(rowid, stem) VALUES (?1, ?2)")?;
        let mut insert_link = transaction
            .prepare("INSERT INTO links VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)")?;
        let mut insert_name =
            transaction.prepare("INSERT OR IGNORE INTO names VALUES (?1, ?2, ?3, ?4, ?5)")?;
        let mut insert_tag = transaction.prepare("INSERT INTO tags VALUES (?1, ?2)")?;
        let mut insert_review =
            transaction.prepare("INSERT INTO page_reviews VALUES (?1, ?2, ?3, ?4)")?;
        for (traversal_rank, page) in pages.iter().enumerate() {
            let page_path = page.rel_path.to_string_lossy();
            let traversal_rank = integer(traversal_rank)?;
            let path_rank = integer(path_ranks[&page.rel_path])?;
            // Immutable RSS payloads must still verify on a changed snapshot even
            // when their origin page's exact bytes and lexical projection are retained.
            // A page whose original is lost previews no evidence: graph evidence holds the
            // concepts it binds until the original is restored.
            let evidence_previews = if page
                .page
                .frontmatter
                .get(lk_core::rss_evidence::CONCEPT_EVIDENCE_FIELD)
                .is_some()
            {
                let raw = reread_page(root, &page.rel_path, &page.file_revision)?;
                match crate::rss_concept_citations(root, &page.rel_path, &raw) {
                    Ok(_) => crate::rss_link_previews(root, &page.rel_path, &raw)?,
                    Err(VaultError::RetainedCaptureChanged(_)) => BTreeMap::new(),
                    Err(error) => return Err(error),
                }
            } else {
                BTreeMap::new()
            };
            let input_revision = lk_core::concept::file_revision(
                &serde_json::to_string(&(
                    &page.file_revision,
                    &page.reviews,
                    &evidence_previews,
                    page.citations_captured,
                ))
                .map_err(|error| VaultError::Serialization(error.to_string()))?,
            );
            let id = if let Some((id, previous, old_path_rank, old_traversal_rank)) =
                stored.remove(page_path.as_ref())
            {
                if previous == input_revision {
                    if old_path_rank != path_rank || old_traversal_rank != traversal_rank {
                        transaction.execute(
                            "UPDATE pages SET path_rank=?1, traversal_rank=?2 WHERE id=?3",
                            params![path_rank, traversal_rank, id],
                        )?;
                    }
                    continue;
                }
                remove_page(&transaction, id, &page_path)?;
                id
            } else {
                next_id = next_id
                    .checked_add(1)
                    .ok_or_else(|| invalid("page ID overflow"))?;
                next_id
            };
            let raw = reread_page(root, &page.rel_path, &page.file_revision)?;
            let mut page = page.clone();
            let mut parsed = crate::parse_page(&raw).map_err(VaultError::Frontmatter)?;
            parsed.original = None;
            page.page = std::sync::Arc::new(parsed);
            page.projection = None;
            let aliases = serde_json::to_string(&page.aliases)
                .map_err(|e| VaultError::Serialization(e.to_string()))?;
            let mut metadata = page.clone();
            let mut frontmatter = page.page.frontmatter.clone();
            frontmatter
                .fields
                .remove(lk_core::rss_evidence::CONCEPT_EVIDENCE_FIELD);
            metadata.page = std::sync::Arc::new(lk_core::frontmatter::VaultPage {
                original: None,
                frontmatter,
                body: String::new(),
            });
            let metadata = serde_json::to_string(&metadata)
                .map_err(|error| VaultError::Serialization(error.to_string()))?;
            let intro = super::search::excerpt(
                &page.page.body,
                page.concept,
                super::search::MatchField::Catalog,
                &[],
                &[],
            );
            let projection = page.match_projection();
            let spacing_text = super::search::compact_blocks(&projection.text);
            let name_text = page.names().map(fold_name).collect::<Vec<_>>().join("\n");
            let spacing_name_text = super::search::compact_blocks(&name_text);
            let identity = page
                .page
                .frontmatter
                .get("source_identity")
                .and_then(|value| {
                    lk_core::source_identity::SourceIdentity::from_value(value.clone()).ok()
                });
            let (repository, provider, namespace) = match identity {
                Some(lk_core::source_identity::SourceIdentity::Repository {
                    repository, ..
                }) => (Some(repository), None, None),
                Some(lk_core::source_identity::SourceIdentity::Provider {
                    provider,
                    namespace,
                    ..
                }) => (None, Some(provider.to_string()), Some(namespace)),
                None => (None, None, None),
            };
            let knowledge = [
                lk_core::vault_path::concepts_dir(dirs),
                lk_core::vault_path::documents_dir(dirs),
                lk_core::vault_path::explorations_dir(dirs),
            ]
            .iter()
            .any(|dir| page.rel_path.starts_with(dir));
            insert_page.execute(params![
                id,
                page.rel_path.to_string_lossy(),
                page.title,
                aliases,
                page.concept,
                knowledge,
                page.page.body,
                metadata,
                intro,
                page.page
                    .frontmatter
                    .get("category")
                    .and_then(|v| v.as_str())
                    .unwrap_or(""),
                page.page
                    .frontmatter
                    .get("type")
                    .and_then(|v| v.as_str())
                    .unwrap_or(""),
                page.page
                    .frontmatter
                    .get("source_record")
                    .and_then(|v| v.get("status"))
                    .and_then(|v| v.as_str())
                    .unwrap_or(""),
                page.created_date().map(|date| date.to_string()),
                path_rank,
                page.knowledge_status().as_str(),
                projection.summary,
                projection.text,
                name_text,
                spacing_text,
                spacing_name_text,
                input_revision,
                traversal_rank,
                repository,
                provider,
                namespace,
            ])?;
            insert_terms.execute(params![
                id,
                name_text,
                projection.text,
                spacing_name_text,
                spacing_text
            ])?;
            let stems = super::search::ascii_words(&name_text)
                .chain(super::search::ascii_words(&projection.text))
                .filter_map(super::search::stem)
                .collect::<std::collections::BTreeSet<_>>();
            insert_stems.execute(params![id, stems.into_iter().collect::<Vec<_>>().join(" ")])?;
            for (ordinal, review) in page.reviews.iter().enumerate() {
                let payload = serde_json::to_string(review)
                    .map_err(|error| VaultError::Serialization(error.to_string()))?;
                let state = serde_json::to_value(review.effective_state)
                    .map_err(|error| VaultError::Serialization(error.to_string()))?;
                insert_review.execute(params![
                    page_path,
                    integer(ordinal)?,
                    state.as_str(),
                    payload
                ])?;
            }
            for name in page.names() {
                insert_name.execute(params![
                    id,
                    name,
                    lk_core::concept::identity_key(name).unwrap_or_default(),
                    fold_name(name),
                    spacing_key(name)
                ])?;
            }
            for tag in super::search::search_tags(&page.page) {
                insert_tag.execute(params![id, tag])?;
            }
            for (ordinal, occurrence) in
                lk_core::link::extract_page_link_occurrences(&page.page.body)
                    .into_iter()
                    .enumerate()
            {
                let target = lk_core::link::resolve_dest(&page.rel_path, &occurrence.link.dest);
                let (context, context_truncated) =
                    crate::links::context_preview(occurrence.context);
                let evidence = evidence_previews.get(&(page.body_line_offset + occurrence.line));
                let evidence =
                    serde_json::to_string(&evidence).map_err(|e| invalid(e.to_string()))?;
                insert_link.execute(params![
                    page.rel_path.to_string_lossy(),
                    integer(ordinal)?,
                    page.file_revision,
                    integer(page.body_line_offset + occurrence.line)?,
                    occurrence.link.text,
                    occurrence.link.dest,
                    target.map(|path| path.to_string_lossy().into_owned()),
                    context,
                    context_truncated,
                    evidence,
                ])?;
            }
        }
    }
    for (path, (id, ..)) in stored {
        remove_page(&transaction, id, &path)?;
    }
    crate::provenance_index::write(&transaction, &provenance)?;
    crate::citations::write(&transaction, citations)?;
    write_browse_facets(&transaction)?;
    transaction.execute_batch("PRAGMA optimize=0x10002;")?;
    let verified = verify(&selected_revisions)?;
    if citations.is_some() {
        verify_selected_capture(root, dirs, &selected_revisions, &verified, read)?;
    }
    let verified_at = jiff::Timestamp::now();
    transaction.execute("DELETE FROM snapshot", [])?;
    transaction.execute(
        "INSERT INTO snapshot VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
        params![
            snapshot,
            context,
            VERSION,
            citations.is_some(),
            integer(pages.len())?,
            verified_at.to_string()
        ],
    )?;
    transaction.commit()?;
    Ok(SearchSnapshot {
        snapshot,
        pages: pages.len(),
        citations_available: citations.is_some(),
        captured_at: verified_at,
        verified_at,
    })
}

fn integer(value: usize) -> Result<i64, VaultError> {
    i64::try_from(value).map_err(|error| invalid(error.to_string()))
}

/// FTS5 external-content deletion needs the old indexed values before the content
/// row changes; deleting only the page would leave old term matches behind.
fn remove_page(connection: &Connection, id: i64, path: &str) -> Result<(), VaultError> {
    connection.execute(
        "INSERT INTO terms(terms, rowid, name_text, text, spacing_name_text, spacing_text)
         SELECT 'delete', id, name_text, text, spacing_name_text, spacing_text FROM pages WHERE id=?1",
        [id],
    )?;
    connection.execute("DELETE FROM stems WHERE rowid=?1", [id])?;
    connection.execute("DELETE FROM names WHERE page_id=?1", [id])?;
    connection.execute("DELETE FROM tags WHERE page_id=?1", [id])?;
    connection.execute("DELETE FROM links WHERE source=?1", [path])?;
    connection.execute("DELETE FROM page_reviews WHERE path=?1", [path])?;
    connection.execute("DELETE FROM pages WHERE id=?1", [id])?;
    Ok(())
}

/// Search and graph have deliberately different inventories. Guard the selected search
/// collection itself, including additions invisible to graph policy, without adopting that
/// collection as the graph's existence or citation-source universe. Files are read through
/// `read`, so a file that keeps the stamp the capture read it at keeps its captured bytes.
fn verify_selected_capture(
    root: &Path,
    dirs: &VaultDirs,
    selected: &[(PathBuf, String)],
    verified: &BTreeMap<PathBuf, VerifiedFileRevision>,
    read: &crate::ReadControl,
) -> Result<(), VaultError> {
    verify_selected_capture_with(root, dirs, selected, verified, |path| {
        Ok(read.page_text(path)?.0)
    })
}

fn verify_selected_capture_with<T: std::ops::Deref<Target = str>>(
    root: &Path,
    dirs: &VaultDirs,
    selected: &[(PathBuf, String)],
    verified: &BTreeMap<PathBuf, VerifiedFileRevision>,
    mut read: impl FnMut(&Path) -> Result<T, VaultError>,
) -> Result<(), VaultError> {
    let mut remaining = selected
        .iter()
        .cloned()
        .collect::<std::collections::BTreeMap<_, _>>();
    super::search::visit_page_files(root, dirs, true, |path, full| {
        if let Some(expected) = remaining.get(path)
            && let Some(current) = verified.get(path)
        {
            if current.file_revision != *expected
                || crate::find_page_owner(root, path)?.as_ref() != Some(&current.owner)
            {
                return Err(page_changed(
                    path,
                    Some(expected),
                    Some(&current.file_revision),
                ));
            }
            remaining.remove(path);
            return Ok(());
        }
        let raw = match read(full) {
            Err(VaultError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(page_changed(
                    path,
                    remaining.get(path).map(String::as_str),
                    None,
                ));
            }
            read => read?,
        };
        let revision = lk_core::concept::file_revision(&raw);
        if remaining.get(path) == Some(&revision) {
            remaining.remove(path);
            return Ok(());
        }
        let page = crate::parse_page(&raw).map_err(VaultError::Frontmatter)?;
        page.frontmatter
            .knowledge_status()
            .map_err(VaultError::Frontmatter)?;
        if page
            .frontmatter
            .get("type")
            .and_then(|value| value.as_str())
            != Some("task-board")
        {
            return Err(page_changed(
                path,
                remaining.get(path).map(String::as_str),
                Some(&revision),
            ));
        }
        Ok(())
    })?;
    if let Some((path, expected)) = remaining.first_key_value() {
        return Err(page_changed(path, Some(expected), None));
    }
    Ok(())
}

pub(super) fn search(
    root: &Path,
    dirs: &VaultDirs,
    options: &SearchOptions<'_>,
    expected: &str,
) -> Result<SearchResult, VaultError> {
    let path = crate::page_path(root, Path::new(INDEX_PATH))?;
    let mut connection = open_read_only(&path)?;
    let transaction = connection.transaction()?;
    verify_snapshot(&transaction, root, dirs, expected)?;
    if options.query.is_none() {
        return browse(&transaction, options);
    }
    let mut collector = super::search::SearchCollector::new(options);
    let (spellings, terms) =
        visit_query_candidates(&transaction, options, |page, spellings, terms, identity| {
            collector.push(
                std::borrow::Cow::Owned(page),
                options,
                spellings,
                terms,
                identity,
            );
            Ok(())
        })?;
    let mut result = collector.finish(options, &spellings, &terms);
    let mut body = transaction.prepare("SELECT body, concept FROM pages WHERE path = ?1")?;
    for hit in &mut result.hits {
        let (captured, concept): (String, bool) =
            body.query_row([&hit.path], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let excerpt = super::search::excerpt_details(
            &captured,
            concept,
            hit.matched,
            &terms,
            &spellings,
            hit.spacing_match,
        );
        hit.excerpt = excerpt.text;
        hit.excerpt_kind = excerpt.kind;
        hit.excerpt_section = excerpt.section;
    }
    attach_synthesis(&transaction, &mut result)?;
    attach_reviews(&transaction, &mut result)?;
    Ok(result)
}

pub(super) fn read_reviews(
    connection: &Connection,
    path: &str,
    expected_states: &crate::ReviewCounts,
    limit: usize,
    offset: usize,
) -> Result<crate::ContextReviews, VaultError> {
    let mut statement = connection
        .prepare("SELECT state, COUNT(*) FROM page_reviews WHERE path=?1 GROUP BY state")?;
    let rows = statement.query_map([path], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    let mut states = crate::ReviewCounts::default();
    for row in rows {
        let (state, count) = row?;
        let state: crate::ReviewEffectiveState =
            serde_json::from_value(serde_json::Value::String(state))
                .map_err(|error| VaultError::Serialization(error.to_string()))?;
        states.record(
            state,
            usize::try_from(count).map_err(|error| invalid(error.to_string()))?,
        );
    }
    if states != *expected_states {
        return Err(invalid(
            "captured review inventory differs from page metadata",
        ));
    }
    let total = states.total();
    let mut statement = connection.prepare(
        "SELECT payload FROM page_reviews WHERE path=?1 ORDER BY ordinal LIMIT ?2 OFFSET ?3",
    )?;
    let rows = statement.query_map(
        params![
            path,
            integer(limit)?,
            i64::try_from(offset).unwrap_or(i64::MAX)
        ],
        |row| row.get::<_, String>(0),
    )?;
    let reviews = rows
        .map(|row| {
            serde_json::from_str(&row?)
                .map_err(|error| VaultError::Serialization(error.to_string()))
        })
        .collect::<Result<Vec<_>, VaultError>>()?;
    let end = offset.saturating_add(reviews.len());
    Ok(crate::ContextReviews {
        reviews,
        total,
        offset,
        next_offset: (end < total).then_some(end),
        states,
    })
}

fn attach_reviews(connection: &Connection, result: &mut SearchResult) -> Result<(), VaultError> {
    for hit in &mut result.hits {
        hit.reviews = read_reviews(
            connection,
            &hit.path,
            &hit.reviews.states,
            super::search::REVIEW_PREVIEW_LIMIT,
            0,
        )?;
    }
    Ok(())
}

/// Enumerate the complete indexed lexical candidate set. The shared matcher decides
/// exact hits; metadata filters and result pagination remain the caller's responsibility.
pub(super) fn visit_query_candidates(
    connection: &Connection,
    options: &SearchOptions<'_>,
    mut visit: impl FnMut(Page, &[String], &[String], Option<&str>) -> Result<(), VaultError>,
) -> Result<(Vec<String>, Vec<String>), VaultError> {
    let plan = query_plan(connection, options)?;
    let (sql, arguments) = build_candidate_query(options, &plan.spellings, &plan.terms);
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map(rusqlite::params_from_iter(&arguments), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (metadata, summary, text) = row?;
        let mut page: Page = serde_json::from_str(&metadata)
            .map_err(|error| VaultError::Serialization(error.to_string()))?;
        page.projection = Some(std::sync::Arc::new(
            MatchProjection { summary, text }.into(),
        ));
        visit(page, &plan.spellings, &plan.terms, plan.identity.as_deref())?;
    }
    Ok((plan.spellings, plan.terms))
}

fn query_plan(
    connection: &Connection,
    options: &SearchOptions<'_>,
) -> Result<super::search::QueryPlan, VaultError> {
    let query = options.query.unwrap_or_default();
    let identity = lk_core::concept::identity_key(query);
    let terms = super::search::query_terms(query, options.phrase);
    let vocabulary = |column: &str, key: &str| -> Result<Vec<Page>, VaultError> {
        let mut statement = connection.prepare(&format!(
            "SELECT DISTINCT pages.metadata FROM names JOIN pages ON pages.id = names.page_id WHERE pages.concept = 1 AND names.{column} = ?1 ORDER BY pages.path"
        ))?;
        let rows = statement.query_map([key], |row| row.get::<_, String>(0))?;
        rows.map(|row| {
            serde_json::from_str(&row?)
                .map_err(|error| VaultError::Serialization(error.to_string()))
        })
        .collect()
    };
    let mut owners = vocabulary("identity_key", identity.as_deref().unwrap_or_default())?;
    if owners.is_empty() {
        owners = vocabulary("key", &fold_name(query))?;
    }
    if owners.is_empty() {
        owners = vocabulary("spacing_key", &spacing_key(query))?;
    }
    let spellings = super::search::spellings_of(identity.as_deref(), &owners);
    Ok(super::search::QueryPlan {
        identity,
        spellings,
        terms,
    })
}

fn build_candidate_query(
    options: &SearchOptions<'_>,
    spellings: &[String],
    terms: &[String],
) -> (String, Vec<String>) {
    let (filter, arguments) = build_candidate_filter(options, spellings, terms);
    (
        format!("SELECT metadata, summary, text FROM pages WHERE {filter} ORDER BY traversal_rank"),
        arguments,
    )
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum CandidateText {
    Exact,
    Spacing,
}

impl CandidateText {
    fn columns(self) -> [&'static str; 2] {
        match self {
            Self::Exact => ["name_text", "text"],
            Self::Spacing => ["spacing_name_text", "spacing_text"],
        }
    }
}

#[derive(PartialEq, Eq, Hash)]
enum CandidatePredicate {
    Trigram(CandidateText, String),
    Substring(CandidateText, String),
    Stem(String),
    NameSpacing(String),
}

impl CandidatePredicate {
    fn text(field: CandidateText, value: String) -> Self {
        if value.chars().count() >= 3 && !value.contains('\0') {
            Self::Trigram(field, value)
        } else {
            Self::Substring(field, value)
        }
    }

    /// A posting list from the prepared index. Literal substrings have no posting list.
    fn indexed(&self) -> Option<(&'static str, String)> {
        match self {
            Self::Trigram(field, value) => {
                let [name, text] = field.columns();
                Some((
                    "SELECT rowid FROM terms WHERE terms MATCH",
                    format!("{{{name} {text}}} : \"{}\"", value.replace('"', "\"\"")),
                ))
            }
            Self::Stem(stem) => Some((
                "SELECT rowid FROM stems WHERE stems MATCH",
                format!("\"{stem}\""),
            )),
            Self::NameSpacing(key) => {
                Some(("SELECT page_id FROM names WHERE spacing_key =", key.clone()))
            }
            Self::Substring(..) => None,
        }
    }
}

struct CandidateFilter<T> {
    needles: Vec<Vec<T>>,
    require_all: bool,
    name: T,
}

fn candidate_filter<T>(
    options: &SearchOptions<'_>,
    spellings: &[String],
    terms: &[String],
    mut predicate: impl FnMut(CandidatePredicate) -> T,
) -> CandidateFilter<T> {
    let needles = if spellings.is_empty() {
        terms
    } else {
        spellings
    };
    let needles = needles
        .iter()
        .map(|needle| {
            let mut variants = vec![predicate(CandidatePredicate::text(
                CandidateText::Exact,
                needle.clone(),
            ))];
            if options.spacing {
                variants.push(predicate(CandidatePredicate::text(
                    CandidateText::Spacing,
                    spacing_key(needle),
                )));
            }
            if let Some(stem) = super::search::stem(needle) {
                variants.push(predicate(CandidatePredicate::Stem(stem)));
            }
            variants
        })
        .collect();
    CandidateFilter {
        needles,
        require_all: spellings.is_empty(),
        name: predicate(CandidatePredicate::NameSpacing(spacing_key(
            options.query.unwrap_or_default(),
        ))),
    }
}

fn build_candidate_filter(
    options: &SearchOptions<'_>,
    spellings: &[String],
    terms: &[String],
) -> (String, Vec<String>) {
    let mut arguments = Vec::new();
    let filter = candidate_filter(options, spellings, terms, |predicate| {
        let parameter = arguments.len() + 1;
        if let Some((sql, argument)) = predicate.indexed() {
            arguments.push(argument);
            return format!("id IN ({sql} ?{parameter})");
        }
        let CandidatePredicate::Substring(field, argument) = predicate else {
            unreachable!("only substrings lack a posting list");
        };
        let [name, text] = field.columns();
        arguments.push(argument);
        format!("(instr({name}, ?{parameter}) > 0 OR instr({text}, ?{parameter}) > 0)")
    });
    let expressions = filter
        .needles
        .iter()
        .map(|variants| format!("({})", variants.join(" OR ")))
        .collect::<Vec<_>>();
    let joined = expressions.join(if filter.require_all { " AND " } else { " OR " });
    let scope = if options.include_sources {
        "1"
    } else {
        "knowledge = 1"
    };
    (
        format!("{scope} AND (({joined}) OR {})", filter.name),
        arguments,
    )
}

/// SQLite filters the same candidates as single-query search. Share each indexed lookup
/// across the batch and answer every unindexed substring in a single scan of the rows.
#[derive(Default)]
pub(super) struct DiscoveryFilters {
    filters: Vec<(bool, CandidateFilter<usize>)>,
    predicates: Vec<(CandidatePredicate, bool)>,
}

impl DiscoveryFilters {
    pub(super) fn build(
        connection: &Connection,
        options: &[SearchOptions<'_>],
        read: &crate::ReadControl,
    ) -> Result<(Vec<super::search::QueryPlan>, Self), VaultError> {
        let mut indexes = std::collections::HashMap::new();
        let mut filters = Vec::new();
        let mut plans = Vec::new();
        for options in options {
            read.check()?;
            let plan = query_plan(connection, options)?;
            let filter = candidate_filter(options, &plan.spellings, &plan.terms, |predicate| {
                let next = indexes.len();
                let (index, include_sources) = indexes.entry(predicate).or_insert((next, false));
                *include_sources |= options.include_sources;
                *index
            });
            filters.push((options.include_sources, filter));
            plans.push(plan);
        }
        let mut predicates = indexes.into_iter().collect::<Vec<_>>();
        predicates.sort_unstable_by_key(|&(_, (index, _))| index);
        Ok((
            plans,
            Self {
                filters,
                predicates: predicates
                    .into_iter()
                    .map(|(predicate, (_, include_sources))| (predicate, include_sources))
                    .collect(),
            },
        ))
    }

    pub(super) fn visit(
        &self,
        connection: &Connection,
        read: &crate::ReadControl,
        mut visit: impl FnMut(PathBuf, String, Vec<usize>),
    ) -> Result<(), VaultError> {
        let mut lookups = Vec::new();
        let mut exact = Vec::new();
        let mut spacing = Vec::new();
        for (index, (predicate, include_sources)) in self.predicates.iter().enumerate() {
            read.check()?;
            match predicate {
                CandidatePredicate::Substring(CandidateText::Exact, value) => {
                    exact.push((index, value.as_str()))
                }
                CandidatePredicate::Substring(CandidateText::Spacing, value) => {
                    spacing.push((index, value.as_str()))
                }
                _ => {
                    let (sql, argument) = predicate.indexed().expect("indexed predicate");
                    let statement = connection.prepare(&format!("{sql} ?1 ORDER BY 1"))?;
                    lookups.push((index, *include_sources, statement, argument));
                }
            }
        }
        let include_sources = self.filters.iter().any(|(include, _)| *include);
        let mut postings = if lookups.is_empty() {
            ScopedPostings::default()
        } else {
            ScopedPostings::new(connection, include_sources, read)?
        };
        for (index, include_sources, statement, argument) in &mut lookups {
            postings.push(
                *index,
                *include_sources,
                statement.query([argument.as_str()])?,
                read,
            )?;
        }
        let exact = SubstringPredicates::build(exact)?;
        let spacing = SubstringPredicates::build(spacing)?;
        // These are wide rows. Scan in rowid order instead of walking a browse index
        // and seeking into the table for each row's revision and visible text.
        let mut statement = connection.prepare(
            "SELECT id, path, json_extract(metadata, '$.file_revision'),
                    CASE WHEN ?1 THEN name_text END, CASE WHEN ?1 THEN text END,
                    CASE WHEN ?2 THEN spacing_name_text END, CASE WHEN ?2 THEN spacing_text END,
                    knowledge
             FROM pages NOT INDEXED WHERE ?3 OR knowledge = 1 ORDER BY id",
        )?;
        let mut rows =
            statement.query(params![exact.is_some(), spacing.is_some(), include_sources])?;
        let mut present = vec![false; self.predicates.len()];
        while let Some(row) = rows.next()? {
            read.check()?;
            present.fill(false);
            postings.mark(row.get(0)?, &mut present, read)?;
            if let Some(exact) = &exact {
                exact.mark(
                    [
                        row.get_ref(3)?
                            .as_str()
                            .map_err(rusqlite::Error::from)?
                            .as_bytes(),
                        row.get_ref(4)?
                            .as_str()
                            .map_err(rusqlite::Error::from)?
                            .as_bytes(),
                    ],
                    &mut present,
                    || read.check(),
                )?;
            }
            if let Some(spacing) = &spacing {
                spacing.mark(
                    [
                        row.get_ref(5)?
                            .as_str()
                            .map_err(rusqlite::Error::from)?
                            .as_bytes(),
                        row.get_ref(6)?
                            .as_str()
                            .map_err(rusqlite::Error::from)?
                            .as_bytes(),
                    ],
                    &mut present,
                    || read.check(),
                )?;
            }
            let knowledge = row.get::<_, bool>(7)?;
            let candidates = self
                .filters
                .iter()
                .enumerate()
                .filter_map(|(index, (include_sources, filter))| {
                    if !knowledge && !include_sources {
                        return None;
                    }
                    let mut needles = filter
                        .needles
                        .iter()
                        .map(|variants| variants.iter().any(|index| present[*index]));
                    (present[filter.name]
                        || if filter.require_all {
                            needles.all(|found| found)
                        } else {
                            needles.any(|found| found)
                        })
                    .then_some(index)
                })
                .collect();
            visit(
                PathBuf::from(row.get::<_, String>(1)?),
                row.get(2)?,
                candidates,
            );
        }
        Ok(())
    }
}

/// Merge the ordered posting lists against the page scan. Each cursor retains one
/// in-scope row ID, even if the predicate matches every page.
#[derive(Default)]
struct ScopedPostings<'a> {
    scope: HashMap<i64, bool>,
    cursors: Vec<PostingCursor<'a>>,
    pending: BinaryHeap<Reverse<(i64, usize)>>,
}

struct PostingCursor<'a> {
    predicate: usize,
    include_sources: bool,
    rows: rusqlite::Rows<'a>,
}

impl<'a> ScopedPostings<'a> {
    fn new(
        connection: &Connection,
        include_sources: bool,
        read: &crate::ReadControl,
    ) -> Result<Self, VaultError> {
        let sql = if include_sources {
            "SELECT id, knowledge FROM pages"
        } else {
            "SELECT id, knowledge FROM pages WHERE knowledge = 1"
        };
        let mut statement = connection.prepare(sql)?;
        let mut scope = HashMap::new();
        for row in statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))? {
            read.check()?;
            let (id, knowledge) = row?;
            scope.insert(id, knowledge);
        }
        Ok(Self {
            scope,
            cursors: Vec::new(),
            pending: BinaryHeap::new(),
        })
    }

    fn push(
        &mut self,
        predicate: usize,
        include_sources: bool,
        rows: rusqlite::Rows<'a>,
        read: &crate::ReadControl,
    ) -> Result<(), VaultError> {
        let cursor = self.cursors.len();
        self.cursors.push(PostingCursor {
            predicate,
            include_sources,
            rows,
        });
        self.advance(cursor, read)
    }

    fn advance(&mut self, cursor: usize, read: &crate::ReadControl) -> Result<(), VaultError> {
        let current = &mut self.cursors[cursor];
        while let Some(row) = current.rows.next()? {
            read.check()?;
            let id = row.get(0)?;
            if self
                .scope
                .get(&id)
                .is_some_and(|&knowledge| knowledge || current.include_sources)
            {
                self.pending.push(Reverse((id, cursor)));
                break;
            }
        }
        Ok(())
    }

    fn mark(
        &mut self,
        row: i64,
        present: &mut [bool],
        read: &crate::ReadControl,
    ) -> Result<(), VaultError> {
        while let Some(&Reverse((id, cursor))) = self.pending.peek() {
            if id != row {
                break;
            }
            self.pending.pop();
            present[self.cursors[cursor].predicate] = true;
            self.advance(cursor, read)?;
        }
        Ok(())
    }
}

const SUBSTRING_SCAN_CHUNK_BYTES: usize = 4096;

struct SubstringPredicates {
    matcher: NFA,
    indexes: Vec<usize>,
}

impl SubstringPredicates {
    fn build(patterns: Vec<(usize, &str)>) -> Result<Option<Self>, VaultError> {
        if patterns.is_empty() {
            return Ok(None);
        }
        let (indexes, patterns): (Vec<_>, Vec<_>) = patterns.into_iter().unzip();
        let matcher = NFA::new(patterns).map_err(std::io::Error::other)?;
        Ok(Some(Self { matcher, indexes }))
    }

    fn mark<F: FnMut() -> Result<(), VaultError>>(
        &self,
        texts: [&[u8]; 2],
        present: &mut [bool],
        mut check: F,
    ) -> Result<(), VaultError> {
        let start = self
            .matcher
            .start_state(Anchored::No)
            .map_err(std::io::Error::other)?;
        let mut remaining = self
            .indexes
            .iter()
            .filter(|&&index| !present[index])
            .count();
        let mut mark_state = |state, check: &mut F| -> Result<bool, VaultError> {
            for i in 0..self.matcher.match_len(state) {
                if i > 0 && i % 1024 == 0 {
                    check()?;
                }
                let index = self.indexes[self.matcher.match_pattern(state, i).as_usize()];
                if !present[index] {
                    present[index] = true;
                    remaining -= 1;
                }
            }
            Ok(remaining == 0)
        };
        check()?;
        if self.matcher.is_match(start) && mark_state(start, &mut check)? {
            return Ok(());
        }
        for text in texts {
            // Keep state between chunks so matches spanning a cancellation check are exact.
            // Reset at each field boundary, which is also a boundary for SQLite instr().
            let mut state = start;
            for chunk in text.chunks(SUBSTRING_SCAN_CHUNK_BYTES) {
                check()?;
                for &byte in chunk {
                    state = self.matcher.next_state(Anchored::No, state, byte);
                    if self.matcher.is_match(state) && mark_state(state, &mut check)? {
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }
}

fn attach_synthesis(connection: &Connection, result: &mut SearchResult) -> Result<(), VaultError> {
    let available: bool =
        connection.query_row("SELECT citations_available FROM snapshot", [], |row| {
            row.get(0)
        })?;
    if !available {
        return Ok(());
    }
    let mut evidence = connection.prepare(
        "SELECT json_extract(metadata, '$.citations_captured'), citation_count, digest
         FROM pages LEFT JOIN concept_evidence ON concept_evidence.path = pages.path
         WHERE pages.path = ?1",
    )?;
    for hit in &mut result.hits {
        if hit.synthesis.status == crate::SynthesisInputStatus::NotApplicable {
            continue;
        }
        let (captured, count, digest): (bool, Option<i64>, Option<String>) = evidence
            .query_row([&hit.path], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
        if !captured {
            continue;
        }
        let (count, digest) = count.zip(digest).ok_or_else(|| {
            invalid("exact concept page is absent from the selected evidence snapshot")
        })?;
        let count = usize::try_from(count).map_err(|error| invalid(error.to_string()))?;
        hit.synthesis = hit.synthesis.clone().with_evidence(count, &digest);
    }
    Ok(())
}

/// Exact captured metadata filters shared by browse and raw-body traversal.
fn scalar_filter(options: &SearchOptions<'_>) -> (String, Vec<rusqlite::types::Value>) {
    let scope = if options.include_sources {
        "1"
    } else {
        "knowledge = 1"
    };
    let mut predicates = vec![scope.to_string()];
    let mut arguments = Vec::<rusqlite::types::Value>::new();
    let provider = options.provider.map(|provider| provider.to_string());
    for (column, value) in [
        ("category", options.category),
        ("format", options.format),
        ("source_status", options.source_status),
        ("repository", options.repository),
        ("provider", provider.as_deref()),
        ("namespace", options.namespace),
        (
            "knowledge_status",
            options.knowledge_status.map(|status| status.as_str()),
        ),
    ] {
        if let Some(value) = value {
            arguments.push(value.to_string().into());
            predicates.push(format!("{column} = ?{}", arguments.len()));
        }
    }
    if let Some(prefix) = options.path_prefix {
        arguments.push(prefix.to_string_lossy().into_owned().into());
        // Windows file walks may retain native separators. The public prefix uses
        // portable slashes; a backslash remains a literal filename character on Unix.
        let path = if cfg!(windows) {
            "replace(path, char(92), '/')"
        } else {
            "path"
        };
        predicates.push(format!(
            "({path} = ?{0} OR substr({path}, 1, length(?{0}) + 1) = ?{0} || '/')",
            arguments.len()
        ));
    }
    for tag in options.tags {
        arguments.push(super::search::tag_key(tag).into());
        predicates.push(format!(
            "id IN (SELECT page_id FROM tags WHERE tag = ?{})",
            arguments.len()
        ));
    }
    for (operator, value) in [(">=", options.created_from), ("<=", options.created_to)] {
        if let Some(value) = value {
            arguments.push(value.to_string().into());
            predicates.push(format!("created_date {operator} ?{}", arguments.len()));
        }
    }
    let filter = predicates.join(" AND ");
    (filter, arguments)
}

fn write_browse_facets(connection: &Connection) -> Result<(), VaultError> {
    connection.execute("DELETE FROM browse_facets", [])?;
    for include_sources in [false, true] {
        let scope = if include_sources {
            "1"
        } else {
            "knowledge = 1"
        };
        for (kind, column) in [
            ("categories", "category"),
            ("formats", "format"),
            ("source_statuses", "source_status"),
            ("knowledge_statuses", "knowledge_status"),
        ] {
            connection.execute(
                &format!(
                    "INSERT INTO browse_facets SELECT ?1, ?2, {column}, COUNT(*)
                    FROM pages WHERE {scope} GROUP BY {column}"
                ),
                params![include_sources, kind],
            )?;
        }
        connection.execute(
            &format!(
                "INSERT INTO browse_facets SELECT ?1, 'tags', tag, COUNT(*)
                FROM tags JOIN pages ON pages.id = tags.page_id WHERE {scope} GROUP BY tag"
            ),
            [include_sources],
        )?;
    }
    Ok(())
}

fn read_facet(
    connection: &Connection,
    kind: &str,
    options: &SearchOptions<'_>,
) -> Result<crate::search::FacetPage, VaultError> {
    let total: i64 = connection.query_row(
        "SELECT COUNT(*) FROM browse_facets WHERE include_sources=?1 AND kind=?2",
        params![options.include_sources, kind],
        |row| row.get(0),
    )?;
    let total = usize::try_from(total).map_err(|error| invalid(error.to_string()))?;
    let mut statement = connection.prepare(
        "SELECT value, page_count FROM browse_facets WHERE include_sources=?1 AND kind=?2
            ORDER BY value LIMIT ?3 OFFSET ?4",
    )?;
    let values = statement
        .query_map(
            params![
                options.include_sources,
                kind,
                integer(options.facet_limit)?,
                i64::try_from(options.facet_offset).unwrap_or(i64::MAX)
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as usize)),
        )?
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let end = options.facet_offset.saturating_add(values.len());
    Ok(crate::search::FacetPage {
        values,
        total,
        offset: options.facet_offset,
        next_offset: (end < total).then_some(end),
    })
}

/// Browse scalar metadata in SQLite; deserialize only the requested page of hits.
fn browse(
    connection: &Connection,
    options: &SearchOptions<'_>,
) -> Result<SearchResult, VaultError> {
    let (filter, mut arguments) = scalar_filter(options);
    let total: i64 = connection.query_row(
        &format!("SELECT COUNT(*) FROM pages WHERE {filter}"),
        rusqlite::params_from_iter(&arguments),
        |row| row.get(0),
    )?;
    let order = match options.sort {
        super::search::BrowseSort::Title => "title, path_rank",
        super::search::BrowseSort::Created => "created_date DESC, path_rank",
    };
    arguments.push(i64::try_from(options.limit).unwrap_or(i64::MAX).into());
    arguments.push(i64::try_from(options.offset).unwrap_or(i64::MAX).into());
    let mut statement = connection.prepare(&format!(
        "SELECT metadata, intro FROM pages WHERE {filter} ORDER BY {order} LIMIT ?{} OFFSET ?{}",
        arguments.len() - 1,
        arguments.len()
    ))?;
    let rows = statement.query_map(rusqlite::params_from_iter(&arguments), |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut pages = Vec::new();
    let mut intros = Vec::new();
    for row in rows {
        let (metadata, intro) = row?;
        pages.push(
            serde_json::from_str(&metadata)
                .map_err(|error| VaultError::Serialization(error.to_string()))?,
        );
        intros.push(intro);
    }
    let selected = SearchOptions {
        offset: 0,
        ..*options
    };
    let mut result = super::search::search_pages(&selected, &pages, &[], &[], None);
    for (hit, intro) in result.hits.iter_mut().zip(intros) {
        hit.excerpt_kind = if intro.is_empty() {
            super::search::ExcerptKind::Unavailable
        } else {
            super::search::ExcerptKind::Opening
        };
        hit.excerpt = intro;
    }
    let total = total as usize;
    result.total = total;
    result.offset = options.offset;
    let end = options.offset.saturating_add(result.hits.len());
    result.next_offset = (end < total).then_some(end);
    result.categories = read_facet(connection, "categories", options)?;
    result.formats = read_facet(connection, "formats", options)?;
    result.source_statuses = read_facet(connection, "source_statuses", options)?;
    result.knowledge_statuses = read_facet(connection, "knowledge_statuses", options)?;
    result.tags = read_facet(connection, "tags", options)?;
    attach_synthesis(connection, &mut result)?;
    attach_reviews(connection, &mut result)?;
    Ok(result)
}

pub(super) fn verify_snapshot(
    connection: &Connection,
    root: &Path,
    dirs: &VaultDirs,
    expected: &str,
) -> Result<(), VaultError> {
    let (snapshot, recorded_context, version): (String, String, i32) =
        connection.query_row("SELECT id, context, version FROM snapshot", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
    if version != VERSION || recorded_context != context(root, dirs)? || snapshot != expected {
        return Err(invalid(
            "search snapshot does not match; run `lore wiki prepare` and restart navigation",
        ));
    }
    Ok(())
}

pub(super) fn visit_body_pages(
    root: &Path,
    dirs: &VaultDirs,
    options: &SearchOptions<'_>,
    expected: &str,
    mut visit: impl FnMut(Page, usize) -> Result<(), VaultError>,
) -> Result<(), VaultError> {
    let path = crate::page_path(root, Path::new(INDEX_PATH))?;
    let mut connection = open_read_only(&path)?;
    let transaction = connection.transaction()?;
    verify_snapshot(&transaction, root, dirs, expected)?;
    let (filter, arguments) = scalar_filter(options);
    let mut statement = transaction.prepare(&format!(
        "SELECT metadata, body FROM pages WHERE {filter} ORDER BY traversal_rank"
    ))?;
    let rows = statement.query_map(rusqlite::params_from_iter(&arguments), |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (metadata, body) = row?;
        let mut page: Page = serde_json::from_str(&metadata)
            .map_err(|error| VaultError::Serialization(error.to_string()))?;
        std::sync::Arc::make_mut(&mut page.page).body = body;
        let offset = page.body_line_offset;
        visit(page, offset)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posting_merge_retains_only_scoped_heads_even_for_dense_matches() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE pages(id INTEGER PRIMARY KEY, knowledge INTEGER NOT NULL);
             CREATE VIRTUAL TABLE terms USING fts5(text, tokenize='trigram case_sensitive 1');
             WITH RECURSIVE ids(id) AS (SELECT 1 UNION ALL SELECT id+1 FROM ids WHERE id<42)
             INSERT INTO pages SELECT id, id % 7 = 0 FROM ids;
             INSERT INTO terms(rowid, text) SELECT id,
                CASE WHEN knowledge THEN 'common' ELSE 'common onlysource' END FROM pages;",
            )
            .unwrap();
        let read = crate::ReadControl::default();
        for include_sources in [false, true] {
            let sql = "SELECT rowid FROM terms WHERE terms MATCH ?1 ORDER BY 1";
            let mut knowledge = connection.prepare(sql).unwrap();
            let mut mixed = connection.prepare(sql).unwrap();
            let mut sources = connection.prepare(sql).unwrap();
            let mut postings = ScopedPostings::new(&connection, include_sources, &read).unwrap();
            postings
                .push(0, false, knowledge.query(["common"]).unwrap(), &read)
                .unwrap();
            postings
                .push(1, include_sources, mixed.query(["common"]).unwrap(), &read)
                .unwrap();
            postings
                .push(2, false, sources.query(["onlysource"]).unwrap(), &read)
                .unwrap();
            for id in 1..=42 {
                assert!(postings.pending.len() <= 2);
                for &Reverse((pending, cursor)) in &postings.pending {
                    assert!(postings.cursors[cursor].include_sources || pending % 7 == 0);
                }
                let knowledge_row = id % 7 == 0;
                if include_sources || knowledge_row {
                    let mut present = [false; 3];
                    postings.mark(id, &mut present, &read).unwrap();
                    assert_eq!(present, [knowledge_row, true, false]);
                }
            }
            assert!(postings.pending.is_empty());
        }
    }

    #[test]
    fn substring_scan_checks_cancellation_preserves_chunk_matches_and_stops_when_complete() {
        let matcher = SubstringPredicates::build(vec![(0, "정책"), (1, "책")])
            .unwrap()
            .unwrap();
        let mut text = vec![b'x'; SUBSTRING_SCAN_CHUNK_BYTES - 1];
        text.extend("정책".as_bytes());
        text.resize(SUBSTRING_SCAN_CHUNK_BYTES * 8, b'x');
        let mut present = [false; 2];
        let mut checks = 0;
        matcher
            .mark([b"", &text], &mut present, || {
                checks += 1;
                assert!(
                    checks <= 3,
                    "an already complete page takes no further checks"
                );
                Ok(())
            })
            .unwrap();
        assert_eq!(present, [true, true]);
        assert_eq!(checks, 3);

        let mut present = [false; 2];
        matcher
            .mark(["정".as_bytes(), "책".as_bytes()], &mut present, || Ok(()))
            .unwrap();
        assert_eq!(present, [false, true], "a match cannot span fields");

        let text = "책".repeat(SUBSTRING_SCAN_CHUNK_BYTES * 4);
        let mut present = [false; 2];
        let mut checks = 0;
        assert!(matches!(
            matcher.mark([b"", text.as_bytes()], &mut present, || {
                checks += 1;
                if checks == 3 {
                    return Err(VaultError::Cancelled);
                }
                Ok(())
            }),
            Err(VaultError::Cancelled)
        ));
        assert_eq!(present, [false, true]);
    }

    #[test]
    fn semantic_search_and_discovery_exclude_only_owned_sources_instructions() {
        use std::collections::BTreeSet;

        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let mut expected = BTreeSet::new();
        for locale in lk_core::i18n::Locale::ALL {
            for (index, newline) in ["\n", "\r\n", "\r"].into_iter().enumerate() {
                for authored in [false, true] {
                    let path = format!(
                        "wiki/concepts/generated-{}-{index}-{authored}.md",
                        locale.tag()
                    );
                    let prose = if authored {
                        "한글🙂 The actual PATH value selects executable directories."
                    } else {
                        "An ordinary semantic paragraph."
                    };
                    let body = format!(
                        "## {}\n\n{}\n\n## Details\n{prose}\n",
                        locale.strings().concept_sources,
                        lk_core::concept_sources::render(*locale),
                    )
                    .replace('\n', newline);
                    let content = format!(
                        "---\ntype: concept\ntitle: Generated owner {} {index} {authored}\n---\n\n{body}",
                        locale.tag(),
                    );
                    write(root.path(), &path, &content);
                    if authored {
                        expected.insert(path);
                    }
                }
            }
        }
        let generated = lk_core::concept_sources::render(lk_core::i18n::Locale::En);
        for (name, format, body, matches) in [
            ("legacy", "", format!("## Sources\n{generated}\n"), false),
            (
                "document",
                "type: document\n",
                format!("## Sources\n{generated}\n"),
                true,
            ),
            (
                "custom",
                "type: concept\n",
                format!("## Sources\n{generated}\nAuthored explanation.\n"),
                true,
            ),
            (
                "duplicate",
                "type: concept\n",
                format!("## Sources\n{generated}\n\n## Sources\n{generated}\n"),
                true,
            ),
            (
                "fenced",
                "type: concept\n",
                format!("## Details\n```markdown\n## Sources\n{generated}\n```\n"),
                true,
            ),
            (
                "nested",
                "type: concept\n",
                format!(
                    "## Details\n{}\n",
                    format!("## Sources\n{generated}")
                        .lines()
                        .map(|line| format!("> {line}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                ),
                true,
            ),
            (
                "other-heading",
                "type: concept\n",
                format!("## Details\n{generated}\n"),
                true,
            ),
            (
                "legacy-citations",
                "type: concept\n",
                "## Sources\n- [PATH guidance](../../daily/example.md)\n".into(),
                true,
            ),
            (
                "alias",
                "type: concept\naliases: [PATH]\n",
                format!("## Sources\n{generated}\n"),
                true,
            ),
            (
                "locator",
                "type: concept\n",
                format!(
                    "## Intro\nAn ordinary statement.\n\n## Sources\n{generated}\n\n## Details\nThe actual PATH value.\n"
                ),
                true,
            ),
        ] {
            let path = format!("wiki/concepts/{name}.md");
            write(
                root.path(),
                &path,
                &format!("---\n{format}title: {name}\n---\n{body}"),
            );
            if matches {
                expected.insert(path);
            }
        }
        let query = lk_core::discovery::DiscoveryQuery {
            query: "PATH".into(),
            phrase: false,
            spacing: false,
        };
        let live_discovery =
            crate::discover_queries(root.path(), &dirs, std::slice::from_ref(&query)).unwrap();
        let capture =
            crate::capture_discovery(root.path(), &dirs, std::slice::from_ref(&query)).unwrap();
        assert_eq!(
            capture
                .candidates
                .iter()
                .map(|candidate| candidate.path.clone())
                .collect::<BTreeSet<_>>(),
            expected
        );
        for candidate in &capture.candidates {
            if candidate.path.contains("/generated-") {
                assert_eq!(
                    candidate.card.matches[0].preview.section,
                    Some(2),
                    "{}",
                    candidate.path
                );
                assert!(
                    candidate.card.matches[0]
                        .preview
                        .text
                        .text
                        .contains("actual PATH")
                );
                let view = crate::inspect_document(
                    root.path(),
                    Path::new(&candidate.path),
                    &crate::DocumentOptions {
                        section: candidate.card.matches[0].preview.section,
                        offset: 0,
                        limit: 1024,
                        revision: Some(&candidate.file_revision),
                    },
                )
                .unwrap();
                assert!(view.content.unwrap().text.contains("actual PATH"));
            }
        }
        let mut options = SearchOptions {
            query: Some("PATH"),
            limit: 100,
            ..Default::default()
        };
        let live = crate::search(root.path(), &dirs, &options).unwrap();
        assert_eq!(
            live.hits
                .iter()
                .map(|hit| hit.path.clone())
                .collect::<BTreeSet<_>>(),
            expected
        );
        for hit in &live.hits {
            if hit.path.contains("/generated-") {
                assert_eq!(hit.excerpt_kind, crate::ExcerptKind::Opening);
                assert!(hit.excerpt.contains("actual PATH"));
            }
        }
        let locator = live
            .hits
            .iter()
            .find(|hit| hit.path == "wiki/concepts/locator.md")
            .unwrap();
        assert_eq!(locator.excerpt_section, Some(3));
        assert!(locator.excerpt.contains("actual PATH"));
        let session = MutationSession::acquire(root.path()).unwrap();
        let snapshot = prepare_search(&session, &dirs).unwrap();
        options.snapshot = Some(&snapshot.snapshot);
        let mut indexed = crate::search(root.path(), &dirs, &options).unwrap();
        assert_eq!(
            indexed.snapshot.as_deref(),
            Some(snapshot.snapshot.as_str())
        );
        indexed.snapshot = None;
        assert_eq!(
            serde_json::to_value(&live).unwrap(),
            serde_json::to_value(&indexed).unwrap()
        );
        assert_eq!(
            crate::discover_queries(root.path(), &dirs, &[query]).unwrap(),
            live_discovery
        );
        for query in ["Sources", "출처", "EXACT_CONCEPT_PATH", "snapshot"] {
            let mut options = SearchOptions {
                query: Some(query),
                limit: 100,
                ..Default::default()
            };
            let live = crate::search(root.path(), &dirs, &options).unwrap();
            assert!(
                live.hits
                    .iter()
                    .all(|hit| !hit.path.contains("/generated-")),
                "{query}"
            );
            options.snapshot = Some(&snapshot.snapshot);
            let mut indexed = crate::search(root.path(), &dirs, &options).unwrap();
            assert_eq!(
                indexed.snapshot.as_deref(),
                Some(snapshot.snapshot.as_str())
            );
            indexed.snapshot = None;
            assert_eq!(
                serde_json::to_value(&live).unwrap(),
                serde_json::to_value(&indexed).unwrap()
            );
        }
        let introductions = crate::search(
            root.path(),
            &dirs,
            &SearchOptions {
                query: Some("Generated owner"),
                snapshot: Some(&snapshot.snapshot),
                limit: 100,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(introductions.total, 12);
        assert!(
            introductions
                .hits
                .iter()
                .all(|hit| !hit.excerpt.contains("EXACT_CONCEPT_PATH"))
        );
        let raw = crate::search_body(
            root.path(),
            &dirs,
            &crate::BodySearchOptions {
                search: SearchOptions {
                    query: Some("EXACT_CONCEPT_PATH"),
                    limit: 100,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            raw.hits
                .iter()
                .any(|hit| hit.path == "wiki/concepts/generated-en-0-false.md")
        );
    }

    #[cfg(unix)]
    #[test]
    fn search_inventory_uses_verified_collection_owners() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let raw = "---\ntype: concept\ntitle: Harbor Semantics\naliases: [항구의 의미]\n---\n## Synthesis\nAn anchored definition.\n";
        write(root.path(), "backing/topic.md", raw);
        std::fs::create_dir_all(root.path().join("wiki/concepts")).unwrap();
        for name in ["topic.md", "z-alias.md"] {
            std::os::unix::fs::symlink(
                "../../backing/topic.md",
                root.path().join("wiki/concepts").join(name),
            )
            .unwrap();
        }
        std::fs::hard_link(
            root.path().join("backing/topic.md"),
            root.path().join("wiki/concepts/independent.md"),
        )
        .unwrap();
        std::os::unix::fs::symlink(".", root.path().join("wiki/concepts/redundant")).unwrap();
        write(
            root.path(),
            "document-pages/group/record.md",
            "---\ntype: document\ntitle: Recorded observation\nsource_identity: {repository: exact-repository, document: exact-document}\nsource_record: {relations: [{relation: extends, target: missing}]}\n---\n## Content\n[Harbor](../../concepts/topic.md)\n",
        );
        std::os::unix::fs::symlink(
            "group/record.md",
            root.path().join("document-pages/alias.md"),
        )
        .unwrap();
        std::os::unix::fs::symlink("group", root.path().join("document-pages/redundant")).unwrap();
        std::os::unix::fs::symlink(
            "../backing/topic.md",
            root.path().join("document-pages/topic-copy.md"),
        )
        .unwrap();
        std::os::unix::fs::symlink("../document-pages", root.path().join("wiki/documents"))
            .unwrap();

        let pages = super::super::search::load_pages(root.path(), &dirs, false).unwrap();
        assert_eq!(pages.len(), 4);
        let concept_paths = pages
            .iter()
            .filter(|page| page.concept)
            .map(|page| page.rel_path.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            concept_paths,
            ["wiki/concepts/independent.md", "wiki/concepts/topic.md"]
        );

        let session = MutationSession::acquire(root.path()).unwrap();
        let capture = prepare_search(&session, &dirs).unwrap();
        assert_eq!(capture.pages, 4);
        for (query, repository, expected) in [
            (Some("항구의 의미"), None, 3),
            (None, None, 4),
            (None, Some("exact-repository"), 1),
        ] {
            let mut options = SearchOptions {
                query,
                repository,
                ..Default::default()
            };
            let live = crate::search(root.path(), &dirs, &options).unwrap();
            options.snapshot = Some(&capture.snapshot);
            let captured = crate::search(root.path(), &dirs, &options).unwrap();
            assert_eq!(live.total, expected);
            assert_eq!(
                serde_json::to_value(&live.hits).unwrap(),
                serde_json::to_value(&captured.hits).unwrap()
            );
            if repository.is_some() {
                assert_eq!(live.hits[0].path, "wiki/documents/group/record.md");
                assert_eq!(
                    live.hits[0].source_identity.as_ref().unwrap()["document"],
                    "exact-document"
                );
            }
        }
        let links = crate::inspect_indexed_links(
            root.path(),
            &dirs,
            Path::new("wiki/documents/group/record.md"),
            &crate::IndexedLinkOptions {
                snapshot: &capture.snapshot,
                direction: crate::LinkDirection::Outgoing,
                limit: 20,
                offset: 0,
            },
        )
        .unwrap();
        assert_eq!(links.total, 1);
        assert_eq!(links.links[0].source, "wiki/documents/group/record.md");
        assert_eq!(links.links[0].destination, "../../concepts/topic.md");
        assert_eq!(
            links.links[0].target.as_deref(),
            Some("wiki/concepts/topic.md")
        );
        let mut options = crate::ProvenanceOptions {
            direction: crate::ProvenanceDirection::Outgoing,
            relation: None,
            limit: 20,
            offset: 0,
            revision: None,
            snapshot: None,
        };
        let alias = Path::new("wiki/documents/alias.md");
        let live = crate::inspect_provenance(root.path(), &dirs, alias, &options).unwrap();
        options.snapshot = Some(&capture.snapshot);
        let captured = crate::inspect_provenance(root.path(), &dirs, alias, &options).unwrap();
        assert_eq!(live.path, "wiki/documents/group/record.md");
        assert_eq!(live.total, 1);
        assert_eq!(live.entries[0]["target_id"], "missing");
        assert_eq!(live.entries[0]["resolution"], "unresolved");
        assert_eq!(live.origin, captured.origin);
        assert_eq!(live.entries, captured.entries);
        assert_eq!(live.coverage["documents"], 1);
        assert_eq!(captured.coverage["documents"], 1);
    }

    #[cfg(unix)]
    #[test]
    fn invalid_collection_aliases_refuse_live_search_and_preserve_capture() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        write(
            root.path(),
            "wiki/concepts/valid.md",
            "---\ntype: concept\ntitle: Valid\n---\nEstablished evidence.\n",
        );
        write(outside.path(), "outside.md", "Outside the vault.\n");
        write(root.path(), "backing/unscanned.md", "Unscanned content.\n");
        let session = MutationSession::acquire(root.path()).unwrap();
        let capture = prepare_search(&session, &dirs).unwrap();
        let before = std::fs::read(root.path().join(INDEX_PATH)).unwrap();
        for target in [
            root.path().join("backing"),
            outside.path().join("outside.md"),
            root.path().join("missing.md"),
        ] {
            let alias = root.path().join("wiki/concepts/invalid.md");
            std::os::unix::fs::symlink(&target, &alias).unwrap();
            assert!(crate::search(root.path(), &dirs, &SearchOptions::default()).is_err());
            assert!(prepare_search(&session, &dirs).is_err());
            assert_eq!(std::fs::read(root.path().join(INDEX_PATH)).unwrap(), before);
            let captured = crate::search(
                root.path(),
                &dirs,
                &SearchOptions {
                    snapshot: Some(&capture.snapshot),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(captured.total, 1);
            assert_eq!(captured.hits[0].path, "wiki/concepts/valid.md");
            std::fs::remove_file(alias).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn alias_only_reviews_preserve_subject_scope_and_live_captured_states() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        write(
            root.path(),
            "wiki/concepts/topic.md",
            "---\ntype: concept\ntitle: Topic\n---\nAn established definition.\n",
        );
        std::os::unix::fs::symlink("topic.md", root.path().join("wiki/concepts/alias.md")).unwrap();
        let evidence = "---\ntype: document\ntitle: Evidence\n---\nA supporting observation.\n";
        write(root.path(), "wiki/documents/evidence.md", evidence);
        std::fs::create_dir_all(root.path().join("wiki/explorations")).unwrap();
        for name in ["review.md", "z-alias.md"] {
            std::os::unix::fs::symlink(
                "../../backing/review.md",
                root.path().join("wiki/explorations").join(name),
            )
            .unwrap();
        }
        let revision = lk_core::concept::source_revision(&crate::parse_page(evidence).unwrap());
        let session = MutationSession::acquire(root.path()).unwrap();
        for (status, expected) in [
            ("open", crate::ReviewEffectiveState::Open),
            ("unsupported", crate::ReviewEffectiveState::Invalid),
        ] {
            let review = serde_json::json!({
                "status":status,"subjects":["wiki/concepts/alias.md"],
                "evidence":[{"path":"wiki/documents/evidence.md","revision":revision}],
                "resolution":null
            });
            write(
                root.path(),
                "backing/review.md",
                &format!(
                    "---\ntype: exploration\ntitle: Review\nreview: {review}\n---\nAn authored assessment.\n"
                ),
            );
            let reports = crate::list_reviews(root.path(), &dirs).unwrap();
            assert_eq!(reports.len(), 1);
            assert_eq!(reports[0].path, "wiki/explorations/review.md");
            assert_eq!(reports[0].subjects(), ["wiki/concepts/alias.md"]);
            assert_eq!(reports[0].effective_state, expected);
            let capture = prepare_search(&session, &dirs).unwrap();
            assert_eq!(capture.pages, 3);
            let mut options = SearchOptions {
                query: Some("Topic"),
                ..Default::default()
            };
            let live = crate::search(root.path(), &dirs, &options).unwrap();
            options.snapshot = Some(&capture.snapshot);
            let captured = crate::search(root.path(), &dirs, &options).unwrap();
            assert_eq!(live.total, 1);
            assert_eq!(live.hits[0].reviews.total, 1);
            assert_eq!(live.hits[0].reviews.reviews[0].effective_state, expected);
            assert_eq!(live.hits[0].reviews.reviews[0].relation, "subject");
            assert_eq!(
                serde_json::to_value(live.hits).unwrap(),
                serde_json::to_value(captured.hits).unwrap()
            );
        }
    }

    #[test]
    fn summary_and_opening_keep_full_document_reference_context() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let session = MutationSession::acquire(root.path()).unwrap();
        let path = "wiki/documents/reference.md";
        for ending in ["\n", "\r\n", "\r"] {
            for suffix in ["", "\n<div>Later HTML.</div>\n"] {
                let body = format!(
                    "## Summary\n[Helios][invisibleanchor] is bright.\n\n## Later\n[Helios][invisibleanchor] is bright.\n\n## Definitions\n[invisibleanchor]: https://example.com\n{suffix}"
                ).replace('\n', ending);
                let raw = format!("---\ntitle: Reference example\ntype: document\n---\n{body}");
                write(root.path(), path, &raw);
                let capture = prepare_search(&session, &dirs).unwrap();
                for (query, expected) in [
                    ("Helios is", Some(crate::MatchField::Summary)),
                    ("Reference example", Some(crate::MatchField::Identity)),
                    ("invisibleanchor", None),
                ] {
                    let mut options = SearchOptions {
                        query: Some(query),
                        phrase: true,
                        ..Default::default()
                    };
                    let live = crate::search(root.path(), &dirs, &options).unwrap();
                    options.snapshot = Some(&capture.snapshot);
                    let captured = crate::search(root.path(), &dirs, &options).unwrap();
                    assert_eq!(
                        serde_json::to_value(&live.hits).unwrap(),
                        serde_json::to_value(&captured.hits).unwrap()
                    );
                    assert_eq!(
                        live.total,
                        usize::from(expected.is_some()),
                        "{query}: {body}"
                    );
                    if let Some(expected) = expected {
                        let hit = &live.hits[0];
                        assert_eq!(hit.matched, expected);
                        assert_eq!(hit.excerpt, "Helios is bright.");
                        assert_eq!(hit.excerpt_kind, crate::ExcerptKind::Opening);
                    }
                }
                assert_eq!(
                    std::fs::read_to_string(root.path().join(path)).unwrap(),
                    raw
                );
            }
        }
    }

    #[test]
    fn footnote_search_keeps_namespaced_fragment_prose_and_source_ranges() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let session = MutationSession::acquire(root.path()).unwrap();
        for ending in ["\n", "\r\n", "\r"] {
            for suffix in ["", "\n<div>Later HTML.</div>\n"] {
                let mut originals = BTreeMap::new();
                for (name, definition) in [
                    ("single", "Helios"),
                    ("linked", "[Helios](https://destination-secret.invalid)"),
                    ("paragraph", "Helios is bright."),
                ] {
                    let fragment = crate::render_markdown_fragment(&format!(
                        "Alpha[^opaque-marker] Beta.\n\n[^opaque-marker]: {definition}\n"
                    ))
                    .unwrap();
                    assert!(fragment.contains("[^lk-"));
                    let later = if name == "linked" {
                        "Helios again."
                    } else {
                        "Later observation."
                    };
                    let body = format!(
                        "## Summary\nUnrelated opening.\n\n## Content\n{fragment}\n\n## Later\n{later}\n{suffix}"
                    )
                    .replace('\n', ending);
                    let raw = format!("---\ntitle: Footnote {name}\ntype: document\n---\n{body}");
                    let path = format!("wiki/documents/{name}.md");
                    write(root.path(), &path, &raw);
                    originals.insert(path, raw);
                }
                let capture = prepare_search(&session, &dirs).unwrap();
                for query in [
                    "Helios",
                    "Alpha Beta",
                    "opaque-marker",
                    "destination-secret",
                ] {
                    let mut options = SearchOptions {
                        query: Some(query),
                        phrase: true,
                        ..Default::default()
                    };
                    let live = crate::search(root.path(), &dirs, &options).unwrap();
                    options.snapshot = Some(&capture.snapshot);
                    let captured = crate::search(root.path(), &dirs, &options).unwrap();
                    assert_eq!(
                        serde_json::to_value(&live.hits).unwrap(),
                        serde_json::to_value(&captured.hits).unwrap()
                    );
                    let expected = if matches!(query, "Helios" | "Alpha Beta") {
                        3
                    } else {
                        0
                    };
                    assert_eq!(live.total, expected, "{query}: {ending:?}: {suffix:?}");
                    for hit in &captured.hits {
                        let expected_excerpt = if query == "Alpha Beta" {
                            "Alpha Beta."
                        } else if hit.path.ends_with("paragraph.md") {
                            "Helios is bright."
                        } else {
                            "Helios"
                        };
                        assert_eq!(hit.excerpt, expected_excerpt);
                        assert_eq!(hit.excerpt_kind, crate::ExcerptKind::MatchedBlock);
                        assert_eq!(
                            hit.excerpt_section,
                            suffix.is_empty().then_some(2),
                            "{query}: {}: {ending:?}: {suffix:?}: {:?}",
                            hit.path,
                            originals[&hit.path]
                        );
                        if let Some(section) = hit.excerpt_section {
                            let selected = crate::inspect_document(
                                root.path(),
                                Path::new(&hit.path),
                                &crate::DocumentOptions {
                                    section: Some(section),
                                    offset: 0,
                                    limit: 1000,
                                    revision: Some(&hit.file_revision),
                                },
                            )
                            .unwrap();
                            let text = selected.content.unwrap().text;
                            assert!(text.contains("Helios"), "{text}");
                            assert!(!text.contains("## Later"), "{text}");
                        }
                    }
                }
                for (path, raw) in originals {
                    assert_eq!(
                        std::fs::read_to_string(root.path().join(path)).unwrap(),
                        raw
                    );
                }
            }
        }
    }

    #[test]
    fn decoded_inline_whitespace_keeps_summary_phrase_with_or_without_html() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let session = MutationSession::acquire(root.path()).unwrap();
        for entity in ["&#13;", "&#10;"] {
            for suffix in ["", "\n## Content\n<div>Later HTML.</div>\n"] {
                write(
                    root.path(),
                    "wiki/documents/entity.md",
                    &format!(
                        "---\ntitle: Entity scope\ntype: document\n---\n## Summary\nAlpha{entity}Beta.\n{suffix}"
                    ),
                );
                let capture = prepare_search(&session, &dirs).unwrap();
                for snapshot in [None, Some(capture.snapshot.as_str())] {
                    let result = crate::search(
                        root.path(),
                        &dirs,
                        &SearchOptions {
                            query: Some("Alpha Beta"),
                            phrase: true,
                            snapshot,
                            ..Default::default()
                        },
                    )
                    .unwrap();
                    assert_eq!(result.total, 1, "{entity}: {suffix}");
                    assert_eq!(result.hits[0].matched, crate::MatchField::Summary);
                    assert_eq!(result.hits[0].excerpt, "Alpha Beta.");
                }
            }
        }
    }

    #[test]
    fn html_openings_require_a_complete_independent_markdown_prefix() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let session = MutationSession::acquire(root.path()).unwrap();
        for (body, visible, expected_total) in [
            ("## Summary\nAlpha <em>Beta</em>.\n", "Alpha Beta", 1),
            (
                "<template>\n\n## Summary\nSecret scope.\n\n</template>\n",
                "Secret scope",
                0,
            ),
            (
                "## Summary <script>\n\nSecret scope.\n\n</script>\n",
                "Secret scope",
                0,
            ),
            (
                "<h2><template>\n\n## Summary\nSecret scope.\n\n</template></h2>\n",
                "Secret scope",
                0,
            ),
            (
                "<table>\n\n## Summary\nOutside fostered.\n\n</table>\n",
                "Outside fostered",
                1,
            ),
            (
                "<div>\n\n## Summary\nVisible nested.\n\n</div>\n",
                "Visible nested",
                1,
            ),
            (
                "## Summary\n<table><tr><td>\n\n## Sources\nOutside cell.\n\n</td></tr>\nOutside fostered\n</table>\n",
                "Outside fostered",
                1,
            ),
            (
                "## Summary\n\n## Content\n<div>Later scope.</div>\n",
                "Later scope",
                1,
            ),
            ("## Summary\n- Alpha\n- <em>Beta</em>\n", "Alpha", 1),
        ] {
            write(
                root.path(),
                "wiki/documents/html.md",
                &format!("---\ntitle: HTML scope\ntype: document\n---\n{body}"),
            );
            let capture = prepare_search(&session, &dirs).unwrap();
            for snapshot in [None, Some(capture.snapshot.as_str())] {
                let named = crate::search(
                    root.path(),
                    &dirs,
                    &SearchOptions {
                        query: Some("HTML scope"),
                        snapshot,
                        ..Default::default()
                    },
                )
                .unwrap();
                assert_eq!(
                    named.hits[0].excerpt_kind,
                    crate::ExcerptKind::Unavailable,
                    "{body}"
                );
                assert_eq!(named.hits[0].excerpt, "");
                let visible = crate::search(
                    root.path(),
                    &dirs,
                    &SearchOptions {
                        query: Some(visible),
                        phrase: true,
                        snapshot,
                        ..Default::default()
                    },
                )
                .unwrap();
                assert_eq!(visible.total, expected_total, "{body}");
                if let Some(hit) = visible.hits.first() {
                    assert_eq!(hit.matched, crate::MatchField::Text, "{body}");
                    assert_eq!(hit.excerpt_section, None);
                }
            }
        }
    }

    #[test]
    fn excerpt_sections_follow_full_document_reference_and_occurrence_ranges() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let session = MutationSession::acquire(root.path()).unwrap();
        let path = "wiki/documents/reference.md";
        for (body, query, expected_body) in [
            (
                "## Summary\nUnrelated opening.\n\n## Match\n[Helios][ref]\n\n## Definitions\n[ref]: https://example.com\n",
                "Helios",
                "[Helios][ref]",
            ),
            (
                "## Summary\nUnrelated opening.\n\n## Production 2026\nHelios retention.\n\n## Development 2025\nHelios retention.\n",
                "Helios retention",
                "## Production 2026",
            ),
        ] {
            for ending in ["\n", "\r\n", "\r"] {
                let body = body.replace('\n', ending);
                write(
                    root.path(),
                    path,
                    &format!("---\ntitle: Reference scope\ntype: document\n---\n{body}"),
                );
                let capture = prepare_search(&session, &dirs).unwrap();
                let mut options = SearchOptions {
                    query: Some(query),
                    ..Default::default()
                };
                let live = crate::search(root.path(), &dirs, &options).unwrap();
                options.snapshot = Some(&capture.snapshot);
                let captured = crate::search(root.path(), &dirs, &options).unwrap();
                assert_eq!(live.total, 1);
                assert_eq!(
                    serde_json::to_value(&live.hits).unwrap(),
                    serde_json::to_value(&captured.hits).unwrap()
                );
                let hit = &captured.hits[0];
                assert_eq!(hit.excerpt_kind, crate::ExcerptKind::MatchedBlock);
                assert_eq!(hit.excerpt_section, Some(2), "{body}");
                let selected = crate::inspect_document(
                    root.path(),
                    Path::new(path),
                    &crate::DocumentOptions {
                        section: hit.excerpt_section,
                        offset: 0,
                        limit: 1000,
                        revision: Some(&hit.file_revision),
                    },
                )
                .unwrap();
                let text = selected.content.unwrap().text;
                assert!(text.contains(expected_body), "{text}");
                assert!(!text.contains("## Development 2025"), "{text}");
            }
        }
    }

    #[test]
    fn html_excerpts_keep_visible_text_without_inventing_source_positions() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        write(
            root.path(),
            "wiki/documents/html.md",
            "---\ntitle: HTML scope\ntype: document\n---\n## Summary\nUnrelated opening.\n\n## Match\n<div>Helios <strong>retention</strong>.</div>\n<script>hidden</script>\n",
        );
        let session = MutationSession::acquire(root.path()).unwrap();
        let capture = prepare_search(&session, &dirs).unwrap();
        let mut options = SearchOptions {
            query: Some("Helios retention"),
            phrase: true,
            ..Default::default()
        };
        let live = crate::search(root.path(), &dirs, &options).unwrap();
        options.snapshot = Some(&capture.snapshot);
        let captured = crate::search(root.path(), &dirs, &options).unwrap();
        assert_eq!(live.total, 1);
        assert_eq!(
            serde_json::to_value(&live.hits).unwrap(),
            serde_json::to_value(&captured.hits).unwrap()
        );
        let hit = &captured.hits[0];
        assert_eq!(hit.excerpt, "Helios retention.");
        assert_eq!(hit.excerpt_kind, crate::ExcerptKind::MatchedBlock);
        assert_eq!(hit.excerpt_section, None);
        options.query = Some("hidden");
        assert_eq!(
            crate::search(root.path(), &dirs, &options).unwrap().total,
            0
        );
    }

    #[test]
    fn empty_opening_is_unavailable_in_live_and_captured_discovery() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let session = MutationSession::acquire(root.path()).unwrap();
        for body in ["", "## Summary\n<script>hidden</script>\n"] {
            write(
                root.path(),
                "wiki/documents/empty.md",
                &format!("---\ntitle: Named\ntype: document\n---\n{body}"),
            );
            let capture = prepare_search(&session, &dirs).unwrap();
            for query in [None, Some("Named")] {
                let mut options = SearchOptions {
                    query,
                    ..Default::default()
                };
                let live = crate::search(root.path(), &dirs, &options).unwrap();
                options.snapshot = Some(&capture.snapshot);
                let captured = crate::search(root.path(), &dirs, &options).unwrap();
                assert_eq!(live.total, 1);
                assert_eq!(
                    serde_json::to_value(&live.hits).unwrap(),
                    serde_json::to_value(&captured.hits).unwrap()
                );
                let hit = &captured.hits[0];
                assert_eq!(hit.excerpt_kind, crate::ExcerptKind::Unavailable);
                assert!(hit.excerpt.is_empty());
                assert_eq!(hit.excerpt_section, None);
            }
        }
    }

    #[test]
    fn exact_identity_path_and_created_filters_compose_without_changing_facets() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        write(
            root.path(),
            "wiki/concepts/retention.md",
            "---\ntype: concept\ntitle: Retention policy\naliases: [보존 정책]\n---\n## Synthesis\nDefinition.\n",
        );
        for (path, identity, date) in [
            (
                "team/a.md",
                "{repository: project-a, document: a}",
                "2026-10-01",
            ),
            (
                "teammate/b.md",
                "{repository: project-a, document: b}",
                "2026-10-02",
            ),
            (
                "team/drive.md",
                "{provider: google-drive, namespace: project-a, document: a}",
                "2026-10-02",
            ),
            (
                "team/gmail.md",
                "{provider: gmail, namespace: project-a, document: a}",
                "2026-10-02",
            ),
            (
                "team/old.md",
                "{repository: project-a, document: old}",
                "2026-09-30",
            ),
            (
                "team/case.md",
                "{repository: Project-a, document: case}",
                "2026-10-02",
            ),
            (
                "team/invalid.md",
                "{repository: project-a, document: invalid, extra: guessed}",
                "2026-10-02",
            ),
            (
                "team%_/literal.md",
                "{repository: project-a, document: literal}",
                "2026-10-02",
            ),
            (
                "teamXY/decoy.md",
                "{repository: project-a, document: decoy}",
                "2026-10-02",
            ),
        ] {
            write(
                root.path(),
                &format!("wiki/documents/{path}"),
                &format!(
                    "---\ntype: document\ntitle: Evidence\ncreated: {date}\nsource_identity: {identity}\ntags: [adr]\n---\n## Summary\n보존 정책을 기록한다.\n"
                ),
            );
        }
        let session = MutationSession::acquire(root.path()).unwrap();
        let capture = prepare_search(&session, &dirs).unwrap();
        let tags = vec!["ADR".to_owned()];
        for query in [None, Some("Retention policy")] {
            let mut options = SearchOptions {
                query,
                repository: Some("project-a"),
                path_prefix: Some(Path::new("wiki/documents/team")),
                created_from: super::super::search::parse_created_date("2026-10-01"),
                created_to: super::super::search::parse_created_date("2026-10-31"),
                tags: &tags,
                limit: 1,
                ..Default::default()
            };
            let live = crate::search(root.path(), &dirs, &options).unwrap();
            options.snapshot = Some(&capture.snapshot);
            let mut captured = crate::search(root.path(), &dirs, &options).unwrap();
            captured.snapshot = None;
            assert_eq!(
                serde_json::to_value(&live).unwrap(),
                serde_json::to_value(&captured).unwrap()
            );
            assert_eq!(live.total, 1);
            assert_eq!(live.hits[0].path, "wiki/documents/team/a.md");
            assert_eq!(live.formats.values["document"], 9);
            assert_eq!(live.formats.values["concept"], 1);
            assert_eq!(live.next_offset, None);

            options.repository = None;
            options.provider = Some(lk_core::config::SourceType::GoogleDrive);
            options.namespace = Some("project-a");
            let captured = crate::search(root.path(), &dirs, &options).unwrap();
            assert_eq!(captured.total, 1);
            assert_eq!(captured.hits[0].path, "wiki/documents/team/drive.md");
            options.snapshot = None;
            let live = crate::search(root.path(), &dirs, &options).unwrap();
            assert_eq!(
                serde_json::to_value(&live.hits).unwrap(),
                serde_json::to_value(&captured.hits).unwrap()
            );

            options.provider = None;
            options.namespace = None;
            options.path_prefix = Some(Path::new("wiki/documents/team%_"));
            let live = crate::search(root.path(), &dirs, &options).unwrap();
            options.snapshot = Some(&capture.snapshot);
            let captured = crate::search(root.path(), &dirs, &options).unwrap();
            assert_eq!(live.total, 1);
            assert_eq!(captured.hits[0].path, "wiki/documents/team%_/literal.md");
            options.path_prefix = Some(Path::new("wiki/Documents/team"));
            assert_eq!(
                crate::search(root.path(), &dirs, &options).unwrap().total,
                0
            );
            options.snapshot = None;
            assert_eq!(
                crate::search(root.path(), &dirs, &options).unwrap().total,
                0
            );
        }
        let mut body = crate::BodySearchOptions {
            search: SearchOptions {
                query: Some("보존 정책"),
                repository: Some("project-a"),
                path_prefix: Some(Path::new("wiki/documents/team/a.md")),
                created_from: super::super::search::parse_created_date("2026-10-01"),
                ..Default::default()
            },
            ..Default::default()
        };
        let live = crate::search_body(root.path(), &dirs, &body).unwrap();
        body.search.snapshot = Some(&capture.snapshot);
        let mut captured = crate::search_body(root.path(), &dirs, &body).unwrap();
        captured.snapshot = None;
        assert_eq!(live.total, 1);
        assert_eq!(
            serde_json::to_value(live).unwrap(),
            serde_json::to_value(captured).unwrap()
        );
    }

    #[test]
    fn exact_scopes_reject_invalid_combinations_before_io() {
        let absent = Path::new("/nonexistent-exact-scope-fixture");
        let dirs = VaultDirs::default();
        for options in [
            SearchOptions {
                repository: Some(" "),
                ..Default::default()
            },
            SearchOptions {
                namespace: Some("project-a"),
                ..Default::default()
            },
            SearchOptions {
                provider: Some(lk_core::config::SourceType::GoogleDrive),
                ..Default::default()
            },
            SearchOptions {
                provider: Some(lk_core::config::SourceType::GoogleDrive),
                namespace: Some(""),
                ..Default::default()
            },
            SearchOptions {
                repository: Some("project-a"),
                provider: Some(lk_core::config::SourceType::GoogleDrive),
                namespace: Some("project-a"),
                ..Default::default()
            },
        ] {
            assert!(
                matches!(crate::search(absent, &dirs, &options), Err(VaultError::Io(error)) if error.kind() == std::io::ErrorKind::InvalidInput)
            );
        }
        for prefix in [
            "",
            ".",
            "../docs",
            "/docs",
            "wiki/./docs",
            "wiki//docs",
            "wiki/docs/",
            "wiki\\docs",
        ] {
            let options = SearchOptions {
                path_prefix: Some(Path::new(prefix)),
                ..Default::default()
            };
            assert!(
                matches!(crate::search(absent, &dirs, &options), Err(VaultError::Io(error)) if error.kind() == std::io::ErrorKind::InvalidInput),
                "{prefix}"
            );
        }
    }

    #[test]
    fn scattered_term_excerpts_locate_actual_passages_in_live_and_captured_reads() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let path = "wiki/documents/scattered.md";
        write(
            root.path(),
            path,
            "---\ntitle: Scattered\ntype: document\n---\n## Summary\nUnrelated opening.\n\n## Same heading\nHelios is documented.\n\n## Same heading\n### Detail\nRetention is documented.\n",
        );
        let session = MutationSession::acquire(root.path()).unwrap();
        let capture = prepare_search(&session, &dirs).unwrap();
        let mut options = SearchOptions {
            query: Some("Helios Retention"),
            ..Default::default()
        };
        let live = crate::search(root.path(), &dirs, &options).unwrap();
        options.snapshot = Some(&capture.snapshot);
        let captured = crate::search(root.path(), &dirs, &options).unwrap();
        assert_eq!(live.total, 1);
        assert_eq!(
            serde_json::to_value(&live.hits).unwrap(),
            serde_json::to_value(&captured.hits).unwrap()
        );
        let hit = &captured.hits[0];
        assert_eq!(hit.excerpt, "Helios is documented.");
        assert_eq!(hit.excerpt_kind, crate::ExcerptKind::PartialMatch);
        assert_eq!(hit.excerpt_section, Some(2));
        let selected = crate::inspect_document(
            root.path(),
            Path::new(path),
            &crate::DocumentOptions {
                section: hit.excerpt_section,
                offset: 0,
                limit: 1000,
                revision: Some(&hit.file_revision),
            },
        )
        .unwrap();
        assert!(
            selected
                .content
                .unwrap()
                .text
                .contains("Helios is documented.")
        );

        options.query = Some("Retention documented");
        let result = crate::search(root.path(), &dirs, &options).unwrap();
        assert_eq!(
            result.hits[0].excerpt_kind,
            crate::ExcerptKind::MatchedBlock
        );
        assert_eq!(result.hits[0].excerpt_section, Some(4));
        assert_eq!(result.hits[0].excerpt, "Retention is documented.");
    }

    #[test]
    fn captured_browse_facets_preserve_scope_filters_and_refresh_membership() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let session = MutationSession::acquire(root.path()).unwrap();
        let assert_parity = |snapshot: &str| {
            for include_sources in [false, true] {
                for (offset, category, knowledge_status) in [
                    (0, None, None),
                    (
                        1,
                        Some("security"),
                        Some(lk_core::frontmatter::KnowledgeStatus::Retired),
                    ),
                    (0, Some("absent"), None),
                ] {
                    let mut options = SearchOptions {
                        include_sources,
                        category,
                        knowledge_status,
                        limit: 1,
                        offset,
                        ..Default::default()
                    };
                    let mut live = crate::search(root.path(), &dirs, &options).unwrap();
                    live.snapshot = Some(snapshot.to_owned());
                    options.snapshot = Some(snapshot);
                    let captured = crate::search(root.path(), &dirs, &options).unwrap();
                    assert_eq!(
                        serde_json::to_value(live).unwrap(),
                        serde_json::to_value(captured).unwrap(),
                        "include_sources={include_sources}, category={category:?}, offset={offset}"
                    );
                }
            }
        };
        let empty = prepare_search(&session, &dirs).unwrap();
        assert_parity(&empty.snapshot);
        for (path, content) in [
            (
                "wiki/concepts/a.md",
                "---\ntype: concept\ntitle: A\ncategory: security\ntags: [Security, 공유태그]\ncreated: 2026-10-10\n---\n## Summary\nFirst meaning.\n",
            ),
            (
                "wiki/concepts/b.md",
                "---\ntype: concept\ntitle: B\ncategory: security\ntags: [security]\nknowledge_status: retired\ncreated: 2026-09-01\n---\n## Summary\nHistorical meaning.\n",
            ),
            (
                "wiki/documents/c.md",
                "---\ntype: document\ntitle: C\ncategory: engineering\ntags: [security]\nsource_record:\n  status: archived\n  manual_frontmatter:\n    tags: [Security, legacy]\n---\n## Summary\nSource meaning.\n",
            ),
            (
                "daily/rss/day.md",
                "---\ntype: rss\ntitle: D\ncategory: observations\ntags: [security]\n---\n## Summary\nDaily meaning.\n",
            ),
        ] {
            write(root.path(), path, content);
        }
        let captured = prepare_search(&session, &dirs).unwrap();
        assert_parity(&captured.snapshot);
        let tags = vec!["SECURITY".to_owned()];
        let options = SearchOptions {
            snapshot: Some(&captured.snapshot),
            tags: &tags,
            created_from: Some("2026-10-01".parse().unwrap()),
            format: Some("concept"),
            ..Default::default()
        };
        let filtered = crate::search(root.path(), &dirs, &options).unwrap();
        assert_eq!(filtered.total, 1);
        assert_eq!(filtered.categories.values["security"], 2);
        assert_eq!(filtered.tags.values["security"], 3);
        assert_eq!(filtered.tags.values["legacy"], 1);
        let prior = serde_json::to_value(&filtered).unwrap();
        std::fs::remove_file(root.path().join("wiki/concepts/b.md")).unwrap();
        write(
            root.path(),
            "wiki/concepts/a.md",
            "---\ntype: concept\ntitle: A\ncategory: engineering\ntags: [new]\n---\n## Summary\nReassessed meaning.\n",
        );
        write(
            root.path(),
            "wiki/documents/new.md",
            "---\ntype: document\ntitle: New\ncategory: newly-added\n---\n## Summary\nNew source.\n",
        );
        assert_eq!(
            serde_json::to_value(crate::search(root.path(), &dirs, &options).unwrap()).unwrap(),
            prior
        );
        let refreshed = prepare_search(&session, &dirs).unwrap();
        assert_ne!(refreshed.snapshot, captured.snapshot);
        assert!(crate::search(root.path(), &dirs, &options).is_err());
        assert_parity(&refreshed.snapshot);
    }

    #[test]
    fn prepared_statistics_keep_selective_queries_candidate_driven_and_broad_queries_complete() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        for index in 0..512 {
            let text = if index % 128 == 0 {
                "Commonword selectiveterm."
            } else {
                "Commonword ordinary evidence."
            };
            write(
                root.path(),
                &format!("wiki/documents/{index:04}.md"),
                &format!("---\ntype: document\ntitle: Note {index}\n---\n## Summary\n{text}\n"),
            );
        }
        for index in 0..64 {
            write(
                root.path(),
                &format!("daily/rss/{index:04}.md"),
                "---\ntype: rss\ntitle: Observation\n---\n## Summary\nCommonword source evidence.\n",
            );
        }
        let session = MutationSession::acquire(root.path()).unwrap();
        let snapshot = prepare_search(&session, &dirs).unwrap();
        let connection = Connection::open(root.path().join(INDEX_PATH)).unwrap();
        let statistics: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_stat1 WHERE tbl='pages'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(statistics > 0);
        let options = SearchOptions {
            query: Some("selectiveterm"),
            ..Default::default()
        };
        let terms = super::super::search::query_terms("selectiveterm", false);
        let (query, arguments) = build_candidate_query(&options, &[], &terms);
        let mut statement = connection.prepare(&query).unwrap();
        let candidates: usize = {
            let mut rows = statement
                .query(rusqlite::params_from_iter(&arguments))
                .unwrap();
            let mut count = 0;
            while rows.next().unwrap().is_some() {
                count += 1;
            }
            count
        };
        assert_eq!(candidates, 4);
        let steps = statement.get_status(rusqlite::StatementStatus::VmStep);
        assert!(steps < 512, "selective query traversed its corpus: {steps}");
        for include_sources in [false, true] {
            for (query, total) in [
                ("selectiveterm", 4),
                ("commonword", if include_sources { 576 } else { 512 }),
            ] {
                let mut options = SearchOptions {
                    query: Some(query),
                    include_sources,
                    limit: 3,
                    offset: 1,
                    ..Default::default()
                };
                let mut live = crate::search(root.path(), &dirs, &options).unwrap();
                assert_eq!(live.total, total);
                live.snapshot = Some(snapshot.snapshot.clone());
                options.snapshot = Some(&snapshot.snapshot);
                let captured = crate::search(root.path(), &dirs, &options).unwrap();
                assert_eq!(
                    serde_json::to_value(live).unwrap(),
                    serde_json::to_value(captured).unwrap(),
                    "query={query}, include_sources={include_sources}"
                );
            }
        }
    }

    #[test]
    fn a_refresh_commits_while_a_reader_holds_its_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let path = "wiki/concepts/topic.md";
        write(
            root.path(),
            path,
            "---\ntype: concept\ntitle: Topic\n---\nOriginal.\n",
        );
        let session = MutationSession::acquire(root.path()).unwrap();
        let first = prepare_search(&session, &dirs).unwrap();
        let mut reader = Connection::open_with_flags(
            root.path().join(INDEX_PATH),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        reader.busy_timeout(std::time::Duration::ZERO).unwrap();
        let held = reader.transaction().unwrap();
        let read = |transaction: &rusqlite::Transaction<'_>| -> String {
            transaction
                .query_row("SELECT id FROM snapshot", [], |row| row.get(0))
                .unwrap()
        };
        assert_eq!(read(&held), first.snapshot);
        write(
            root.path(),
            path,
            "---\ntype: concept\ntitle: Topic\n---\nChanged.\n",
        );
        let second = prepare_search(&session, &dirs).unwrap();
        assert_ne!(second.snapshot, first.snapshot);
        assert_eq!(read(&held), first.snapshot);
        drop(held);
        assert_eq!(
            inspect_search_snapshot(root.path(), &dirs)
                .unwrap()
                .snapshot,
            second.snapshot
        );
    }

    #[test]
    fn converting_a_held_rollback_journal_index_is_busy_and_keeps_its_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let path = "wiki/concepts/topic.md";
        write(
            root.path(),
            path,
            "---\ntype: concept\ntitle: Topic\n---\nOriginal.\n",
        );
        let session = MutationSession::acquire(root.path()).unwrap();
        let first = prepare_search(&session, &dirs).unwrap();
        let journal: String = Connection::open(root.path().join(INDEX_PATH))
            .unwrap()
            .pragma_update_and_check(None, "journal_mode", "DELETE", |row| row.get(0))
            .unwrap();
        assert_eq!(journal, "delete");
        let mut reader = Connection::open_with_flags(
            root.path().join(INDEX_PATH),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let held = reader.transaction().unwrap();
        let read = |transaction: &rusqlite::Transaction<'_>| -> String {
            transaction
                .query_row("SELECT id FROM snapshot", [], |row| row.get(0))
                .unwrap()
        };
        assert_eq!(read(&held), first.snapshot);
        write(
            root.path(),
            path,
            "---\ntype: concept\ntitle: Topic\n---\nChanged.\n",
        );
        let Err(busy) = prepare_search(&session, &dirs) else {
            panic!("converting a held index must not succeed");
        };
        assert!(busy.is_search_index_busy(), "{busy}");
        assert_eq!(read(&held), first.snapshot);
        drop(held);
        drop(reader);
        assert_eq!(
            inspect_search_snapshot(root.path(), &dirs)
                .unwrap()
                .snapshot,
            first.snapshot
        );
        let converted = prepare_search(&session, &dirs).unwrap();
        assert_ne!(converted.snapshot, first.snapshot);
    }

    #[cfg(unix)]
    #[test]
    fn a_cleanly_closed_index_in_a_read_only_directory_serves_pinned_reads() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concept = "wiki/concepts/topic.md";
        write(
            root.path(),
            concept,
            "---\ntype: concept\ntitle: Topic\n---\nPinned knowledge.\n",
        );
        let prepared = {
            let session = MutationSession::acquire(root.path()).unwrap();
            prepare_search(&session, &dirs).unwrap()
        };
        let index = root.path().join(INDEX_PATH);
        let directory = index.parent().unwrap();
        assert!(!sidecar(&index, "-wal").exists());
        let pinned_reads = || -> Result<(), VaultError> {
            let found = crate::search(
                root.path(),
                &dirs,
                &SearchOptions {
                    query: Some("Pinned"),
                    snapshot: Some(&prepared.snapshot),
                    limit: 10,
                    ..Default::default()
                },
            )?;
            assert_eq!(found.total, 1);
            crate::inspect_page_context(
                root.path(),
                &dirs,
                Path::new(concept),
                &crate::ContextOptions {
                    snapshot: &prepared.snapshot,
                    limit: 10,
                    offset: 0,
                },
            )?;
            Ok(())
        };
        let set_mode = |mode| {
            std::fs::set_permissions(directory, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        set_mode(0o555);
        let clean = pinned_reads();
        set_mode(0o755);
        clean.unwrap();
        for suffix in ["-wal", "-journal"] {
            // A leftover log may hold commits, and a hot journal requires recovery the
            // immutable reading would skip.
            std::fs::write(sidecar(&index, suffix), b"uncommitted pages").unwrap();
            set_mode(0o555);
            let leftover = pinned_reads();
            set_mode(0o755);
            assert!(leftover.is_err(), "{suffix}");
            std::fs::remove_file(sidecar(&index, suffix)).unwrap();
        }
        set_mode(0o555);
        let restored = pinned_reads();
        set_mode(0o755);
        restored.unwrap();
    }

    #[test]
    fn snapshot_inspection_is_read_only_and_does_not_certify_current_pages() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        assert!(inspect_search_snapshot(root.path(), &dirs).is_err());
        assert!(!root.path().join(".lorekeeper").exists());
        let path = "wiki/concepts/topic.md";
        write(
            root.path(),
            path,
            "---\ntype: concept\ntitle: Topic\n---\nOriginal.\n",
        );
        let session = MutationSession::acquire(root.path()).unwrap();
        let prepared = prepare_search(&session, &dirs).unwrap();
        let index_before = std::fs::read(root.path().join(INDEX_PATH)).unwrap();
        write(root.path(), path, "---\ninvalid: [\n---\nChanged.\n");
        let captured = inspect_search_snapshot(root.path(), &dirs).unwrap();
        assert_eq!(captured.snapshot, prepared.snapshot);
        assert_eq!(captured.pages, 1);
        assert_eq!(captured.captured_at, prepared.captured_at);
        assert_eq!(captured.verified_at, prepared.verified_at);
        assert_eq!(
            std::fs::read(root.path().join(INDEX_PATH)).unwrap(),
            index_before
        );
        assert!(prepare_search(&session, &dirs).is_err());
        assert_eq!(
            inspect_search_snapshot(root.path(), &dirs)
                .unwrap()
                .verified_at,
            prepared.verified_at
        );
        let incompatible = VaultDirs {
            wiki: "other".into(),
            ..dirs
        };
        assert!(inspect_search_snapshot(root.path(), &incompatible).is_err());
    }

    #[test]
    fn successful_reverification_preserves_capture_and_updates_verification_time() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        write(
            root.path(),
            "wiki/concepts/topic.md",
            "---\ntype: concept\ntitle: Topic\n---\nOriginal.\n",
        );
        let session = MutationSession::acquire(root.path()).unwrap();
        let prepared = prepare_search(&session, &dirs).unwrap();
        let connection = Connection::open(root.path().join(INDEX_PATH)).unwrap();
        connection
            .execute(
                "UPDATE snapshot SET verified_at = '2000-01-01T00:00:00Z'",
                [],
            )
            .unwrap();
        let reused = prepare_search(&session, &dirs).unwrap();
        assert_eq!(reused.snapshot, prepared.snapshot);
        assert_eq!(reused.captured_at, prepared.captured_at);
        assert!(reused.verified_at >= prepared.verified_at);
        assert_eq!(
            inspect_search_snapshot(root.path(), &dirs)
                .unwrap()
                .verified_at,
            reused.verified_at
        );
    }

    #[test]
    fn citation_capture_guards_the_selected_search_inventory_separately() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        verify_selected_capture(
            root.path(),
            &dirs,
            &[],
            &BTreeMap::new(),
            &crate::ReadControl::default(),
        )
        .unwrap();
        let path = PathBuf::from("wiki/documents/.drafts/hidden.md");
        let raw = "---\ntype: document\n---\nSearchable hidden draft.\n";
        write(root.path(), path.to_str().unwrap(), raw);
        assert!(
            verify_selected_capture(
                root.path(),
                &dirs,
                &[],
                &BTreeMap::new(),
                &crate::ReadControl::default()
            )
            .is_err()
        );
        let selected = vec![(path.clone(), lk_core::concept::file_revision(raw))];
        verify_selected_capture(
            root.path(),
            &dirs,
            &selected,
            &BTreeMap::new(),
            &crate::ReadControl::default(),
        )
        .unwrap();
        std::fs::write(root.path().join(&path), raw.replace("draft", "revision")).unwrap();
        assert!(
            verify_selected_capture(
                root.path(),
                &dirs,
                &selected,
                &BTreeMap::new(),
                &crate::ReadControl::default()
            )
            .is_err()
        );
    }

    fn verified_files(
        root: &Path,
        selected: &[(PathBuf, String)],
    ) -> BTreeMap<PathBuf, VerifiedFileRevision> {
        selected
            .iter()
            .map(|(path, _)| {
                (
                    path.clone(),
                    VerifiedFileRevision {
                        owner: crate::find_page_owner(root, path).unwrap().unwrap(),
                        file_revision: lk_core::concept::file_revision(
                            &std::fs::read_to_string(root.join(path)).unwrap(),
                        ),
                    },
                )
            })
            .collect()
    }

    #[test]
    fn final_search_verification_reads_only_files_outside_the_verified_graph_capture() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let raw = "---\ntype: document\n---\nExact 한글 🦀 body.\n";
        let selected = [
            "wiki/documents/visible.md",
            "wiki/documents/.drafts/hidden.md",
        ]
        .map(|path| {
            write(root.path(), path, raw);
            (PathBuf::from(path), lk_core::concept::file_revision(raw))
        });
        let mut reads = Vec::new();
        verify_selected_capture_with(root.path(), &dirs, &selected, &BTreeMap::new(), |path| {
            reads.push(path.to_path_buf());
            Ok(std::fs::read_to_string(path)?)
        })
        .unwrap();
        assert_eq!(reads.len(), 2);
        reads.clear();
        let verified = verified_files(root.path(), &selected[..1]);
        verify_selected_capture_with(root.path(), &dirs, &selected, &verified, |path| {
            reads.push(path.to_path_buf());
            Ok(std::fs::read_to_string(path)?)
        })
        .unwrap();
        assert_eq!(reads, [root.path().join(&selected[1].0)]);
    }

    #[test]
    fn shared_verification_keeps_hidden_inventory_and_invalid_input_guards() {
        for change in [
            "addition",
            "removal",
            "revision",
            "invalid-yaml",
            "invalid-utf8",
        ] {
            let root = tempfile::tempdir().unwrap();
            let dirs = VaultDirs::default();
            let raw = "---\ntype: document\n---\nExact input.\n";
            let visible = "wiki/documents/visible.md";
            let hidden = "wiki/documents/.drafts/hidden.md";
            write(root.path(), visible, raw);
            write(root.path(), hidden, raw);
            let selected = [visible, hidden]
                .map(|path| (PathBuf::from(path), lk_core::concept::file_revision(raw)));
            let verified = verified_files(root.path(), &selected[..1]);
            match change {
                "addition" => write(root.path(), "wiki/documents/.drafts/new.md", raw),
                "removal" => std::fs::remove_file(root.path().join(hidden)).unwrap(),
                "revision" => write(root.path(), hidden, &format!("{raw}Changed.\n")),
                "invalid-yaml" => write(root.path(), hidden, "---\ntype: [\n---\n"),
                "invalid-utf8" => std::fs::write(root.path().join(hidden), [0xff]).unwrap(),
                _ => unreachable!(),
            }
            let refused = verify_selected_capture(
                root.path(),
                &dirs,
                &selected,
                &verified,
                &crate::ReadControl::default(),
            )
            .expect_err(change);
            assert_eq!(
                matches!(refused, VaultError::CitationCapture(_)),
                !change.starts_with("invalid"),
                "{change}: {refused}"
            );
        }
    }

    #[test]
    fn shared_verification_failure_rolls_back_index_views_and_preserves_capture() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let raw = "---\ntype: document\n---\nOriginal input.\n";
        let path = "wiki/documents/source.md";
        let hidden = "wiki/documents/.drafts/hidden.md";
        write(root.path(), path, raw);
        write(root.path(), hidden, raw);
        let session = MutationSession::acquire(root.path()).unwrap();
        let projection = citation_projection(&[]);
        let before =
            prepare_search_with_citations(&session, &dirs, &projection, |_| Ok(())).unwrap();
        let rows = database_rows(root.path());
        write(root.path(), path, &raw.replace("Original", "Changed"));
        let result = prepare_search_with_verified_citations(
            &session,
            &dirs,
            &projection,
            &crate::ReadControl::default(),
            |selected| {
                let verified = verified_files(
                    root.path(),
                    &selected
                        .iter()
                        .filter(|(path, _)| path != Path::new(hidden))
                        .cloned()
                        .collect::<Vec<_>>(),
                );
                write(root.path(), hidden, &raw.replace("Original", "Late edit"));
                Ok(verified)
            },
        );
        assert!(matches!(result, Err(VaultError::CitationCapture(_))));
        assert_eq!(database_rows(root.path()), rows);
        assert_eq!(
            inspect_search_snapshot(root.path(), &dirs)
                .unwrap()
                .snapshot,
            before.snapshot
        );
    }

    #[test]
    fn shared_verification_preserves_task_board_exclusion_and_checks_provided_revisions() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let raw = "---\ntype: document\n---\nExact input.\n";
        let path = "wiki/documents/source.md";
        write(root.path(), path, raw);
        let selected = [(PathBuf::from(path), lk_core::concept::file_revision(raw))];
        let mut verified = verified_files(root.path(), &selected);
        write(
            root.path(),
            "wiki/documents/.drafts/tasks.md",
            "---\ntype: task-board\n---\nTasks.\n",
        );
        verify_selected_capture(
            root.path(),
            &dirs,
            &selected,
            &verified,
            &crate::ReadControl::default(),
        )
        .unwrap();
        verified.get_mut(Path::new(path)).unwrap().file_revision = "different".into();
        assert!(
            verify_selected_capture(
                root.path(),
                &dirs,
                &selected,
                &verified,
                &crate::ReadControl::default()
            )
            .is_err()
        );
        let verified = verified_files(root.path(), &selected);
        write(
            root.path(),
            "wiki/documents/.drafts/tasks.md",
            "---\ntype: task-board\nknowledge_status: invalid\n---\nTasks.\n",
        );
        assert!(
            verify_selected_capture(
                root.path(),
                &dirs,
                &selected,
                &verified,
                &crate::ReadControl::default()
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn shared_verification_rejects_retargeted_aliases_and_keeps_hard_link_entries() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let raw = "---\ntype: document\n---\nIdentical bytes.\n";
        write(root.path(), "authored/first.md", raw);
        write(root.path(), "authored/second.md", raw);
        std::fs::create_dir_all(root.path().join("wiki/documents")).unwrap();
        let alias = "wiki/documents/link.md";
        std::os::unix::fs::symlink("../../authored/first.md", root.path().join(alias)).unwrap();
        let selected = [(PathBuf::from(alias), lk_core::concept::file_revision(raw))];
        let verified = verified_files(root.path(), &selected);
        verify_selected_capture(
            root.path(),
            &dirs,
            &selected,
            &verified,
            &crate::ReadControl::default(),
        )
        .unwrap();
        std::fs::remove_file(root.path().join(alias)).unwrap();
        std::os::unix::fs::symlink("../../authored/second.md", root.path().join(alias)).unwrap();
        assert!(
            verify_selected_capture(
                root.path(),
                &dirs,
                &selected,
                &verified,
                &crate::ReadControl::default()
            )
            .is_err()
        );
        std::fs::remove_file(root.path().join(alias)).unwrap();
        let first = "wiki/documents/first.md";
        let second = "wiki/documents/second.md";
        write(root.path(), first, raw);
        std::fs::hard_link(root.path().join(first), root.path().join(second)).unwrap();
        let selected =
            [first, second].map(|path| (PathBuf::from(path), lk_core::concept::file_revision(raw)));
        let verified = verified_files(root.path(), &selected);
        assert_ne!(
            verified[Path::new(first)].owner,
            verified[Path::new(second)].owner
        );
        verify_selected_capture(
            root.path(),
            &dirs,
            &selected,
            &verified,
            &crate::ReadControl::default(),
        )
        .unwrap();
    }

    #[test]
    fn visible_html_search_matches_live_and_indexed_without_crossing_cells() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        write(
            root.path(),
            "wiki/documents/table.md",
            "---\ntype: document\ntitle: Result\n---\n## Summary\nObserved table.\n\n<table><tr><td rowspan=\"2\">검색 <strong>품질</strong></td><td>별도 셀</td></tr><tr><td>추가</td></tr></table>\n",
        );
        let session = MutationSession::acquire(root.path()).unwrap();
        let snapshot = prepare_search(&session, &dirs).unwrap();
        for (query, spacing, total) in [
            ("검색 품질", false, 1),
            ("검색품질", true, 1),
            ("품질 별도", false, 0),
            ("품질별도", true, 0),
        ] {
            let mut options = SearchOptions {
                query: Some(query),
                phrase: true,
                spacing,
                ..Default::default()
            };
            let live = crate::search(root.path(), &dirs, &options).unwrap();
            options.snapshot = Some(&snapshot.snapshot);
            let indexed = crate::search(root.path(), &dirs, &options).unwrap();
            assert_eq!(live.total, total, "{query}");
            assert_eq!(
                serde_json::to_value(&live.hits).unwrap(),
                serde_json::to_value(&indexed.hits).unwrap(),
                "{query}"
            );
            if total > 0 {
                assert_eq!(live.hits[0].excerpt, "검색 품질");
            }
        }
    }

    #[test]
    fn spacing_preserves_original_ascii_word_edges_in_sentences() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        for (name, body) in [
            ("spaced", "We run Cloud Run for hosting."),
            ("joined", "We run CloudRun for hosting."),
            ("prefix", "We run MyCloudRun for hosting."),
            ("suffix", "We run CloudRunTime for hosting."),
            ("paragraphs", "We run Cloud\n\nRun for hosting."),
            ("other", "Cloudflare runs the service."),
        ] {
            write(
                root.path(),
                &format!("wiki/documents/{name}.md"),
                &format!("---\ntype: document\ntitle: {name}\n---\n## Summary\n{body}\n"),
            );
        }
        let session = MutationSession::acquire(root.path()).unwrap();
        let snapshot = prepare_search(&session, &dirs).unwrap();
        for query in ["CloudRun", "Cloud Run"] {
            for spacing in [false, true] {
                let mut options = SearchOptions {
                    query: Some(query),
                    phrase: true,
                    spacing,
                    ..Default::default()
                };
                let live = crate::search(root.path(), &dirs, &options).unwrap();
                options.snapshot = Some(&snapshot.snapshot);
                let indexed = crate::search(root.path(), &dirs, &options).unwrap();
                assert_eq!(
                    serde_json::to_value(&live.hits).unwrap(),
                    serde_json::to_value(&indexed.hits).unwrap()
                );
                assert_eq!(live.total, if spacing { 2 } else { 1 });
                assert!(!live.hits[0].spacing_match);
                if spacing {
                    assert!(live.hits[1].spacing_match);
                    assert!(live.hits[1].excerpt.contains(if query == "CloudRun" {
                        "Cloud Run"
                    } else {
                        "CloudRun"
                    }));
                }
            }
        }
    }

    #[test]
    fn exact_identity_precedes_folded_and_spacing_alias_owners() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        for (name, title, alias) in [
            ("upper", "Go", "Language Alias"),
            ("lower", "go", "Board Alias"),
            ("circled", "①", "Circled Alias"),
            ("number", "1", "Number Alias"),
            ("spaced", "AB C", "Spaced Alias"),
            ("joined", "ABC", "Joined Alias"),
        ] {
            write(
                root.path(),
                &format!("wiki/concepts/{name}.md"),
                &format!(
                    "---\ntype: concept\ntitle: '{title}'\naliases: [{alias}]\n---\n## Summary\nDistinct {name} subject.\n"
                ),
            );
            write(
                root.path(),
                &format!("wiki/documents/{name}.md"),
                &format!(
                    "---\ntype: document\ntitle: {name} source\n---\n## Summary\n{alias} is described here.\n"
                ),
            );
        }
        let session = MutationSession::acquire(root.path()).unwrap();
        let snapshot = prepare_search(&session, &dirs).unwrap();
        for (query, owner) in [
            ("Go", "upper"),
            ("go", "lower"),
            ("①", "circled"),
            ("1", "number"),
            ("AB C", "spaced"),
            ("ABC", "joined"),
        ] {
            let mut options = SearchOptions {
                query: Some(query),
                format: Some("document"),
                ..Default::default()
            };
            let live = crate::search(root.path(), &dirs, &options).unwrap();
            options.snapshot = Some(&snapshot.snapshot);
            let indexed = crate::search(root.path(), &dirs, &options).unwrap();
            assert_eq!(
                serde_json::to_value(&live.hits).unwrap(),
                serde_json::to_value(&indexed.hits).unwrap(),
                "{query}"
            );
            assert_eq!(live.total, 1, "{query}");
            assert_eq!(live.hits[0].path, format!("wiki/documents/{owner}.md"));
        }
        let plan: String = rusqlite::Connection::open(root.path().join(INDEX_PATH))
            .unwrap()
            .query_row(
                "EXPLAIN QUERY PLAN SELECT page_id FROM names WHERE identity_key='Go'",
                [],
                |row| row.get(3),
            )
            .unwrap();
        assert!(plan.contains("names_identity"), "{plan}");
    }

    #[test]
    fn spacing_operator_is_explicit_block_bounded_and_identical_in_sqlite() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        for (name, body) in [
            ("spaced", "서비스의 인증 정보를 보호한다."),
            ("joined", "서비스의 인증정보를 보호한다."),
            ("paragraphs", "인증\n\n정보"),
            ("list", "- 인증\n- 정보"),
            ("table", "| 인증 | 정보 |\n| --- | --- |\n| other | value |"),
            ("link", "[참고](https://example.com/인증정보)"),
        ] {
            write(
                root.path(),
                &format!("wiki/documents/{name}.md"),
                &format!("---\ntype: document\ntitle: {name}\n---\n## Summary\n{body}\n"),
            );
        }
        let session = MutationSession::acquire(root.path()).unwrap();
        let snapshot = prepare_search(&session, &dirs).unwrap();
        for query in ["인증정보", "인증 정보"] {
            for spacing in [false, true] {
                let mut options = SearchOptions {
                    query: Some(query),
                    phrase: true,
                    spacing,
                    ..Default::default()
                };
                let live = crate::search(root.path(), &dirs, &options).unwrap();
                options.snapshot = Some(&snapshot.snapshot);
                let indexed = crate::search(root.path(), &dirs, &options).unwrap();
                assert_eq!(
                    serde_json::to_value(&live.hits).unwrap(),
                    serde_json::to_value(&indexed.hits).unwrap()
                );
                assert_eq!(live.total, if spacing { 2 } else { 1 });
                if spacing {
                    assert!(!live.hits[0].spacing_match);
                    assert!(live.hits[1].spacing_match);
                    assert!(live.hits[1].excerpt.contains(if query == "인증정보" {
                        "인증 정보"
                    } else {
                        "인증정보"
                    }));
                }
            }
        }
        for (phrase, spacing) in [(true, false), (false, true)] {
            assert!(
                crate::search_body(
                    root.path(),
                    &dirs,
                    &crate::BodySearchOptions {
                        search: SearchOptions {
                            query: Some("인증정보"),
                            phrase,
                            spacing,
                            ..Default::default()
                        },
                        ..Default::default()
                    }
                )
                .is_err()
            );
        }
    }

    #[test]
    fn discovery_names_tags_phrases_and_retirement_share_one_projection() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        for (path, content) in [
            (
                "wiki/concepts/injection.md",
                "---\ntype: concept\ntitle: Prompt Injection\naliases: [프롬프트 인젝션]\n---\n## 핵심\n비신뢰 입력이 지시로 해석되는 문제.",
            ),
            (
                "wiki/documents/credential.md",
                "---\ntype: document\ntitle: Credential setup\nsource_record:\n  manual_frontmatter:\n    tags: [Security, api]\n---\n## Summary\nAPI 토큰 설정을 설명한다.",
            ),
            (
                "wiki/documents/model.md",
                "---\ntype: document\ntitle: Model\nsource_count: 999\n---\n## Summary\nAPI 응답 형식과 토큰 한도.",
            ),
            (
                "wiki/concepts/retired.md",
                "---\ntype: concept\ntitle: Unsupported\nknowledge_status: retired\n---\n## Summary\nUnverified historical definition.",
            ),
            (
                "wiki/concepts/one.md",
                "---\ntype: concept\ntitle: AB C\naliases: [First meaning]\n---\n## Summary\nFirst.",
            ),
            (
                "wiki/concepts/two.md",
                "---\ntype: concept\ntitle: A BC\naliases: [Second meaning]\n---\n## Summary\nSecond.",
            ),
            (
                "wiki/documents/meaning.md",
                "---\ntype: document\ntitle: Other\n---\n## Summary\nFirst meaning explained.",
            ),
        ] {
            write(root.path(), path, content);
        }
        let session = MutationSession::acquire(root.path()).unwrap();
        let snapshot = prepare_search(&session, &dirs).unwrap();
        for query in ["프롬프트인젝션", "API 토큰", "ABC", "Unsupported"] {
            let mut options = SearchOptions {
                query: Some(query),
                limit: 100,
                ..Default::default()
            };
            let live = crate::search(root.path(), &dirs, &options).unwrap();
            options.snapshot = Some(&snapshot.snapshot);
            let indexed = crate::search(root.path(), &dirs, &options).unwrap();
            assert_eq!(
                serde_json::to_value(&live.hits).unwrap(),
                serde_json::to_value(&indexed.hits).unwrap(),
                "{query}"
            );
            match query {
                "프롬프트인젝션" => {
                    assert_eq!(indexed.hits[0].matched, crate::MatchField::NameVariant)
                }
                "API 토큰" => {
                    assert_eq!(indexed.hits[0].path, "wiki/documents/credential.md");
                    options.phrase = true;
                    assert_eq!(
                        crate::search(root.path(), &dirs, &options).unwrap().total,
                        1
                    );
                }
                "ABC" => assert_eq!(
                    indexed.total, 2,
                    "ambiguous variants must not borrow either owner's aliases"
                ),
                _ => {
                    assert_eq!(indexed.total, 0);
                    options.knowledge_status = Some(lk_core::frontmatter::KnowledgeStatus::Retired);
                    assert_eq!(
                        crate::search(root.path(), &dirs, &options).unwrap().total,
                        1
                    );
                }
            }
        }
        let tags = vec!["SECURITY".to_owned(), "api".to_owned()];
        let options = SearchOptions {
            tags: &tags,
            snapshot: Some(&snapshot.snapshot),
            ..Default::default()
        };
        let indexed = crate::search(root.path(), &dirs, &options).unwrap();
        assert_eq!(indexed.total, 1);
        assert_eq!(indexed.hits[0].tags, ["api", "security"]);
        let plan: String = rusqlite::Connection::open(root.path().join(INDEX_PATH))
            .unwrap()
            .query_row(
                "EXPLAIN QUERY PLAN SELECT page_id FROM names WHERE key='prompt injection'",
                [],
                |row| row.get(3),
            )
            .unwrap();
        assert!(plan.contains("names_key"), "{plan}");
    }

    fn write(root: &Path, path: &str, content: &str) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn overlapping_source_roots_exclude_navigation_in_live_body_and_snapshot_searches() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs {
            wiki: "knowledge".into(),
            daily: "knowledge".into(),
            personal: "personal".into(),
            ..Default::default()
        };
        for path in [
            "knowledge/concepts/a.md",
            "knowledge/catalogue/a.md",
            "knowledge/feed/catalog/a.md",
            "knowledge/feed/index.md",
            "personal/catalog/a.md",
            "knowledge/map.md",
            "knowledge/log.md",
            "knowledge/catalog/index/0.md",
            "knowledge/catalog/map/0.md",
            "knowledge/catalog/log/0.md",
        ] {
            write(
                root.path(),
                path,
                "---\ntype: concept\ntitle: Needle\n---\n## Claim\nNeedle evidence.\n",
            );
        }
        for path in ["knowledge/index.md", "knowledge/AGENTS.md"] {
            // Exclusion must happen before frontmatter parsing, not by generated type.
            write(
                root.path(),
                path,
                "---\ninvalid: [\n---\nNeedle navigation\n",
            );
        }
        let mut options = SearchOptions {
            query: Some("Needle"),
            include_sources: true,
            ..Default::default()
        };
        let live = crate::search(root.path(), &dirs, &options).unwrap();
        assert_eq!(live.total, 10);
        for path in [
            "knowledge/map.md",
            "knowledge/log.md",
            "knowledge/catalog/index/0.md",
        ] {
            assert!(live.hits.iter().any(|hit| hit.path == path));
        }
        let body = crate::search_body(
            root.path(),
            &dirs,
            &crate::BodySearchOptions {
                search: SearchOptions {
                    query: Some("Needle"),
                    include_sources: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(body.total, 10);
        let session = MutationSession::acquire(root.path()).unwrap();
        let prepared = prepare_search(&session, &dirs).unwrap();
        assert_eq!(prepared.pages, 10);
        options.snapshot = Some(&prepared.snapshot);
        let snapshot = crate::search(root.path(), &dirs, &options).unwrap();
        assert_eq!(snapshot.total, live.total);
        assert_eq!(
            serde_json::to_value(snapshot.hits).unwrap(),
            serde_json::to_value(live.hits).unwrap()
        );
        let connection = Connection::open(root.path().join(INDEX_PATH)).unwrap();
        connection
            .execute("UPDATE snapshot SET version = 1", [])
            .unwrap();
        assert!(crate::search(root.path(), &dirs, &options).is_err());
    }

    #[test]
    fn indexed_queries_preserve_live_semantics_and_pin_captured_revisions() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        write(
            root.path(),
            "wiki/concepts/kg.md",
            "---\ntitle: Knowledge Graph\naliases: [지식그래프, 지식 그래프, KG]\ntype: concept\ncategory: theory\n---\n## Synthesis\nA **knowledge**\ngraph connects evidence.\n",
        );
        write(
            root.path(),
            "wiki/documents/korean.md",
            "---\ntitle: Korean\ntype: document\n---\n## Summary\n지식그래프를 탐색한다. C# and C++ are distinct.\n",
        );
        write(
            root.path(),
            "wiki/documents/words.md",
            "---\ntitle: Words\ntype: document\n---\n## Summary\nknowledge elsewhere.\n\nGraph.\n",
        );
        write(
            root.path(),
            "daily/feed/day.md",
            "---\ntitle: Feed\ntype: daily\n---\n## Summary\nKG, 기호, 그리고 \"quotes\".\n",
        );
        let session = MutationSession::acquire(root.path()).unwrap();
        let prepared = prepare_search(&session, &dirs).unwrap();
        assert_eq!(prepared.pages, 4);
        assert_eq!(
            prepare_search(&session, &dirs).unwrap().snapshot,
            prepared.snapshot
        );
        for query in [
            None,
            Some("Knowledge Graph"),
            Some("지식그래프"),
            Some("KG"),
            Some("기호"),
            Some("C#"),
            Some("C++"),
            Some("\"quotes\""),
            Some("nothing"),
            Some("knowledge elsewhere"),
        ] {
            for include_sources in [false, true] {
                let mut options = SearchOptions {
                    query,
                    include_sources,
                    limit: 2,
                    ..Default::default()
                };
                let live = crate::search(root.path(), &dirs, &options).unwrap();
                options.snapshot = Some(&prepared.snapshot);
                let indexed = crate::search(root.path(), &dirs, &options).unwrap();
                assert_eq!(
                    serde_json::to_value(&live.hits).unwrap(),
                    serde_json::to_value(&indexed.hits).unwrap(),
                    "{query:?}"
                );
                assert_eq!(live.total, indexed.total);
                assert_eq!(live.categories, indexed.categories);
                assert_eq!(live.formats, indexed.formats);
            }
        }
        let options = SearchOptions {
            query: Some("지식그래프"),
            snapshot: Some(&prepared.snapshot),
            ..Default::default()
        };
        let captured = crate::search(root.path(), &dirs, &options).unwrap();
        write(
            root.path(),
            "wiki/concepts/kg.md",
            "---\ntitle: Changed\ntype: concept\n---\n## Synthesis\nNew claim.\n",
        );
        let frozen = crate::search(root.path(), &dirs, &options).unwrap();
        assert_eq!(frozen.hits[0].file_revision, captured.hits[0].file_revision);
        let read = crate::DocumentOptions {
            section: None,
            offset: 0,
            limit: 20,
            revision: Some(&frozen.hits[0].file_revision),
        };
        assert!(
            crate::inspect_document(root.path(), Path::new(&frozen.hits[0].path), &read).is_err()
        );
        prepare_search(&session, &dirs).unwrap();
        assert!(crate::search(root.path(), &dirs, &options).is_err());
    }

    #[test]
    fn failed_refresh_preserves_the_previous_snapshot_and_deletions_change_identity() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        write(
            root.path(),
            "wiki/concepts/a.md",
            "---\ntitle: Alpha\n---\nEvidence.",
        );
        let session = MutationSession::acquire(root.path()).unwrap();
        let snapshot = prepare_search(&session, &dirs).unwrap();
        write(
            root.path(),
            "wiki/concepts/b.md",
            "---\ntitle: [invalid\n---\n",
        );
        assert!(prepare_search(&session, &dirs).is_err());
        let options = SearchOptions {
            query: Some("Alpha"),
            snapshot: Some(&snapshot.snapshot),
            ..Default::default()
        };
        assert_eq!(
            crate::search(root.path(), &dirs, &options).unwrap().total,
            1
        );
        std::fs::remove_file(root.path().join("wiki/concepts/b.md")).unwrap();
        std::fs::remove_file(root.path().join("wiki/concepts/a.md")).unwrap();
        let empty = prepare_search(&session, &dirs).unwrap();
        assert_eq!(empty.pages, 0);
        assert_ne!(empty.snapshot, snapshot.snapshot);
        assert!(crate::search(root.path(), &dirs, &options).is_err());
    }

    fn citation_projection(paths: &[(&str, &[&str])]) -> crate::ConceptCitationProjection {
        crate::ConceptCitationProjection {
            input_revision: "captured-graph".into(),
            concepts: paths
                .iter()
                .map(|(path, sources)| crate::ConceptCitationSet {
                    path: (*path).into(),
                    source_count: sources.len(),
                    citations: sources
                        .iter()
                        .map(|source| {
                            lk_core::concept::Citation::at_revision(
                                Path::new(source),
                                "captured-source".into(),
                            )
                        })
                        .collect(),
                })
                .collect(),
        }
    }

    #[test]
    fn page_evidence_capture_tracks_membership_and_rejects_missing_expected_rows() {
        use crate::SynthesisInputStatus as Status;

        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concept = "wiki/concepts/topic.md";
        write(
            root.path(),
            concept,
            "---\ntype: concept\ntitle: Topic\n---\n<!--\n```\n-->\n\n<div>\n## False heading\n</div>\n\n## Synthesis\nScoped knowledge.\n\n## Sources\n",
        );
        let session = MutationSession::acquire(root.path()).unwrap();
        let inspect = |snapshot: &str, status: Status| {
            for query in [None, Some("Topic")] {
                let result = crate::search(
                    root.path(),
                    &dirs,
                    &SearchOptions {
                        snapshot: Some(snapshot),
                        query,
                        ..Default::default()
                    },
                )
                .unwrap();
                assert_eq!(result.hits[0].synthesis.status, status);
                assert_eq!(result.hits[0].excerpt, "Scoped knowledge.");
            }
            let context = crate::inspect_page_context(
                root.path(),
                &dirs,
                Path::new(concept),
                &crate::ContextOptions {
                    snapshot,
                    limit: 1,
                    offset: 0,
                },
            )
            .unwrap();
            assert_eq!(context.synthesis.status, status);
            assert_eq!(context.summary, "Scoped knowledge.");
            match context.evidence {
                crate::ContextEvidence::Available(evidence) => {
                    assert_eq!(status, Status::EmptyEvidence);
                    assert_eq!(evidence.total, 0);
                }
                crate::ContextEvidence::NotCaptured => assert_eq!(status, Status::NotCaptured),
                crate::ContextEvidence::NotApplicable => panic!("concept evidence is applicable"),
            }
        };
        let mut prior = None;
        for captured in [false, true, false, true] {
            let projection = if captured {
                citation_projection(&[(concept, &[])])
            } else {
                citation_projection(&[])
            };
            let snapshot =
                prepare_search_with_citations(&session, &dirs, &projection, |_| Ok(())).unwrap();
            assert!(snapshot.citations_available);
            assert_ne!(prior.as_deref(), Some(snapshot.snapshot.as_str()));
            inspect(
                &snapshot.snapshot,
                if captured {
                    Status::EmptyEvidence
                } else {
                    Status::NotCaptured
                },
            );
            prior = Some(snapshot.snapshot);
        }
        let snapshot = prior.unwrap();
        let connection = Connection::open(root.path().join(INDEX_PATH)).unwrap();
        connection
            .execute("DELETE FROM concept_evidence WHERE path=?1", [concept])
            .unwrap();
        for query in [None, Some("Topic")] {
            assert!(
                crate::search(
                    root.path(),
                    &dirs,
                    &SearchOptions {
                        snapshot: Some(&snapshot),
                        query,
                        ..Default::default()
                    },
                )
                .err()
                .unwrap()
                .to_string()
                .contains("absent from the selected evidence snapshot")
            );
        }
        assert!(
            crate::inspect_page_context(
                root.path(),
                &dirs,
                Path::new(concept),
                &crate::ContextOptions {
                    snapshot: &snapshot,
                    limit: 1,
                    offset: 0,
                },
            )
            .err()
            .unwrap()
            .to_string()
            .contains("absent from the selected evidence snapshot")
        );
    }

    #[test]
    fn synthesis_freshness_tracks_captured_evidence_across_all_discovery_views() {
        use crate::SynthesisInputStatus as Status;
        use lk_core::concept::{Citation, citation_digest};

        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concept = "wiki/concepts/retention.md";
        let source = "wiki/documents/policy.md";
        let source_text = "---\ntype: document\ntitle: Policy\n---\n## Summary\nProduction retention is 30 days.\n\n[Retention](../concepts/retention.md)\n";
        write(root.path(), source, source_text);
        let first = Citation::new(Path::new(source), &crate::parse_page(source_text).unwrap());
        let first_digest = citation_digest(std::slice::from_ref(&first));
        let concept_text = |markers: &str, body: &str| {
            format!(
                "---\ntype: concept\ntitle: Retention\n{markers}---\n## Synthesis\n{body}\n\n## Sources\n\n## Related\n"
            )
        };
        let tracked = concept_text(
            &format!("llm_inputs: {{synthesis: {first_digest}, synthesis_done: {first_digest}}}\n"),
            "Production retention is 30 days.",
        );
        write(root.path(), concept, &tracked);
        let session = MutationSession::acquire(root.path()).unwrap();
        let capture = |citations: Vec<Citation>| {
            prepare_search_with_citations(
                &session,
                &dirs,
                &crate::ConceptCitationProjection {
                    input_revision: "fixture-graph".into(),
                    concepts: vec![crate::ConceptCitationSet {
                        path: concept.into(),
                        source_count: usize::from(!citations.is_empty()),
                        citations,
                    }],
                },
                |_| Ok(()),
            )
            .unwrap()
        };
        let inspect = |snapshot: &str, status: Status| {
            let mut values = Vec::new();
            for query in [None, Some("Retention")] {
                let result = crate::search(
                    root.path(),
                    &dirs,
                    &SearchOptions {
                        query,
                        snapshot: Some(snapshot),
                        format: Some("concept"),
                        ..Default::default()
                    },
                )
                .unwrap();
                assert_eq!(result.hits.len(), 1);
                values.push(result.hits[0].synthesis.clone());
            }
            let context = crate::inspect_page_context(
                root.path(),
                &dirs,
                Path::new(concept),
                &crate::ContextOptions {
                    snapshot,
                    limit: 1,
                    offset: 0,
                },
            )
            .unwrap();
            values.push(context.synthesis);
            for value in &values {
                assert_eq!(value.status, status);
                assert_eq!(value, &values[0]);
            }
            values.remove(0)
        };
        let prepared = prepare_search(&session, &dirs).unwrap();
        inspect(&prepared.snapshot, Status::NotCaptured);
        let live = crate::search(
            root.path(),
            &dirs,
            &SearchOptions {
                query: Some("Retention"),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            live.hits
                .iter()
                .filter(|hit| hit.format.as_deref() == Some("concept"))
                .all(|hit| hit.synthesis.status == Status::NotCaptured)
        );
        let prepared = capture(vec![first]);
        inspect(&prepared.snapshot, Status::CurrentInput);

        let changed = source_text.replace("30 days", "7 days");
        write(root.path(), source, &changed);
        let second = Citation::new(Path::new(source), &crate::parse_page(&changed).unwrap());
        let second_digest = citation_digest(std::slice::from_ref(&second));
        let prepared = capture(vec![second.clone()]);
        let pending = inspect(&prepared.snapshot, Status::Pending);
        assert_eq!(
            pending.evidence_digest.as_deref(),
            Some(second_digest.as_str())
        );
        assert_eq!(pending.recorded_input, pending.completed_input);
        assert_eq!(
            std::fs::read_to_string(root.path().join(concept)).unwrap(),
            tracked
        );

        write(
            root.path(),
            concept,
            &concept_text(
                &format!(
                    "llm_inputs: {{synthesis: {second_digest}, synthesis_done: {first_digest}}}\n"
                ),
                "Production retention is 30 days.",
            ),
        );
        let prepared = capture(vec![second.clone()]);
        inspect(&prepared.snapshot, Status::Pending);
        write(
            root.path(),
            concept,
            &concept_text(
                &format!(
                    "llm_inputs: {{synthesis: {second_digest}, synthesis_done: {second_digest}}}\n"
                ),
                "",
            ),
        );
        let prepared = capture(vec![second.clone()]);
        inspect(&prepared.snapshot, Status::CurrentInput);

        write(root.path(), concept, &concept_text("", "Authored scope."));
        let prepared = capture(vec![second.clone()]);
        inspect(&prepared.snapshot, Status::Untracked);
        write(
            root.path(),
            concept,
            &concept_text("llm_inputs: {synthesis_done: 42}\n", "Authored scope."),
        );
        let prepared = capture(vec![second]);
        assert!(
            !inspect(&prepared.snapshot, Status::InvalidMetadata)
                .issues
                .is_empty()
        );

        write(root.path(), concept, &tracked);
        let prepared = capture(Vec::new());
        inspect(&prepared.snapshot, Status::EmptyEvidence);
        let document = crate::inspect_page_context(
            root.path(),
            &dirs,
            Path::new(source),
            &crate::ContextOptions {
                snapshot: &prepared.snapshot,
                limit: 1,
                offset: 0,
            },
        )
        .unwrap();
        assert_eq!(document.synthesis.status, Status::NotApplicable);
    }

    #[test]
    fn incremental_refresh_matches_fresh_views_without_replacing_unchanged_owners() {
        let root = tempfile::tempdir().unwrap();
        let fresh = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let mut files = BTreeMap::from([
            (
                "wiki/concepts/a.md",
                "---\ntype: concept\ntitle: Alpha\naliases: [Old Alias]\ntags: [old]\n---\n## Synthesis\nOldneedle evidence. [Old](../documents/old.md)\n",
            ),
            (
                "wiki/concepts/z.md",
                "---\ntype: concept\ntitle: Zulu\ntags: [stable]\n---\n## Synthesis\nEvidence remains. [Alpha](a.md)\n",
            ),
            (
                "wiki/documents/old.md",
                "---\ntype: document\ntitle: Old\nsource_identity: {repository: r, document: old}\nsource_record: {superseded_by: new}\n---\nOldneedle evidence.\n",
            ),
            (
                "wiki/documents/new.md",
                "---\ntype: document\ntitle: New\nsource_identity: {repository: r, document: new}\n---\nEvidence retained.\n",
            ),
        ]);
        for (path, text) in &files {
            write(root.path(), path, text);
        }
        let session = MutationSession::acquire(root.path()).unwrap();
        let before_projection = citation_projection(&[
            ("wiki/concepts/a.md", &["wiki/documents/old.md"]),
            ("wiki/concepts/z.md", &[]),
        ]);
        let before =
            prepare_search_with_citations(&session, &dirs, &before_projection, |_| Ok(())).unwrap();
        let connection = Connection::open(root.path().join(INDEX_PATH)).unwrap();
        let ids = |connection: &Connection| {
            connection
                .prepare("SELECT path, id FROM pages")
                .unwrap()
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })
                .unwrap()
                .collect::<Result<BTreeMap<_, _>, _>>()
                .unwrap()
        };
        let before_ids = ids(&connection);
        connection.execute_batch("CREATE TRIGGER keep_page BEFORE DELETE ON pages
            WHEN old.path='wiki/concepts/z.md' BEGIN SELECT RAISE(ABORT, 'unchanged page deleted'); END;
            CREATE TRIGGER keep_body BEFORE UPDATE OF body,metadata ON pages
            WHEN old.path='wiki/concepts/z.md' BEGIN SELECT RAISE(ABORT, 'unchanged page replaced'); END;
            CREATE TRIGGER keep_names BEFORE DELETE ON names
            WHEN old.page_id=(SELECT id FROM pages WHERE path='wiki/concepts/z.md')
            BEGIN SELECT RAISE(ABORT, 'unchanged names deleted'); END;
            CREATE TRIGGER keep_tags BEFORE DELETE ON tags
            WHEN old.page_id=(SELECT id FROM pages WHERE path='wiki/concepts/z.md')
            BEGIN SELECT RAISE(ABORT, 'unchanged tags deleted'); END;
            CREATE TRIGGER keep_links BEFORE DELETE ON links WHEN old.source='wiki/concepts/z.md'
            BEGIN SELECT RAISE(ABORT, 'unchanged links deleted'); END;
            CREATE TRIGGER keep_provenance BEFORE UPDATE ON provenance_documents
            WHEN old.path='wiki/documents/new.md' BEGIN SELECT RAISE(ABORT, 'unchanged provenance replaced'); END;
            CREATE TRIGGER keep_citations BEFORE UPDATE ON concept_evidence
            WHEN old.path='wiki/concepts/z.md' BEGIN SELECT RAISE(ABORT, 'unchanged citations replaced'); END;").unwrap();
        files.insert("wiki/concepts/a.md", "---\ntype: concept\ntitle: Beta\naliases: [New Alias]\ncategory: updated\ntags: [new]\n---\n## Synthesis\nNewneedle evidence. [First](z.md) [Second](z.md)\n");
        files.insert(
            "wiki/concepts/000.md",
            "---\ntype: concept\ntitle: First\n---\n## Synthesis\nNewneedle evidence first.\n",
        );
        files.insert("wiki/documents/child.md", "---\ntype: document\ntitle: Child\nsource_identity: {repository: r, document: child}\nsource_record: {superseded_by: new}\n---\nNewneedle evidence.\n");
        files.remove("wiki/documents/old.md");
        std::fs::remove_file(root.path().join("wiki/documents/old.md")).unwrap();
        for (path, text) in &files {
            write(root.path(), path, text);
            write(fresh.path(), path, text);
        }
        let projection = citation_projection(&[
            ("wiki/concepts/000.md", &[]),
            ("wiki/concepts/a.md", &["wiki/documents/new.md"]),
            ("wiki/concepts/z.md", &[]),
        ]);
        let updated =
            prepare_search_with_citations(&session, &dirs, &projection, |_| Ok(())).unwrap();
        let fresh_session = MutationSession::acquire(fresh.path()).unwrap();
        let rebuilt =
            prepare_search_with_citations(&fresh_session, &dirs, &projection, |_| Ok(())).unwrap();
        assert_ne!(updated.snapshot, before.snapshot);
        let after_ids = ids(&connection);
        for path in [
            "wiki/concepts/a.md",
            "wiki/concepts/z.md",
            "wiki/documents/new.md",
        ] {
            assert_eq!(before_ids[path], after_ids[path], "{path}");
        }
        assert!(after_ids["wiki/concepts/000.md"] > *before_ids.values().max().unwrap());
        assert!(!after_ids.contains_key("wiki/documents/old.md"));
        let triggers: i64 = connection
            .query_row(
                "SELECT count(*) FROM sqlite_schema WHERE type='trigger' AND name LIKE 'keep_%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            triggers, 7,
            "compatible refresh must not rebuild the schema"
        );
        connection
            .execute(
                "INSERT INTO terms(terms, rank) VALUES ('integrity-check', 1)",
                [],
            )
            .unwrap();
        let fresh_connection = Connection::open(fresh.path().join(INDEX_PATH)).unwrap();
        for stem in ["oldneedl", "newneedl", "evid"] {
            let pages = |connection: &Connection| -> i64 {
                connection
                    .query_row(
                        "SELECT count(*) FROM stems WHERE stems MATCH ?1",
                        [stem],
                        |row| row.get(0),
                    )
                    .unwrap()
            };
            assert_eq!(pages(&connection), pages(&fresh_connection), "{stem}");
        }
        for query in [
            None,
            Some("Oldneedle"),
            Some("Newneedle"),
            Some("Newneedles"),
            Some("Old Alias"),
            Some("New Alias"),
            Some("evidence"),
        ] {
            for tags in [vec![], vec!["old".to_owned()], vec!["new".to_owned()]] {
                let mut options = SearchOptions {
                    query,
                    include_sources: true,
                    tags: &tags,
                    limit: 100,
                    ..Default::default()
                };
                let live = crate::search(root.path(), &dirs, &options).unwrap();
                options.snapshot = Some(&updated.snapshot);
                let mut incremental = crate::search(root.path(), &dirs, &options).unwrap();
                options.snapshot = Some(&rebuilt.snapshot);
                let mut full = crate::search(fresh.path(), &dirs, &options).unwrap();
                incremental.snapshot = None;
                full.snapshot = None;
                assert_eq!(
                    serde_json::to_value(&incremental).unwrap(),
                    serde_json::to_value(&full).unwrap(),
                    "{query:?} {tags:?}"
                );
                for (captured, current) in incremental.hits.iter_mut().zip(&live.hits) {
                    if current.synthesis.status == crate::SynthesisInputStatus::NotCaptured {
                        assert!(captured.synthesis.evidence_digest.is_some());
                        assert_ne!(
                            captured.synthesis.status,
                            crate::SynthesisInputStatus::NotCaptured
                        );
                    } else {
                        assert_eq!(captured.synthesis, current.synthesis);
                    }
                    captured.synthesis = current.synthesis.clone();
                }
                assert_eq!(
                    serde_json::to_value(&incremental.hits).unwrap(),
                    serde_json::to_value(&live.hits).unwrap(),
                    "{query:?} {tags:?}"
                );
            }
        }
        let mut body = crate::BodySearchOptions {
            search: SearchOptions {
                query: Some("evidence"),
                include_sources: true,
                limit: 2,
                offset: 1,
                ..Default::default()
            },
            ..Default::default()
        };
        let live = crate::search_body(root.path(), &dirs, &body).unwrap();
        body.search.snapshot = Some(&updated.snapshot);
        let captured = crate::search_body(root.path(), &dirs, &body).unwrap();
        assert_eq!(
            serde_json::to_value(live.hits).unwrap(),
            serde_json::to_value(captured.hits).unwrap(),
            "stable IDs must not change traversal pagination"
        );
        let links = crate::inspect_indexed_links(
            root.path(),
            &dirs,
            Path::new("wiki/concepts/a.md"),
            &crate::IndexedLinkOptions {
                snapshot: &updated.snapshot,
                direction: crate::LinkDirection::Outgoing,
                limit: 100,
                offset: 0,
            },
        )
        .unwrap();
        assert_eq!(
            links
                .links
                .iter()
                .map(|link| link.label.as_str())
                .collect::<Vec<_>>(),
            ["First", "Second"]
        );
        let provenance = crate::ProvenanceOptions {
            direction: crate::ProvenanceDirection::Incoming,
            relation: None,
            limit: 100,
            offset: 0,
            revision: None,
            snapshot: None,
        };
        let live = crate::inspect_provenance(
            root.path(),
            &dirs,
            Path::new("wiki/documents/new.md"),
            &provenance,
        )
        .unwrap();
        let captured = crate::inspect_provenance(
            root.path(),
            &dirs,
            Path::new("wiki/documents/new.md"),
            &crate::ProvenanceOptions {
                snapshot: Some(&updated.snapshot),
                ..provenance
            },
        )
        .unwrap();
        assert_eq!(live.entries, captured.entries);
        assert_eq!(live.total, captured.total);
        let citations = crate::inspect_concept_citations(
            root.path(),
            &dirs,
            Path::new("wiki/concepts/a.md"),
            &crate::CitationOptions {
                snapshot: &updated.snapshot,
                limit: 100,
                offset: 0,
            },
        )
        .unwrap();
        assert_eq!(citations.citations, projection.concepts[1].citations);
        assert!(
            crate::search(
                root.path(),
                &dirs,
                &SearchOptions {
                    query: None,
                    snapshot: Some(&before.snapshot),
                    ..Default::default()
                }
            )
            .is_err()
        );
    }

    fn database_rows(root: &Path) -> Vec<Vec<Vec<rusqlite::types::Value>>> {
        let connection = Connection::open(root.join(INDEX_PATH)).unwrap();
        [
            "snapshot",
            "pages",
            "names",
            "tags",
            "browse_facets",
            "page_reviews",
            "links",
            "provenance_documents",
            "provenance_addresses",
            "provenance_relations",
            "provenance_issues",
            "provenance_coverage",
            "concept_evidence",
            "concept_citations",
        ]
        .into_iter()
        .map(|table| {
            let mut query = connection
                .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
                .unwrap();
            let count = query.column_count();
            query
                .query_map([], |row| (0..count).map(|column| row.get(column)).collect())
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        })
        .collect()
    }

    #[test]
    fn incremental_refresh_rolls_back_all_views_on_verifier_or_sql_rejection() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let path = "wiki/concepts/a.md";
        write(
            root.path(),
            path,
            "---\ntype: concept\ntitle: Alpha\naliases: [Old Alias]\ntags: [old]\n---\nOldneedle [old](../documents/old.md).\n",
        );
        write(
            root.path(),
            "wiki/documents/old.md",
            "---\ntype: document\ntitle: Old\nsource_identity: {repository: r, document: old}\n---\nOldneedle.\n",
        );
        let session = MutationSession::acquire(root.path()).unwrap();
        let projection = citation_projection(&[(path, &["wiki/documents/old.md"])]);
        let before =
            prepare_search_with_citations(&session, &dirs, &projection, |_| Ok(())).unwrap();
        let rows = database_rows(root.path());
        write(
            root.path(),
            path,
            "---\ntype: concept\ntitle: Beta\ntags: [new]\n---\nNewneedle [new](../documents/new.md).\n",
        );
        std::fs::remove_file(root.path().join("wiki/documents/old.md")).unwrap();
        write(
            root.path(),
            "wiki/documents/new.md",
            "---\ntype: document\ntitle: New\nsource_identity: {repository: r, document: new}\n---\nNewneedle.\n",
        );
        let changed = citation_projection(&[(path, &["wiki/documents/new.md"])]);
        let error = prepare_search_with_citations(&session, &dirs, &changed, |_| {
            Err(invalid("deterministic capture drift"))
        })
        .err()
        .unwrap();
        assert!(error.to_string().contains("deterministic capture drift"));
        assert_eq!(database_rows(root.path()), rows);
        let connection = Connection::open(root.path().join(INDEX_PATH)).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER reject_provenance BEFORE INSERT ON provenance_documents
            BEGIN SELECT RAISE(ABORT, 'deterministic SQL rejection'); END;",
            )
            .unwrap();
        let error = prepare_search_with_citations(&session, &dirs, &changed, |_| Ok(()))
            .err()
            .unwrap();
        assert!(error.to_string().contains("deterministic SQL rejection"));
        assert_eq!(database_rows(root.path()), rows);
        let captured = crate::search(
            root.path(),
            &dirs,
            &SearchOptions {
                query: Some("Oldneedle"),
                snapshot: Some(&before.snapshot),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(captured.total, 2);
        connection
            .execute(
                "INSERT INTO terms(terms, rank) VALUES ('integrity-check', 1)",
                [],
            )
            .unwrap();
    }

    #[test]
    fn discovery_pages_facets_and_reviews_without_loading_full_review_vectors() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let subject = "wiki/documents/hub.md";
        let tags = (0..241).map(|i| format!("tag-{i:03}")).collect::<Vec<_>>();
        let raw = format!(
            "---\ntype: document\ntitle: Needle\ntags: {}\n---\nHub evidence.\n",
            serde_json::to_string(&tags).unwrap(),
        );
        write(root.path(), subject, &raw);
        let revision = lk_core::concept::source_revision(&crate::parse_page(&raw).unwrap());
        for i in 0..300 {
            let review = serde_json::json!({
                "status":if i < 3 { "resolved" } else { "open" }, "subjects":[subject],
                "evidence":[{"path":subject,"revision":revision}],
                "resolution":if i < 3 { Some("Scoped judgment recorded") } else { None },
            });
            write(
                root.path(),
                &format!("wiki/explorations/review-{i:03}.md"),
                &format!(
                    "---\ntype: exploration\ntitle: Review {i:03}\nreview: {review}\n---\nUnresolved judgment.\n",
                ),
            );
        }
        let session = MutationSession::acquire(root.path()).unwrap();
        let prepared = prepare_search(&session, &dirs).unwrap();
        let options = SearchOptions {
            query: Some("Needle"),
            limit: 1,
            facet_limit: 7,
            facet_offset: 14,
            ..Default::default()
        };
        let live = crate::search(root.path(), &dirs, &options).unwrap();
        let mut captured = SearchOptions {
            snapshot: Some(&prepared.snapshot),
            ..options
        };
        let indexed = crate::search(root.path(), &dirs, &captured).unwrap();
        assert_eq!(
            serde_json::to_value(&live.hits).unwrap(),
            serde_json::to_value(&indexed.hits).unwrap()
        );
        assert_eq!(indexed.hits[0].reviews.total, 300);
        assert_eq!(indexed.hits[0].reviews.states.resolved, 3);
        assert_eq!(indexed.hits[0].reviews.states.open, 297);
        assert!(
            indexed.hits[0]
                .reviews
                .reviews
                .iter()
                .all(|review| review.effective_state == crate::ReviewEffectiveState::Resolved)
        );
        assert_eq!(indexed.hits[0].reviews.reviews.len(), 3);
        assert_eq!(indexed.hits[0].reviews.next_offset, Some(3));
        assert_eq!(indexed.tags.values.len(), 7);
        assert_eq!(indexed.tags.total, 241);
        assert_eq!(indexed.tags.offset, 14);
        assert_eq!(indexed.tags.next_offset, Some(21));
        assert_eq!(indexed.tags.values.keys().next().unwrap(), "tag-014");
        assert_eq!(
            serde_json::to_value(&live.tags).unwrap(),
            serde_json::to_value(&indexed.tags).unwrap()
        );
        captured.query = None;
        captured.format = Some("document");
        let browse = crate::search(root.path(), &dirs, &captured).unwrap();
        assert_eq!(browse.total, 1);
        assert_eq!(browse.hits[0].reviews.total, 300);
        assert_eq!(
            serde_json::to_value(&browse.tags).unwrap(),
            serde_json::to_value(&indexed.tags).unwrap()
        );
        captured.facet_offset = 238;
        let tail = crate::search(root.path(), &dirs, &captured).unwrap();
        assert_eq!(tail.tags.values.len(), 3);
        assert_eq!(tail.tags.next_offset, None);
        captured.facet_offset = 300;
        let empty = crate::search(root.path(), &dirs, &captured).unwrap();
        assert_eq!(empty.tags.total, 241);
        assert!(empty.tags.values.is_empty());
        assert_eq!(empty.tags.next_offset, None);
        let context = crate::inspect_page_context(
            root.path(),
            &dirs,
            Path::new(subject),
            &crate::ContextOptions {
                snapshot: &prepared.snapshot,
                limit: 7,
                offset: 293,
            },
        )
        .unwrap();
        assert_eq!(context.reviews.reviews.len(), 7);
        assert_eq!(context.reviews.total, 300);
        assert_eq!(context.reviews.next_offset, None);
        assert!(context.reviews.reviews[0].path.ends_with("review-293.md"));
        let connection = Connection::open(root.path().join(INDEX_PATH)).unwrap();
        let metadata: String = connection
            .query_row(
                "SELECT metadata FROM pages WHERE path=?1",
                [subject],
                |row| row.get(0),
            )
            .unwrap();
        let metadata: serde_json::Value = serde_json::from_str(&metadata).unwrap();
        assert!(metadata.get("reviews").is_none());
        assert_eq!(metadata["review_states"]["open"], 297);
        assert_eq!(metadata["review_states"]["resolved"], 3);
        connection
            .execute(
                "DELETE FROM page_reviews WHERE path=?1 AND ordinal=1",
                [subject],
            )
            .unwrap();
        assert!(
            crate::search(root.path(), &dirs, &captured)
                .err()
                .unwrap()
                .to_string()
                .contains("review inventory")
        );
    }

    #[test]
    fn incremental_refresh_updates_review_previews_without_target_byte_changes() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        let concept = "wiki/concepts/a.md";
        let source = "wiki/documents/evidence.md";
        write(
            root.path(),
            concept,
            "---\ntype: concept\ntitle: Alpha\n---\nEvidence.\n",
        );
        let raw = "---\ntype: document\ntitle: Evidence\n---\nOriginal evidence.\n";
        write(root.path(), source, raw);
        let revision = lk_core::concept::source_revision(&crate::parse_page(raw).unwrap());
        let review = serde_json::json!({"status":"open", "subjects":[concept], "evidence":[{"path":source,"revision":revision}], "resolution":null});
        write(
            root.path(),
            "wiki/explorations/review.md",
            &format!(
                "---\ntype: exploration\ntitle: Review\nreview: {review}\n---\nAuthored judgment.\n"
            ),
        );
        let session = MutationSession::acquire(root.path()).unwrap();
        let prepared = prepare_search(&session, &dirs).unwrap();
        let mut options = SearchOptions {
            query: Some("Alpha"),
            snapshot: Some(&prepared.snapshot),
            ..Default::default()
        };
        let before = crate::search(root.path(), &dirs, &options).unwrap();
        crate::archive_evidence(root.path(), &[source.into()]).unwrap();
        write(root.path(), source, &raw.replace("Original", "Changed"));
        let refreshed = prepare_search(&session, &dirs).unwrap();
        options.snapshot = Some(&refreshed.snapshot);
        let after = crate::search(root.path(), &dirs, &options).unwrap();
        assert_eq!(before.hits[0].file_revision, after.hits[0].file_revision);
        assert_ne!(
            serde_json::to_value(&before.hits[0]).unwrap(),
            serde_json::to_value(&after.hits[0]).unwrap()
        );
        options.snapshot = None;
        let live = crate::search(root.path(), &dirs, &options).unwrap();
        assert_eq!(
            serde_json::to_value(after.hits).unwrap(),
            serde_json::to_value(live.hits).unwrap()
        );
    }

    #[test]
    fn incompatible_version_or_configuration_rebuilds_the_current_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        write(
            root.path(),
            "wiki/concepts/a.md",
            "---\ntype: concept\ntitle: Alpha\n---\nEvidence.\n",
        );
        write(
            root.path(),
            "daily/feed/old.md",
            "---\ntype: daily\ntitle: Old\n---\nOld scope.\n",
        );
        write(
            root.path(),
            "observations/feed/new.md",
            "---\ntype: daily\ntitle: New\n---\nNew scope.\n",
        );
        let session = MutationSession::acquire(root.path()).unwrap();
        let before = prepare_search(&session, &dirs).unwrap();
        let connection = Connection::open(root.path().join(INDEX_PATH)).unwrap();
        connection
            .execute("UPDATE snapshot SET version=?1", [VERSION - 1])
            .unwrap();
        assert!(inspect_search_snapshot(root.path(), &dirs).is_err());
        assert_eq!(
            prepare_search(&session, &dirs).unwrap().snapshot,
            before.snapshot
        );
        // Simulate the absence of maintenance columns in a previous schema.
        connection
            .execute_batch(
                "DROP INDEX pages_traversal;
            ALTER TABLE pages DROP COLUMN input_revision;
            ALTER TABLE pages DROP COLUMN traversal_rank;
            ALTER TABLE concept_evidence DROP COLUMN input_revision;
            UPDATE snapshot SET version=0;",
            )
            .unwrap();
        let migrated = prepare_search(&session, &dirs).unwrap();
        assert_eq!(migrated.snapshot, before.snapshot);
        connection
            .execute(
                "INSERT INTO terms(terms, rank) VALUES ('integrity-check', 1)",
                [],
            )
            .unwrap();
        let changed = VaultDirs {
            daily: "observations".into(),
            ..dirs.clone()
        };
        let prepared = prepare_search(&session, &changed).unwrap();
        assert_ne!(prepared.snapshot, before.snapshot);
        let options = SearchOptions {
            query: None,
            include_sources: true,
            limit: 100,
            snapshot: Some(&prepared.snapshot),
            ..Default::default()
        };
        let captured = crate::search(root.path(), &changed, &options).unwrap();
        assert_eq!(captured.total, 2);
        assert!(
            captured
                .hits
                .iter()
                .any(|hit| hit.path == "observations/feed/new.md")
        );
        assert!(
            !captured
                .hits
                .iter()
                .any(|hit| hit.path == "daily/feed/old.md")
        );
        assert!(crate::search(root.path(), &dirs, &options).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn unchanged_rss_origin_refreshes_alias_previews_and_previews_nothing_once_its_payload_is_lost()
    {
        let root = tempfile::tempdir().unwrap();
        let dirs = VaultDirs::default();
        for name in ["a", "b"] {
            write(
                root.path(),
                &format!("wiki/concepts/{name}.md"),
                &format!("---\ntype: concept\ntitle: {name}\n---\nEvidence.\n"),
            );
        }
        let alias = root.path().join("wiki/concepts/alias.md");
        std::os::unix::fs::symlink("a.md", &alias).unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let event: lk_core::event::Event = serde_json::from_value(serde_json::json!({
            "id":"rss:2026-10-18:0000000000000001", "source_id":"rss", "source_type":"rss",
            "timestamp":"2026-10-18T00:00:00Z", "date":"2026-10-18", "title":"Title", "body":"Original evidence.",
            "url":"https://example.com", "author":null, "labels":[], "category":null,
            "performance_category":null, "is_self":false, "is_personal":false, "metadata":{}
        })).unwrap();
        let capture = lk_core::rss_original::RssOriginalCapture::from_events(&[&event]).unwrap();
        let reference = crate::publish_rss_original(&session, &capture).unwrap();
        let entry = &capture.manifest.events[0];
        let bindings = serde_json::json!([{
            "schema":lk_core::rss_evidence::RSS_EVIDENCE_SCHEMA, "concept":"wiki/concepts/a.md",
            "manifest":reference, "events":[{"event_id":entry.event_id,"revision":entry.revision}]
        }]);
        let source = "daily/rss.md";
        let raw = format!(
            "---\ntype: daily\nsource: rss\ncreated: 2026-10-18\nsource_record: {{rss_original: {}}}\nconcept_evidence: {bindings}\n---\n## Related Concepts\n- [Canonical](../wiki/concepts/a.md)\n- [Alias](../wiki/concepts/alias.md)\n",
            serde_json::to_string(&reference).unwrap()
        );
        write(root.path(), source, &raw);
        let prepared = prepare_search(&session, &dirs).unwrap();
        let links = |snapshot: &str| {
            crate::inspect_indexed_links(
                root.path(),
                &dirs,
                Path::new(source),
                &crate::IndexedLinkOptions {
                    snapshot,
                    direction: crate::LinkDirection::Outgoing,
                    limit: 100,
                    offset: 0,
                },
            )
            .unwrap()
        };
        let before = links(&prepared.snapshot);
        assert_eq!(before.links.len(), 2);
        assert!(before.links.iter().all(|link| link.rss_evidence.is_some()));
        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink("b.md", &alias).unwrap();
        // Redundant aliases share the direct owner's inventory row. Change the
        // selected inventory to exercise incremental refresh rather than the
        // identical-snapshot fast path.
        write(
            root.path(),
            "wiki/documents/new.md",
            "---\ntype: document\ntitle: New\n---\nNew evidence.\n",
        );
        let refreshed = prepare_search(&session, &dirs).unwrap();
        assert_ne!(prepared.snapshot, refreshed.snapshot);
        let after = links(&refreshed.snapshot);
        assert_eq!(before.file_revision, after.file_revision);
        assert!(after.links[0].rss_evidence.is_some());
        assert!(after.links[1].rss_evidence.is_none());
        std::fs::write(
            root.path().join(format!(
                "{}/events/{}.json",
                lk_core::rss_original::RSS_ORIGINAL_STORE,
                entry.revision
            )),
            "corrupt",
        )
        .unwrap();
        write(
            root.path(),
            "wiki/concepts/b.md",
            "---\ntype: concept\ntitle: Changed\n---\nNew evidence.\n",
        );
        let lost = prepare_search(&session, &dirs).unwrap();
        assert!(
            links(&lost.snapshot)
                .links
                .iter()
                .all(|link| link.rss_evidence.is_none()),
            "a page whose original is lost previews no evidence"
        );
    }
}
