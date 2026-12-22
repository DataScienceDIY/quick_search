//! Shared scaffolding for the integration-test binaries.

#![allow(dead_code)]

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use quicksearch_core::config::Config;
use quicksearch_core::db;
use quicksearch_core::indexing::IndexingService;
use quicksearch_core::scope::{advance, WorkCursor};
use quicksearch_core::testutil;

#[allow(unused_imports)]
pub use quicksearch_core::testutil::{run_to_idle, touch, Lcg, BODY_TERM};

const INDEX_TIMEOUT: Duration = Duration::from_secs(120);

/// A reader of the index at `db`, under the process key when a test set one.
pub fn conn(db: &Path) -> rusqlite::Connection {
    db::open_existing(&db.to_string_lossy(), false).unwrap()
}

/// The single integer `sql` returns.
pub fn count(db: &Path, sql: &str) -> i64 {
    conn(db).query_row(sql, [], |r| r.get(0)).unwrap()
}

/// FTS rows matching `term`, asked for as the index's layout allows.
pub fn fts_count(db: &Path, term: &str) -> i64 {
    testutil::fts_count(&conn(db), term)
}

/// Whether `db` holds the `last_full_index` marker, which only a run that
/// finished writes.
pub fn completed(db: &Path) -> bool {
    matches!(db::repo::get_last_full_index(&conn(db)), Ok(Some(_)))
}

/// Run `cursor` to its end, `slice` at a time.
pub fn drive(
    conn: &mut rusqlite::Connection,
    config: &Config,
    cursor: &mut WorkCursor,
    slice: Duration,
) {
    let run = AtomicBool::new(false);
    while !cursor.done() {
        let deadline = Instant::now() + slice;
        advance(conn, config, cursor, deadline, &run).unwrap();
    }
}

/// Delete `db`'s `last_full_index` marker, so only the next run to finish
/// can put it back.
pub fn clear_marker(db: &Path) {
    rusqlite::Connection::open(db)
        .unwrap()
        .execute("DELETE FROM schema_info WHERE key = 'last_full_index'", [])
        .unwrap();
}

/// One full indexing run, awaited until `Idle`, then checked for the
/// `last_full_index` marker, which is written only on a successful finish.
///
/// `Idle` and not the marker ends the wait: the marker lands before the
/// run's tail and the post-run VACUUM, which would otherwise still be
/// writing when the caller's next statement runs.
pub struct IndexOnce<'a> {
    pub db: &'a Path,
    pub roots: Vec<String>,
    pub config: &'a Config,
    /// Delete any existing completion marker first. Off for suites indexing a
    /// database whose lifecycle they are themselves testing.
    pub fresh_marker: bool,
}

impl IndexOnce<'_> {
    pub fn run(mut self) {
        if self.fresh_marker && self.db.exists() {
            clear_marker(self.db);
        }

        let service = IndexingService::new();
        service
            .start_indexing(
                std::mem::take(&mut self.roots),
                self.db.to_string_lossy().into_owned(),
                self.config.clone(),
                false,
            )
            .unwrap();

        run_to_idle(&service, INDEX_TIMEOUT, Duration::from_millis(10), |_| {});
        assert!(completed(self.db), "the run ended without finishing");
    }
}
