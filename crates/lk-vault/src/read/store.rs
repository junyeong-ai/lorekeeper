//! Page texts kept between commands. Opening a file can cost milliseconds where security software
//! inspects every open, while its stamp costs microseconds, so a command opens only the pages
//! written since the navigation index was last refreshed.

use super::{FileStamp, Kept, PageText};
use crate::{MutationSession, VaultError};
use lk_core::config::VaultDirs;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const STORE_PATH: &str = ".lorekeeper/cache/pages.sqlite";
const VERSION: i32 = 1;

/// How long a text answers before its page is read again. A filesystem that records no
/// status-change time can leave an edit under an unchanged stamp, which would otherwise never end.
const MAX_AGE: jiff::SignedDuration = jiff::SignedDuration::from_hours(7 * 24);

/// The kept texts of one vault's pages, each under the stamp its file carried when it was read.
pub(super) struct PageStore {
    /// The vault's root as the command names it and as it resolves; pages are read below either.
    roots: [PathBuf; 2],
    connection: Mutex<Option<Connection>>,
}

impl std::fmt::Debug for PageStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageStore")
            .field("root", &self.roots[0])
            .finish_non_exhaustive()
    }
}

impl PageStore {
    /// The store below `root`, empty when nothing was kept there yet, another version kept it or
    /// it cannot be read: the pages themselves then answer.
    pub(super) fn open(root: &Path) -> Self {
        let connection = open_current(&root.join(STORE_PATH)).unwrap_or_else(|error| {
            unusable(&error);
            None
        });
        Self {
            roots: [
                root.to_path_buf(),
                lk_core::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()),
            ],
            connection: Mutex::new(connection),
        }
    }

    fn address<'a>(&self, path: &'a Path) -> Option<&'a str> {
        self.roots
            .iter()
            .find_map(|root| path.strip_prefix(root).ok())?
            .to_str()
    }

    /// The text kept of the file `stamp` describes at `path`.
    pub(super) fn text(&self, path: &Path, stamp: FileStamp) -> Option<Vec<u8>> {
        let address = self.address(path)?;
        let mut kept = self.connection.lock().ok()?;
        let found = kept
            .as_ref()?
            .prepare_cached("SELECT text FROM pages WHERE path = ?1 AND stamp = ?2");
        match found.and_then(|mut statement| {
            statement
                .query_row(params![address, stamp.key()], |row| row.get::<_, String>(0))
                .optional()
        }) {
            Ok(text) => text
                .map(String::into_bytes)
                .filter(|text| text.len() as u64 == stamp.length),
            Err(error) => {
                unusable(&error.into());
                *kept = None;
                None
            }
        }
    }

    /// Makes the store hold exactly the texts `kept` holds of the pages the navigation index
    /// holds, so a note of the user's own is never copied. A store that could not answer is made
    /// anew, so none of its texts outlives it.
    pub(super) fn replace(
        &self,
        session: &MutationSession,
        dirs: &VaultDirs,
        kept: &Kept<PageText>,
    ) -> Result<(), VaultError> {
        let indexed = crate::search::page_directories(dirs, true);
        let path = crate::writable_page_path(session.root(), Path::new(STORE_PATH))?;
        let texts = kept
            .entries
            .lock()
            .expect("page reads do not panic")
            .contents
            .iter()
            .filter_map(|(path, (stamp, page))| {
                let address = self.address(path)?;
                indexed
                    .iter()
                    .any(|directory| lk_core::vault_path::is_under(address, directory))
                    .then(|| (address.to_owned(), (stamp.key(), page.clone())))
            })
            .collect::<BTreeMap<String, (String, Arc<PageText>)>>();
        if self.connection.lock().is_ok_and(|kept| kept.is_none()) {
            create(&path)?;
        }
        let mut connection = Connection::open(path)?;
        let transaction = connection.transaction()?;
        let stored = transaction
            .prepare("SELECT path, stamp FROM pages")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<BTreeMap<String, String>, _>>()?;
        {
            let mut remove = transaction.prepare("DELETE FROM pages WHERE path = ?1")?;
            for path in stored.keys().filter(|path| !texts.contains_key(*path)) {
                remove.execute([path])?;
            }
            let mut keep = transaction.prepare("REPLACE INTO pages VALUES (?1, ?2, ?3)")?;
            for (path, (stamp, page)) in &texts {
                if stored.get(path) != Some(stamp) {
                    keep.execute(params![path, stamp, &*page.text])?;
                }
            }
        }
        Ok(transaction.commit()?)
    }
}

fn unusable(error: &VaultError) {
    tracing::warn!(%error, "kept page texts cannot be read; reading the pages instead");
}

