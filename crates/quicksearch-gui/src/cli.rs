//! Terminal query mode: `quicksearch [FLAGS] <query terms...>` runs the
//! same ranked cascade the GUI uses and prints results to stdout. With no
//! arguments the binary opens the GUI instead. `--index` is the one mode
//! here that is no query: it runs the indexer with no window, until a
//! termination signal.
//!
//! Notes and errors go out through `writeln!` with the result dropped, never
//! `eprintln!`, which panics when stderr is a closed pipe (`2>&1 | head -n1`):
//! a note nobody reads must not turn a finished search into exit 101.

use std::ffi::OsString;
use std::io::{self, IsTerminal, Write};
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use quicksearch_core::config::{Config, SecurityConfig};
use quicksearch_core::coordinator::IndexCoordinator;
use quicksearch_core::db;
use quicksearch_core::platform::{IndexLock, LockError};
use quicksearch_core::query::split::split_for_cascade;
use quicksearch_core::query::translator::exact_subtree_filter;
use quicksearch_core::search::{cascade, MatchField, SearchHit, SearchOptions};
use quicksearch_core::security::{derive_key, IndexKey};
use quicksearch_core::textenc::{one_line, scrub_controls};
use zeroize::Zeroizing;

use crate::format::{fmt_mtime, group_thousands, human_size};

/// Scripting escape hatch. Caveat: other processes of the same user can read
/// the environment, and exported variables end up in shell history.
const PASSWORD_ENV: &str = "QUICKSEARCH_PASSWORD";

pub(crate) const USAGE: &str = "\
QuickSearch: indexed file search

USAGE:
    quicksearch                          open the GUI
    quicksearch --toggle                 focus the running GUI, or start it
    quicksearch [FLAGS] <query terms>    search from the terminal
                                         (Windows: quicksearch-cli)
    quicksearch --index                  index with no window, until
                                         SIGTERM or SIGINT
    quicksearch --status [--json]        what the index holds

FLAGS:
    --toggle        bring the running GUI forward with the search box
                    focused, or start it. Bind a key to this in your
                    desktop's keyboard settings for a system-wide shortcut.
    --fuzzy         also run the fuzzy filename and full-text passes
    --limit <N>     maximum results, a positive number
                    (default: [search].display_limit)
    --long          rank, size, mtime and snippets instead of bare paths
    --json          one JSON object per result, one per line: path, size,
                    mtime, rank, the field that matched, and the snippet
                    with the byte ranges in it that matched
    --path <DIR>    only results in DIR and below, DIR spelled byte for byte
                    as the index holds it (path: folds ASCII case)
    --index         run the indexer with no window: index the configured
                    folders and keep the index current until SIGTERM or
                    SIGINT. Takes no other argument.
    --status        what the index holds: its size, its files, how many have
                    searchable text, are waiting for it or failed it, and when
                    the last full run finished. Takes only --json, which
                    prints it as one JSON object. Reads the index only.
    --              every later argument is a query term, even one that
                    starts with '-'
    -h, --help      this help
    -V, --version   version and the commit it was built from

Flags come before the query: from the first term on, every argument is
part of it.

Query syntax matches the GUI: plain words form one phrase, and filters such
as type:Document, modified:>=2024-01-01, path:/dir, mime:application/pdf and
name:frag combine with it.

A password-protected index unlocks from, in order: the OS keychain (when
'Remember on this device' is on in the GUI), the QUICKSEARCH_PASSWORD
environment variable, or a prompt. Other processes of the same user can
read environment variables.";

/// Runs terminal mode on `args`, the arguments after the program name:
/// `Some(exit_code)`, or `None` for an empty argv (open the GUI).
/// A query never builds an `IndexCoordinator`: a one-shot query must not
/// compete for the per-user inotify budget with a running GUI. `--index`
/// builds the one its process is for, and returns only when it could not
/// start.
pub fn maybe_run_cli(args: &[OsString]) -> Option<i32> {
    // Write errors are ignored: there is no one left to tell.
    Some(match parse(args_from(args))? {
        Ok(Command::Query(cli)) => run_query(&cli),
        Ok(Command::Index) => run_indexer(),
        Ok(Command::Status { json }) => run_status(json),
        Err((0, text)) => {
            let _ = writeln!(io::stdout(), "{}", text);
            0
        }
        Err((code, text)) => {
            let _ = writeln!(io::stderr(), "{}", text);
            code
        }
    })
}

