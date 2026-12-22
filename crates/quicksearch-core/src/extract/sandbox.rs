//! The extraction sandbox. A binary that calls [`run_child_or_enable`] parses
//! every file of a sandboxed format in a child process of its own, under CPU
//! and memory limits. The sandboxed formats (`Format::sandboxed` in the
//! parent module) are the ones parsed mostly by third-party code that can
//! recurse or allocate without bound on crafted input, and a stack overflow
//! or a failed allocation aborts the process past `catch_unwind`:
//! - PDF: lopdf's loader recurses without bound (an indirect `/Length`
//!   naming a stream whose own `/Length` is indirect, thousands deep; an
//!   object stream whose `/Length` lives inside it), so does the Type1 font
//!   parser, and loading inflates without a cap.
//! - Audio: lofty sizes a Vorbis comment list (FLAC, Ogg, Opus) from the
//!   count the file declares, past its own allocation limit, so a damaged
//!   FLAC of a few hundred bytes asks for 80 GB.
//! - Legacy Office (doc, xls, ppt): cfb's compound-file reader, over sector
//!   tables the file chooses.
//!
//! In the child, each of these fails the one file. A binary that enables no
//! sandbox (core's tests, the examples) parses every format in-process.
//!
//! One child per file. Starting it costs about 1.5 ms of CPU, so reading an
//! MP3's tags takes about 1.6 ms in all. A child reused for many files would
//! save most of that, but one file's parse could then reach the next one's:
//! considered, and declined for the isolation.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use super::{ExtractError, Limits, Scratch};

/// `argv[1]` of a sandbox child: `<exe> --qs-extract-child <parent's pid>
/// <mime> <read limit> <text limit> <path>`.
const SANDBOX_FLAG: &str = "--qs-extract-child";

/// The child's exit status for a file that failed to parse; its stdout
/// carries the reason. 0 carries the text; any status but these and
/// [`EXIT_UNLIMITED`], a signal included, reads as a crash, or after a stop's
/// kill as cancelled.
const EXIT_FAILED: i32 = 2;

/// The child's exit status when it could not limit itself, and so read nothing.
const EXIT_UNLIMITED: i32 = 3;

/// CPU time one child may spend. PDF's work budget ends rendering within a
/// few seconds; the rest is for loading, which nothing else bounds. Tags and
/// legacy Office text take far less.
const CHILD_CPU: Duration = Duration::from_secs(60);

/// Heap one child may hold, on top of what the process maps anyway
/// ([`crate::platform::spawn_limited`]). A ceiling, not a budget: the
/// largest real documents measured here hold a tenth of it (a 16 MB PDF at
/// 150 MB, a 2 MiB one at 74 MiB), and a crafted stream that inflates past
/// it, or a declared count sizing an allocation, fails alone.
const CHILD_MEMORY: u64 = 1 << 30;

/// Output kept past the text limit. The caller truncates at the limit
/// anyway, so whatever a child sends past this is read and dropped; PDF's
/// sink stops one glyph's text past it.
const OUTPUT_SLACK: usize = 64 * 1024;

/// The binary run as the sandbox child, once [`enable_sandbox`] names it.
static SANDBOX: OnceLock<PathBuf> = OnceLock::new();

/// The first statement of every binary's `main`. In a sandbox child it parses
/// the one file and exits: the child's stdout is its parent's pipe, so
/// nothing may print, redirect stdio or parse the arguments before it.
/// Otherwise it enables the sandbox, with this binary as the child.
pub fn run_child_or_enable() {
    let mut args = std::env::args_os().skip(1);
    if args.next().is_some_and(|arg| arg == SANDBOX_FLAG) {
        std::process::exit(child_main(args));
    }
    // /proc/self/exe names this image even once an upgrade has replaced the
    // file on disk. In an AppImage that is the binary inside the mounted
    // image, and deliberately not $APPIMAGE (`platform::launched_exe`):
    // running the .AppImage would mount the image again for every file. The
    // mount lasts as long as this process, which no child outlives.
    #[cfg(target_os = "linux")]
    enable_sandbox(PathBuf::from("/proc/self/exe"));
    #[cfg(not(target_os = "linux"))]
    if let Ok(exe) = std::env::current_exe() {
        enable_sandbox(exe);
    }
}

