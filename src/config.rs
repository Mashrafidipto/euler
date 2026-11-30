//! Configuration options for Euler.

use serde::{Deserialize, Deserializer, Serialize};
use std::path::{Path, PathBuf};

/// Deserialize an optional YAML field, substituting `T::default()` when the value is `null`.
fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// Deserialize the `opener` YAML field, substituting `"xdg-open"` when the value is `null`.
fn deserialize_null_opener<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_else(|| "xdg-open".to_string()))
}

/// Runtime configuration loaded from `config.yaml` with environment and sensible defaults.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Whether hidden files (starting with '.') are visible by default.
    pub show_hidden: bool,

    /// Whether to show the diff confirmation dialog on `:w` when deletions are present.
    pub confirm_diff: bool,

    /// Whether deleted files are moved to system trash (true) or permanently deleted (false).
    pub trash_deletes: bool,

    /// Whether to sort filenames using natural sorting (e.g. "2.txt" before "10.txt").
    pub natural_sort: bool,

    /// Default command for opening files in terminal (e.g. "nvim", "vim", "nano").
    /// When empty, Euler falls back to `opener` (`xdg-open`).
    #[serde(deserialize_with = "deserialize_null_default")]
    pub default_editor: String,

    /// System opener command for `gx` (e.g. "xdg-open", "open").
    #[serde(deserialize_with = "deserialize_null_opener")]
    pub opener: String,

    /// Whether to explicitly disable all arrow keys across the entire application.
    pub disable_arrow_keys: bool,

    /// Whether to highlight the line containing the cursor (Vim `cursorline`).
    pub cursorline: bool,
}

impl Default for Config {
    /// Build default settings, resolving `default_editor` from `$EDITOR`, then `$VISUAL`, or `""`.
    fn default() -> Self {
        let editor = std::env::var("EDITOR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("VISUAL")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .unwrap_or_default();

        Self {
            show_hidden: true,
            confirm_diff: true,
            trash_deletes: true,
            natural_sort: true,
            default_editor: editor,
            opener: "xdg-open".to_string(),
            disable_arrow_keys: true,
            cursorline: true, // enabled by default
        }
    }
}

impl Config {
    /// Load config from a specific YAML file, supporting partial configs and comment-only files.
    pub fn load_from_path(path: &Path) -> Result<Self, String> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("Error: failed to read config '{}': {}", path.display(), e))?;

        if content.trim().is_empty() {
            return Ok(Self::default());
        }

        let val: serde_yaml::Value = serde_yaml::from_str(&content)
            .map_err(|e| format!("Error: invalid YAML in '{}': {}", path.display(), e))?;
        if val.is_null() {
            return Ok(Self::default());
        }

        serde_yaml::from_value::<Config>(val)
            .map_err(|e| format!("Error: invalid config '{}': {}", path.display(), e))
    }

    /// Load config from `$XDG_CONFIG_HOME/euler/config.yaml` (or `~/.config/euler/config.yaml`),
    /// returning the config plus an optional error/warning message if the file could not be parsed.
    pub fn load_with_warning() -> (Self, Option<String>) {
        if let Some(config_root) = dirs_config_path() {
            let euler_dir = config_root.join("euler");
            let yaml_path = euler_dir.join("config.yaml");
            let yml_path = euler_dir.join("config.yml");

            let target = if yaml_path.exists() {
                Some(yaml_path)
            } else if yml_path.exists() {
                Some(yml_path)
            } else {
                None
            };

            if let Some(path) = target {
                match Self::load_from_path(&path) {
                    Ok(config) => return (config, None),
                    Err(err) => return (Self::default(), Some(err)),
                }
            }
        }
        (Self::default(), None)
    }

    /// Load config from `$HOME/.config/euler/config.yaml`, or return default.
    pub fn load_or_default() -> Self {
        Self::load_with_warning().0
    }
}

/// Helper to get the user's config directory.
fn dirs_config_path() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return Some(PathBuf::from(xdg));
    }
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .map(|home| PathBuf::from(home).join(".config"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_partial_config_yaml_uses_defaults_for_omitted_fields() {
        let temp_dir = std::env::temp_dir().join(format!("euler_cfg_partial_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        let cfg_path = temp_dir.join("config.yaml");
        fs::write(
            &cfg_path,
            "show_hidden: false\ndefault_editor: hx\ncursorline: false\n",
        )
        .unwrap();

        let cfg = Config::load_from_path(&cfg_path).unwrap();
        let def = Config::default();
        assert!(!cfg.show_hidden);
        assert_eq!(cfg.default_editor, "hx");
        assert!(!cfg.cursorline);
        assert_eq!(cfg.confirm_diff, def.confirm_diff);
        assert_eq!(cfg.trash_deletes, def.trash_deletes);
        assert_eq!(cfg.natural_sort, def.natural_sort);
        assert_eq!(cfg.opener, def.opener);
        assert_eq!(cfg.disable_arrow_keys, def.disable_arrow_keys);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_empty_and_null_fields_config_yaml() {
        let temp_dir = std::env::temp_dir().join(format!("euler_cfg_empty_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        let cfg_path = temp_dir.join("config.yaml");
        fs::write(&cfg_path, "# only comments\n").unwrap();
        let cfg = Config::load_from_path(&cfg_path).unwrap();
        assert!(cfg.show_hidden);
        assert_eq!(cfg.opener, "xdg-open");

        fs::write(&cfg_path, "default_editor:\nopener:\n").unwrap();
        let cfg2 = Config::load_from_path(&cfg_path).unwrap();
        assert_eq!(cfg2.default_editor, "");
        assert_eq!(cfg2.opener, "xdg-open");

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_invalid_config_yaml_returns_error() {
        let temp_dir = std::env::temp_dir().join(format!("euler_cfg_bad_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        let cfg_path = temp_dir.join("config.yaml");
        fs::write(&cfg_path, "show_hidden: not_a_bool\n").unwrap();

        let err = Config::load_from_path(&cfg_path).unwrap_err();
        assert!(err.starts_with("Error:"), "Expected Error prefix, got: {}", err);

        let _ = fs::remove_dir_all(&temp_dir);
    }
}