/// `args` decoded lossily, never refused: a name that is not Unicode is never
/// indexed, so a term holding U+FFFD in its place matching nothing is the
/// right answer.
fn args_from(args: &[OsString]) -> Vec<String> {
    args.iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

/// A terminal query, as [`parse`] read it.
#[derive(Debug, PartialEq)]
struct Cli {
    query: String,
    fuzzy: bool,
    limit: Option<NonZeroUsize>,
    long: bool,
    json: bool,
    /// `--path`: the folder results are held to, with everything below it.
    path: Option<String>,
}

/// What the arguments ask for.
#[derive(Debug, PartialEq)]
enum Command {
    Query(Cli),
    /// `--index`: the indexer with no window.
    Index,
    /// `--status`: what the index holds; `json` for one JSON object.
    Status { json: bool },
}

/// What follows the first of `flag <value>` and `flag=<value>`: the value,
/// or `None` when `arg` is neither spelling of `flag`. A `flag` with nothing
/// after it has the value `None`.
fn flag_value(
    arg: &str,
    flag: &str,
    rest: &mut impl Iterator<Item = String>,
) -> Option<Option<String>> {
    if arg == flag {
        return Some(rest.next());
    }
    let value = arg.strip_prefix(flag)?.strip_prefix('=')?;
    Some(Some(value.to_string()))
}

/// `None` only for an empty argv; `Err((0, text))` for --help and
/// --version; `Err((2, message))` for a usage error, with the usage
/// appended. Flags lead: before the first term any other dash-argument is
/// an error, `--` makes every later argument a term, and from the first
/// term on dash-words are terms too. `--index` is a command of its own: it
/// stands alone or is a usage error. So is `--status`, which takes `--json`
/// alone, before or after it.
fn parse(args: Vec<String>) -> Option<Result<Command, (i32, String)>> {
    if args.is_empty() {
        return None;
    }
    let usage = |message: &str| Some(Err((2, format!("{}\n\n{}", message, USAGE))));
    if args.first().is_some_and(|a| a == "--index") {
        return if args.len() == 1 {
            Some(Ok(Command::Index))
        } else {
            usage("--index takes no other argument")
        };
    }
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["--status"] => return Some(Ok(Command::Status { json: false })),
        ["--status", "--json"] | ["--json", "--status"] => {
            return Some(Ok(Command::Status { json: true }))
        }
        ["--status", ..] => return usage("--status takes no argument but --json"),
        _ => {}
    }
    let mut fuzzy = false;
    let mut long = false;
    let mut json = false;
    let mut limit = None;
    let mut path = None;

    let mut it = args.into_iter();
    let terms: Vec<String> = loop {
        let Some(arg) = it.next() else {
            break Vec::new();
        };
        match arg.as_str() {
            "--" => break it.collect(),
            "-h" | "--help" => return Some(Err((0, USAGE.to_string()))),
            "-V" | "--version" => {
                return Some(Err((
                    0,
                    format!("QuickSearch {}", crate::version::BUILD_ID),
                )));
            }
            "--fuzzy" => fuzzy = true,
            "--long" => long = true,
            "--json" => json = true,
            "--index" => return usage("--index takes no other argument"),
            "--status" => return usage("--status takes no argument but --json"),
            other if other == "--limit" || other.starts_with("--limit=") => {
                // `NonZeroUsize` refuses 0 as well as anything past `usize::MAX`.
                let value = flag_value(other, "--limit", &mut it).flatten();
                let Some(n) = value.and_then(|v| v.parse().ok()) else {
                    return usage("--limit requires a positive number");
                };
                limit = Some(n);
            }
            other if other == "--path" || other.starts_with("--path=") => {
                let value = flag_value(other, "--path", &mut it).flatten();
                let Some(dir) = value.filter(|v| !v.is_empty()) else {
                    return usage("--path requires a folder");
                };
                path = Some(dir);
            }
            other if other.starts_with('-') => {
                return usage(&format!(
                    "unknown option '{}'; put -- before a term that starts with '-'",
                    other
                ));
            }
            _ => break std::iter::once(arg).chain(it).collect(),
        }
    };

    if terms.is_empty() {
        return usage("nothing to search for");
    }
    if json && long {
        return usage("--json and --long are two forms of one output; give one");
    }
    Some(Ok(Command::Query(Cli {
        query: terms.join(" "),
        fuzzy,
        limit,
        long,
        json,
        path,
    })))
}

/// Unlocks a protected index: keychain → `QUICKSEARCH_PASSWORD` (an empty
/// one counts as unset) → interactive prompt (three attempts) → an
/// instructive error. `keychain` is the remembered entry, whose key is tried
/// only if it was remembered under the config's salt. Password buffers are
/// zeroized on drop and consumed immediately by the KDF; nothing here
/// retains or logs them.
pub(crate) fn resolve_key(
    security: &SecurityConfig,
    is_tty: bool,
    env_password: Option<Zeroizing<String>>,
    keychain: Option<Zeroizing<String>>,
    mut prompt: impl FnMut() -> Option<Zeroizing<String>>,
    mut try_key: impl FnMut(IndexKey) -> Result<(), String>,
) -> Result<(), String> {
    if !security.password_protected {
        return Ok(());
    }
    let salt = security.salt_bytes()?;

    if let Some(text) = keychain {
        match crate::keychain::remembered_key(&text, &salt) {
            Ok(key) => match attempt(&mut try_key, key) {
                Ok(()) => return Ok(()),
                Err(Rejection::WrongPassword) => {
                    let _ = writeln!(
                        io::stderr(),
                        "warning: the key remembered in the OS keychain no longer opens this index"
                    );
                }
                // Not a stale entry: say which, then fall through.
                Err(Rejection::Mismatch(detail)) => {
                    let _ = writeln!(io::stderr(), "warning: {}", detail);
                }
                Err(Rejection::Fatal(e)) => return Err(e),
            },
            Err(e) => {
                let _ = writeln!(io::stderr(), "warning: keychain entry: {}", e);
            }
        }
    }

    if let Some(password) = env_password.filter(|p| !p.is_empty()) {
        let key = derive_key(&password, &salt);
        drop(password);
        return attempt(&mut try_key, key).map_err(|rejection| match rejection {
            Rejection::WrongPassword => {
                format!("{} does not match this index's password", PASSWORD_ENV)
            }
            // Don't blame the env var for a cause that is not about it.
            Rejection::Mismatch(detail) => detail,
            Rejection::Fatal(e) => e,
        });
    }

    if !is_tty {
        return Err(format!(
            "the index is password-protected; run from a terminal, set {}, \
             or enable 'Remember on this device' in the GUI",
            PASSWORD_ENV
        ));
    }
    for _ in 0..3 {
        let Some(password) = prompt() else {
            return Err("failed to read password".to_string());
        };
        let key = derive_key(&password, &salt);
        drop(password);
        match attempt(&mut try_key, key) {
            Ok(()) => return Ok(()),
            // Only a wrong password is worth another attempt; the other
            // causes are facts about the index, and retrying makes the user
            // type a *correct* password twice more.
            Err(Rejection::WrongPassword) => {
                let _ = writeln!(io::stderr(), "Wrong password.");
            }
            Err(Rejection::Mismatch(e) | Rejection::Fatal(e)) => return Err(e),
        }
    }
    Err("wrong password (3 attempts)".to_string())
}

/// Why [`attempt`] turned a key down.
enum Rejection {
    /// Wrong for this index: another password may be worth a try.
    WrongPassword,
    /// A key mismatch not about the password; says which.
    Mismatch(String),
    /// Not a key mismatch at all (the database vanished, say).
    Fatal(String),
}

/// Tries one key, sorting a failure by what it means for the next source.
fn attempt(
    try_key: &mut impl FnMut(IndexKey) -> Result<(), String>,
    key: IndexKey,
) -> Result<(), Rejection> {
    try_key(key).map_err(|e| match db::key_mismatch_parts(&e) {
        Some((db::KeyMismatch::WrongPassword, _)) => Rejection::WrongPassword,
        Some((_, detail)) => Rejection::Mismatch(detail.to_string()),
        None => Rejection::Fatal(e),
    })
}

