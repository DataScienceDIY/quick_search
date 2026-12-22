//! Path ↔ `files.parent`/`files.name` string normalization and the filtered
//! walkdir wrappers the reconcile passes use.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use walkdir::{DirEntry, WalkDir};

use crate::config::IgnoreSet;

/// Render a path in the spelling the index stores. Strips Windows'
/// extended-length prefix only where the result still opens:
/// `\\?\UNC\server\share` → `\\server\share`, `\\?\C:\…` → `C:\…`; anything
/// else (e.g. a folder-mounted `\\?\Volume{GUID}\…`) keeps it.
///
/// Lossy: a non-UTF-8 name comes out with U+FFFD, an ordinary filename
/// character, so that spelling is another file's real name. A lossy path must
/// never become a DB key or be opened by its stored spelling; callers screen
/// with [`warn_if_unrepresentable`] or, in the walk, on the directory entry.
pub(crate) fn path_to_db_string(path: &Path) -> String {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{}", rest)
    } else if let Some(rest) = s
        .strip_prefix(r"\\?\")
        .filter(|r| starts_with_drive_letter(r))
    {
        rest.to_string()
    } else {
        s.into_owned()
    }
}

/// What SQLite and we hang off the index's own filename. The `-` entries are
/// SQLite's and are deleted with the index; `.lock` is
/// [`crate::platform::IndexLock`]'s and never is.
pub(crate) const INDEX_SIDECAR_SUFFIXES: [&str; 4] = ["-wal", "-shm", "-journal", ".lock"];

/// Every file of the index at `db_path` (database, SQLite sidecars, lock), in
/// walk spelling.
///
/// **Nothing may ever open one**: on POSIX, closing any descriptor on an inode
/// drops every advisory lock the process holds on it. Hashing
/// `index.sqlite-shm` destroys SQLite's DMS lock, the next connection
/// truncates the wal-index under our mapping, and the next commit dies with
/// SIGBUS; the same close drops the main database's locks too
/// (howtocorrupt.html §2.2). The directory, not the files, is canonicalized:
/// sidecars come and go.
///
/// The walk screens with this set; watcher events and live paths go through
/// [`crate::config::Config::is_index_file`] instead, at the coordinator's
/// event drain (so they never queue) and in `incremental::upsert_file`
/// (before any open, a directory event's walk included).
pub(crate) fn index_file_set(db_path: &Path) -> HashSet<PathBuf> {
    let mut set = HashSet::new();
    // An empty filename means `database_path` names a directory; joining ""
    // onto the parent would prune the entire tree below it.
    let Some(name) = db_path.file_name().and_then(|s| s.to_str()) else {
        return set;
    };
    let dir = db_path.parent().unwrap_or_else(|| Path::new("."));
    let dir = PathBuf::from(path_to_db_string(
        &dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf()),
    ));
    set.insert(dir.join(name));
    for suffix in INDEX_SIDECAR_SUFFIXES {
        set.insert(dir.join(format!("{}{}", name, suffix)));
    }
    set
}

/// Canonicalize a root string for storage and comparison: the spelling stored
/// parents are prefixed with, so `~/docs` and `/home/me/docs` name one root
/// and do not read as a change.
///
/// A root that cannot be resolved comes back as spelled. Offline, a link or a
/// trailing separator then compares unequal to the spelling recorded while it
/// was online; [`crate::scope::hold_offline_roots`] keeps that from reading as
/// a removed root.
pub(crate) fn normalize_root_string(indexing_path: &str) -> String {
    let path = Path::new(indexing_path)
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(indexing_path));
    path_to_db_string(&path)
}

/// Warn and report `true` for a path that cannot round-trip through the index
/// (see [`path_to_db_string`]); such a file is skipped whole. For callers
/// holding a single path; the full walk screens earlier, on the directory
/// entry itself (`crate::walk`).
pub(crate) fn warn_if_unrepresentable(path: &Path) -> bool {
    if path.to_str().is_some() {
        return false;
    }
    crate::log_warn!(
        "Skipping file (name is not valid UTF-8, so it cannot be hashed \
         or text-indexed): {:?}",
        path
    );
    true
}

/// Whether `s` begins `X:` for some ASCII letter: the only `\\?\` payload
/// that is still a usable path once the prefix is gone.
fn starts_with_drive_letter(s: &str) -> bool {
    matches!(s.as_bytes(), [c, b':', ..] if c.is_ascii_alphabetic())
}

