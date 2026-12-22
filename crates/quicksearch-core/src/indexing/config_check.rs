//! Reconciling an index with a configuration edited since its last run.

use rusqlite::Connection;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::config::Config;
use crate::db;

use super::*;

impl IndexingService {
    /// Bring the index into line with `config` before a run walks anything.
    /// Runs in slices, so the stop flag is read between statements and
    /// `interrupt` reaches the one in flight. Returns the roots to stamp:
    /// `roots`, plus every recorded root while one of them is offline (see
    /// [`crate::scope::hold_offline_roots`]), so the record keeps an offline
    /// root's canonical spelling. `None` if cut short, when nothing may be
    /// recorded as reconciled.
    pub(super) fn reconcile_stored_config(
        status: &Arc<Mutex<IndexingStatus>>,
        interrupt: &db::InterruptSlot,
        conn: &mut Connection,
        config: &Config,
        roots: &[String],
        stop_flag: &Arc<AtomicBool>,
    ) -> Result<Option<Vec<String>>, String> {
        let mut current = config.clone();
        current.paths.indexing_paths = roots.to_vec();
        crate::scope::hold_offline_roots(conn, &mut current)?;
        let effective: Vec<String> = current.normalized_indexing_paths().into_iter().collect();

        let stored = crate::scope::stored_config(conn, &current)?;
        let work = crate::config::diff_actions(&stored, &current).work;
        if !work.touches_index() {
            return Ok(Some(effective));
        }
        crate::log_info!(
            "configuration changed since the last run: reconciling the index ({})",
            work.summary()
        );
        let mut cursor = crate::scope::WorkCursor::new(work, &current)?;
        let interrupted = |cursor: &crate::scope::WorkCursor| {
            crate::log_info!(
                "configuration reconcile interrupted after {} index entries; \
                 the next run starts it again",
                cursor.progress().examined
            );
            None
        };
        while !cursor.done() {
            if stop_flag.load(Ordering::Relaxed) {
                return Ok(interrupted(&cursor));
            }
            let outcome = {
                // Armed per slice, so the handle names only this scan's statement.
                let _armed = db::InterruptGuard::arm(interrupt, conn);
                crate::scope::advance(
                    conn,
                    &current,
                    &mut cursor,
                    Instant::now() + crate::scope::SLICE,
                    stop_flag,
                )
            };
            if let Err(e) = outcome {
                // An interrupted statement fails like any other; ask the flag, not the message.
                if stop_flag.load(Ordering::Relaxed) {
                    return Ok(interrupted(&cursor));
                }
                return Err(e);
            }
            Self::set_prep_step(status, PrepStep::Reconciling(cursor.progress()));
        }
        if cursor.deleted > 0 || cursor.recontented > 0 {
            crate::log_info!(
                "configuration changed since the last run: {} index entries removed, \
                 {} re-examined for text extraction",
                cursor.deleted,
                cursor.recontented
            );
        }
        Ok(Some(effective))
    }
}
