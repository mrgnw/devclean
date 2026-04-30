use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub const ENV_DEFAULT_SCAN_DIR: &str = "DEVCLEAN_DEFAULT_SCAN_DIR";
pub const ENV_DEFAULT_SCAN_DIR_COMPAT: &str = "DEFAULT_SCAN_DIR";
pub const ENV_CONFIG_PATH: &str = "DEVCLEAN_CONFIG";

#[derive(Default, Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub default_scan_dir: Option<String>,
    #[serde(default)]
    pub exclude_names: Vec<String>,
}

pub fn config_path() -> Result<PathBuf, String> {
    if let Ok(path) = env::var(ENV_CONFIG_PATH) {
        return Ok(expand_home(&path));
    }

    if let Ok(path) = env::var("XDG_CONFIG_HOME") {
        return Ok(PathBuf::from(path).join("devclean/config.toml"));
    }

    let home = home_dir().ok_or_else(|| "Could not determine your home directory".to_string())?;
    Ok(home.join(".config/devclean/config.toml"))
}

pub fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME").map(PathBuf::from)
}

pub fn default_scan_dir_suggestion() -> String {
    match home_dir() {
        Some(home) => home.join("dev").display().to_string(),
        None => ".".into(),
    }
}

pub fn expand_home(input: &str) -> PathBuf {
    if input == "~" {
        return home_dir().unwrap_or_else(|| PathBuf::from(input));
    }

    if let Some(rest) = input.strip_prefix("~/") {
        if let Some(home) = home_dir() {
            return home.join(rest);
        }
    }

    PathBuf::from(input)
}

pub fn load_config(path: &Path) -> Result<Config, String> {
    if !path.exists() {
        return Ok(Config::default());
    }

    let content = fs::read_to_string(path)
        .map_err(|err| format!("Failed to read config {}: {}", path.display(), err))?;

    toml::from_str(&content)
        .map_err(|err| format!("Failed to parse config {}: {}", path.display(), err))
}

pub fn save_config(path: &Path, config: &Config) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("Config path {} has no parent directory", path.display()))?;
    fs::create_dir_all(parent).map_err(|err| {
        format!(
            "Failed to create config directory {}: {}",
            parent.display(),
            err
        )
    })?;
    let content =
        toml::to_string(config).map_err(|err| format!("Failed to serialize config: {}", err))?;
    fs::write(path, content)
        .map_err(|err| format!("Failed to write config {}: {}", path.display(), err))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_home_leaves_plain_paths_unchanged() {
        assert_eq!(expand_home("/tmp/dev"), PathBuf::from("/tmp/dev"));
    }
}
