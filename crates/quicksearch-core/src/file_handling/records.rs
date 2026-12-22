//! Building one file's index record: classification against stored rows,
//! hashing, MIME sniffing, and the inline-content decision.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::time::UNIX_EPOCH;

use rusqlite::Connection;
use sha2::{Digest, Sha256};

use super::*;
use crate::config::Config;
use crate::db::repo::{self, NewFile};
use crate::extract::{self, Scratch};
use crate::mime::{guess_mime_from_head, mime_to_type, FileType};

/// One directory's indexed files, as `name -> stamp`.
pub type DirRows = HashMap<String, Stamp>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileIndexAction {
    Skip,
    Update,
    Insert,
}

/// What [`classify`] compares: a file's whole-second mtime, its size, and
/// whether its head was hashed. Sub-second times are not stored; DESIGN.md
/// lists that under its deliberate omissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    pub mtime: u64,
    pub size: u64,
    /// For a row, whether it was stored with a hash: `false` only for a
    /// dehydrated cloud file, indexed unread. For a file on disk, whether it
    /// can be hashed without recalling it.
    pub hashed: bool,
}

impl Stamp {
    /// What a `stat` says about the file now.
    pub fn of(meta: &std::fs::Metadata) -> Stamp {
        Stamp {
            mtime: mtime_secs(meta),
            size: meta.len(),
            hashed: !crate::platform::is_cloud_placeholder(meta),
        }
    }

    /// What a prepared record describes: the file as it was opened.
    pub fn of_record(rec: &OwnedNewFile) -> Stamp {
        Stamp {
            mtime: rec.mtime,
            size: rec.size,
            hashed: rec.hash.is_some(),
        }
    }
}

/// Decide what Phase 1 should do with a file: `stored` is its row's stamp,
/// `None` when it has no row, and `seen` the disk's. Unchanged means the same
/// mtime and size and no hash still owed: a row stored unhashed is read again
/// once its file can be hashed, while a hashed row whose file has since
/// dehydrated stays as it is.
pub fn classify(stored: Option<Stamp>, seen: Stamp) -> FileIndexAction {
    match stored {
        None => FileIndexAction::Insert,
        Some(row)
            if row.mtime == seen.mtime && row.size == seen.size && (row.hashed || !seen.hashed) =>
        {
            FileIndexAction::Skip
        }
        Some(_) => FileIndexAction::Update,
    }
}

/// Truncate in place to at most `max_bytes`, backing up to a UTF-8 char
/// boundary, and give back the capacity: the text goes on to wait in the
/// content pass's queues, where a 40 MiB log truncated without the shrink
/// would still hold 40 MiB per queued row.
pub(crate) fn safe_truncate(s: &mut String, max_bytes: usize) {
    if s.len() > max_bytes {
        s.truncate(s.floor_char_boundary(max_bytes));
        s.shrink_to_fit();
    }
}