/// The store at `path`, unless it is absent, of another version or past `MAX_AGE`.
fn open_current(path: &Path) -> Result<Option<Connection>, VaultError> {
    if !lk_core::fs::try_exists(path)? {
        return Ok(None);
    }
    let connection = crate::search_index::open_read_only(path)?;
    let version: i32 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version != VERSION {
        return Ok(None);
    }
    let started: i64 =
        connection.query_row("SELECT started_at FROM store", [], |row| row.get(0))?;
    let age = jiff::Timestamp::now().as_second() - started;
    Ok((0..MAX_AGE.as_secs()).contains(&age).then_some(connection))
}

fn create(path: &Path) -> Result<(), VaultError> {
    // An abandoned rollback journal would be replayed over the new file.
    for file in [
        path.to_path_buf(),
        crate::search_index::sidecar(path, "-journal"),
    ] {
        match std::fs::remove_file(file) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut connection = Connection::open(path)?;
    let transaction = connection.transaction()?;
    transaction.execute_batch(
        "CREATE TABLE store (started_at INTEGER NOT NULL);
        CREATE TABLE pages (path TEXT PRIMARY KEY, stamp TEXT NOT NULL, text TEXT NOT NULL);",
    )?;
    transaction.execute(
        "INSERT INTO store VALUES (?1)",
        [jiff::Timestamp::now().as_second()],
    )?;
    transaction.pragma_update(None, "user_version", VERSION)?;
    Ok(transaction.commit()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ReadControl;
    use crate::read::{PAGE_BUDGET, TEST_FILE_OPENS};
    use std::time::Duration;

    const A: &str = "daily/a.md";
    const B: &str = "daily/b.md";
    const NOTE: &str = "note.md";

    /// A control of a new command over the vault at `root`, without the settling window.
    fn command(root: &Path) -> ReadControl {
        ReadControl {
            page_texts: Some(Arc::new(Kept::new(Duration::ZERO, PAGE_BUDGET))),
            stored: Some(Arc::new(PageStore::open(root))),
            ..ReadControl::default()
        }
    }

    /// What a new command reads of `pages`, and how many of them it opens.
    fn read(root: &Path, pages: &[&str]) -> (Vec<String>, usize) {
        let control = command(root);
        let before = TEST_FILE_OPENS.with(std::cell::Cell::get);
        let texts = pages
            .iter()
            .map(|page| {
                control
                    .page_text(&root.join(page))
                    .unwrap()
                    .0
                    .as_ref()
                    .to_owned()
            })
            .collect();
        (texts, TEST_FILE_OPENS.with(std::cell::Cell::get) - before)
    }

    /// The refresh that reads `pages` and keeps their texts.
    fn refresh(root: &Path, pages: &[&str]) {
        let control = command(root);
        for page in pages {
            control.page_text(&root.join(page)).unwrap();
        }
        control
            .keep_page_texts(
                &MutationSession::acquire(root).unwrap(),
                &VaultDirs::default(),
            )
            .unwrap();
    }

    fn vault() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(directory.path().join("daily")).unwrap();
        for (page, text) in [(A, "한글 a"), (B, "한글 b"), (NOTE, "a note")] {
            std::fs::write(directory.path().join(page), text).unwrap();
        }
        directory
    }

    #[test]
    fn a_command_opens_only_the_pages_written_since_the_last_refresh() {
        let directory = vault();
        let root = directory.path();
        let pages = [A, B];
        assert_eq!(read(root, &pages).1, 2);
        assert!(!root.join(".lorekeeper").exists(), "a query keeps nothing");
        refresh(root, &pages);
        assert_eq!(
            read(root, &pages),
            (vec!["한글 a".into(), "한글 b".into()], 0)
        );

        std::fs::write(root.join(B), "changed").unwrap();
        assert_eq!(
            read(root, &pages),
            (vec!["한글 a".into(), "changed".into()], 1)
        );
        refresh(root, &pages);
        assert_eq!(read(root, &pages).1, 0);

        refresh(root, &[A, NOTE]);
        assert_eq!(
            read(root, &pages).1,
            1,
            "a page no refresh read keeps no text"
        );
    }

    #[test]
    fn a_store_that_cannot_answer_is_read_around_and_made_anew_by_the_next_refresh() {
        let directory = vault();
        let root = directory.path();
        let pages = [A, B];
        let store = root.join(STORE_PATH);
        let edit = |sql: &str| {
            Connection::open(&store)
                .unwrap()
                .execute_batch(sql)
                .unwrap()
        };
        let expire = format!(
            "UPDATE store SET started_at = started_at - {}",
            MAX_AGE.as_secs()
        );
        let unusable: [&dyn Fn(); 3] = [
            &|| edit(&expire),
            &|| edit("PRAGMA user_version = 2"),
            &|| {
                std::fs::write(&store, "not a database, and longer than a header".repeat(9))
                    .unwrap()
            },
        ];
        for make_unusable in unusable {
            refresh(root, &pages);
            assert_eq!(read(root, &pages).1, 0);
            make_unusable();
            assert_eq!(
                read(root, &pages),
                (vec!["한글 a".into(), "한글 b".into()], 2)
            );
        }
        refresh(root, &pages);
        assert_eq!(read(root, &pages).1, 0);
    }
}