/// [`resolve_key`] wired to the real terminal, environment and keychain. With
/// no index at `db_path` there is nothing to check a key against, and the
/// first one offered is taken: the key the indexer builds the index under.
fn resolve_key_for_terminal(security: &SecurityConfig, db_path: &str) -> Result<(), String> {
    let keychain = if security.use_keychain {
        crate::keychain::load_entry(db_path).unwrap_or_else(|e| {
            let _ = writeln!(io::stderr(), "warning: {}", e);
            None
        })
    } else {
        None
    };
    resolve_key(
        security,
        std::io::stdin().is_terminal(),
        std::env::var(PASSWORD_ENV).ok().map(Zeroizing::new),
        keychain,
        || {
            rpassword::prompt_password("Index password: ")
                .ok()
                .map(Zeroizing::new)
        },
        |key| {
            db::set_process_key(Some(key));
            if Path::new(db_path).exists() {
                db::verify_process_key(db_path)
            } else {
                Ok(())
            }
        },
    )
}

/// `--index`: the indexer with no window. Indexes the configured folders and
/// keeps the index current, as the GUI does in automatic mode, until a
/// termination signal stops it the way closing the window stops the GUI
/// ([`quicksearch_core::shutdown`]). Returns only when it could not start.
///
/// The process is the index's one writer: it takes the instance lock, so it
/// and a GUI never index the same file. It leaves SQLite's `-wal` and `-shm`
/// files in place between writes and at exit ([`db::keep_sidecars`]), which a
/// search needs when it runs where it cannot write the index's folder.
fn run_indexer() -> i32 {
    let mut config = match Config::load() {
        Ok(c) => c,
        Err(e) => {
            let _ = writeln!(io::stderr(), "config: {}", e);
            return 2;
        }
    };
    let db_path = config.resolved_database_path();
    match IndexLock::hold(&db_path) {
        Ok(()) => {}
        Err(LockError::Held { pid }) => {
            let holder = pid.map_or_else(String::new, |pid| format!(" (process {})", pid));
            let _ = writeln!(
                io::stderr(),
                "QuickSearch is already running on the index at {}{}; only one process may write it.",
                db_path.display(),
                holder
            );
            return 1;
        }
        // As the GUI: a filesystem that cannot lock is no reason not to index.
        Err(LockError::Unsupported(why)) => {
            let _ = writeln!(
                io::stderr(),
                "warning: cannot lock the index ({}); starting anyway",
                why
            );
        }
    }
    if config.security.password_protected {
        if let Err(e) = resolve_key_for_terminal(&config.security, &db_path.to_string_lossy()) {
            let _ = writeln!(io::stderr(), "{}", e);
            return 2;
        }
    }
    // Before the coordinator opens its first connection.
    db::keep_sidecars();
    // The process exists to index: a config left in manual mode by the GUI's
    // Stop button indexes here all the same. Nothing writes the file back.
    config.indexing.auto_index = true;
    let folders = config.paths.indexing_paths.len();
    let coordinator = match IndexCoordinator::start(config, Arc::new(|| {})) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            let _ = writeln!(io::stderr(), "indexer: {}", e);
            return 2;
        }
    };
    // Without the handler a signal would end the process mid-write, with a
    // sandbox child left running: that is no way to run unattended.
    if let Err(e) = quicksearch_core::shutdown::install_signal_handler(coordinator) {
        let _ = writeln!(io::stderr(), "indexer: {}", e);
        return 2;
    }
    quicksearch_core::log_info!(
        "Indexing {} folder(s) into {}; SIGTERM or SIGINT stops it",
        folders,
        db_path.display()
    );
    // The coordinator's threads do the work; the handler ends the process.
    loop {
        std::thread::park();
    }
}

/// `--status`: what the index holds, read without a lock or a write, so it
/// runs beside an indexer and where it may only read the index's folder.
fn run_status(json: bool) -> i32 {
    let config = match Config::load() {
        Ok(c) => c,
        Err(e) => {
            let _ = writeln!(io::stderr(), "config: {}", e);
            return 2;
        }
    };
    let db_path = config.resolved_database_path();
    let no_index = |e: &str| {
        let _ = writeln!(
            io::stderr(),
            "No usable index at {}; run the GUI or `quicksearch --index` to build it.\n({})",
            db_path.display(),
            e
        );
        2
    };
    if config.security.password_protected {
        if !db_path.exists() {
            return no_index("there is no file there");
        }
        if let Err(e) = resolve_key_for_terminal(&config.security, &db_path.to_string_lossy()) {
            let _ = writeln!(io::stderr(), "{}", e);
            return 2;
        }
    }
    let status = match quicksearch_core::cli::index_status(&db_path.to_string_lossy()) {
        Ok(s) => s,
        Err(e) => return no_index(&e),
    };
    // The index with its write-ahead log, which holds what a running indexer
    // has written since its last checkpoint.
    let size = |p: &Path| std::fs::metadata(p).map_or(0, |m| m.len());
    let mut wal = db_path.clone().into_os_string();
    wal.push("-wal");
    let bytes = size(&db_path) + size(Path::new(&wal));
    let printed = if json {
        print_status_json(&mut io::stdout().lock(), &db_path.to_string_lossy(), bytes, &status)
    } else {
        print_status(&mut io::stdout().lock(), &db_path.to_string_lossy(), bytes, &status)
    };
    exit_code(&printed)
}

/// `--status` for a reader: one line a figure.
fn print_status(
    out: &mut impl Write,
    db_path: &str,
    bytes: u64,
    s: &quicksearch_core::cli::IndexStatus,
) -> io::Result<()> {
    let count = |n: i64| group_thousands(n.max(0) as u64);
    let last = s
        .last_full_run
        .map_or_else(|| "not yet".to_string(), |t| fmt_mtime(t as i64));
    writeln!(out, "Index            {}", scrub_controls(db_path))?;
    writeln!(out, "Size             {}", human_size(bytes))?;
    writeln!(out, "Files            {}", count(s.files))?;
    writeln!(out, "With text        {}", count(s.with_text))?;
    writeln!(out, "Text to read     {}", count(s.text_pending))?;
    writeln!(out, "Text failed      {}", count(s.text_failed))?;
    writeln!(out, "Last full run    {}", last)
}

