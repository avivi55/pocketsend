/*
 * This program is free software. It comes without any warranty, to
 * the extent permitted by applicable law. You can redistribute it
 * and/or modify it under the terms of the Do What The Fuck You Want
 * To Public License, Version 2, as published by Sam Hocevar. See
 * http://www.wtfpl.net/ for more details.
 */

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::warn;

const CONFIG_FILE: &str = "config.json";
const CONFIG_TMP_FILE: &str = ".config.json.tmp";

/// Persistent user preferences stored in `<config_dir>/config.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    pub default_save_dir: PathBuf,
    #[serde(default)]
    pub quick_save: bool,
}

impl AppConfig {
    /// Loads `<config_dir>/config.json`, falling back cleanly to `fallback_save_dir`
    /// and `quick_save: false` if the file is missing or unreadable/invalid JSON.
    pub fn load_or_default(config_dir: &Path, fallback_save_dir: PathBuf) -> Self {
        let path = config_dir.join(CONFIG_FILE);
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(_) => {
                return Self {
                    default_save_dir: fallback_save_dir,
                    quick_save: false,
                };
            }
        };

        match serde_json::from_slice::<AppConfig>(&bytes) {
            Ok(cfg) if !cfg.default_save_dir.as_os_str().is_empty() => cfg,
            Ok(_) => {
                warn!(path = %path.display(), "config.json has empty defaultSaveDir; using fallback");
                Self {
                    default_save_dir: fallback_save_dir,
                    quick_save: false,
                }
            }
            Err(e) => {
                warn!(path = %path.display(), error = %e, "invalid config.json; using defaults");
                Self {
                    default_save_dir: fallback_save_dir,
                    quick_save: false,
                }
            }
        }
    }

    /// Atomically persists the configuration to `<config_dir>/config.json`.
    pub fn save(&self, config_dir: &Path) -> Result<(), std::io::Error> {
        fs::create_dir_all(config_dir)?;
        let json = serde_json::to_vec_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

        let tmp_path = config_dir.join(CONFIG_TMP_FILE);
        let dest_path = config_dir.join(CONFIG_FILE);
        let mut file = File::create(&tmp_path)?;
        file.write_all(&json)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, &dest_path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn load_missing_returns_default() {
        let dir = TempDir::new().expect("tempdir");
        let fallback = PathBuf::from("/mnt/ext1/LocalSend");
        let cfg = AppConfig::load_or_default(dir.path(), fallback.clone());
        assert_eq!(cfg.default_save_dir, fallback);
        assert!(!cfg.quick_save);
    }

    #[test]
    fn save_and_reload_round_trip() {
        let dir = TempDir::new().expect("tempdir");
        let cfg = AppConfig {
            default_save_dir: PathBuf::from("/mnt/ext1/Books"),
            quick_save: true,
        };
        cfg.save(dir.path()).expect("save");
        let loaded = AppConfig::load_or_default(dir.path(), PathBuf::from("/mnt/ext1/LocalSend"));
        assert_eq!(loaded, cfg);
    }

    #[test]
    fn corrupt_json_falls_back_cleanly() {
        let dir = TempDir::new().expect("tempdir");
        fs::write(dir.path().join(CONFIG_FILE), b"{not valid json").expect("write corrupt");
        let fallback = PathBuf::from("/mnt/ext1/LocalSend");
        let cfg = AppConfig::load_or_default(dir.path(), fallback.clone());
        assert_eq!(cfg.default_save_dir, fallback);
        assert!(!cfg.quick_save);
    }
}