/// `path` canonicalized; a missing one through its deepest existing ancestor,
/// with the missing tail re-joined. Left as it is, it would not compare with
/// canonical paths, which start `\\?\C:\...` on Windows and spell a linked
/// parent as its target. Unchanged only when no ancestor resolves.
pub(crate) fn canonical_spelling(path: &Path) -> PathBuf {
    let mut tail = Vec::new();
    let mut cursor = path;
    loop {
        if let Ok(real) = cursor.canonicalize() {
            return tail.iter().rev().fold(real, |p, part| p.join(part));
        }
        match (cursor.file_name(), cursor.parent()) {
            (Some(name), Some(parent)) => {
                tail.push(name);
                cursor = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// The stored spelling of a path that may no longer exist: its parent's
/// [`canonical_spelling`] with the name re-joined. On Linux a root reached
/// through a symlinked parent (`/home` → `/mnt/home`) makes every removal a
/// no-op without this.
///
/// Like `symlink_metadata`, it never resolves the path itself, so a link that
/// has appeared there since never redirects a delete to its target (a link
/// to `/` would otherwise key every row).
///
/// **The caller must have screened `path` for representability.** The key is
/// used to delete, and a lossy one (see [`path_to_db_string`]) names another,
/// real file: deleting by it takes that file's row and everything under it.
pub fn db_key_for_missing_path(path: &Path) -> String {
    // `/` and a trailing `..` name no entry of their own.
    let (Some(name), Some(parent)) = (path.file_name(), path.parent()) else {
        return path_to_db_string(path);
    };
    path_to_db_string(&canonical_spelling(parent).join(name))
}

/// Render a directory as the string stored in `files.parent`.
///
/// `files.parent` always ends in the platform separator, the invariant the
/// whole schema rests on:
///
/// * A file's path is `parent` concatenated with `name`, with no separator
///   logic at the join, and so no special case for `/` or `C:\`, whose
///   children would otherwise be spelled `//x` and `C:\\x`.
/// * A root's subtree is the single range `[root + SEP, root + succ(SEP))`,
///   because the root's *own* parent is `root + SEP` rather than `root`. With
///   a bare `root` there is no such range: strings between `root` and
///   `root + SEP` are siblings (`/a-b` sorts inside `["/a", "/a0")`).
pub(crate) fn dir_to_db_parent(dir: &Path) -> String {
    let mut s = path_to_db_string(dir);
    // The platform's own separator only. On Unix `\` is an ordinary filename
    // character, so a directory named `weird\` must still get its `/`;
    // testing both separators would leave that row unjoinable.
    if !s.ends_with(std::path::MAIN_SEPARATOR) {
        s.push(std::path::MAIN_SEPARATOR);
    }
    s
}

/// `s` without its trailing separators, by the platform's rules: `/` and `\`
/// on Windows, `/` alone on Unix, where `\` is a name byte (see
/// [`dir_to_db_parent`]), so `notes\` stays a name and never becomes
/// `notes`. For keys and paths; ignore patterns trim both everywhere, as
/// glob syntax (`crate::config::IgnoreSet::compile`).
pub fn trim_trailing_separators(s: &str) -> &str {
    s.trim_end_matches(std::path::is_separator)
}

/// Split a stored path into the `(parent, name)` pair the index keys on. The
/// separator stays with the parent, so `parent` + `name` is the original
/// string back. `None` for anything that cannot be a file's path.
pub fn split_db_path(path: &str) -> Option<(&str, &str)> {
    let cut = path.rfind(std::path::MAIN_SEPARATOR)?;
    let (parent, name) = path.split_at(cut + 1);
    (!name.is_empty()).then_some((parent, name))
}

/// Paths a walk could not read. A full run deletes rows for everything it did
/// not see, so "could not read" and "gone" must not look alike, or an
/// unplugged drive would silently delete its whole subtree from the index.
#[derive(Debug, Default)]
pub struct UnreadableDirs {
    dirs: Mutex<Vec<std::path::PathBuf>>,
}

impl UnreadableDirs {
    pub fn record(&self, path: std::path::PathBuf) {
        crate::lock_ok(&self.dirs).push(path);
    }

    pub fn is_empty(&self) -> bool {
        crate::lock_ok(&self.dirs).is_empty()
    }

    pub fn paths(&self) -> Vec<std::path::PathBuf> {
        crate::lock_ok(&self.dirs).clone()
    }

    /// Whether `path` lies under a directory the walk failed to read.
    /// Containment is by path component, never by string prefix: a
    /// `str::starts_with` would match a sibling (`/a/bc` under `/a/b`).
    pub fn covers(&self, path: &str) -> bool {
        let path = Path::new(path);
        crate::lock_ok(&self.dirs)
            .iter()
            .any(|d| path.starts_with(d))
    }
}

/// "Would we index this" for the walkdir walks below, which serve directory
/// events and watch registration. The indexer's walk (`crate::walk`),
/// [`crate::scope::Scope::covers`] and the watcher's event filter apply the
/// same rules themselves and must agree with it. As a `filter_entry`
/// predicate, returning `false` for a directory prunes the whole subtree.
fn walk_filter(e: &DirEntry, include_hidden: bool, ignore: &IgnoreSet) -> bool {
    // Depth 0 is the root itself: users explicitly chose their roots.
    if e.depth() == 0 {
        return true;
    }
    let name = e.file_name().to_string_lossy();
    // The closure runs only on Windows. Below the root nothing is followed,
    // so `DirEntry::metadata` reports the entry's own attributes.
    if !include_hidden && crate::platform::entry_is_hidden(&name, || e.metadata().ok()) {
        return false;
    }
    !ignore.matches_component(&name) && !ignore.matches_path_pattern(e.path())
}

/// The shared walk behind [`filtered_walk`] and [`filtered_dirs`]: prunes
/// hidden and ignored subtrees *before* descending, and records unreadable
/// directories in `failures`. A root that is itself a link is descended, as
/// the indexer's walk does; no link beneath it is. Entries never grow a
/// Windows `\\?\` prefix: walkdir does not canonicalize.
///
/// `sorted` yields siblings by name, which makes the pre-order walk `Path`
/// order (component by component, so `a/x` before `a-b`). That is what lets
/// `after` resume it: every entry up to `after` is pruned, and no subtree
/// that lies wholly before it is descended.
fn walk_entries<'a>(
    root: &str,
    include_hidden: bool,
    ignore: &'a IgnoreSet,
    failures: &'a UnreadableDirs,
    after: Option<&'a Path>,
    sorted: bool,
) -> impl Iterator<Item = DirEntry> + 'a {
    let walk = WalkDir::new(root)
        .follow_links(false)
        .follow_root_links(true);
    let walk = if sorted {
        walk.sort_by_file_name()
    } else {
        walk
    };
    walk.into_iter()
        .filter_entry(move |e| {
            walk_filter(e, include_hidden, ignore)
                && after.is_none_or(|after| {
                    e.path() > after || (after.starts_with(e.path()) && is_walked_dir(e))
                })
        })
        .filter_map(move |res| match res {
            Ok(e) => Some(e),
            Err(err) => {
                // Dropping this on the floor turns a transient mount failure
                // into a deletion.
                if let Some(p) = err.path() {
                    crate::log_warn!("cannot read {}: {}", p.display(), err);
                    failures.record(p.to_path_buf());
                } else {
                    crate::log_warn!("walk error: {}", err);
                }
                None
            }
        })
        // walkdir yields a link it does not follow as an entry of its own.
        // The root is the exception: followed, though still reported as the
        // link it is.
        .filter(|e| e.depth() == 0 || !e.file_type().is_symlink())
}

/// Whether walkdir descended `e`: a directory, or a root linking to one.
fn is_walked_dir(e: &DirEntry) -> bool {
    e.file_type().is_dir() || (e.depth() == 0 && e.path().is_dir())
}

/// Walk `root` yielding only files, pruning hidden and ignored subtrees
/// *before* descending into them. `sorted` yields them in `Path` order, at
/// the cost of a sort per directory; otherwise in the order each directory
/// lists. With `after`, only the files that sort after it: a sliced walk
/// resumes after the last file it wrote, whatever was added or removed
/// since. `after` assumes `sorted`.
pub fn filtered_walk<'a>(
    root: &str,
    include_hidden: bool,
    ignore: &'a IgnoreSet,
    failures: &'a UnreadableDirs,
    after: Option<&'a Path>,
    sorted: bool,
) -> impl Iterator<Item = DirEntry> + 'a {
    walk_entries(root, include_hidden, ignore, failures, after, sorted)
        .filter(|entry| !is_walked_dir(entry))
}

/// Walk `root` yielding only directories, with [`filtered_walk`]'s pruning.
/// inotify has no recursive mode, so this is exactly the set of watch
/// descriptors a root costs.
pub fn filtered_dirs<'a>(
    root: &str,
    include_hidden: bool,
    ignore: &'a IgnoreSet,
    failures: &'a UnreadableDirs,
) -> impl Iterator<Item = DirEntry> + 'a {
    walk_entries(root, include_hidden, ignore, failures, None, false).filter(is_walked_dir)
}