/// `--status --json`: one object on one line. `last_full_run` is Unix
/// seconds, or null before the first.
fn print_status_json(
    out: &mut impl Write,
    db_path: &str,
    bytes: u64,
    s: &quicksearch_core::cli::IndexStatus,
) -> io::Result<()> {
    let mut line = String::from("{\"index\":");
    push_json_string(&mut line, db_path);
    let last = s.last_full_run.map_or_else(|| "null".to_string(), |t| t.to_string());
    line.push_str(&format!(
        ",\"bytes\":{},\"files\":{},\"with_text\":{},\"text_pending\":{},\"text_failed\":{},\"last_full_run\":{}}}",
        bytes, s.files, s.with_text, s.text_pending, s.text_failed, last
    ));
    writeln!(out, "{}", line)
}

fn run_query(cli: &Cli) -> i32 {
    let config = match Config::load() {
        Ok(c) => c,
        Err(e) => {
            let _ = writeln!(io::stderr(), "config: {}", e);
            return 2;
        }
    };
    let db_path = config.resolved_database_path();
    if config.security.password_protected {
        if !db_path.exists() {
            let _ = writeln!(
                io::stderr(),
                "No usable index at {}; run the GUI once to build it.",
                db_path.display()
            );
            return 2;
        }
        if let Err(e) = resolve_key_for_terminal(&config.security, &db_path.to_string_lossy()) {
            let _ = writeln!(io::stderr(), "{}", e);
            return 2;
        }
    }
    // Read-only: a search writes nothing to the index, and takes no instance
    // lock, so it runs beside an indexer and in a folder it cannot write.
    // There SQLite can create neither of its `-wal` and `-shm` files, and
    // reads the index only while both exist: while a process holds it open,
    // or after `--index`, which leaves them.
    let conn = match db::open_existing(&db_path.to_string_lossy(), false) {
        Ok(c) => c,
        Err(e) => {
            let _ = writeln!(
                io::stderr(),
                "No usable index at {}; run the GUI or `quicksearch --index` to build it.\n({})",
                db_path.display(),
                e
            );
            return 2;
        }
    };

    let split = split_for_cascade(&cli.query).map(|mut split| {
        // `--path` holds the results to the folder, given apart from the query
        // so that it holds whatever the query's text does: the folder spelled
        // byte for byte, where the `path:` filter folds ASCII case.
        if let Some(dir) = &cli.path {
            let filter = exact_subtree_filter(dir);
            split.filter_sql.push_str(" AND (");
            split.filter_sql.push_str(&filter.sql);
            split.filter_sql.push(')');
            split.filter_params.extend(filter.params);
        }
        split
    });
    let split = match split {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(io::stderr(), "query: {}", e);
            return 2;
        }
    };

    if cli.fuzzy {
        if let Some(warning) = config.search.fuzzy_edits_warning() {
            let _ = writeln!(io::stderr(), "warning: {}", warning);
        }
    }
    let options = SearchOptions {
        fuzzy: cli.fuzzy,
        fuzzy_max_edits: config.search.fuzzy_max_edits,
        limit: cli
            .limit
            .map_or(config.search.display_limit, NonZeroUsize::get),
        batch: config.search.results_per_page.max(1),
        session_ignores: Vec::new(),
    };
    let latest = AtomicU64::new(1);
    let mut hits: Vec<SearchHit> = Vec::new();
    let outcome = cascade::run(&conn, &split, &options, 1, &latest, &mut |batch| {
        hits.extend(batch)
    });

    match outcome {
        Ok(Some(outcome)) => {
            let printed = if cli.json {
                print_json(&mut io::stdout().lock(), &hits)
            } else {
                let tty = io::stdout().is_terminal();
                print_hits(&mut io::stdout().lock(), &hits, cli.long, tty)
            };
            let code = exit_code(&printed);
            if printed.is_ok() && outcome.limited {
                let _ = writeln!(
                    io::stderr(),
                    "(truncated at {} results; raise with --limit)",
                    hits.len()
                );
            }
            code
        }
        Ok(None) => 0, // unreachable: nothing cancels a CLI search
        Err(e) => {
            let _ = writeln!(io::stderr(), "search: {}", e);
            2
        }
    }
}

/// Writes one path per hit, or with `long` a detail line and a snippet.
/// Control characters are scrubbed only for a terminal (the way `ls` does
/// it): raw escape sequences in a filename can rewrite the line or reach the
/// clipboard via OSC 52. Piped output stays byte-exact.
fn print_hits(out: &mut impl Write, hits: &[SearchHit], long: bool, tty: bool) -> io::Result<()> {
    let color = long && tty && enable_vt();
    let show = |s: &str| -> String {
        if tty {
            scrub_controls(s).into_owned()
        } else {
            s.to_string()
        }
    };
    for hit in hits {
        if long {
            writeln!(
                out,
                "{:6.3}  {:>9}  {}  {}",
                hit.rank,
                human_size(hit.size),
                fmt_mtime(hit.mtime),
                show(&hit.path)
            )?;
            if let Some(snip) = &hit.snippet {
                writeln!(out, "        {}", render_snippet(snip, color, tty))?;
            }
        } else {
            writeln!(out, "{}", show(&hit.path))?;
        }
    }
    out.flush()
}