/// A file's modified time in whole seconds, the unit `files.mtime` stores and
/// [`classify`] compares. A time before 1970, or none at all (a zero
/// `FILETIME`), clamps to 0: such a file is still indexed, though a change
/// between two pre-1970 times shows only if the size moves too.
pub(crate) fn mtime_secs(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

/// The first half of a SHA-256 digest: chance never makes two of 128 bits
/// meet, and the `files` row and its hash index each hold one. Inline rather
/// than a `Vec`, so hashing allocates nothing per file.
pub type FileHash = [u8; 16];

/// Identify a file by `sha256(size || first hash_length bytes)`, leaving the
/// head bytes in `head` for MIME sniffing. Head only, for indexing speed: the
/// walk reads these bytes anyway. The cost is a collision class: same-size
/// files with identical heads hash alike, 3.44% of 86k real files at 8 KiB
/// (`examples/hashprobe.rs` measures it). The Duplicates tab's tail check
/// ([`crate::search::split_by_tail`]) brings that to 0.10%, and
/// `crate::verify` is the byte-exact way out.
///
/// Returned with the opened handle's metadata, which is where the hashed size
/// comes from: a record built from it describes the file that was read, not
/// the one an earlier `stat` saw.
///
/// `head` is the caller's buffer, reused file after file; it is resized to
/// the bytes actually read and its previous contents are discarded.
pub fn get_file_hash(
    path: &Path,
    hash_length: usize,
    head: &mut Vec<u8>,
) -> Result<(FileHash, std::fs::Metadata), std::io::Error> {
    // The caller's `is_file()` came from a `stat` taken before this open; a
    // FIFO renamed over the name in between would block this walk worker
    // forever and park the pool behind it. See `platform::open_regular_file`,
    // whose `fstat` also answers for the size; and no link is followed
    // (`platform::open_indexed_file`).
    let (mut f, meta): (File, _) = crate::platform::open_indexed_file(path)?;
    let size = meta.len();
    head.clear();
    head.resize(size.min(hash_length as u64) as usize, 0);
    f.read_exact(head)?;

    let mut hasher = Sha256::new();
    hasher.update(size.to_le_bytes());
    hasher.update(&*head);
    let digest: [u8; 32] = hasher.finalize().into();
    Ok((
        *digest.first_chunk().expect("shorter than the digest"),
        meta,
    ))
}

/// Run the FTS5 special command `cmd` with `value`. Best-effort: failure is
/// logged, and an index without the setting is still correct.
fn fts_command(conn: &Connection, cmd: &str, value: i64) {
    if let Err(e) = conn.execute(
        &format!("INSERT INTO searchabletext(searchabletext, rank) VALUES('{cmd}', ?1)"),
        [value],
    ) {
        crate::log_warn!("FTS {} failed (non-fatal): {}", cmd, e);
    }
}

/// FTS5's automerge threshold (2..=16). 16 measured ~19% faster cold indexing
/// and a third fewer bytes written for no search cost; don't retune casually.
const WRITE_AUTOMERGE: u8 = 16;

/// FTS5's crisis-merge threshold (its default is 16). 32 measured a 13%
/// smaller, more build-stable index for no cost; 64 measured identically.
const WRITE_CRISISMERGE: u8 = 32;

/// FTS5's default `deletemerge`: the tombstone percentage at which a level is
/// rewritten, the dominant cost of bulk content removal. `0` disables
/// delete-merging, even for an explicit `'merge'`, so only
/// [`fts_begin_tombstone_burst`] sets it, always paired with a restore.
pub const FTS_DELETEMERGE: u8 = 10;

/// Stop FTS5 reclaiming tombstones while a pass creates them, for a caller
/// about to delete many postings at once; it calls [`fts_end_tombstone_burst`]
/// when done.
///
/// Every contentless delete counts toward the write counter that drives
/// `fts5IndexAutomerge`, and once a level passes [`FTS_DELETEMERGE`],
/// `fts5IndexFindDeleteMerge` rewrites the whole level, inline with the scan
/// and again as the deletes go on: the pass keeps rebuilding the index. Of 40k
/// rows, 7,273 losing their content (`examples/contentprobe.rs`), a pass took
/// 141 ms instead of 891 with this, and 211 instead of 1,576 on a keyed index,
/// which pays for every page twice. The gain grows with the index, as the
/// rewritten levels do.
///
/// Measured and not adopted: sorting each page's ids into rowid order before
/// deleting moved nothing, because FTS5 picks a tombstone page by hashing the
/// rowid.
///
/// The pairing is load-bearing: `deletemerge` persists in FTS5's `%_config`
/// shadow table, so a value left at `0` outlives the process and no later
/// `'merge'` would reclaim a tombstone. [`fts_end_tombstone_burst`] restores
/// it, and [`fts_begin_bulk_write`] sets it unconditionally, so the next
/// indexing run repairs a crash between the two.
pub fn fts_begin_tombstone_burst(conn: &Connection) {
    fts_command(conn, "deletemerge", 0);
}

/// Rounds of [`fts_finalize_after_text_indexing`] a burst may spend
/// consolidating before leaving the rest to the next run. The measured corpus
/// needed three; the cap only keeps a pathological index from holding the
/// calling thread indefinitely.
const BURST_MERGE_ROUNDS: u32 = 8;

/// Restore delete-merging, then merge to quiescence; the mirror of
/// [`fts_begin_tombstone_burst`]. The threshold goes back first, since the
/// merge reclaims nothing at `0`, and even with nothing to merge, since a `0`
/// would outlive the process.
///
/// Unlike [`fts_finalize_after_text_indexing`]'s single merge, which the next
/// run finishes, this merges until nothing changes: a burst leaves a backlog
/// several times larger than a run without one (`%_data` 4,931 rows against
/// 1,886), and the pass that built it should pay for it, not later searches.
/// It costs 77 ms plain and 162 ms keyed against the ~750 ms and ~1,450 ms the
/// burst saved. Quiescence is read off FTS5's structure record, which a merge
/// rewrites only when it changed something; `sqlite3_changes()` after a
/// `'merge'` stays non-zero forever (`examples/pruneprobe.rs`).
pub fn fts_end_tombstone_burst(conn: &Connection) {
    fts_command(conn, "deletemerge", FTS_DELETEMERGE.into());
    let mut last = fts_structure(conn);
    for _ in 0..BURST_MERGE_ROUNDS {
        fts_finalize_after_text_indexing(conn);
        let now = fts_structure(conn);
        if now == last {
            return;
        }
        last = now;
    }
}

/// FTS5's structure record (row 10 of `%_data`): every level and segment of
/// the full-text index. One row, where counting `%_data` would read the whole
/// index. `None` if it cannot be read, which stops
/// [`fts_end_tombstone_burst`]'s loop rather than spinning it.
fn fts_structure(conn: &Connection) -> Option<Vec<u8>> {
    let sql = "SELECT block FROM searchabletext_data WHERE id = 10";
    conn.query_row(sql, [], |r| r.get(0)).ok()
}

/// Apply the write-side FTS5 settings before a run starts writing. These set
/// parameters and merge nothing (the merge is
/// [`fts_finalize_after_text_indexing`]); `automerge` in particular must be
/// set before the bulk load, since set at the end of a run it affects nothing.
///
/// `pgsz` is not a per-run setting: it must suit the page size and reserve,
/// so schema creation sets it once ([`crate::db::schema::fts_pgsz_for`]).
///
/// Nor is `hashsize` raised from its 1 MiB: 4 MiB measured 8% less CPU and 12%
/// less log (`indexprobe cold`, 20k source files), but an index 8% larger, whose
/// content searches ran 3–20% slower (`searchtime`).
///
/// `deletemerge` is set even though this never lowers it: it gives an index
/// whose tombstone burst a stop or a crash cut short its reclamation back
/// (see [`fts_begin_tombstone_burst`]).
pub fn fts_begin_bulk_write(conn: &Connection) {
    fts_command(conn, "automerge", WRITE_AUTOMERGE.into());
    fts_command(conn, "deletemerge", FTS_DELETEMERGE.into());
    fts_command(conn, "crisismerge", WRITE_CRISISMERGE.into());
}

/// Output leaf pages [`fts_finalize_after_text_indexing`] may write: FTS5's own
/// `FTS5_OPT_WORK_UNIT`, unswept, unlike the constants above. It is tested only
/// at a term boundary, so one term with a very long doclist writes past it.
const FINALIZE_MERGE_PAGES: i64 = 1000;

/// Merge FTS5 segments once a run has finished writing, reclaiming the
/// tombstones a `contentless_delete` table accumulates. Best-effort; an
/// unconsolidated index is still correct.
///
/// The sign of the argument picks the algorithm (`sqlite3Fts5IndexMerge`):
///
/// - Positive `N`: ordinary consolidation. Merges any level holding at least
///   `usermerge` segments (FTS5's default 4; we set `automerge` and
///   `crisismerge`, never `usermerge`), for up to `N` output leaf pages.
/// - Negative `N`: `fts5IndexOptimizeStruct` with `nMin` forced to 1, i.e.
///   `'optimize'`, hoisting every segment into one level at `|N|` pages per
///   call. It must be looped until `changes() == 0`; called once, it leaves
///   the structure permanently mid-optimize, persisted in `%_data`.
///
/// So this takes the positive form. Tombstone reclamation still happens:
/// `fts5IndexMerge` falls through to `fts5IndexFindDeleteMerge` when no level
/// has `nMin` segments, and that path keys off `deletemerge` whatever the sign.
pub fn fts_finalize_after_text_indexing(conn: &Connection) {
    fts_command(conn, "merge", FINALIZE_MERGE_PAGES);
}

/// An owned, fully-derived file record, produced by [`prepare_file_record`].
#[derive(Debug, Clone)]
pub struct OwnedNewFile {
    /// Parent and name in one buffer; the parent ends in the platform
    /// separator. One allocation rather than two: `indexprobe cold`, 100k
    /// files, 7.2 → 6.2 allocations per file.
    pub path: repo::RowPath,
    pub size: u64,
    pub mtime: u64,
    /// Borrowed from the static tables [`guess_mime_from_head`] answers from.
    pub mime: Option<&'static str>,
    pub ftype: FileType,
    /// `None` only for a dehydrated cloud placeholder. Stored as SQL NULL,
    /// which keeps such files out of duplicate detection: an empty or zero
    /// hash would make every one of them look identical.
    pub hash: Option<FileHash>,
    /// Text extracted from the head bytes during the walk, for files small
    /// enough that the head *was* the whole file. `Some` means the content
    /// pass never has to open this file; `None` leaves it pending.
    pub inline_text: Option<String>,
    /// `false` means the row is born `STATE_NA`.
    pub needs_content: bool,
}

impl OwnedNewFile {
    pub fn path(&self) -> &str {
        self.path.as_str()
    }

    pub fn as_new_file(&self) -> NewFile<'_> {
        NewFile {
            name: self.path.name(),
            parent: self.path.parent(),
            size: self.size,
            mtime: self.mtime,
            mime: self.mime,
            ftype: self.ftype,
            hash: self.hash.as_ref().map(|h| &h[..]),
            needs_content: self.needs_content,
        }
    }
}

