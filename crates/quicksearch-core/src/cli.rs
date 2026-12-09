//! Programmatic query helpers, **consumed from outside this repository** (the
//! parent repo's Baloo compat daemon), so not dead code: the signatures are a
//! compatibility surface. The one mutator, [`clear_path`], opens its own
//! writer and is safe only where no local coordinator is running.

use rusqlite::{params, OptionalExtension};

use crate::db::open_existing;
use crate::db::repo::{STATE_DONE, STATE_FAILED, STATE_NA, STATE_PENDING};

/// Per-file indexing status, mirroring Baloo's multi-state reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexState {
    NotIndexed,
    Pending,
    Done,
    Failed,
    NotApplicable,
}

impl From<i64> for IndexState {
    fn from(v: i64) -> Self {
        match v {
            x if x == STATE_PENDING => IndexState::Pending,
            x if x == STATE_DONE => IndexState::Done,
            x if x == STATE_FAILED => IndexState::Failed,
            x if x == STATE_NA => IndexState::NotApplicable,
            _ => IndexState::Pending,
        }
    }
}

/// Indexing status for a single file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStatus {
    pub path: String,
    pub basic: IndexState,
    pub content: IndexState,
    pub failure_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedEntry {
    pub file_id: i64,
    pub path: String,
    pub reason: Option<String>,
    pub ts: i64,
}

/// Storage footprint report: per-table row/size counts.
#[derive(Debug, Clone, PartialEq)]
pub struct SizeReport {
    pub file_size_bytes: u64,
    pub files_row_count: i64,
    pub failed_files_row_count: i64,
    pub searchabletext_row_count: i64,
    pub documents_text_row_count: i64,
    pub documents_text_raw_bytes: i64,
    pub documents_text_compressed_bytes: i64,
}

impl SizeReport {
    /// Compressed:raw ratio for the stored text; `None` when no rows yet.
    pub fn documents_text_ratio(&self) -> Option<f64> {
        if self.documents_text_raw_bytes <= 0 {
            return None;
        }
        Some(self.documents_text_compressed_bytes as f64 / self.documents_text_raw_bytes as f64)
    }
}

/// What an index holds, as a status report gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexStatus {
    /// Files the index holds, by name at least.
    pub files: i64,
    /// Of those, the ones whose text is searchable.
    pub with_text: i64,
    /// Files whose text is still to be read.
    pub text_pending: i64,
    /// Files whose text could not be read (see [`list_failed`]).
    pub text_failed: i64,
    /// Unix seconds the last successful full run finished; `None` before
    /// the first.
    pub last_full_run: Option<u64>,
}

/// What the index at `db_path` holds, from one read-only pass over its file
/// rows. Writes nothing and takes no lock, so it runs beside an indexer.
pub fn index_status(db_path: &str) -> Result<IndexStatus, String> {
    let conn = open_existing(db_path, false)?;
    let (files, with_text, text_pending, text_failed) = conn
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(content_state = ?1), 0), \
                    COALESCE(SUM(content_state = ?2), 0), COALESCE(SUM(content_state = ?3), 0) \
               FROM files",
            params![STATE_DONE, STATE_PENDING, STATE_FAILED],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .map_err(|e| format!("index_status: {}", e))?;
    Ok(IndexStatus {
        files,
        with_text,
        text_pending,
        text_failed,
        last_full_run: crate::db::repo::get_last_full_index(&conn)?,
    })
}

