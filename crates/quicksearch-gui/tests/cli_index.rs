//! `--index`: the indexer with no window. It indexes the configured folder,
//! follows what changes there, is the index's one writer, and stops cleanly on
//! SIGTERM and on SIGINT, leaving an index that a search reads even where it
//! cannot write the index's folder.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::Duration;

use quicksearch_core::testutil::{eventually, touch, wait_for, Scratch};

/// A root to index and the home holding the config and the index.
struct Fixture {
    root: Scratch,
    home: Scratch,
}

impl Fixture {
    fn new(tag: &str) -> Fixture {
        let root = Scratch::canonical(&format!("{tag}-root"));
        let home = Scratch::canonical(&format!("{tag}-home"));
        let config_dir = home.join("quicksearch");
        std::fs::create_dir_all(&config_dir).unwrap();
        // The index in a folder of its own, which a test makes unwritable.
        let index_dir = home.join("index");
        std::fs::create_dir_all(&index_dir).unwrap();
        std::fs::write(
            config_dir.join("config.toml"),
            format!(
                "[paths]\nindexing_paths = ['{}']\ndatabase_path = '{}'\n",
                root.display(),
                index_dir.join("index.sqlite").display()
            ),
        )
        .unwrap();
        Fixture { root, home }
    }

    fn index_dir(&self) -> PathBuf {
        self.home.join("index")
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_quicksearch-cli"));
        cmd.env("XDG_CONFIG_HOME", &*self.home)
            .env("XDG_DATA_HOME", &*self.home)
            .stdin(Stdio::null());
        cmd
    }

    /// Start the indexer, its log in `log`, and wait until it says it runs:
    /// from then on a signal stops it cleanly.
    fn start_indexer(&self, log: &Path) -> Child {
        let stderr = std::fs::File::create(log).unwrap();
        let child = self
            .command()
            .arg("--index")
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn()
            .unwrap();
        wait_for("the indexer to start", Duration::from_secs(60), || {
            std::fs::read_to_string(log)
                .is_ok_and(|text| text.contains("SIGTERM or SIGINT stops it"))
        });
        child
    }

    fn search(&self, term: &str) -> Output {
        self.command().args(["--json", term]).output().unwrap()
    }

    /// The names of the files a search for `term` finds, sorted.
    fn found(&self, term: &str) -> Vec<String> {
        let out = self.search(term);
        let mut names: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter_map(|hit| Some(hit["path"].as_str()?.rsplit('/').next()?.to_string()))
            .collect();
        names.sort();
        names
    }
}