/// Parse every file of a sandboxed format in a child process of `exe` from
/// now on: a binary whose `main` starts with [`run_child_or_enable`], which
/// calls this. The first call wins. Public for the tests and probes that
/// name another binary than their own.
pub fn enable_sandbox(exe: PathBuf) {
    let _ = SANDBOX.set(exe);
}

/// The binary [`enable_sandbox`] named, if any.
pub(super) fn sandbox_exe() -> Option<&'static Path> {
    SANDBOX.get().map(PathBuf::as_path)
}

/// Sandbox children still running; see [`kill_sandbox_children`].
static RUNNING: Mutex<Vec<Arc<Mutex<Child>>>> = Mutex::new(Vec::new());

/// How many times [`kill_sandbox_children`] has run.
static KILLS: AtomicU64 = AtomicU64::new(0);

/// Kill every sandbox child running now, and every one spawned later under
/// a [`KillMark`] read before this call. The read waiting on each child's
/// output then ends, so a stop never waits on a parse; the file reads as
/// [`super::CANCELLED`] and stays pending.
pub fn kill_sandbox_children() {
    KILLS.fetch_add(1, Ordering::SeqCst);
    for child in crate::lock_ok(&RUNNING).iter() {
        let _ = crate::lock_ok(child).kill();
    }
}

/// How many times [`kill_sandbox_children`] had run when this was read. A
/// sandbox child spawned under a mark dies at once if a kill ran since. A
/// caller reads its mark before it last checks its own stop condition (a
/// content worker once per pass, through [`Scratch::new`]), so a stop that
/// lands after that check still reaches every child the caller spawns.
/// Every stop sets its flag before it kills. Marks order as they were read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct KillMark(u64);

impl KillMark {
    pub fn now() -> KillMark {
        KillMark(KILLS.load(Ordering::SeqCst))
    }

    /// Whether a kill ran since this mark was read.
    fn passed(self) -> bool {
        KILLS.load(Ordering::SeqCst) != self.0
    }
}

/// A sandbox child, listed in [`RUNNING`] until dropped.
struct Running(Arc<Mutex<Child>>);

impl Running {
    /// List `child`, killing it at once if a kill ran since `kills`: the
    /// stop it belongs to has already gone past its caller's check.
    fn new(child: Child, kills: KillMark) -> Running {
        let child = Arc::new(Mutex::new(child));
        crate::lock_ok(&RUNNING).push(child.clone());
        if kills.passed() {
            let _ = crate::lock_ok(&child).kill();
        }
        Running(child)
    }

    /// Reap the child. Called once its stdout has closed, so it is exiting
    /// and the lock that [`kill_sandbox_children`] waits on is held briefly;
    /// a kill after the reap is a no-op, never a signal to a reused pid.
    fn wait(&self) -> std::io::Result<ExitStatus> {
        crate::lock_ok(&self.0).wait()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        crate::lock_ok(&RUNNING).retain(|child| !Arc::ptr_eq(child, &self.0));
    }
}

