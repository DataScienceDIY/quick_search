//! End-to-end timing and syscall accounting for a full indexing run.
//!
//! [`walkprobe`](walkprobe.rs) covers phase 1 alone; this covers the whole
//! pipeline: parallel walk, `files` writes and content extraction.
//!
//! ```text
//! cargo build -p quicksearch-core --example indexprobe --release
//! ./target/release/examples/indexprobe gen  /tmp/qs-bench
//! ./target/release/examples/indexprobe cold /tmp/qs-bench /tmp/qs-bench.db
//! ./target/release/examples/indexprobe warm /tmp/qs-bench /tmp/qs-bench.db
//! ```
//!
//! `cold` deletes the database first; `warm` re-runs untouched, the case that
//! must stay at one `stat` per file. `touch <tree> [n]` moves on the mtime of
//! every n-th file (default 5), so the next `warm` rewrites that share of the
//! rows; it changes the tree, so run it on a copy. `evict <tree> [db]` drops
//! both from the page cache.
//!
//! `seconds` ends when the run's own work does; `to idle` adds the maintenance
//! pass. Judge a change on a busy machine by `cpu`, user plus system time
//! until idle, and by the byte counts.
//!
//! The run modes inspect nothing themselves, so every syscall a trace
//! attributes to the tree is the indexer's:
//!
//! ```text
//! strace -f -y -o /tmp/t.log \
//!     -e trace=openat,statx,newfstatat,fstat,read,pread64,readlink,close,getdents64,lseek \
//!     ./target/release/examples/indexprobe cold /tmp/qs-bench /tmp/qs-bench.db
//! grep -oP '^\d+ \K[a-z0-9_]+' <(grep '/tmp/qs-bench/' /tmp/t.log) | sort | uniq -c
//! ```
//!
//! From the environment:
//!
//! - `QSB_SCALE=<n>`: `gen` writes n thousand files.
//! - `QSB_HASH_LENGTH=<bytes>`: `[processing] hash_length`, pricing the read
//!   cost [`hashprobe`](hashprobe.rs) leaves out.
//! - `QSB_IGNORE=<pattern,...>`: ignore patterns on top of the defaults, which
//!   hold no full-path pattern and so skip that test.
//! - `QSB_WORKERS=<n>`: the tree's walker count (`indexing.root_workers`), in
//!   place of the one picked from its mount (4 local, 16 network).
//! - `QSB_KEY=<64 hex digits>`: an encrypted index; `warm` needs the key
//!   `cold` had.
//! - `QSB_SANDBOX=<path to a built quicksearch binary>`: parse PDFs, audio and
//!   legacy Office files in its sandbox children, as the app does
//!   (`extract::sandbox`), not in-process.
//! - `QSB_JSON=1`: the summary as one JSON object on stdout too. Harnesses
//!   outside this repository parse it: add keys, never change one.

mod common;

use std::alloc::{GlobalAlloc, Layout};

// `Counting` wraps the allocator the shipped binaries install, so the
// throughput figures describe a real build.
use quicksearch_core::platform::Allocator as Inner;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use common::{evict, mib, Io};

// ---------------------------------------------------------------------------
// Allocation accounting
// ---------------------------------------------------------------------------

/// [`Inner`] with allocation accounting, installed in this binary only.
/// Global atomics, not `benches/alloc`'s per-thread `Cell`s: the work spreads
/// over several pools and nothing else runs here, so a global count is the
/// run. The contended atomics cost throughput, so compare only against
/// another instrumented build.
struct Counting;

static ALLOCS: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
static LIVE: AtomicU64 = AtomicU64::new(0);
static PEAK_LIVE: AtomicU64 = AtomicU64::new(0);

