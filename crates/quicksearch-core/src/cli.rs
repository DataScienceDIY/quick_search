//! What an index holds, for `--status`.

use rusqlite::params;

use crate::db::open_existing;
use crate::db::repo::{STATE_DONE, STATE_FAILED, STATE_PENDING};

/// What an index holds, as a status report gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexStatus {
    /// Files the index holds, by name at least.
    pub files: i64,
    /// Of those, the ones whose text is searchable.
    pub with_text: i64,
    /// Files whose text is still to be read.
    pub text_pending: i64,
    /// Files whose text could not be read (the `failed_files` rows).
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Scratch;

    #[test]
    fn a_missing_index_is_an_error_and_is_not_created() {
        let (_dir, path) = Scratch::db("status-missing");
        assert!(index_status(path.to_str().unwrap()).is_err());
        assert!(!path.exists());
    }
}