/// Query the per-file indexing status; `basic == NotIndexed` if the path
/// isn't in the database. There is no stored basic state: the row existing
/// *is* the basic-indexed state.
pub fn status_for_path(db_path: &str, path: &str) -> Result<FileStatus, String> {
    let conn = open_existing(db_path, false)?;
    let split = crate::file_handling::split_db_path(path);
    let row: Option<(i64, Option<String>)> = match split {
        None => None,
        Some((parent, name)) => conn
            .query_row(
                "SELECT f.content_state, ff.reason \
               FROM files f \
               LEFT JOIN failed_files ff ON ff.file_id = f.id \
              WHERE f.parent = ?1 AND f.name = ?2",
                params![parent, name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| format!("status_for_path({}): {}", path, e))?,
    };
    let (basic, content, failure_reason) = match row {
        None => (IndexState::NotIndexed, IndexState::NotIndexed, None),
        Some((content, reason)) => (IndexState::Done, IndexState::from(content), reason),
    };
    Ok(FileStatus {
        path: path.to_string(),
        basic,
        content,
        failure_reason,
    })
}

/// Return every file that failed content extraction, newest first.
pub fn list_failed(db_path: &str, limit: Option<u32>) -> Result<Vec<FailedEntry>, String> {
    let conn = open_existing(db_path, false)?;
    let limit_sql = limit.map(|n| format!(" LIMIT {}", n)).unwrap_or_default();
    let sql = format!(
        "SELECT ff.file_id, f.parent, f.name, ff.reason, ff.ts \
         FROM failed_files ff \
         JOIN files f ON f.id = ff.file_id \
         ORDER BY ff.ts DESC{}",
        limit_sql
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("list_failed prepare: {}", e))?;
    let rows = stmt
        .query_map([], |r| {
            let parent: String = r.get(1)?;
            let name: String = r.get(2)?;
            Ok(FailedEntry {
                file_id: r.get(0)?,
                path: format!("{}{}", parent, name),
                reason: r.get(3)?,
                ts: r.get(4)?,
            })
        })
        .map_err(|e| format!("list_failed query: {}", e))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("list_failed row: {}", e))
}

/// Return a rough size breakdown of the database on disk and by table.
pub fn index_size_breakdown(db_path: &str) -> Result<SizeReport, String> {
    let file_size_bytes = std::fs::metadata(db_path).map(|m| m.len()).unwrap_or(0);
    let conn = open_existing(db_path, false)?;
    let count = |table: &str| -> Result<i64, String> {
        conn.query_row(&format!("SELECT COUNT(*) FROM {}", table), [], |r| r.get(0))
            .map_err(|e| format!("count {}: {}", table, e))
    };
    let dt_row_count: i64 = count("documents_text")?;
    // The uncompressed length lives in each zstd frame header (at most 18
    // bytes), so nothing is decompressed.
    let mut stmt = conn
        .prepare("SELECT substr(text_zstd, 1, 18), LENGTH(text_zstd) FROM documents_text")
        .map_err(|e| format!("documents_text size sum prepare: {}", e))?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?)))
        .map_err(|e| format!("documents_text size sum: {}", e))?;
    let (mut dt_raw, mut dt_compressed) = (0i64, 0i64);
    for row in rows {
        let (header, compressed) = row.map_err(|e| format!("documents_text size row: {}", e))?;
        // A frame with no recorded content size contributes nothing.
        dt_raw += crate::db::repo::raw_text_len(&header).unwrap_or(0) as i64;
        dt_compressed += compressed;
    }
    drop(stmt);

    Ok(SizeReport {
        file_size_bytes,
        files_row_count: count("files")?,
        failed_files_row_count: count("failed_files")?,
        searchabletext_row_count: count("searchabletext")?,
        documents_text_row_count: dt_row_count,
        documents_text_raw_bytes: dt_raw,
        documents_text_compressed_bytes: dt_compressed,
    })
}

/// Count pending files: outstanding extraction work, not
/// `files − searchabletext`, which would count never-extractable rows
/// forever. Used by the Baloo compat daemon.
pub fn pending_content_count(db_path: &str) -> Result<i64, String> {
    let conn = open_existing(db_path, false)?;
    conn.query_row(
        "SELECT COUNT(*) FROM files WHERE content_state = ?1",
        rusqlite::params![crate::db::repo::STATE_PENDING],
        |r| r.get(0),
    )
    .map_err(|e| format!("pending_content_count: {}", e))
}

