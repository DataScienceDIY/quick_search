//! A search opens the index read-only: in a folder it cannot write it reads
//! what another process is writing, and leaves the folder as it found it, no
//! lock file and no SQLite file made. Where no process holds the index and
//! none left SQLite's `-wal` and `-shm` files, such a folder's index cannot
//! be read at all, and the search says so instead of making them.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::SystemTime;

use quicksearch_core::db;
use quicksearch_core::db::repo::{insert_file, store_pending_text, NewFile};
use quicksearch_core::mime::FileType;
use quicksearch_core::testutil::{seed_index, zstd_of, Scratch, SeedSpec};

/// A folder made unwritable, with every file in it, until dropped: the
/// scratch guard could not remove it otherwise.
struct Unwritable(PathBuf);

impl Unwritable {
    fn new(dir: &Path) -> Unwritable {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        Unwritable(dir.to_path_buf())
    }
}

impl Drop for Unwritable {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

/// Root writes through any mode, so no folder is unwritable to it and these
/// tests have nothing to show.
fn runs_as_root() -> bool {
    let root =
        std::fs::metadata("/proc/self").is_ok_and(|m| std::os::unix::fs::MetadataExt::uid(&m) == 0);
    if root {
        eprintln!("running as root: no folder is unwritable; skipped");
    }
    root
}

/// Every file of `dir`: its size and when it was last written.
fn listing(dir: &Path) -> BTreeMap<String, (u64, SystemTime)> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let meta = entry.metadata().unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            (name, (meta.len(), meta.modified().unwrap()))
        })
        .collect()
}

/// An index in a folder of its own, seeded, and beside it the config home
/// that names it: `(guard, index folder, index, config home)`.
fn seeded(tag: &str) -> (Scratch, PathBuf, PathBuf, PathBuf) {
    let dir = Scratch::dir(tag);
    let index_dir = dir.join("index");
    std::fs::create_dir_all(&index_dir).unwrap();
    let db = index_dir.join("index.sqlite");
    seed_index(
        &db,
        &SeedSpec {
            files: 20,
            dirs: 2,
            needle_names: 0,
            needle_docs: 0,
            body_term_docs: 0,
            ..SeedSpec::default()
        },
    );
    let config_home = dir.join("config");
    std::fs::create_dir_all(config_home.join("quicksearch")).unwrap();
    std::fs::write(
        config_home.join("quicksearch").join("config.toml"),
        format!("[paths]\ndatabase_path = '{}'\n", db.display()),
    )
    .unwrap();
    (dir, index_dir, db, config_home)
}

fn search(config_home: &Path, term: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_quicksearch-cli"))
        .args(["--json", term])
        .env("XDG_CONFIG_HOME", config_home)
        .env("APPDATA", config_home)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// The paths of the hits `out` printed, in its order.
fn paths(out: &Output) -> Vec<String> {
    String::from_utf8(out.stdout.clone())
        .unwrap()
        .lines()
        .map(|line| {
            let hit: serde_json::Value = serde_json::from_str(line).unwrap();
            hit["path"].as_str().unwrap().to_string()
        })
        .collect()
}

/// `/seed/000/<name>`, a text file whose content is still to be stored.
fn text_row(name: &str) -> NewFile<'_> {
    NewFile {
        name,
        parent: "/seed/000/",
        size: 1,
        mtime: 1_700_000_000,
        mime: Some("text/plain"),
        ftype: FileType::TEXT,
        hash: None,
        needs_content: true,
    }
}

/// The writer is this process, the search another: it reads what the writer
/// has committed to its log, never what it has not, and writes nothing.
#[test]
fn a_search_reads_an_index_it_cannot_write_while_another_process_writes_it() {
    if runs_as_root() {
        return;
    }
    let (_dir, index_dir, db, config_home) = seeded("cli-read-only");
    let config_dir = config_home.join("quicksearch");
    let mut writer = db::open_existing(&db.to_string_lossy(), true).unwrap();
    {
        let body = "a seam of obsidian in the cliff";
        let tx = writer.transaction().unwrap();
        let id = insert_file(&tx, &text_row("committed.txt"))
            .unwrap()
            .expect("unique path");
        store_pending_text(&tx, id, body, zstd_of(body).as_deref()).unwrap();
        tx.commit().unwrap();
    }
    // A write under way for as long as the search runs.
    let tx = writer.transaction().unwrap();
    let id = insert_file(&tx, &text_row("uncommitted.txt"))
        .unwrap()
        .expect("unique path");
    store_pending_text(
        &tx,
        id,
        "obsidian again",
        zstd_of("obsidian again").as_deref(),
    )
    .unwrap();

    let (_index_guard, _config_guard) = (Unwritable::new(&index_dir), Unwritable::new(&config_dir));
    let before = (listing(&index_dir), listing(&config_dir));
    assert!(
        before.0.contains_key("index.sqlite-wal") && before.0.contains_key("index.sqlite-shm"),
        "the writer holds its log open: {before:?}"
    );

    let out = search(&config_home, "obsidian");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    assert_eq!(
        paths(&out),
        ["/seed/000/committed.txt"],
        "what the log holds committed, and no more"
    );

    let after = (listing(&index_dir), listing(&config_dir));
    assert_eq!(before, after, "the search made, removed or wrote a file");
    assert!(
        !after.0.contains_key("index.sqlite.lock"),
        "a search takes no instance lock"
    );

    // The writer was never in the search's way, nor the search in its.
    tx.commit().unwrap();
    let out = search(&config_home, "obsidian");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(paths(&out).len(), 2);
}

/// With no `-wal` and `-shm` beside it, SQLite reads a WAL-mode database only
/// by making them. A search that cannot fails with the reason, and makes
/// nothing.
#[test]
fn an_unwritable_index_nobody_holds_or_left_open_is_refused_not_written() {
    if runs_as_root() {
        return;
    }
    let (_dir, index_dir, _db, config_home) = seeded("cli-read-only-closed");
    let _guard = Unwritable::new(&index_dir);
    let before = listing(&index_dir);
    assert_eq!(
        before.keys().collect::<Vec<_>>(),
        ["index.sqlite"],
        "the seed's writer closed and took its files"
    );

    let out = search(&config_home, "alpha");
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.starts_with("No usable index"), "{stderr}");
    assert_eq!(before, listing(&index_dir));
}
