//! App data locations under `%LOCALAPPDATA%\WALite\data`.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

static ROOT: LazyLock<PathBuf> = LazyLock::new(|| {
    // Debug builds: run against a throwaway copy of the data (UI checks never touch the real one).
    #[cfg(debug_assertions)]
    if let Some(dir) = std::env::var_os("WA_LITE_DATA_DIR") {
        return PathBuf::from(dir);
    }
    directories::ProjectDirs::from("", "", "WALite")
        .expect("cannot resolve the local app data directory")
        .data_local_dir()
        .to_path_buf()
});

/// Create the data directories. Call once at startup.
pub fn init() -> anyhow::Result<()> {
    std::fs::create_dir_all(ROOT.join("media"))?;
    std::fs::create_dir_all(ROOT.join("logs"))?;
    Ok(())
}

fn root() -> &'static Path {
    &ROOT
}

/// whatsapp-rust session/protocol database.
pub fn session_db() -> PathBuf {
    root().join("session.db")
}

/// App-owned chat history database.
pub fn chats_db() -> PathBuf {
    root().join("chats.db")
}

pub fn media_dir() -> PathBuf {
    root().join("media")
}

pub fn log_file() -> PathBuf {
    root().join("logs").join("wa-lite.log")
}

pub fn icon_png() -> PathBuf {
    root().join("icon.png")
}