/// Writes one JSON object per hit, one per line, for a program to read:
///
/// ```text
/// {"path":"/d/a.txt","size":42,"mtime":1700000000,"rank":5.25,"field":"contents",
///  "snippet":{"text":"a needle here","ranges":[[2,8]],"truncated_start":false,"truncated_end":true}}
/// ```
///
/// `mtime` is Unix seconds. `field` says what matched, and so what the
/// snippet excerpts: `name`, `contents` or `path`. `ranges` are byte ranges
/// into `text`'s UTF-8, each `[start, end)`, sorted, apart, on character
/// boundaries. `snippet` is `null` where no window could be cut. Text is
/// byte-exact, as piped paths are: nothing is scrubbed or flattened, and a
/// line break inside it is escaped, so a line is always one hit.
fn print_json(out: &mut impl Write, hits: &[SearchHit]) -> io::Result<()> {
    let mut line = String::new();
    for hit in hits {
        line.clear();
        line.push_str("{\"path\":");
        push_json_string(&mut line, &hit.path);
        // A rank is finite by construction; JSON has no spelling for one
        // that is not.
        let rank = if hit.rank.is_finite() { hit.rank } else { 0.0 };
        let field = match hit.match_field() {
            MatchField::Name => "name",
            MatchField::Contents => "contents",
            MatchField::Path => "path",
        };
        line.push_str(&format!(
            ",\"size\":{},\"mtime\":{},\"rank\":{},\"field\":\"{}\",\"snippet\":",
            hit.size, hit.mtime, rank, field
        ));
        match &hit.snippet {
            None => line.push_str("null"),
            Some(snip) => {
                line.push_str("{\"text\":");
                push_json_string(&mut line, &snip.window);
                line.push_str(",\"ranges\":[");
                for (i, (start, end)) in snip.ranges.iter().enumerate() {
                    let comma = if i == 0 { "" } else { "," };
                    line.push_str(&format!("{}[{},{}]", comma, start, end));
                }
                line.push_str(&format!(
                    "],\"truncated_start\":{},\"truncated_end\":{}}}",
                    snip.truncated_start, snip.truncated_end
                ));
            }
        }
        line.push('}');
        writeln!(out, "{}", line)?;
    }
    out.flush()
}