#[inline]
fn note_alloc(size: usize) {
    ALLOCS.fetch_add(1, Ordering::Relaxed);
    ALLOC_BYTES.fetch_add(size as u64, Ordering::Relaxed);
    let live = LIVE.fetch_add(size as u64, Ordering::Relaxed) + size as u64;
    PEAK_LIVE.fetch_max(live, Ordering::Relaxed);
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { Inner.alloc(l) };
        if !p.is_null() {
            note_alloc(l.size());
        }
        p
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        let p = unsafe { Inner.alloc_zeroed(l) };
        if !p.is_null() {
            note_alloc(l.size());
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size() as u64, Ordering::Relaxed);
        unsafe { Inner.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let q = unsafe { Inner.realloc(p, l, new) };
        if !q.is_null() {
            let (old, new) = (l.size() as u64, new as u64);
            ALLOC_BYTES.fetch_add(new.saturating_sub(old), Ordering::Relaxed);
            let live = if new >= old {
                LIVE.fetch_add(new - old, Ordering::Relaxed) + (new - old)
            } else {
                LIVE.fetch_sub(old - new, Ordering::Relaxed) - (old - new)
            };
            PEAK_LIVE.fetch_max(live, Ordering::Relaxed);
        }
        q
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

use std::time::{Duration, Instant};

use quicksearch_core::config::Config;
use quicksearch_core::indexing::{IndexingService, IndexingStatus};
use quicksearch_core::testutil;

/// Text files the walk's head read covers whole, so never reopened.
const SMALL_TEXT: usize = 800;
/// Text files past `hash_length`, which extraction must still read.
const LARGE_TEXT: usize = 100;
/// Files no extractor claims: a control group whose cost must not move.
const BINARY: usize = 100;

/// The generated tree's scale (`QSB_SCALE`), with the mix fixed. The default
/// thousand files is dominated by fixed start-up; the difference between two
/// scales separates it from per-file cost.
fn scale() -> usize {
    std::env::var("QSB_SCALE")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n| *n >= 1)
        .unwrap_or(1)
}

const WORDS: &[&str] = &[
    "alpha",
    "beta",
    "gamma",
    "delta",
    "epsilon",
    "zeta",
    "eta",
    "theta",
    "quick",
    "brown",
    "fox",
    "jumps",
    "over",
    "lazy",
    "dog",
    "indexer",
    "rust",
    "cargo",
    "sqlite",
    "baloo",
    "tokenizer",
    "trigram",
    "snippet",
    "ocean",
    "forest",
    "mountain",
    "river",
    "valley",
    "bridge",
    "tunnel",
    "morning",
    "afternoon",
    "evening",
    "midnight",
    "yesterday",
    "today",
];

/// Deterministic, so two runs index byte-identical trees.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }

    fn in_range(&mut self, lo: usize, hi: usize) -> usize {
        lo + (self.next() as usize) % (hi - lo)
    }
}

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_default();
    let tree = PathBuf::from(
        std::env::args()
            .nth(2)
            .expect("usage: indexprobe <gen|evict|touch|cold|warm> <tree> [db|n]"),
    );

    match mode.as_str() {
        "gen" => generate(&tree),
        "evict" => {
            let db = std::env::args().nth(3).map(PathBuf::from);
            let (files, bytes) = evict(&tree, db.as_deref());
            eprintln!(
                "evicted {} files ({}) from the page cache",
                files,
                mib(bytes)
            );
        }
        "touch" => {
            let nth = std::env::args()
                .nth(3)
                .map_or(5, |n| n.parse().expect("every n-th file"));
            touch(&tree, nth);
        }
        "cold" | "warm" => {
            let db = PathBuf::from(
                std::env::args()
                    .nth(3)
                    .expect("usage: indexprobe <cold|warm> <tree> <db>"),
            );
            if mode == "cold" {
                for suffix in ["", "-wal", "-shm"] {
                    let _ = std::fs::remove_file(format!("{}{}", db.display(), suffix));
                }
            }
            run(&mode, &tree, &db);
        }
        _ => {
            eprintln!("usage: indexprobe <gen|evict|touch|cold|warm> <tree> [db|n]");
            std::process::exit(2);
        }
    }
}

