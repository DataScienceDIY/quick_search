//! `--status`: what the index holds, read without writing or locking, in
//! lines for a reader or as one JSON object for a script.

use std::path::Path;
use std::process::{Command, Output, Stdio};

use quicksearch_core::testutil::{seed_index, Scratch, SeedSpec};
use serde_json::Value;

/// A config home naming the index at `db`.
fn config_for(dir: &Path, db: &Path) -> std::path::PathBuf {
    let config_home = dir.join("config");
    std::fs::create_dir_all(config_home.join("quicksearch")).unwrap();
    std::fs::write(
        config_home.join("quicksearch").join("config.toml"),
        format!("[paths]\ndatabase_path = '{}'\n", db.display()),
    )
    .unwrap();
    config_home
}

fn status(config_home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_quicksearch-cli"))
        .args(args)
        .env("XDG_CONFIG_HOME", config_home)
        .env("APPDATA", config_home)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn json_of(out: &Output) -> Value {
    let stdout = String::from_utf8(out.stdout.clone()).expect("stdout is UTF-8");
    assert_eq!(stdout.lines().count(), 1, "one line: {stdout:?}");
    assert!(stdout.ends_with('\n'), "{stdout:?}");
    serde_json::from_str(stdout.trim_end()).unwrap_or_else(|e| panic!("{stdout:?}: {e}"))
}

#[test]
fn status_counts_what_the_index_holds_and_agrees_with_the_library() {
    let (dir, db) = Scratch::db("cli-status");
    seed_index(
        &db,
        &SeedSpec {
            files: 40,
            dirs: 4,
            content_every: 2,
            pending_every: 5,
            ..SeedSpec::default()
        },
    );
    let config_home = config_for(&dir, &db);
    let out = status(&config_home, &["--status", "--json"]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let s = json_of(&out);
    let lib = quicksearch_core::cli::index_status(&db.to_string_lossy()).unwrap();
    assert_eq!(s["index"].as_str(), Some(&*db.to_string_lossy()));
    assert_eq!(s["files"].as_i64(), Some(40));
    assert_eq!(s["with_text"].as_i64(), Some(lib.with_text));
    assert_eq!(s["text_pending"].as_i64(), Some(lib.text_pending));
    assert_eq!(s["text_failed"].as_i64(), Some(lib.text_failed));
    assert!(lib.with_text > 0 && lib.with_text < 40, "{lib:?}");
    assert_eq!(
        lib.text_pending,
        quicksearch_core::cli::pending_content_count(&db.to_string_lossy()).unwrap()
    );
    let on_disk = std::fs::metadata(&db).unwrap().len();
    assert!(s["bytes"].as_u64().is_some_and(|b| b >= on_disk), "{s}");
    // No full run has finished on a seeded index.
    assert!(s["last_full_run"].is_null(), "{s}");

    // Once one has, its time.
    {
        let conn = quicksearch_core::db::open_existing(&db.to_string_lossy(), true).unwrap();
        quicksearch_core::db::repo::set_last_full_index(&conn, 1_700_000_123).unwrap();
    }
    let s = json_of(&status(&config_home, &["--json", "--status"]));
    assert_eq!(s["last_full_run"].as_u64(), Some(1_700_000_123));

    // For a reader: one line a figure, nothing on stderr.
    let out = status(&config_home, &["--status"]);
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("Files            40\n"), "{text}");
    assert!(out.stderr.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn status_takes_no_index_lock() {
    let (dir, db) = Scratch::db("cli-status-lock");
    seed_index(&db, &SeedSpec { files: 10, ..SeedSpec::default() });
    let config_home = config_for(&dir, &db);
    let lock = quicksearch_core::platform::IndexLock::path_for(&db);
    assert!(!lock.exists());
    let out = status(&config_home, &["--status", "--json"]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(!lock.exists(), "a status takes no lock, so it runs beside an indexer");
}

#[test]
fn status_of_no_index_says_so_on_stderr_and_fails() {
    let (dir, _db) = Scratch::db("cli-status-none");
    let missing = dir.join("nowhere").join("index.sqlite");
    let config_home = config_for(&dir, &missing);
    for args in [&["--status"][..], &["--status", "--json"]] {
        let out = status(&config_home, args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("No usable index"), "{args:?}");
    }
}
