//! `--json`: terminal search as a program reads it. Stdout carries one JSON
//! object per hit, one per line, and nothing else; whatever goes wrong is
//! said on stderr, with a non-zero exit and an empty stdout. `--path` holds
//! the results to one folder, whatever the query's own text says.

use std::path::Path;
use std::process::{Command, Output, Stdio};

use quicksearch_core::testutil::{seed_index, Scratch, SeedSpec, NEEDLE};
use serde_json::Value;

/// A seeded index and the per-user config that names it: the guard, and the
/// folder to hand the CLI as its config home.
fn seeded(tag: &str) -> (Scratch, std::path::PathBuf) {
    let (dir, db) = Scratch::db(tag);
    seed_index(
        &db,
        &SeedSpec {
            files: 40,
            dirs: 4,
            content_every: 1,
            body_words: 400,
            needle_names: 2,
            needle_docs: 4,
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
    (dir, config_home)
}

fn search(config_home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_quicksearch-cli"))
        .args(args)
        .env("XDG_CONFIG_HOME", config_home)
        .env("APPDATA", config_home)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// Stdout as the hits it must be: every line one JSON object.
fn hits(out: &Output) -> Vec<Value> {
    let stdout = String::from_utf8(out.stdout.clone()).expect("stdout is UTF-8");
    assert!(stdout.is_empty() || stdout.ends_with('\n'), "{stdout:?}");
    stdout
        .lines()
        .map(|line| {
            let hit: Value = serde_json::from_str(line).unwrap_or_else(|e| panic!("{line:?}: {e}"));
            assert!(hit.is_object(), "{line:?}");
            hit
        })
        .collect()
}

#[test]
fn json_prints_one_object_per_hit_with_its_snippet_ranges() {
    let (_dir, config_home) = seeded("cli-json");
    let out = search(&config_home, &["--json", NEEDLE]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    let hits = hits(&out);
    // Two names carry the needle and four bodies; one row may carry both, and
    // is then one hit, by its name.
    assert!((4..=6).contains(&hits.len()), "{hits:?}");

    let mut fields = Vec::new();
    for hit in &hits {
        let path = hit["path"].as_str().expect("path");
        assert!(path.starts_with("/seed/"), "{path}");
        assert_eq!(hit["size"].as_u64(), Some(4096));
        assert!(hit["mtime"].as_i64().is_some_and(|t| t >= 1_700_000_000));
        let rank = hit["rank"].as_f64().expect("rank");
        let field = hit["field"].as_str().expect("field");
        fields.push(field.to_string());
        let snippet = &hit["snippet"];
        let text = snippet["text"].as_str().expect("snippet text");
        let ranges = snippet["ranges"].as_array().expect("ranges");
        assert!(!ranges.is_empty(), "{hit}");
        assert!(snippet["truncated_start"].is_boolean() && snippet["truncated_end"].is_boolean());
        // Every range is the needle, where the text has it: byte offsets.
        for range in ranges {
            let (start, end) = (
                range[0].as_u64().unwrap() as usize,
                range[1].as_u64().unwrap() as usize,
            );
            assert_eq!(&text.as_bytes()[start..end], NEEDLE.as_bytes(), "{hit}");
        }
        match field {
            "name" => {
                assert!((1.0..5.0).contains(&rank), "{hit}");
                assert!(path.ends_with(text), "a name hit excerpts its name: {hit}");
            }
            "contents" => {
                assert!((5.0..7.0).contains(&rank), "{hit}");
                assert!(text.contains(' '), "a body hit excerpts the body: {hit}");
                assert_eq!(snippet["truncated_start"], Value::Bool(true), "{hit}");
            }
            other => panic!("unexpected field {other}: {hit}"),
        }
    }
    assert!(
        fields.iter().any(|f| f == "name") && fields.iter().any(|f| f == "contents"),
        "{fields:?}"
    );
}

/// `--path` is given apart from the query: it holds for a query whose own
/// text could not carry it, an unbalanced quote among it.
#[test]
fn path_holds_the_results_to_a_folder() {
    let (_dir, config_home) = seeded("cli-json-path");
    let everywhere = hits(&search(&config_home, &["--json", NEEDLE]));
    let folders: std::collections::BTreeSet<&str> = everywhere
        .iter()
        .map(|h| &h["path"].as_str().unwrap()[..10])
        .collect();
    assert!(
        folders.len() > 1,
        "the needle is in more than one folder: {folders:?}"
    );
    let folder = *folders.iter().next().unwrap();
    assert!(
        folder.starts_with("/seed/") && folder.ends_with('/'),
        "{folder}"
    );

    for spelling in [&["--path", folder][..], &[&format!("--path={folder}")]] {
        let mut args = vec!["--json"];
        args.extend(spelling);
        args.push(NEEDLE);
        let out = search(&config_home, &args);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let held = hits(&out);
        assert!(
            !held.is_empty() && held.len() < everywhere.len(),
            "{held:?}"
        );
        assert!(
            held.iter()
                .all(|h| h["path"].as_str().unwrap().starts_with(folder)),
            "{held:?}"
        );
    }

    // A `path:` typed in the query narrows further; it never widens.
    let other = folders.iter().nth(1).unwrap();
    let typed = format!("{NEEDLE} path:{other}");
    let out = search(&config_home, &["--json", "--path", folder, "--", &typed]);
    assert_eq!(out.status.code(), Some(0));
    assert!(hits(&out).is_empty(), "two folders at once hold nothing");

    // Unlexable text is searched as it is, and the folder still holds.
    let out = search(
        &config_home,
        &["--json", "--path", folder, "--", "\"quartz"],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        hits(&out).is_empty(),
        "nothing holds a quote before the needle"
    );

    // A folder with nothing indexed below it.
    let out = search(&config_home, &["--json", "--path", "/elsewhere", NEEDLE]);
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
}

/// `--path` is the folder spelled byte for byte: a folder whose name differs
/// in case alone is another folder where case tells names apart, and none of
/// its hits are the folder's, as the `path:` filter's `LIKE`, which folds
/// ASCII case, had them.
#[test]
fn path_is_the_folder_spelled_byte_for_byte() {
    let (_dir, config_home) = seeded("cli-json-path-case");
    let everywhere = hits(&search(&config_home, &["--json", NEEDLE]));
    let folder = &everywhere[0]["path"].as_str().unwrap()[..10];
    assert!(folder.starts_with("/seed/"), "{folder}");
    let held = hits(&search(&config_home, &["--json", "--path", folder, NEEDLE]));
    assert!(!held.is_empty(), "{folder}");
    for other in [folder.to_uppercase(), folder.replacen("seed", "Seed", 1)] {
        let out = search(&config_home, &["--json", "--path", &other, NEEDLE]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(hits(&out).is_empty(), "{other}: {:?}", hits(&out));
    }
}

/// Nothing but hits ever reaches stdout: a query that fails says so on
/// stderr, and its exit status is not zero.
#[test]
fn json_errors_go_to_stderr_with_a_failing_exit() {
    let (dir, config_home) = seeded("cli-json-errors");
    // A query that cannot be translated.
    let out = search(&config_home, &["--json", "modified:>=never", NEEDLE]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        out.stdout.is_empty(),
        "{:?}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("query:"));

    // A usage error.
    let out = search(&config_home, &["--json", "--long", NEEDLE]);
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("--json and --long"));

    // No index where the config says.
    let empty_home = dir.join("empty");
    std::fs::create_dir_all(empty_home.join("quicksearch")).unwrap();
    std::fs::write(
        empty_home.join("quicksearch").join("config.toml"),
        format!(
            "[paths]\ndatabase_path = '{}'\n",
            dir.join("none.sqlite").display()
        ),
    )
    .unwrap();
    let out = search(&empty_home, &["--json", NEEDLE]);
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("No usable index"));

    // The limit's note is stderr's too, and the hits before it are whole.
    let out = search(&config_home, &["--json", "--limit", "1", NEEDLE]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(hits(&out).len(), 1);
    assert!(String::from_utf8_lossy(&out.stderr).contains("truncated at 1 results"));
}