fn generate(tree: &Path) {
    let _ = std::fs::remove_dir_all(tree);
    std::fs::create_dir_all(tree).expect("create tree");

    let mut rng = Rng(0x5eed);
    let (mut small_bytes, mut large_bytes, mut bin_bytes) = (0usize, 0usize, 0usize);
    let scale = scale();
    let (small_text, large_text, binary) = (SMALL_TEXT * scale, LARGE_TEXT * scale, BINARY * scale);

    for i in 0..small_text {
        let dir = tree.join(format!("src/mod{}", i % (40 * scale)));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let ext = ["txt", "md", "rs", "json"][i % 4];
        let size = rng.in_range(200, 8 * 1024);
        let body = prose(&mut rng, size);
        small_bytes += body.len();
        std::fs::write(dir.join(format!("f{}.{}", i, ext)), body).expect("write");
    }

    for i in 0..large_text {
        let dir = tree.join(format!("docs/set{}", i % (10 * scale)));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let size = rng.in_range(8 * 1024 + 1, 200 * 1024);
        let body = prose(&mut rng, size);
        large_bytes += body.len();
        std::fs::write(dir.join(format!("doc{}.md", i)), body).expect("write");
    }

    for i in 0..binary {
        let dir = tree.join(format!("assets/set{}", i % (10 * scale)));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let n = rng.in_range(1024, 50 * 1024);
        let blob: Vec<u8> = (0..n).map(|_| (rng.next() & 0xff) as u8).collect();
        bin_bytes += blob.len();
        std::fs::write(dir.join(format!("blob{}.bin", i)), blob).expect("write");
    }

    let total = small_text + large_text + binary;
    eprintln!("generated {} files under {}", total, tree.display());
    eprintln!(
        "  text <= 8 KiB : {:5} files, {:8.1} MiB  (head covers the whole file)",
        small_text,
        small_bytes as f64 / (1024.0 * 1024.0)
    );
    eprintln!(
        "  text >  8 KiB : {:5} files, {:8.1} MiB  (extraction must read it)",
        large_text,
        large_bytes as f64 / (1024.0 * 1024.0)
    );
    eprintln!(
        "  binary        : {:5} files, {:8.1} MiB  (no extractor; control group)",
        binary,
        bin_bytes as f64 / (1024.0 * 1024.0)
    );
}

/// Move on the mtime of every `nth` file under `tree` by two seconds, past the
/// whole-second stamp, in name order.
fn touch(tree: &Path, nth: usize) {
    let mut files: Vec<PathBuf> = Vec::new();
    let mut dirs = vec![tree.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).expect("read dir").flatten() {
            match entry.file_type() {
                Ok(t) if t.is_dir() => dirs.push(entry.path()),
                Ok(t) if t.is_file() => files.push(entry.path()),
                _ => {}
            }
        }
    }
    files.sort();
    let mut touched = 0usize;
    for path in files.iter().step_by(nth.max(1)) {
        let at =
            path.metadata().and_then(|m| m.modified()).expect("mtime") + Duration::from_secs(2);
        testutil::set_mtime(path, at).expect("set mtime");
        touched += 1;
    }
    eprintln!("touched {} of {} files", touched, files.len());
}

fn prose(rng: &mut Rng, target: usize) -> String {
    let mut s = String::with_capacity(target + 16);
    while s.len() < target {
        s.push_str(WORDS[rng.next() as usize % WORDS.len()]);
        s.push(if rng.next().is_multiple_of(12) {
            '\n'
        } else {
            ' '
        });
    }
    s.truncate(target);
    s
}

/// What the WAL did during a run, sampled from its file size: growth between
/// samples is frames appended, a drop is a checkpoint, and the size it
/// dropped from bounds the copy-back. More frames means the load rewrites
/// pages; more copy-back means checkpointing too often, where checkpointing
/// less can be strictly cheaper.
#[derive(Default, Clone, Copy)]
struct WalStats {
    peak: u64,
    appended: u64,
    /// Sum of the sizes before each truncation; bounds the copy-back.
    copied_back: u64,
    checkpoints: u64,
}