/// "Cannot hash" warnings allowed per run before only the count is kept.
static HASH_FAILURES: crate::log::Throttle = crate::log::Throttle::new(20);

/// Arm the per-run warning throttles, at the start of an indexing run.
pub fn reset_run_warnings() {
    HASH_FAILURES.reset();
}

/// How many files could not be hashed this run, and how many went unlogged.
pub fn hash_failure_counts() -> (u64, u64) {
    (HASH_FAILURES.seen(), HASH_FAILURES.suppressed())
}

/// Build the `files` row for one on-disk file. Returns `None` for anything
/// that isn't a readable regular file.
///
/// `meta` is the caller's `stat`, which decides only whether to open the
/// file: the row's size and mtime come from the opened handle, so its stamp
/// is the one its hash was read under. A dehydrated cloud file, which is
/// never opened, is the exception.
///
/// `path` must be canonical, in stored spelling, and must still name the file
/// once parsed back into a [`Path`], since this opens it by that string; a
/// lossy spelling does not qualify (see `path_to_db_string`). `scratch` holds
/// the head buffer this reads into, reused across every file a walk worker
/// handles.
pub fn prepare_file_record(
    path: &str,
    meta: &std::fs::Metadata,
    config: &Config,
    scratch: &mut Scratch,
) -> Option<OwnedNewFile> {
    if !meta.is_file() {
        return None;
    }

    // A dehydrated cloud file is indexed from the caller's `stat` alone:
    // opening it, let alone reading a byte, could recall the whole file. Its
    // row is born NA, but other routes can make it pending again, so the
    // content pass (`decide_content`) and the live view re-check.
    let dehydrated = crate::platform::is_cloud_placeholder(meta);

    let (size, mtime, hash) = if dehydrated {
        // No head either: an empty buffer sniffs to the extension's answer,
        // which is all a placeholder can be classified by.
        scratch.head_buffer().clear();
        (meta.len(), mtime_secs(meta), None)
    } else {
        match get_file_hash(
            Path::new(path),
            config.processing.hash_length,
            scratch.head_buffer(),
        ) {
            Ok((hash, opened)) => (opened.len(), mtime_secs(&opened), Some(hash)),
            Err(e) => {
                // Throttled: on Windows a file another process holds open
                // fails here as a matter of course.
                if HASH_FAILURES.allow() {
                    crate::log_warn!("Skipping file (cannot hash) {}: {}", path, e);
                }
                return None;
            }
        }
    };

    let (parent, name) = split_db_path(path)?;
    let row_path = repo::RowPath::new(parent, name);
    let head = scratch.head();
    let mime = guess_mime_from_head(Path::new(path), head);
    let ftype = mime.map(mime_to_type).unwrap_or(FileType::EMPTY);

    let needs_content = !dehydrated
        && size <= config.processing.maximum_text_file_size
        && content_extractable(Path::new(path), mime, config);

    // When the head is the whole file, an extractor that works from bytes can
    // finish the job now; otherwise the file stays pending. Size 0 is
    // excluded: procfs, sysfs and some FUSE mounts report it for files that
    // do have content. A failure, a contained panic included, also stays
    // pending: recording one needs a file id the walk does not have.
    let inline_text = mime
        .filter(|_| needs_content && size != 0 && size <= config.processing.hash_length as u64)
        .and_then(|m| {
            let mut text = extract::extract_complete_head(Path::new(path), m, head)?.ok()?;
            safe_truncate(&mut text, config.processing.maximum_text_size);
            Some(text)
        });

    Some(OwnedNewFile {
        path: row_path,
        size,
        mtime,
        mime,
        ftype,
        hash,
        inline_text,
        needs_content,
    })
}