/// Send `signal` to `child` and wait for it to end.
fn stop(child: &mut Child, signal: &str) -> ExitStatus {
    let sent = Command::new("kill")
        .args([signal, &child.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success(), "kill {signal}");
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            panic!("the indexer did not end within 30 s of {signal}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_headless_indexer_follows_its_folder_until_a_signal_stops_it() {
    let fx = Fixture::new("cli-index");
    touch(&fx.root.join("a.txt"), b"an obsidian arrowhead");
    touch(&fx.root.join("sub/b.txt"), b"a basalt column");
    let log = fx.home.join("indexer.log");
    let mut indexer = fx.start_indexer(&log);
    let said = || std::fs::read_to_string(&log).unwrap_or_default();

    // The first run, with nobody asking for it.
    wait_for(
        "the first run to index the folder",
        Duration::from_secs(120),
        || fx.found("obsidian") == ["a.txt"] && fx.found("basalt") == ["b.txt"],
    );

    // One writer: a second indexer on the same index is turned away, and the
    // first goes on.
    let second = fx.command().arg("--index").output().unwrap();
    assert_eq!(
        second.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(String::from_utf8_lossy(&second.stderr).contains("already running"));
    assert!(matches!(indexer.try_wait(), Ok(None)), "{}", said());

    // What changes in the folder reaches the index with no new run asked for.
    // The watcher registers behind the first run, and a change made before
    // it has is one it never hears of: the file is written again until it is
    // heard.
    let heard = (0..12).any(|_| {
        touch(&fx.root.join("c.txt"), b"obsidian, again");
        eventually(Duration::from_secs(10), || {
            fx.found("obsidian") == ["a.txt", "c.txt"]
        })
    });
    assert!(heard, "a new file was never indexed: {}", said());
    std::fs::remove_file(fx.root.join("a.txt")).unwrap();
    wait_for(
        "a removed file to leave the index",
        Duration::from_secs(120),
        || fx.found("obsidian") == ["c.txt"],
    );

    let status = stop(&mut indexer, "-TERM");
    assert_eq!(status.code(), Some(0), "{}", said());
    assert!(said().contains("shutting down gracefully"), "{}", said());

    // It left SQLite's files beside the index, so a reader that cannot write
    // the folder reads it with no indexer running; and nothing is made there.
    let names = |dir: &Path| {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    let index_dir = fx.index_dir();
    let left = names(&index_dir);
    assert_eq!(
        left,
        [
            "index.sqlite",
            "index.sqlite-shm",
            "index.sqlite-wal",
            "index.sqlite.lock"
        ],
        "{}",
        said()
    );
    let unwritable =
        std::fs::metadata("/proc/self").is_ok_and(|m| std::os::unix::fs::MetadataExt::uid(&m) != 0);
    if unwritable {
        std::fs::set_permissions(&index_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    }
    let found = (fx.found("obsidian"), fx.found("basalt"));
    std::fs::set_permissions(&index_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        found,
        (vec!["c.txt".to_string()], vec!["b.txt".to_string()])
    );
    assert_eq!(names(&index_dir), left);

    // The lock went with the process: the next indexer starts, and SIGINT
    // stops it as SIGTERM did.
    let log = fx.home.join("indexer-2.log");
    let mut indexer = fx.start_indexer(&log);
    let status = stop(&mut indexer, "-INT");
    assert_eq!(
        status.code(),
        Some(0),
        "{}",
        std::fs::read_to_string(&log).unwrap_or_default()
    );
}

/// The binary's own start-up enables the sandbox and answers as its child: a
/// FLAC whose comment list declares 1,679,818,758 comments, 80 GB that lofty
/// asks for at once, aborts that child and not the indexer.
#[test]
fn a_file_that_aborts_its_parser_does_not_end_the_indexer() {
    let fx = Fixture::new("cli-index-sandbox");
    let silence = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../quicksearch-core/tests/fixtures/silence.flac");
    // "fLaC" and the stream info block, then the comment block, the last one:
    // an empty vendor string and the count.
    let mut flac = std::fs::read(silence).unwrap()[..4 + 4 + 34].to_vec();
    flac.extend_from_slice(&[0x80 | 4, 0, 0, 8, 0, 0, 0, 0]);
    flac.extend_from_slice(&1_679_818_758u32.to_le_bytes());
    touch(&fx.root.join("track.flac"), &flac);
    touch(&fx.root.join("a.txt"), b"an obsidian arrowhead");
    let log = fx.home.join("indexer.log");
    let mut indexer = fx.start_indexer(&log);
    let said = || std::fs::read_to_string(&log).unwrap_or_default();

    wait_for("the damaged file to fail", Duration::from_secs(120), || {
        said().contains(".flac: extractor crashed on ")
    });
    assert_eq!(fx.found("obsidian"), ["a.txt"]);
    let status = stop(&mut indexer, "-TERM");
    assert_eq!(status.code(), Some(0), "{}", said());
}

/// `--index` is a command of its own: with anything beside it, it is a usage
/// error, and nothing starts.
#[test]
fn index_with_another_argument_is_a_usage_error() {
    let fx = Fixture::new("cli-index-usage");
    for args in [&["--index", "term"][..], &["--json", "--index"]] {
        let out = fx.command().args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(out.stdout.is_empty());
        assert!(String::from_utf8_lossy(&out.stderr).starts_with("--index takes no other argument"));
    }
    assert!(
        std::fs::read_dir(fx.index_dir()).unwrap().next().is_none(),
        "no index was made"
    );
}