/// Watch `path` until `stop`, at `SAMPLE` (1 ms): a sampler that misses a
/// small log's rise and fall reports neither.
fn sample_wal(
    path: PathBuf,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<WalStats> {
    const SAMPLE: Duration = Duration::from_millis(1);
    std::thread::spawn(move || {
        let mut stats = WalStats::default();
        let mut last = 0u64;
        while !stop.load(Ordering::Relaxed) {
            let now = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            if now > last {
                stats.appended += now - last;
            } else if now < last {
                // A shrink is a checkpoint; `last` bounds its copy-back.
                stats.checkpoints += 1;
                stats.copied_back += last;
            }
            stats.peak = stats.peak.max(now);
            last = now;
            std::thread::sleep(SAMPLE);
        }
        stats
    })
}

fn db_sizes(db: &Path) -> (u64, u64) {
    let len = |p: PathBuf| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    (
        len(db.to_path_buf()),
        len(PathBuf::from(format!("{}-wal", db.display()))),
    )
}

/// `[processing] hash_length` for this run, from `QSB_HASH_LENGTH`. The walk
/// pays for it and the content pass gets it back, so the knob has to be swept
/// end-to-end. Out-of-range values are clamped, with a warning.
fn hash_length_override() -> Option<usize> {
    std::env::var("QSB_HASH_LENGTH")
        .ok()
        .and_then(|v| v.parse().ok())
}

/// The tree's walker count for this run, from `QSB_WORKERS`: what
/// `indexing.root_workers` sets (clamped there to 1..=64).
fn workers_override() -> Option<usize> {
    std::env::var("QSB_WORKERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n| *n >= 1)
}

/// `s` as a JSON string, quotes included.
fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Install `QSB_KEY` (64 hex digits) process-wide before any connection
/// exists, as the GUI does after an unlock. Raw hex rather than a password
/// keeps Argon2id derivation out of the timed run.
fn install_key() {
    if let Ok(hex) = std::env::var("QSB_KEY") {
        let key = quicksearch_core::security::IndexKey::from_hex(hex.trim())
            .expect("QSB_KEY must be 64 hex digits");
        quicksearch_core::db::set_process_key(Some(key));
    }
}

fn run(mode: &str, tree: &Path, db: &Path) {
    let mut config = Config::default();
    if let Some(n) = hash_length_override() {
        config.processing.hash_length = n;
    }
    let hash_length = config.processing.hash_length;
    if let Ok(patterns) = std::env::var("QSB_IGNORE") {
        let patterns = patterns.split(',').map(str::to_string);
        config.indexing.ignore_patterns.extend(patterns);
    }
    let workers = workers_override();
    if let Some(n) = workers {
        // Keyed by the root as `paths.indexing_paths` spells it, so the tree is
        // listed there too.
        let root = tree.to_string_lossy().into_owned();
        config.paths.indexing_paths = vec![root.clone()];
        config.indexing.root_workers.insert(root, n);
    }
    install_key();
    if let Some(exe) = std::env::var_os("QSB_SANDBOX") {
        quicksearch_core::extract::sandbox::enable_sandbox(PathBuf::from(exe));
    }

    // Cleared so the phase summaries below belong to this run alone.
    quicksearch_core::log::clear();
    let io_start = Io::read();
    let (db_before, wal_before) = db_sizes(db);

    let wal_path = PathBuf::from(format!("{}-wal", db.display()));
    let wal_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let wal_sampler = sample_wal(wal_path, wal_stop.clone());

    let service = IndexingService::new();
    let cpu_start = common::cpu_time();
    let start = Instant::now();
    service
        .start_indexing(
            vec![tree.to_string_lossy().into_owned()],
            db.to_string_lossy().into_owned(),
            config,
            false,
        )
        .expect("start indexing");

    // Three hours, as in `memprobe`: a scale sweep runs hundreds of thousands
    // of files, and a run that times out reports nothing. Past this is a
    // hang, not a slow disk.
    let mut elapsed = None;
    let every = Duration::from_millis(1);
    testutil::run_to_idle(&service, Duration::from_secs(3 * 3600), every, |status| {
        // The run's own work ends where the maintenance pass begins.
        if matches!(status, IndexingStatus::Optimizing | IndexingStatus::Idle) {
            elapsed.get_or_insert_with(|| start.elapsed());
        }
    });
    let to_idle = start.elapsed();
    let elapsed = elapsed.unwrap_or(to_idle);
    let cpu = common::cpu_time().saturating_sub(cpu_start);
    wal_stop.store(true, Ordering::Relaxed);
    let wal = wal_sampler.join().unwrap_or_default();

    // Count what was indexed rather than assuming `gen`'s tree, so the rate
    // holds for any tree.
    let total = quicksearch_core::db::open_existing(&db.to_string_lossy(), false)
        .and_then(|c| quicksearch_core::db::repo::row_count(&c))
        .expect("count the indexed rows");

    // Read once idle, so the maintenance pass's checkpoint is inside the totals.
    let io = Io::read().since(&io_start);
    let (db_after, wal_after) = db_sizes(db);
    let per_file = |n: u64| {
        if total == 0 {
            "-".to_string()
        } else {
            format!("{:.0} B/file", n as f64 / total as f64)
        }
    };

    eprintln!(
        "\n{}: {:?} ({:.0} files/sec over {} files, hash_length {})",
        mode,
        elapsed,
        total as f64 / elapsed.as_secs_f64(),
        total,
        hash_length,
    );

    eprintln!(
        "  cpu     {:.3}s   to idle {:.3}s",
        cpu.as_secs_f64(),
        to_idle.as_secs_f64()
    );

    // One log line per root per phase: the walk/extract split without `perf`.
    let mut phases = Vec::new();
    for line in quicksearch_core::log::snapshot() {
        let m = &line.text;
        if m.contains("walk done")
            || m.contains("walk ended early")
            || m.contains("content done")
            || m.contains("stale cleanup")
            || m.contains("indexing complete")
        {
            eprintln!("  phase   {}", m);
            phases.push(m.clone());
        }
    }

    let allocs = ALLOCS.load(Ordering::Relaxed);
    eprintln!(
        "  wal     peak {}, {} appended, {} copied back over {} checkpoint(s)",
        mib(wal.peak),
        mib(wal.appended),
        mib(wal.copied_back),
        wal.checkpoints,
    );
    eprintln!(
        "  memory  {} allocations ({:.1} per file), {} churned, peak live {}, VmHWM {}",
        allocs,
        allocs as f64 / total.max(1) as f64,
        mib(ALLOC_BYTES.load(Ordering::Relaxed)),
        mib(PEAK_LIVE.load(Ordering::Relaxed)),
        mib(common::vm_hwm().unwrap_or(0)),
    );
    eprintln!(
        "  index   {} -> {}   wal {} -> {}",
        mib(db_before),
        mib(db_after),
        mib(wal_before),
        mib(wal_after),
    );
    eprintln!(
        "  syscall {} reads, {} writes   ({:.1} reads/file, {:.1} writes/file)",
        io.syscr,
        io.syscw,
        io.syscr as f64 / total.max(1) as f64,
        io.syscw as f64 / total.max(1) as f64,
    );
    eprintln!(
        "  bytes   rchar {} / wchar {}   (through the syscall layer, cache included)",
        mib(io.rchar),
        mib(io.wchar),
    );
    if std::env::var_os("QSB_JSON").is_some() {
        let phases: Vec<String> = phases.iter().map(|p| json_string(p)).collect();
        println!(
            "{{\"mode\":{},\"seconds\":{:.6},\"files\":{},\"hash_length\":{},\"workers\":{},\"phases\":[{}],\"syscr\":{},\"syscw\":{},\"rchar\":{},\"wchar\":{},\"vm_hwm\":{},\"cpu_seconds\":{:.6},\"idle_seconds\":{:.6},\"wal_appended\":{},\"index_bytes\":{},\"allocs\":{}}}",
            json_string(mode),
            elapsed.as_secs_f64(),
            total,
            hash_length,
            workers.map_or("null".to_string(), |n| n.to_string()),
            phases.join(","),
            io.syscr,
            io.syscw,
            io.rchar,
            io.wchar,
            common::vm_hwm().unwrap_or(0),
            cpu.as_secs_f64(),
            to_idle.as_secs_f64(),
            wal.appended,
            db_after,
            allocs,
        );
    }
    if io.read_bytes == 0 && io.write_bytes == 0 {
        eprintln!(
            "  disk    not reported for this filesystem (virtiofs/tmpfs); \
             use rchar/wchar and the index sizes above"
        );
    } else {
        eprintln!(
            "  disk    read {} / written {} (cancelled {})   ->  {} written",
            mib(io.read_bytes),
            mib(io.write_bytes),
            mib(io.cancelled),
            per_file(io.write_bytes.saturating_sub(io.cancelled)),
        );
    }
}
