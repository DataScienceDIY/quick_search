//! The per-user config and the command line the `quicksearch-cli` tests share.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A config home in `dir` whose config names the index at `db`.
pub fn config_for(dir: &Path, db: &Path) -> PathBuf {
    let config_home = dir.join("config");
    std::fs::create_dir_all(config_home.join("quicksearch")).unwrap();
    std::fs::write(
        config_home.join("quicksearch").join("config.toml"),
        format!("[paths]\ndatabase_path = '{}'\n", db.display()),
    )
    .unwrap();
    config_home
}

/// `quicksearch-cli` finding its config under `config_home`, on either
/// platform.
pub fn cli(config_home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_quicksearch-cli"));
    cmd.env("XDG_CONFIG_HOME", config_home)
        .env("APPDATA", config_home)
        .stdin(Stdio::null());
    cmd
}
