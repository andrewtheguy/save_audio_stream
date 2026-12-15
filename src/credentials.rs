use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;

/// Credentials file structure
///
/// Format:
/// ```toml
/// [postgres.profile_name]
/// password = "your_postgres_password_here"
/// ```
#[derive(Debug, Clone, Deserialize, Default)]
pub struct Credentials {
    #[serde(default)]
    pub postgres: HashMap<String, CredentialProfile>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CredentialProfile {
    pub password: String,
}

/// Get the default credentials file path.
///
/// Resolved through [`crate::paths::config_dir`], so credentials always sit
/// beside the config file that references them — the installed `<prefix>/etc`
/// when running from an install, the per-user config directory otherwise.
pub fn get_credentials_path() -> PathBuf {
    crate::paths::config_path("credentials.toml")
}

/// Load credentials from the default location
/// Returns None if the file doesn't exist
pub fn load_credentials() -> Result<Option<Credentials>, Box<dyn std::error::Error + Send + Sync>> {
    let creds_path = get_credentials_path();

    if !creds_path.exists() {
        return Ok(None);
    }

    let content = std::fs::read_to_string(&creds_path)?;
    let credentials: Credentials = toml::from_str(&content)?;

    Ok(Some(credentials))
}

/// Build the environment variable name for a PostgreSQL credential profile
/// e.g., default -> CRED_POSTGRES_DEFAULT_PASSWORD
fn build_env_var_name(profile: &str) -> String {
    // Replace non-alphanumeric chars with underscore and uppercase
    let profile_normalized: String = profile
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("CRED_POSTGRES_{}_PASSWORD", profile_normalized)
}

/// Get the PostgreSQL password for a credential profile
///
/// Checks in order:
/// 1. Environment variable: CRED_POSTGRES_{PROFILE}_PASSWORD
///    (e.g., CRED_POSTGRES_MY_SERVER_PASSWORD)
/// 2. Credentials file: ~/.config/save_audio_stream/credentials.toml
pub fn get_postgres_password(
    credentials: &Option<Credentials>,
    profile: &str,
) -> Result<String, String> {
    // First, check environment variable
    let env_var_name = build_env_var_name(profile);
    if let Ok(password) = std::env::var(&env_var_name) {
        return Ok(password);
    }

    // Fall back to credentials file
    match credentials {
        Some(creds) => {
            creds
                .postgres
                .get(profile)
                .map(|p| p.password.clone())
                .ok_or_else(|| {
                    format!(
                        "Credential profile '[postgres.{}]' not found. Set {} or add to credentials file",
                        profile, env_var_name
                    )
                })
        }
        None => Err(format!(
            "Credentials not found. Set {} or create credentials file at: {}",
            env_var_name,
            get_credentials_path().display()
        )),
    }
}