/// Remove a single file from the index; returns whether a row was deleted.
pub fn clear_path(db_path: &str, path: &str) -> Result<bool, String> {
    let mut conn = open_existing(db_path, true)?;
    let tx = conn
        .transaction()
        .map_err(|e| format!("clear_path begin tx: {}", e))?;
    let removed = crate::db::repo::delete_file_by_path(&tx, path)?;
    tx.commit()
        .map_err(|e| format!("clear_path commit: {}", e))?;
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_or_recreate;
    use crate::db::repo::{complete_pending, insert_file, store_pending_text, NewFile};
    use crate::file_handling::ContentOutcome;
    use crate::mime::FileType;
    use crate::testutil::{zstd_of, Scratch};

    /// A `/tmp/` row: a text file awaiting extraction when `text`, else a
    /// binary that is `NA` on arrival.
    fn row(tx: &rusqlite::Transaction<'_>, name: &str, text: bool) -> i64 {
        insert_file(
            tx,
            &NewFile {
                name,
                parent: "/tmp/",
                size: 1,
                mtime: 1,
                mime: text.then_some("text/plain"),
                ftype: if text {
                    FileType::TEXT
                } else {
                    FileType::EMPTY
                },
                hash: None,
                needs_content: text,
            },
        )
        .unwrap()
        .expect("unique path")
    }

    fn seed_fixture(db_path: &str) -> (i64, i64) {
        let mut conn = open_or_recreate(db_path, &Default::default()).unwrap();
        let (a, b) = {
            let tx = conn.transaction().unwrap();
            let a = row(&tx, "a.txt", true);
            store_pending_text(&tx, a, "hello", zstd_of("hello").as_deref()).unwrap();
            // Pending, not NA: only an extraction that ran can fail.
            let b = row(&tx, "b.bin", true);
            let failed = ContentOutcome::Failed("bad extract".into());
            assert!(complete_pending(&tx, b, &failed, None).unwrap());
            tx.commit().unwrap();
            (a, b)
        };
        drop(conn);
        (a, b)
    }

    #[test]
    fn status_for_path_returns_states() {
        let (_dir, p) = Scratch::db("cli");
        let (_a, _b) = seed_fixture(p.to_str().unwrap());

        let st_a = status_for_path(p.to_str().unwrap(), "/tmp/a.txt").unwrap();
        assert_eq!(st_a.basic, IndexState::Done);
        assert_eq!(st_a.content, IndexState::Done);

        let st_b = status_for_path(p.to_str().unwrap(), "/tmp/b.bin").unwrap();
        assert_eq!(st_b.basic, IndexState::Done);
        assert_eq!(st_b.content, IndexState::Failed);
        assert_eq!(st_b.failure_reason.as_deref(), Some("bad extract"));

        let st_missing = status_for_path(p.to_str().unwrap(), "/tmp/never.txt").unwrap();
        assert_eq!(st_missing.basic, IndexState::NotIndexed);
    }

    #[test]
    fn list_failed_returns_failed_rows() {
        let (_dir, p) = Scratch::db("cli");
        let (_a, b) = seed_fixture(p.to_str().unwrap());

        let failed = list_failed(p.to_str().unwrap(), None).unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].file_id, b);
        assert_eq!(failed[0].path, "/tmp/b.bin");
        assert_eq!(failed[0].reason.as_deref(), Some("bad extract"));
    }

    /// A file nothing extracts is settled, not waiting: it must not be
    /// reported as a backlog that never drains.
    #[test]
    fn pending_content_count_counts_only_outstanding_work() {
        let (_dir, p) = Scratch::db("cli");
        let dbp = p.to_str().unwrap();
        let _ = seed_fixture(dbp);
        assert_eq!(pending_content_count(dbp).unwrap(), 0);

        let mut conn = open_or_recreate(dbp, &Default::default()).unwrap();
        {
            let tx = conn.transaction().unwrap();
            // Claimed by an extractor, text not read yet: the backlog.
            row(&tx, "c.txt", true);
            // NA on arrival; must not inflate the figure.
            row(&tx, "d.bin", false);
            tx.commit().unwrap();
        }
        drop(conn);

        assert_eq!(
            pending_content_count(dbp).unwrap(),
            1,
            "only the file awaiting extraction counts"
        );
    }

    #[test]
    fn pending_content_count_on_a_missing_db_is_an_error() {
        let missing = crate::testutil::scratch_dir("cli-missing").join("nope.sqlite");
        assert!(pending_content_count(missing.to_str().unwrap()).is_err());
    }

    #[test]
    fn index_size_breakdown_counts_rows() {
        let (_dir, p) = Scratch::db("cli");
        let _ = seed_fixture(p.to_str().unwrap());

        let r = index_size_breakdown(p.to_str().unwrap()).unwrap();
        assert!(r.file_size_bytes > 0);
        assert_eq!(r.files_row_count, 2);
        assert_eq!(r.failed_files_row_count, 1);
        assert_eq!(r.documents_text_row_count, 1);
        assert_eq!(r.documents_text_raw_bytes, "hello".len() as i64);
        assert!(r.documents_text_compressed_bytes > 0);
    }

    #[test]
    fn documents_text_ratio_reports_savings_on_compressible_prose() {
        // Guards against silently swapping compression for a pass-through.
        let (_dir, p) = Scratch::db("cli");
        let mut conn = open_or_recreate(p.to_str().unwrap(), &Default::default()).unwrap();
        {
            let tx = conn.transaction().unwrap();
            let id = row(&tx, "big.txt", true);
            let prose = "the quick brown fox jumps over the lazy dog. ".repeat(500);
            store_pending_text(&tx, id, &prose, zstd_of(&prose).as_deref()).unwrap();
            tx.commit().unwrap();
        }
        drop(conn);

        let r = index_size_breakdown(p.to_str().unwrap()).unwrap();
        let ratio = r.documents_text_ratio().expect("has rows");
        // Loose bound protects the test from zstd version churn.
        assert!(
            ratio < 0.3,
            "ratio too high: {ratio} raw={} comp={}",
            r.documents_text_raw_bytes,
            r.documents_text_compressed_bytes
        );
    }

    #[test]
    fn clear_path_removes_file_and_returns_true() {
        let (_dir, p) = Scratch::db("cli");
        let _ = seed_fixture(p.to_str().unwrap());

        assert!(clear_path(p.to_str().unwrap(), "/tmp/a.txt").unwrap());
        let st = status_for_path(p.to_str().unwrap(), "/tmp/a.txt").unwrap();
        assert_eq!(st.basic, IndexState::NotIndexed);
        assert!(!clear_path(p.to_str().unwrap(), "/tmp/a.txt").unwrap());
    }

    #[test]
    fn clear_path_on_nondefault_layout_db_removes_only_target() {
        // Must never trigger the owner's schema-mismatch wipe.
        let (_dir, p) = Scratch::db("cli");
        let dbp = p.to_str().unwrap();
        {
            let positions = crate::config::ProcessingConfig {
                compact_text_index: false,
                ..Default::default()
            };
            let mut conn = open_or_recreate(dbp, &positions).unwrap();
            let tx = conn.transaction().unwrap();
            for name in ["a.txt", "b.txt"] {
                row(&tx, name, true);
            }
            tx.commit().unwrap();
        }

        assert!(clear_path(dbp, "/tmp/a.txt").unwrap());
        assert_eq!(
            status_for_path(dbp, "/tmp/b.txt").unwrap().basic,
            IndexState::Done
        );
        assert_eq!(
            status_for_path(dbp, "/tmp/a.txt").unwrap().basic,
            IndexState::NotIndexed
        );
    }
}
