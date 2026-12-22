//! Batched DB writes: the insert/update paths every walk funnels into,
//! stale-row cleanup, and the extraction cursor/scope bookkeeping.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rusqlite::Connection;

use super::*;
use crate::config::Config;
use crate::db::repo;

/// Write one batch of prepared records in one transaction through
/// `write_row`, storing any inline text on the row, which both row writers
/// leave pending. `enc` is the run's one encoder (see [`store_extracted`]).
///
/// Writing an inline row as done outright would save the claim's `UPDATE`,
/// but it would be a second way out of pending beside
/// [`repo::complete_pending`], for 0.5–1.1 µs a row: about 0.1% of a cold
/// run's CPU, below `memprobe`'s noise. Measured and rejected.
fn write_prepared_records(
    conn_mutex: &Arc<Mutex<Connection>>,
    records: &[OwnedNewFile],
    stop_flag: &Arc<AtomicBool>,
    enc: &mut repo::DocEncoder,
    write_row: impl Fn(&rusqlite::Transaction<'_>, &OwnedNewFile) -> Result<Option<i64>, String>,
) -> Result<(), String> {
    let conn = crate::lock_ok(conn_mutex);
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("Failed to begin transaction: {}", e))?;

    for rec in records {
        if stop_flag.load(Ordering::Relaxed) {
            return Ok(());
        }
        let id = write_row(&tx, rec)?;
        if let (Some(id), Some(text)) = (id, rec.inline_text.as_deref()) {
            match enc.body(text) {
                Ok(zstd) => {
                    repo::store_pending_text(&tx, id, text, zstd)?;
                }
                Err(e) => crate::log_warn!("compress text for {}: {}", rec.path(), e),
            }
        }
    }

    tx.commit()
        .map_err(|e| format!("Failed to commit transaction: {}", e))
}

/// Write one batch of already-prepared records for files whose content
/// changed. No filesystem I/O; records carrying inline text are stored
/// complete here, the rest stay pending.
pub fn process_batch_updates(
    conn_mutex: &Arc<Mutex<Connection>>,
    files_to_update: &[OwnedNewFile],
    stop_flag: &Arc<AtomicBool>,
    enc: &mut repo::DocEncoder,
) -> Result<(), String> {
    if files_to_update.is_empty() {
        return Ok(());
    }

    // The row leaves this closure pending whenever it carries inline text:
    // `update_file_basic` cleared a DONE row's content and reset its state
    // in this same transaction, and the insert fallback created it pending.
    write_prepared_records(conn_mutex, files_to_update, stop_flag, enc, |tx, rec| {
        let updated = repo::update_file_basic(tx, &rec.as_new_file()).map_err(|e| {
            format!(
                "Failed to update file record + clear stale content for {}: {}",
                rec.path(),
                e
            )
        })?;

        // No row matched: dropping the update would leave the mtime stale
        // and the file re-hashed on every run forever.
        match updated {
            None => {
                crate::log_warn!(
                    "no indexed row matched {} during update; inserting instead",
                    rec.path()
                );
                repo::insert_file(tx, &rec.as_new_file())
                    .map_err(|e| format!("Failed to insert file record: {}", e))
            }
            some => Ok(some),
        }
    })
}

/// Write one batch of already-prepared records for newly discovered files.
pub fn process_batch_inserts(
    conn_mutex: &Arc<Mutex<Connection>>,
    files_to_insert: &[OwnedNewFile],
    stop_flag: &Arc<AtomicBool>,
    enc: &mut repo::DocEncoder,
) -> Result<(), String> {
    if files_to_insert.is_empty() {
        return Ok(());
    }

    // `insert_file` returned `Some` only by creating the row, pending when it
    // needs content, so it cannot carry content from anywhere.
    write_prepared_records(conn_mutex, files_to_insert, stop_flag, enc, |tx, rec| {
        repo::insert_file(tx, &rec.as_new_file())
            .map_err(|e| format!("Failed to insert file record: {}", e))
    })
}