/// Append `text` as a JSON string: quotes and backslashes escaped, every
/// control character as `\u00XX`, everything else as it is.
fn push_json_string(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// What a print ends in. A reader that stops early (`| head`) closed the
/// pipe because it has what it wanted, which is success, not an error.
fn exit_code(printed: &io::Result<()>) -> i32 {
    match printed {
        Ok(()) => 0,
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => 0,
        Err(e) => {
            let _ = writeln!(io::stderr(), "output: {}", e);
            2
        }
    }
}

/// Whether ANSI escapes will render. On Windows the console only interprets
/// them once `ENABLE_VIRTUAL_TERMINAL_PROCESSING` is set; anything that
/// refuses gets plain text rather than a screen of `\x1b[1m`.
#[cfg(not(windows))]
fn enable_vt() -> bool {
    true
}

#[cfg(windows)]
fn enable_vt() -> bool {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{
        GetConsoleMode, GetStdHandle, SetConsoleMode, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
        STD_OUTPUT_HANDLE,
    };

    unsafe {
        let handle = GetStdHandle(STD_OUTPUT_HANDLE);
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut mode = 0;
        if GetConsoleMode(handle, &mut mode) == 0 {
            return false;
        }
        mode & ENABLE_VIRTUAL_TERMINAL_PROCESSING != 0
            || SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0
    }
}

/// One-line snippet with matches emphasized (ANSI bold on TTYs).
fn render_snippet(snip: &quicksearch_core::snippet::Snippet, color: bool, tty: bool) -> String {
    // Each piece is scrubbed as it goes in, before the emphasis codes, so
    // the only escapes in the result are the ones put there here.
    let mut out = String::new();
    let push = |out: &mut String, piece: &str| {
        // Flattened *before* the scrub; `one_line` says why.
        let flat = one_line(piece);
        if tty {
            out.push_str(&scrub_controls(&flat));
        } else {
            out.push_str(&flat);
        }
    };
    if snip.truncated_start {
        out.push('…');
    }
    let mut cursor = 0;
    for &(start, end) in &snip.ranges {
        push(&mut out, &snip.window[cursor..start]);
        if color {
            out.push_str("\x1b[1m");
        }
        push(&mut out, &snip.window[start..end]);
        if color {
            out.push_str("\x1b[0m");
        }
        cursor = end;
    }
    push(&mut out, &snip.window[cursor..]);
    if snip.truncated_end {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use quicksearch_core::security::{generate_salt, salt_to_hex};

    fn protected() -> SecurityConfig {
        SecurityConfig {
            password_protected: true,
            salt: Some(salt_to_hex(&generate_salt())),
            use_keychain: false,
        }
    }

    fn mismatch() -> Result<(), String> {
        Err(format!(
            "{}wrong-password: index at /x: wrong password",
            db::KEY_MISMATCH_PREFIX
        ))
    }

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    /// The query `args` parse to.
    fn query(args: &[&str]) -> Cli {
        match parse(argv(args)) {
            Some(Ok(Command::Query(cli))) => cli,
            other => panic!("{args:?} should be a query, got {other:?}"),
        }
    }

    /// The message of the usage error `args` must be.
    fn usage_error(args: &[&str]) -> String {
        match parse(argv(args)) {
            Some(Err((2, message))) => {
                assert!(message.ends_with(USAGE), "{args:?}: usage appended");
                message
            }
            other => panic!("{args:?} should be a usage error, got {other:?}"),
        }
    }

    #[test]
    fn help_and_version_return_their_text_with_code_0() {
        for flag in ["-h", "--help"] {
            assert_eq!(parse(argv(&[flag])), Some(Err((0, USAGE.to_string()))));
        }
        for flag in ["-V", "--version"] {
            let Some(Err((0, text))) = parse(argv(&[flag])) else {
                panic!("{flag} should answer with code 0");
            };
            assert!(text.contains(crate::version::BUILD_ID), "{text}");
        }
        // Still flags after other flags, before any term.
        assert_eq!(
            parse(argv(&["--fuzzy", "-h"])).map(|r| r.map_err(|e| e.0)),
            Some(Err(0))
        );
    }

    #[test]
    fn only_empty_argv_opens_the_gui() {
        assert_eq!(parse(argv(&[])), None);
        // What used to fall through to the GUI as a possible windowing flag.
        usage_error(&["--some-winit-flag"]);
    }

    #[test]
    fn flags_without_terms_are_usage_errors() {
        for args in [
            &["--fuzzy"][..],
            &["--long", "--limit", "3"],
            &["--"],
            &["--fuzzy", "--"],
        ] {
            assert!(
                usage_error(args).starts_with("nothing to search for"),
                "{args:?}"
            );
        }
    }

    #[test]
    fn an_unknown_leading_flag_is_a_usage_error() {
        for flag in ["--frobnicate", "-x", "-", "--toggle"] {
            let message = usage_error(&[flag, "term"]);
            assert!(message.contains(&format!("'{flag}'")), "{message}");
        }
    }

    /// `-h` after a query is something to find, not a request for help.
    #[test]
    fn a_later_dash_word_is_a_term() {
        let cli = query(&["--fuzzy", "notes", "-h", "--limit", "0", "--", "-draft"]);
        assert_eq!(cli.query, "notes -h --limit 0 -- -draft");
        assert!(cli.fuzzy);
        assert_eq!(cli.limit, None);
    }

    #[test]
    fn double_dash_makes_the_rest_terms() {
        let cli = query(&["--long", "--", "-draft", "--help"]);
        assert_eq!(
            cli,
            Cli {
                query: "-draft --help".to_string(),
                fuzzy: false,
                limit: None,
                long: true,
                json: false,
                path: None,
            }
        );
        // Only the first one is the separator.
        assert_eq!(query(&["--", "--"]).query, "--");
    }

    #[test]
    fn json_is_an_output_form_of_its_own() {
        let cli = query(&["--json", "--limit", "3", "--", "-draft"]);
        assert!(cli.json && !cli.long);
        assert_eq!(cli.query, "-draft");
        assert_eq!(query(&["notes", "--json"]).query, "notes --json");
        for args in [
            &["--json", "--long", "term"][..],
            &["--long", "--json", "term"],
        ] {
            assert!(
                usage_error(args).starts_with("--json and --long"),
                "{args:?}"
            );
        }
    }

    /// Both spellings; the folder is taken as given, dashes and spaces and all.
    #[test]
    fn path_takes_a_folder() {
        assert_eq!(
            query(&["--path", "/d/a b", "term"]).path.as_deref(),
            Some("/d/a b")
        );
        assert_eq!(query(&["--path=/d", "term"]).path.as_deref(), Some("/d"));
        assert_eq!(
            query(&["--path", "--json", "term"]).path.as_deref(),
            Some("--json")
        );
        assert_eq!(query(&["term"]).path, None);
        for args in [
            &["--path"][..],
            &["--path=", "term"],
            &["--path", "", "term"],
        ] {
            assert!(usage_error(args).starts_with("--path requires"), "{args:?}");
        }
        // Not a prefix match: another flag that only begins like it.
        usage_error(&["--pathological", "term"]);
    }

    #[test]
    fn index_stands_alone() {
        assert_eq!(parse(argv(&["--index"])), Some(Ok(Command::Index)));
        for args in [
            &["--index", "term"][..],
            &["--index", "--json"],
            &["--fuzzy", "--index"],
            &["--index", "--"],
        ] {
            assert!(
                usage_error(args).starts_with("--index takes no"),
                "{args:?}"
            );
        }
        // From the first term on it is a word to search for.
        assert_eq!(query(&["notes", "--index"]).query, "notes --index");
        assert_eq!(query(&["--", "--index"]).query, "--index");
    }

    #[test]
    fn status_takes_json_alone_on_either_side() {
        assert_eq!(parse(argv(&["--status"])), Some(Ok(Command::Status { json: false })));
        for args in [&["--status", "--json"][..], &["--json", "--status"]] {
            assert_eq!(parse(argv(args)), Some(Ok(Command::Status { json: true })), "{args:?}");
        }
        for args in [
            &["--status", "term"][..],
            &["--status", "--long"],
            &["--status", "--json", "--json"],
            &["--status", "--"],
            &["--long", "--status"],
            &["--json", "--status", "term"],
        ] {
            assert!(
                usage_error(args).starts_with("--status takes no argument but --json"),
                "{args:?}"
            );
        }
        // From the first term on it is a word to search for.
        assert_eq!(query(&["notes", "--status"]).query, "notes --status");
        assert_eq!(query(&["--", "--status"]).query, "--status");
    }

    #[test]
    fn status_prints_one_line_a_figure_and_one_json_object() {
        let s = quicksearch_core::cli::IndexStatus {
            files: 12_345,
            with_text: 3_456,
            text_pending: 12,
            text_failed: 3,
            last_full_run: None,
        };
        let mut out = Vec::new();
        print_status(&mut out, "/i/index.sqlite", 2048, &s).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.lines().count(), 7, "{text}");
        assert!(text.contains("Files            12,345"), "{text}");
        assert!(text.contains("Last full run    not yet"), "{text}");
        let mut out = Vec::new();
        print_status_json(&mut out, "/i/\"q\"\n.sqlite", 2048, &s).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(
            text,
            "{\"index\":\"/i/\\\"q\\\"\\u000a.sqlite\",\"bytes\":2048,\"files\":12345,\"with_text\":3456,\
             \"text_pending\":12,\"text_failed\":3,\"last_full_run\":null}\n"
        );
        let s = quicksearch_core::cli::IndexStatus { last_full_run: Some(1_700_000_000), ..s };
        let mut out = Vec::new();
        print_status_json(&mut out, "/i", 0, &s).unwrap();
        assert!(String::from_utf8(out).unwrap().ends_with(",\"last_full_run\":1700000000}\n"));
    }

    /// Both spellings, since only one of them goes through `it.next()`.
    #[test]
    fn a_non_numeric_limit_is_a_usage_error() {
        for args in [
            &["--limit", "x", "term"][..],
            &["--limit=x", "term"],
            &["--limit=", "term"],
            &["--limit", "-3", "term"],
            &["--limit"],
        ] {
            assert!(
                usage_error(args).starts_with("--limit requires"),
                "{args:?}"
            );
        }
    }

    /// `0` would print nothing and then "(truncated at 0 results...)".
    #[test]
    fn a_zero_limit_is_a_usage_error() {
        usage_error(&["--limit", "0", "term"]);
        usage_error(&["--limit=0", "term"]);
    }

    #[test]
    fn an_overflowing_limit_is_a_usage_error() {
        let past = format!("{}0", usize::MAX);
        usage_error(&["--limit", &past, "term"]);
        usage_error(&[&format!("--limit={past}"), "term"]);
    }

    /// No upper bound: the cascade saturates its arithmetic instead.
    #[test]
    fn a_usize_max_limit_is_accepted() {
        let max = usize::MAX.to_string();
        assert_eq!(
            query(&["--limit", &max, "term"]).limit,
            NonZeroUsize::new(usize::MAX)
        );
        let cli = query(&[&format!("--limit={max}"), "term"]);
        assert_eq!(cli.limit, NonZeroUsize::new(usize::MAX));
        assert_eq!(query(&["--limit", "7", "term"]).limit, NonZeroUsize::new(7));
    }

    #[cfg(unix)]
    #[test]
    fn a_non_utf8_argument_is_a_term_not_a_panic() {
        use std::os::unix::ffi::OsStringExt;
        let args = args_from(&[OsString::from_vec(vec![b'a', 0xff])]);
        assert_eq!(args, ["a\u{FFFD}"]);
        let Some(Ok(Command::Query(cli))) = parse(args) else {
            panic!("a term that is not Unicode should be a query");
        };
        assert_eq!(cli.query, "a\u{FFFD}");
    }

    /// A writer whose reader has gone, as `| head` leaves stdout.
    struct ClosedPipe;

    impl Write for ClosedPipe {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn hit(path: &str) -> SearchHit {
        SearchHit {
            file_id: 1,
            name: path.rsplit('/').next().unwrap_or(path).to_string(),
            path: path.to_string(),
            size: 42,
            mtime: 0,
            rank: 1.0,
            stage: 1,
            snippet: None,
        }
    }

    #[test]
    fn a_closed_pipe_is_reported_as_broken_pipe() {
        let hits = [hit("/d/a.txt")];
        for long in [false, true] {
            let printed = print_hits(&mut ClosedPipe, &hits, long, false);
            assert_eq!(
                printed.as_ref().map_err(|e| e.kind()),
                Err(io::ErrorKind::BrokenPipe)
            );
            assert_eq!(exit_code(&printed), 0, "a closed pipe is success");
        }
        let other = Err(io::Error::other("disk full"));
        assert_eq!(exit_code(&other), 2, "any other write error is not");
        assert_eq!(exit_code(&Ok(())), 0);
    }

    /// Piped output is byte-exact: no scrub, one path per line.
    #[test]
    fn piped_hits_print_one_raw_path_per_line() {
        let hits = [hit("/d/a.txt"), hit("/d/b\x1b[2Jc.txt")];
        let mut out = Vec::new();
        print_hits(&mut out, &hits, false, false).unwrap();
        assert_eq!(out, b"/d/a.txt\n/d/b\x1b[2Jc.txt\n");
    }

    /// One object a line, whatever the text holds: a line break, a quote, a
    /// backslash and an escape sequence are all inside their string.
    #[test]
    fn json_hits_print_one_object_per_line() {
        let mut named = hit("/d/a \"b\"\\c\n.txt");
        named.rank = 3.25;
        let mut found = hit("/d/é.txt");
        found.stage = 5;
        found.rank = f64::NAN;
        found.snippet = Some(quicksearch_core::snippet::Snippet {
            window: "x\r\né\x1b[2J\ty".to_string(),
            ranges: vec![(3, 5), (10, 11)],
            truncated_start: true,
            truncated_end: false,
        });
        let mut path_hit = hit("/d/sub/z");
        path_hit.stage = 9;
        let mut out = Vec::new();
        print_json(&mut out, &[named, found, path_hit]).unwrap();
        let out = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(
            lines,
            [
                r#"{"path":"/d/a \"b\"\\c\u000a.txt","size":42,"mtime":0,"rank":3.25,"field":"name","snippet":null}"#,
                concat!(
                    r#"{"path":"/d/é.txt","size":42,"mtime":0,"rank":0,"field":"contents","#,
                    r#""snippet":{"text":"x\u000d\u000aé\u001b[2J\u0009y","ranges":[[3,5],[10,11]],"#,
                    r#""truncated_start":true,"truncated_end":false}}"#
                ),
                r#"{"path":"/d/sub/z","size":42,"mtime":0,"rank":1,"field":"path","snippet":null}"#,
            ]
        );
        assert!(out.ends_with('\n'));
    }

    #[test]
    fn a_json_string_escapes_what_json_must() {
        let mut out = String::new();
        push_json_string(&mut out, "a\"b\\c\0\x1f\x7f é\u{2028}😀");
        assert_eq!(out, "\"a\\\"b\\\\c\\u0000\\u001f\x7f é\u{2028}😀\"");
        let mut empty = String::new();
        push_json_string(&mut empty, "");
        assert_eq!(empty, "\"\"");
    }

    #[test]
    fn a_closed_pipe_under_json_is_a_broken_pipe() {
        let printed = print_json(&mut ClosedPipe, &[hit("/d/a.txt")]);
        assert_eq!(
            printed.as_ref().map_err(|e| e.kind()),
            Err(io::ErrorKind::BrokenPipe)
        );
        assert_eq!(exit_code(&printed), 0);
    }

    /// Breaks print as spaces piped or not; a terminal also gets the OSC 52
    /// escape scrubbed, leaving the emphasis codes the only escapes.
    #[test]
    fn a_snippet_prints_on_one_line() {
        let snip = quicksearch_core::snippet::Snippet {
            window: "a\nb\r\nc\td\x1b]52;c;eA==\x07e".to_string(),
            ranges: vec![(2, 3)],
            truncated_start: true,
            truncated_end: false,
        };
        let mut long = hit("/d/a.txt");
        long.snippet = Some(snip.clone());
        let mut out = Vec::new();
        print_hits(&mut out, &[long], true, false).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(out.lines().count(), 2, "{out:?}");
        assert!(
            out.ends_with("        …a b  c d\x1b]52;c;eA==\x07e\n"),
            "{out:?}"
        );

        let scrubbed = "  c d\u{fffd}]52;c;eA==\u{fffd}e";
        assert_eq!(
            render_snippet(&snip, false, true),
            format!("…a b{scrubbed}")
        );
        assert_eq!(
            render_snippet(&snip, true, true),
            format!("…a \x1b[1mb\x1b[0m{scrubbed}")
        );
    }

    #[test]
    fn unprotected_needs_nothing() {
        let sec = SecurityConfig::default();
        let res = resolve_key(
            &sec,
            false,
            None,
            None,
            || panic!("must not prompt"),
            |_| panic!("must not try a key"),
        );
        assert!(res.is_ok());
    }

    #[test]
    fn protected_without_salt_is_a_hard_error() {
        let sec = SecurityConfig {
            password_protected: true,
            salt: None,
            use_keychain: false,
        };
        let res = resolve_key(&sec, true, None, None, || None, |_| Ok(()));
        assert!(res.unwrap_err().contains("no salt"));
    }

    /// What the keychain would hold for `key_hex` under `sec`'s salt.
    fn remembered(sec: &SecurityConfig, key_hex: &str) -> Option<Zeroizing<String>> {
        let salt = sec.salt.as_deref().expect("a protected config has a salt");
        Some(crate::keychain::entry_text(salt, key_hex))
    }

    #[test]
    fn keychain_key_wins_without_prompting() {
        let sec = protected();
        let hex = "ab".repeat(32);
        let mut tried = 0;
        let res = resolve_key(
            &sec,
            true,
            Some(Zeroizing::new("unused".to_string())),
            remembered(&sec, &hex),
            || panic!("must not prompt"),
            |key| {
                tried += 1;
                assert_eq!(key.to_hex(), hex);
                Ok(())
            },
        );
        assert!(res.is_ok());
        assert_eq!(tried, 1);
    }

    #[test]
    fn stale_keychain_falls_through_to_env() {
        let sec = protected();
        let mut calls = 0;
        let res = resolve_key(
            &sec,
            false,
            Some(Zeroizing::new("pw".to_string())),
            remembered(&sec, &"cd".repeat(32)),
            || panic!("must not prompt"),
            |_| {
                calls += 1;
                if calls == 1 {
                    mismatch() // the stale keychain key
                } else {
                    Ok(()) // the env-derived key
                }
            },
        );
        assert!(res.is_ok());
        assert_eq!(calls, 2);
    }

    #[test]
    fn malformed_keychain_entry_is_skipped() {
        let sec = protected();
        let res = resolve_key(
            &sec,
            false,
            Some(Zeroizing::new("pw".to_string())),
            remembered(&sec, "not hex at all"),
            || panic!("must not prompt"),
            |_| Ok(()),
        );
        assert!(res.is_ok(), "bad keychain data must not be fatal");
    }

    /// An entry remembered for an earlier password, or in the old format
    /// with no salt, is never tried: the next source decides.
    #[test]
    fn a_stale_keychain_entry_is_not_tried() {
        let sec = protected();
        let derived = derive_key("pw", &sec.salt_bytes().unwrap()).to_hex();
        let earlier = SecurityConfig {
            salt: Some(salt_to_hex(&[0x11; 16])),
            ..protected()
        };
        let unsalted = Some(Zeroizing::new("ab".repeat(32)));
        for stale in [remembered(&earlier, &"ab".repeat(32)), unsalted] {
            let mut tried = Vec::new();
            let res = resolve_key(
                &sec,
                false,
                Some(Zeroizing::new("pw".to_string())),
                stale,
                || panic!("must not prompt"),
                |key| {
                    tried.push(key.to_hex());
                    Ok(())
                },
            );
            assert!(res.is_ok());
            assert_eq!(tried, vec![derived.clone()], "only the env password's key");
        }
    }

    #[test]
    fn wrong_env_password_fails_without_prompting() {
        let sec = protected();
        let res = resolve_key(
            &sec,
            true, // even on a TTY: a wrong explicit secret is an error, not a prompt
            Some(Zeroizing::new("wrong".to_string())),
            None,
            || panic!("must not prompt"),
            |_| mismatch(),
        );
        assert!(res.unwrap_err().contains(PASSWORD_ENV));
    }

    /// A set-but-empty variable is unset, not a wrong password: without a
    /// terminal the error says how to unlock, and with one the prompt runs.
    #[test]
    fn an_empty_env_password_counts_as_unset() {
        let sec = protected();
        let empty = || Some(Zeroizing::new(String::new()));
        let err = resolve_key(
            &sec,
            false,
            empty(),
            None,
            || panic!("must not prompt"),
            |_| panic!("must not try a key"),
        )
        .unwrap_err();
        assert!(err.contains("run from a terminal"), "{err}");
        assert!(!err.contains("does not match"), "{err}");

        let mut prompts = 0;
        let res = resolve_key(
            &sec,
            true,
            empty(),
            None,
            || {
                prompts += 1;
                Some(Zeroizing::new("pw".to_string()))
            },
            |_| Ok(()),
        );
        assert!(res.is_ok());
        assert_eq!(prompts, 1, "the prompt is the next source");
    }

    #[test]
    fn no_tty_no_sources_is_instructive() {
        let sec = protected();
        let err = resolve_key(&sec, false, None, None, || None, |_| Ok(())).unwrap_err();
        assert!(err.contains(PASSWORD_ENV));
        assert!(err.contains("Remember on this device"));
    }

    #[test]
    fn prompt_retries_then_succeeds() {
        let sec = protected();
        let mut prompts = 0;
        let mut tries = 0;
        let res = resolve_key(
            &sec,
            true,
            None,
            None,
            || {
                prompts += 1;
                Some(Zeroizing::new(format!("attempt{}", prompts)))
            },
            |_| {
                tries += 1;
                if tries < 2 {
                    mismatch()
                } else {
                    Ok(())
                }
            },
        );
        assert!(res.is_ok());
        assert_eq!(prompts, 2);
    }

    #[test]
    fn prompt_gives_up_after_three_wrong_passwords() {
        let sec = protected();
        let mut prompts = 0;
        let err = resolve_key(
            &sec,
            true,
            None,
            None,
            || {
                prompts += 1;
                Some(Zeroizing::new("nope".to_string()))
            },
            |_| mismatch(),
        )
        .unwrap_err();
        assert_eq!(prompts, 3);
        assert!(err.contains("3 attempts"));
    }

    #[test]
    fn unreadable_prompt_is_an_error() {
        let sec = protected();
        let err = resolve_key(&sec, true, None, None, || None, |_| Ok(())).unwrap_err();
        assert!(err.contains("failed to read password"));
    }

    #[test]
    fn non_mismatch_errors_are_fatal_immediately() {
        // e.g. the database vanished: retrying the password would mislead.
        let sec = protected();
        let err = resolve_key(
            &sec,
            true,
            None,
            None,
            || Some(Zeroizing::new("pw".to_string())),
            |_| Err("Failed to open database at /x: unable to open database file".to_string()),
        )
        .unwrap_err();
        assert!(err.contains("unable to open"));
    }
}