/// What should be written for one file's content, decided without touching
/// the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentOutcome {
    /// Text, already truncated to `maximum_text_size`.
    Done {
        text: String,
    },
    NotApplicable,
    Failed(String),
    /// A stop cut the extraction short ([`crate::extract::CANCELLED`]): the
    /// row stays pending for the next run.
    Cancelled,
}

/// Whether extraction will produce anything for this file. The single
/// predicate behind both the `content_state` a row is born with and
/// [`decide_content`]'s early-out: if they disagreed, a file the walk wrote
/// off as NA would silently never be full-text indexed.
pub fn content_extractable(path: &Path, mime: Option<&str>, config: &Config) -> bool {
    crate::config::content_allowed(path, config) && mime.is_some_and(extract::supports)
}

/// Read `path` and decide what its content row should say: the expensive
/// half, with no database access and no locks held.
///
/// `scratch` is the calling worker's, reused for every file it handles; the
/// text is a fresh `String` because it goes on to cross a channel.
pub fn decide_content(
    path: &str,
    mime: Option<&str>,
    config: &Config,
    scratch: &mut Scratch,
) -> ContentOutcome {
    let p = Path::new(path);
    let Some(m) = mime.filter(|_| content_extractable(p, mime, config)) else {
        return ContentOutcome::NotApplicable;
    };
    // Asked of the disk, not the row: a placeholder's row is born NA, but a
    // content reconcile, `retry_failed_files` or an interrupted run can make
    // it pending again. One stat per extracted file, on Windows only; the
    // link-level stat reads the placeholder's own attributes without
    // following its reparse point.
    if cfg!(windows)
        && std::fs::symlink_metadata(p)
            .is_ok_and(|meta| crate::platform::is_cloud_placeholder(&meta))
    {
        return ContentOutcome::NotApplicable;
    }
    // `extract` contains a panicking parser: an `Err`, which becomes this
    // row's recorded failure reason, not a dead worker.
    match extract::extract(p, m, scratch) {
        Ok(Some(mut text)) => {
            // Extractors stop at the limit themselves; this is the backstop
            // for the ones that can overshoot by a run or a slide.
            safe_truncate(&mut text, config.processing.maximum_text_size);
            ContentOutcome::Done { text }
        }
        Ok(None) => ContentOutcome::NotApplicable,
        Err(reason) if reason == extract::CANCELLED => ContentOutcome::Cancelled,
        Err(reason) => ContentOutcome::Failed(reason),
    }
}

/// The body a [`ContentOutcome`] would store, if any.
pub fn outcome_body(outcome: &ContentOutcome) -> Option<&str> {
    match outcome {
        ContentOutcome::Done { text } => Some(text),
        _ => None,
    }
}