/// Delete the rows a completed run found no file behind; returns how many
/// went. A chunk either commits whole or is not begun, so a stop cannot leave
/// the index half-reconciled.
///
/// FTS5's delete-merging is held off for the whole pass
/// ([`fts_begin_tombstone_burst`]). A stop mid-pass returns without restoring
/// it; the next run's [`fts_begin_bulk_write`] puts the threshold back.
/// `examples/pruneprobe.rs`'s stale table (200k-row index, 40k stale paths,
/// 1 in 7 holding a posting): 532 ms plain / 1,226 ms keyed, against 794 /
/// 1,627 deleting path by path without the burst. The gain is smaller than
/// the reconcile's because only a seventh of the doomed rows hold a posting.
///
/// Each chunk resolves `(id, content_state)` inside its own transaction and
/// hands [`repo::delete_ids`] the `STATE_DONE` subset as `with_postings`.
/// Extraction may still be running (its writes serialize on this connection
/// mutex), so between chunks a doomed row can flip PENDING→DONE; resolved any
/// earlier, its posting would outlive the row.
///
/// Not worth folding the lookup into the delete (`DELETE … RETURNING` per
/// path): the lookups are 35–52 ms of 1.4–1.5 s over the 40k paths above,
/// where the commit, FTS5 writing its tombstones, is 1.0–1.2 s.
pub fn cleanup_stale_index_entries(
    conn_mutex: &Arc<Mutex<Connection>>,
    stale_paths: &[String],
    stop_flag: &Arc<AtomicBool>,
    config: &Config,
) -> Result<usize, String> {
    if stale_paths.is_empty() {
        return Ok(0);
    }
    let chunk = config.processing.batch();
    let mut deleted_count = 0usize;

    {
        let conn = crate::lock_ok(conn_mutex);
        fts_begin_tombstone_burst(&conn);
    }

    let mut ids: Vec<i64> = Vec::new();
    let mut with_postings: Vec<i64> = Vec::new();
    for batch in stale_paths.chunks(chunk) {
        if stop_flag.load(Ordering::Relaxed) {
            return Ok(deleted_count);
        }
        let conn = crate::lock_ok(conn_mutex);
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| format!("Failed to begin stale cleanup transaction: {}", e))?;
        ids.clear();
        with_postings.clear();
        for path in batch {
            if let Some((id, state)) = repo::id_and_state_for_path(&tx, path)
                .map_err(|e| format!("Failed to resolve stale index entry: {}", e))?
            {
                ids.push(id);
                if state == repo::STATE_DONE {
                    with_postings.push(id);
                }
            }
        }
        deleted_count += repo::delete_ids(&tx, &ids, &with_postings)?;
        tx.commit()
            .map_err(|e| format!("Failed to commit stale cleanup transaction: {}", e))?;
    }

    if !stop_flag.load(Ordering::Relaxed) {
        let conn = crate::lock_ok(conn_mutex);
        fts_end_tombstone_burst(&conn);
    }

    Ok(deleted_count)
}

/// Everything stored beneath one directory: the half-open range
/// `[dir + SEP, dir + (SEP + 1))` over `files.parent`. It covers `dir`'s own
/// files because every stored parent ends in a separator (see
/// `dir_to_db_parent`).
///
/// The separator must be the platform's own: the successor of `/` is `'0'`
/// while the successor of `\` is `']'`, so the Unix pair on Windows yields a
/// `hi` every stored parent sorts above, silently disabling content
/// extraction and the vanished-directory sweep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootRange {
    pub lo: String,
    pub hi: String,
}

impl RootRange {
    /// The range covering everything under `root`.
    pub fn for_root(root: &str) -> RootRange {
        const SEP: char = std::path::MAIN_SEPARATOR;
        // `/` and the platform separator are trimmed; on Unix `\` is a name
        // byte (see `dir_to_db_parent`), and trimming it would bracket the
        // file `notes\`'s sibling directory `notes/`.
        let base = trim_trailing_separators(root);
        let next = char::from_u32(SEP as u32 + 1).expect("separator successor is a valid char");
        RootRange {
            lo: format!("{}{}", base, SEP),
            hi: format!("{}{}", base, next),
        }
    }
}

/// Keyset cursor over a [`RootRange`]'s rows in `files.id` order: the content
/// pass pages through pending rows after `last_id`.
#[derive(Debug, Clone)]
pub struct ExtractCursor {
    pub range: RootRange,
    pub last_id: i64,
}

impl ExtractCursor {
    /// Cursor at the start of everything under `root`.
    pub fn for_root(root: &str) -> ExtractCursor {
        ExtractCursor {
            range: RootRange::for_root(root),
            last_id: 0,
        }
    }
}

/// What a root's extraction scope holds. Both halves count only files an
/// extractor claims, so their sum is a denominator for the *work*, not for
/// every file under the root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtractScope {
    pub pending: usize,
    pub already_done: usize,
}

pub(crate) fn max_text_file_size(config: &Config) -> i64 {
    i64::try_from(config.processing.maximum_text_file_size).unwrap_or(i64::MAX)
}

/// Flip a root's oversize pending rows to NA. Idempotent. Covers what
/// walk-time decisions cannot: a `maximum_text_file_size` *lowered* between
/// runs, and rows left pending by an older build.
///
/// `INDEXED BY`: the planner's choice fetches every table row in the range on
/// the writer thread, and the partial index measured faster in every shape,
/// so this cannot be left to statistics.
pub fn mark_oversize_pending_na(
    conn: &Connection,
    range: &RootRange,
    config: &Config,
) -> Result<(), String> {
    conn.execute(
        "UPDATE files INDEXED BY idx_files_content_pending SET content_state = 3 \
         WHERE content_state = 0 AND size > ?1 AND parent >= ?2 AND parent < ?3",
        rusqlite::params![max_text_file_size(config), range.lo, range.hi],
    )
    .map_err(|e| format!("mark oversize files NA: {}", e))?;
    Ok(())
}

