//! Every filesystem location the program derives rather than is told: where config files are, and where recordings go.
//!
//! Each resolves the same way — an environment override, then `%ProgramData%` on Windows or a per-user directory
//! elsewhere. The container image sets both overrides (packaging/Dockerfile).

use std::path::PathBuf;

const APP_NAME: &str = "save_audio_stream";

/// `%ProgramData%\save_audio_stream\<sub>`.
#[cfg(windows)]
fn system_dir(sub: &str) -> Option<PathBuf> {
    let base = std::env::var_os("ProgramData")?;
    Some(PathBuf::from(base).join(APP_NAME).join(sub))
}

/// Only Windows has a machine-wide default.
#[cfg(not(windows))]
fn system_dir(_sub: &str) -> Option<PathBuf> {
    None
}

fn resolve(env: &str, sub: &str, per_user: Option<PathBuf>) -> PathBuf {
    if let Some(dir) = std::env::var_os(env) {
        return PathBuf::from(dir);
    }
    system_dir(sub).unwrap_or_else(|| {
        per_user
            .unwrap_or_else(|| PathBuf::from("."))
            .join(APP_NAME)
    })
}

/// The directory holding `record.toml`, `receiver.toml` and `credentials.toml`.
///
/// 1. `SAVE_AUDIO_STREAM_CONFIG_DIR`
/// 2. windows: `%ProgramData%\save_audio_stream\etc`
/// 3. elsewhere: `dirs::config_dir()/save_audio_stream`
pub fn config_dir() -> PathBuf {
    resolve("SAVE_AUDIO_STREAM_CONFIG_DIR", "etc", dirs::config_dir())
}

/// A named config file inside [`config_dir`].
pub fn config_path(file_name: &str) -> PathBuf {
    config_dir().join(file_name)
}

/// The directory holding mutable state.
///
/// 1. `SAVE_AUDIO_STREAM_DATA_DIR`
/// 2. windows: `%ProgramData%\save_audio_stream\data`
/// 3. elsewhere: `dirs::data_dir()/save_audio_stream`
pub fn data_dir() -> PathBuf {
    resolve("SAVE_AUDIO_STREAM_DATA_DIR", "data", dirs::data_dir())
}

/// Where recordings, their SQLite databases and their lock files go when the
/// config omits `output_dir`.
pub fn default_output_dir() -> PathBuf {
    data_dir().join("recordings")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One test, not several: these all mutate process-wide environment, and the
    /// test harness runs test functions on parallel threads.
    #[test]
    fn env_overrides_win_and_compose() {
        // SAFETY: single-threaded within this test, and no other test in this
        // crate reads these variables.
        unsafe {
            std::env::set_var("SAVE_AUDIO_STREAM_CONFIG_DIR", "/tmp/sas-cfg");
            std::env::set_var("SAVE_AUDIO_STREAM_DATA_DIR", "/tmp/sas-data");
        }

        assert_eq!(config_dir(), PathBuf::from("/tmp/sas-cfg"));
        assert_eq!(
            config_path("record.toml"),
            PathBuf::from("/tmp/sas-cfg/record.toml")
        );
        assert_eq!(data_dir(), PathBuf::from("/tmp/sas-data"));
        // The recordings default is derived from the data directory, so an
        // override moves the databases and their lock files together.
        assert_eq!(
            default_output_dir(),
            PathBuf::from("/tmp/sas-data/recordings")
        );

        unsafe {
            std::env::remove_var("SAVE_AUDIO_STREAM_CONFIG_DIR");
            std::env::remove_var("SAVE_AUDIO_STREAM_DATA_DIR");
        }

        #[cfg(not(windows))]
        assert_eq!(config_dir(), dirs::config_dir().unwrap().join(APP_NAME));
    }
}
