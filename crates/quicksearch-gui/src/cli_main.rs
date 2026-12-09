//! `quicksearch-cli <query>`: terminal search, and `quicksearch-cli --index`,
//! the indexer with no window. Never a GUI.
//!
//! A console-subsystem binary, so redirection, pipes, exit codes, and the
//! shell waiting for the process all behave normally. `src/cli.rs` and
//! `src/format.rs` are compiled into both binaries.

// Per-binary, like the GUI's; see `platform::Allocator`.
#[global_allocator]
static GLOBAL: quicksearch_core::platform::Allocator = quicksearch_core::platform::Allocator;

mod cli;
#[allow(dead_code)]
mod format;
#[allow(dead_code)]
mod keychain;
#[allow(dead_code)]
mod version;

use std::io::Write;

use quicksearch_core::extract::sandbox;

fn main() {
    // An extraction sandbox child of `--index`, before anything else: its
    // stdout is the parent's pipe. As the GUI binary's `main` has it.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|a| a == sandbox::SANDBOX_FLAG)
    {
        std::process::exit(sandbox::sandbox_child_main(std::env::args_os().skip(2)));
    }
    // What `--index` parses of PDFs, audio and legacy Office files goes to
    // such a child; a query parses nothing.
    #[cfg(target_os = "linux")]
    sandbox::enable_sandbox(std::path::PathBuf::from("/proc/self/exe"));
    #[cfg(not(target_os = "linux"))]
    if let Ok(exe) = std::env::current_exe() {
        sandbox::enable_sandbox(exe);
    }

    // `None` means "no arguments"; this binary has no GUI to fall back to.
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let code = cli::maybe_run_cli(&args).unwrap_or_else(|| {
        // Not `eprintln!`, which panics on a closed stderr (`src/cli.rs`).
        let _ = writeln!(std::io::stderr(), "{}", cli::USAGE);
        2
    });
    std::process::exit(code);
}