/// Count what a root's range holds, in one range scan. The content pass runs
/// it on its own read connection, never the writer's: on a large root it
/// takes seconds, and seconds of writer time stalls every other root's walk.
pub fn count_extract_scope(
    conn: &Connection,
    range: &RootRange,
    config: &Config,
) -> Result<ExtractScope, String> {
    let (pending, already_done): (i64, i64) = conn
        .query_row(
            "SELECT COALESCE(SUM(content_state = 0 AND size <= ?1), 0), \
                    COALESCE(SUM(content_state = 1), 0) \
             FROM files WHERE parent >= ?2 AND parent < ?3",
            rusqlite::params![max_text_file_size(config), range.lo, range.hi],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| format!("Failed to count text files: {}", e))?;
    Ok(ExtractScope {
        pending: pending.max(0) as usize,
        already_done: already_done.max(0) as usize,
    })
}

/// What one [`store_extracted`] call did with the rows it was handed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Stored {
    /// Rows the caller must now drop from its buffer, written or not.
    pub consumed: usize,
    /// Rows whose write succeeded, so whose `content_state` moved; a row
    /// no longer pending by the time it is written is consumed, not written.
    pub written: usize,
    /// Of those written, the rows stored with text.
    pub with_text: usize,
    /// Of those written, the rows stored as failed: their places in the rows
    /// handed in, for the caller to say why.
    pub failed: Vec<usize>,
}

/// Write already-extracted rows, all that runs with the connection held,
/// until `deadline`, in one transaction. FTS5 tokenization happens here: the
/// writer thread's dominant cost. A turn overruns the deadline by at most one
/// document; at least one row is always consumed unless the run is stopped,
/// so a caller looping on this cannot spin. A write error rolls back the
/// turn and is returned; its rows stay pending. A row whose text fails to
/// compress is logged and consumed unwritten; it stays pending for the next
/// run.
///
/// `enc` is the run's one encoder, compressing each body as its row is
/// written: a zstd context per call is wasted CPU (`benches/index.rs`,
/// `zstd_encode`), and nothing else takes the connection during a run but
/// `stop_indexing`'s checkpoint, so compressing outside the lock bought
/// nothing. Measured against compressing each 32-row chunk into an arena
/// first and committing per chunk (`memprobe cold`): bytes written 855 → 825
/// MiB on the cargo registry (41k files) and 2.88 → 2.81 GB on `/usr` (373k),
/// peak RSS 180–200 → 174–176 MiB, CPU within noise.
pub fn store_extracted(
    conn_mutex: &Arc<Mutex<Connection>>,
    rows: &[crate::content::ExtractedRow],
    stop_flag: &Arc<AtomicBool>,
    deadline: std::time::Instant,
    enc: &mut repo::DocEncoder,
) -> Result<Stored, String> {
    let mut done = Stored::default();
    if stop_flag.load(Ordering::Relaxed) {
        return Ok(done);
    }
    let conn = crate::lock_ok(conn_mutex);
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("Failed to begin transaction: {}", e))?;
    for (i, row) in rows.iter().enumerate() {
        // Counted before anything can skip it: a failed row still leaves.
        done.consumed += 1;
        let body = crate::file_handling::outcome_body(&row.outcome).map(|text| enc.body(text));
        match body.transpose() {
            Err(e) => crate::log_warn!("compress text for {}: {}", row.path(), e),
            Ok(zstd) => {
                match repo::complete_pending(&tx, row.file_id, &row.outcome, zstd.flatten()) {
                    Ok(true) => {
                        done.written += 1;
                        match row.outcome {
                            ContentOutcome::Done { .. } => done.with_text += 1,
                            ContentOutcome::Failed(_) => done.failed.push(i),
                            ContentOutcome::NotApplicable | ContentOutcome::Cancelled => {}
                        }
                    }
                    // No longer pending: stored or deleted since it was paged.
                    Ok(false) => {}
                    // Every write starts with its claim: committed past an
                    // error, the claim would stand without the rest of the row.
                    Err(e) => return Err(format!("content indexing for {}: {}", row.path(), e)),
                }
            }
        }
        if stop_flag.load(Ordering::Relaxed) || std::time::Instant::now() >= deadline {
            break;
        }
    }
    tx.commit()
        .map_err(|e| format!("Failed to commit transaction: {}", e))?;
    Ok(done)
}

/// The writer's oversize sweep, then the content pass's count, on one
/// connection: the extraction scope as a run sees it.
#[cfg(test)]
pub(crate) fn extract_scope_prepare(
    conn_mutex: &Arc<Mutex<Connection>>,
    range: &RootRange,
    config: &Config,
) -> Result<ExtractScope, String> {
    let conn = crate::lock_ok(conn_mutex);
    mark_oversize_pending_na(&conn, range, config)?;
    count_extract_scope(&conn, range, config)
}
