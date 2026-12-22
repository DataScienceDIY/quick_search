//! Batched DB writes: the insert/update paths every walk funnels into,
//! stale-row cleanup, and the content pass's scope and writes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use rusqlite::Connection;

use super::*;
use crate::config::Config;
use crate::db::repo;

/// Write one batch of already-prepared records in one transaction, no
/// filesystem I/O: `action` is `Update` for files whose content changed and
/// `Insert` for new ones. Inline text is stored on the row, which both row
/// writers leave pending whenever there is any. `enc` is the run's one
/// encoder (see [`store_extracted`]).
///
/// Writing an inline row as done outright would save the claim's `UPDATE`,
/// but it would be a second way out of pending beside
/// [`repo::complete_pending`], for 0.5–1.1 µs a row: about 0.1% of a cold
/// run's CPU, below `memprobe`'s noise. Measured and rejected.
pub fn process_batch(
    conn: &Connection,
    action: FileIndexAction,
    records: &[OwnedNewFile],
    stop_flag: &Arc<AtomicBool>,
    enc: &mut repo::DocEncoder,
) -> Result<(), String> {
    if records.is_empty() {
        return Ok(());
    }
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("Failed to begin transaction: {}", e))?;

    let mut ordered: Vec<&OwnedNewFile> = records.iter().collect();
    if action == FileIndexAction::Update {
        // Changed files arrive interleaved from the walk's workers, and FTS5
        // flushes its pending index at each write whose rowid is below the
        // last one's. A failed lookup only loses its place: the update itself
        // reports it. Measured with the run's delete-merging held off, too
        // (`RunCx::tombstones_held`): `indexprobe touch` then `warm`, a quarter
        // of 20k source files changed, 3.9 → 2.5 s of CPU, 239 → 186 MiB written.
        ordered.sort_by_cached_key(|rec| {
            let stored = repo::id_and_state_for_path(&tx, rec.path());
            stored.ok().flatten().map_or(i64::MAX, |(id, _)| id)
        });
    }
    for rec in ordered {
        if stop_flag.load(Ordering::Relaxed) {
            return Ok(());
        }
        let file = rec.as_new_file();
        let mut id = None;
        if action == FileIndexAction::Update {
            id = repo::update_file_basic(&tx, &file).map_err(|e| {
                format!(
                    "Failed to update file record + clear stale content for {}: {}",
                    rec.path(),
                    e
                )
            })?;
            // No row matched: dropping the update would leave the mtime stale
            // and the file re-hashed on every run forever.
            if id.is_none() {
                crate::log_warn!(
                    "no indexed row matched {} during update; inserting instead",
                    rec.path()
                );
            }
        }
        if id.is_none() {
            id = repo::insert_file(&tx, &file)
                .map_err(|e| format!("Failed to insert file record: {}", e))?;
        }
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
/// Each chunk resolves `(id, content_state)` inside the transaction that
/// deletes the rows and hands [`repo::delete_ids`] the `STATE_DONE` subset as
/// `with_postings`: a row missing from it would leave its posting behind.
///
/// Not worth folding the lookup into the delete (`DELETE … RETURNING` per
/// path): the lookups are 35–52 ms of 1.4–1.5 s over the 40k paths above,
/// where the commit, FTS5 writing its tombstones, is 1.0–1.2 s.
pub fn cleanup_stale_index_entries(
    conn: &Connection,
    stale_paths: &[String],
    stop_flag: &Arc<AtomicBool>,
    config: &Config,
) -> Result<usize, String> {
    if stale_paths.is_empty() {
        return Ok(0);
    }
    let chunk = config.processing.batch();
    let mut deleted_count = 0usize;

    fts_begin_tombstone_burst(conn);

    let mut ids: Vec<i64> = Vec::new();
    let mut with_postings: Vec<i64> = Vec::new();
    for batch in stale_paths.chunks(chunk) {
        if stop_flag.load(Ordering::Relaxed) {
            return Ok(deleted_count);
        }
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
        fts_end_tombstone_burst(conn);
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

/// Write already-extracted rows until `deadline`, in one transaction. FTS5
/// tokenization happens here: the writer thread's dominant cost. A turn
/// overruns the deadline by at most one document; at least one row is always
/// consumed unless the run is stopped, so a caller looping on this cannot
/// spin. A write error rolls back the turn and is returned; its rows stay
/// pending. A row whose text fails to compress is logged and consumed
/// unwritten; it stays pending for the next run.
///
/// `enc` is the run's one encoder, compressing each body as its row is
/// written: a zstd context per call is wasted CPU (`benches/index.rs`,
/// `zstd_encode`). Measured and rejected: compressing each 32-row chunk into
/// an arena first (more bytes written and a higher peak, for the same CPU),
/// and compressing on the workers that extract the text (3–4% off the
/// writer's CPU, 12% on tiny files, for more CPU and memory in all).
pub fn store_extracted(
    conn: &Connection,
    rows: &[crate::content::ExtractedRow],
    stop_flag: &Arc<AtomicBool>,
    deadline: std::time::Instant,
    enc: &mut repo::DocEncoder,
) -> Result<Stored, String> {
    let mut done = Stored::default();
    if stop_flag.load(Ordering::Relaxed) {
        return Ok(done);
    }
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
    conn: &Connection,
    range: &RootRange,
    config: &Config,
) -> Result<ExtractScope, String> {
    mark_oversize_pending_na(conn, range, config)?;
    count_extract_scope(conn, range, config)
}