/// The sandbox child's `main`; `args` follow [`SANDBOX_FLAG`]: the parent's
/// pid, the MIME, the read limit, the text limit, then the path. Runs
/// [`super::extract_in_process`], writes the text to stdout and returns 0,
/// or writes the reason and returns [`EXIT_FAILED`]. Parses on a
/// [`crate::platform::spawn_worker`] thread, the stack the indexer parses on
/// in-process, so the recursion bounds tested there hold here.
fn child_main(mut args: impl Iterator<Item = OsString>) -> i32 {
    // No input before the limits are in force. On Windows the child exists
    // before it can be put in its job, and the parent closes this handle once
    // it is (`platform::spawn_limited`); on Unix the child limits itself, and
    // stdin is closed.
    #[cfg(windows)]
    let _ = std::io::stdin().read_to_end(&mut Vec::new());
    let Some(parent) = args.next().and_then(|p| p.to_str()?.parse().ok()) else {
        return 1;
    };
    if crate::platform::limit_self(CHILD_CPU, CHILD_MEMORY, parent).is_err() {
        return EXIT_UNLIMITED;
    }
    let Some(mime) = args.next().and_then(|m| m.into_string().ok()) else {
        return 1;
    };
    let mut number = || args.next()?.to_str()?.parse::<usize>().ok();
    let (Some(read), Some(text)) = (number(), number()) else {
        return 1;
    };
    let (Some(path), None) = (args.next(), args.next()) else {
        return 1;
    };
    let path = PathBuf::from(path);
    let parsed = crate::platform::spawn_worker("qs-extract-child", move || {
        let mut scratch = Scratch::with_limits(Limits::new(read, text), KillMark::now());
        super::extract_in_process(&path, &mime, &mut scratch)
    })
    .join();
    let (code, output) = match parsed {
        Ok(Ok(Some(text))) => (0, text),
        Ok(Err(reason)) => (EXIT_FAILED, reason),
        // A MIME no format claims is a caller's mistake, as bad arguments are.
        Ok(Ok(None)) | Err(_) => return 1,
    };
    let mut stdout = std::io::stdout().lock();
    match stdout
        .write_all(output.as_bytes())
        .and_then(|()| stdout.flush())
    {
        Ok(()) => code,
        Err(_) => 1,
    }
}

/// [`super::extract_in_process`] for `mime` in a sandbox child of `exe`,
/// under `limits`. A child that a kill since `kills` cut short gives
/// [`super::CANCELLED`], not a crash, and so does a child that could not be
/// spawned, limited or reaped (descriptors, processes or memory ran out):
/// neither is a verdict on the file, which stays pending.
pub(super) fn extract_in_child(
    exe: &Path,
    path: &Path,
    mime: &str,
    limits: Limits,
    kills: KillMark,
) -> Result<String, ExtractError> {
    let mut command = Command::new(exe);
    command
        .arg(SANDBOX_FLAG)
        .arg(std::process::id().to_string())
        .arg(mime)
        .arg(limits.read.to_string())
        .arg(limits.text.to_string())
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let (mut child, _limits) =
        crate::platform::spawn_limited(&mut command, CHILD_CPU, CHILD_MEMORY)
            .map_err(|e| not_run("spawn", path, e))?;
    let stdout = child.stdout.take().expect("stdout is piped");
    let child = Running::new(child, kills);
    let mut output = Vec::new();
    let mut capped = stdout.take(limits.text.saturating_add(OUTPUT_SLACK) as u64);
    let _ = capped.read_to_end(&mut output);
    // To EOF even past the cap, so a child is never left blocked on a full
    // pipe: the text it sends is bounded by its extractor, and its failures
    // are one line.
    let _ = std::io::copy(&mut capped.into_inner(), &mut std::io::sink());
    let status = child.wait().map_err(|e| not_run("reap", path, e))?;
    let output = String::from_utf8_lossy(&output).into_owned();
    match status.code() {
        Some(0) => Ok(output),
        Some(EXIT_FAILED) => Err(output),
        Some(EXIT_UNLIMITED) => Err(not_run(
            "limit",
            path,
            std::io::Error::other(status.to_string()),
        )),
        // A signal, or on Windows the termination `Child::kill` exits with.
        _ if kills.passed() => Err(super::CANCELLED.to_string()),
        _ => Err(format!(
            "extractor crashed on {}: {}",
            path.display(),
            status
        )),
    }
}

/// A sandbox child that failed to `what` for `path`, logged: the file was
/// never judged, so it reads as [`super::CANCELLED`].
fn not_run(what: &str, path: &Path, e: std::io::Error) -> ExtractError {
    crate::log_warn!(
        "extractor sandbox: could not {} the child for {}: {}",
        what,
        path.display(),
        e
    );
    super::CANCELLED.to_string()
}
