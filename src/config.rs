//! Configuration options for Euler.

use serde::{Deserialize, Deserializer, Serialize};
use std::path::{Path, PathBuf};

/// Deserialize an optional YAML field, substituting `T::default()` when the value is `null`.
pub(crate) fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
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

/// Resolve an effective editor command from `configured`, falling back to
/// `$EDITOR` then `$VISUAL` whenever the configured value is empty or whitespace-only.
pub(crate) fn resolve_editor_with_env(
    configured: &str,
    editor_env: Option<&str>,
    visual_env: Option<&str>,
) -> String {
    let trimmed = configured.trim();
    if !trimmed.is_empty() {
        return trimmed.to_string();
    }

    editor_env
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| visual_env.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or_default()
        .to_string()
}

/// Read the fallback editor command from `$EDITOR` then `$VISUAL`.
fn env_default_editor() -> String {
    resolve_editor_with_env(
        "",
        std::env::var("EDITOR").ok().as_deref(),
        std::env::var("VISUAL").ok().as_deref(),
    )
}

/// Normalize a YAML config mapping so an `editor` key populates `default_editor`
/// whenever `default_editor` is omitted, null, or blank.
fn normalize_editor_alias(val: &mut serde_yaml::Value) {
    let Some(map) = val.as_mapping_mut() else {
        return;
    };
    let editor_key = serde_yaml::Value::String("editor".to_string());
    let default_key = serde_yaml::Value::String("default_editor".to_string());
    let editor_val = map.remove(&editor_key);
    let has_non_empty_default = matches!(
        map.get(&default_key),
        Some(serde_yaml::Value::String(s)) if !s.trim().is_empty()
    );

    if !has_non_empty_default {
        if let Some(v) = editor_val {
            match &v {
                serde_yaml::Value::Null => {}
                serde_yaml::Value::String(s) if s.trim().is_empty() => {}
                _ => {
                    let default_is_blank_or_absent = matches!(
                        map.get(&default_key),
                        None | Some(serde_yaml::Value::Null)
                    ) || matches!(
                        map.get(&default_key),
                        Some(serde_yaml::Value::String(s)) if s.trim().is_empty()
                    );
                    if default_is_blank_or_absent {
                        map.insert(default_key, v);
                    }
                }
            }
        }
    } else if let Some(v) = editor_val
        && !matches!(v, serde_yaml::Value::String(_) | serde_yaml::Value::Null)
    {
        // Keep invalid non-string `editor` values so YAML validation reports an error.
        map.insert(editor_key, v);
    }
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

    /// Whether to sort filenames naturally within files-before-folders groups (e.g. "2.txt" before "10.txt").
    pub natural_sort: bool,

    /// Default command for opening files in terminal (e.g. "nvim", "neovim", "vim", "nano").
    /// Also accepts YAML alias `editor`; empty or null falls back to `$EDITOR` -> `$VISUAL` -> `opener`.
    #[serde(alias = "editor", deserialize_with = "deserialize_null_default")]
    pub default_editor: String,

    /// System opener command for `<Enter>`, `gx`, and empty `default_editor` fallback (e.g. "xdg-open").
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
        Self {
            show_hidden: true,
            confirm_diff: true,
            trash_deletes: true,
            natural_sort: true,
            default_editor: env_default_editor(),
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

        let mut val: serde_yaml::Value = serde_yaml::from_str(&content)
            .map_err(|e| format!("Error: invalid YAML in '{}': {}", path.display(), e))?;
        if val.is_null() {
            return Ok(Self::default());
        }

        normalize_editor_alias(&mut val);

        let mut cfg = serde_yaml::from_value::<Config>(val)
            .map_err(|e| format!("Error: invalid config '{}': {}", path.display(), e))?;
        cfg.default_editor = resolve_editor_with_env(
            &cfg.default_editor,
            std::env::var("EDITOR").ok().as_deref(),
            std::env::var("VISUAL").ok().as_deref(),
        );
        let trimmed_opener = cfg.opener.trim();
        cfg.opener = if trimmed_opener.is_empty() {
            "xdg-open".to_string()
        } else {
            trimmed_opener.to_string()
        };
        Ok(cfg)
    }

    /// Load config from `$XDG_CONFIG_HOME/euler/config.yaml` (or `config.yml`, falling back to
    /// `~/.config/euler/`), returning the config plus an optional warning if parsing failed.
    pub fn load_with_warning() -> (Self, Option<String>) {
        if let Some(config_root) = dirs_config_path() {
            let euler_dir = config_root.join("euler");
            let yaml_path = euler_dir.join("config.yaml");
            let yml_path = euler_dir.join("config.yml");

            let target = if yaml_path.symlink_metadata().is_ok() {
                Some(yaml_path)
            } else if yml_path.symlink_metadata().is_ok() {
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

    /// Load config from `$XDG_CONFIG_HOME/euler/config.{yaml,yml}` (or `~/.config/euler/`), or return default.
    pub fn load_or_default() -> Self {
        Self::load_with_warning().0
    }
}

/// Expand a leading `~` or `~/` path segment against `home_dir`.
pub(crate) fn expand_tilde(token: &str, home_dir: Option<&Path>) -> String {
    let Some(home) = home_dir else {
        return token.to_string();
    };
    if token == "~" {
        home.to_string_lossy().into_owned()
    } else if let Some(rest) = token.strip_prefix("~/") {
        let rest = rest.trim_start_matches('/');
        if rest.is_empty() {
            home.to_string_lossy().into_owned()
        } else {
            home.join(rest).to_string_lossy().into_owned()
        }
    } else {
        token.to_string()
    }
}

/// Return the user's home directory from `$HOME` when set and non-empty.
pub(crate) fn resolve_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.to_string_lossy().trim().is_empty())
        .map(PathBuf::from)
}

/// Helper to get the user's config directory.
pub(crate) fn dirs_config_path() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return Some(PathBuf::from(xdg));
    }
    resolve_home_dir().map(|home| home.join(".config"))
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
        assert_eq!(cfg2.default_editor, Config::default().default_editor);
        assert_eq!(cfg2.opener, "xdg-open");

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_editor_alias_and_env_resolution() {
        let temp_dir = std::env::temp_dir().join(format!("euler_cfg_alias_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        let cfg_path = temp_dir.join("config.yaml");

        // 1. `editor:` YAML alias populates `default_editor`
        fs::write(&cfg_path, "editor: neovim\n").unwrap();
        let cfg_alias = Config::load_from_path(&cfg_path).unwrap();
        assert_eq!(cfg_alias.default_editor, "neovim");

        // 2. Empty `default_editor` + `editor:` in same file prefers `editor:` cleanly without duplicate-field error
        fs::write(&cfg_path, "default_editor: \"\"\neditor: \" nvim --clean \"\n").unwrap();
        let cfg_both = Config::load_from_path(&cfg_path).unwrap();
        assert_eq!(cfg_both.default_editor, "nvim --clean");

        // 3. Explicit non-empty `default_editor` overrides `editor`
        fs::write(&cfg_path, "default_editor: hx\neditor: neovim\n").unwrap();
        let cfg_override = Config::load_from_path(&cfg_path).unwrap();
        assert_eq!(cfg_override.default_editor, "hx");

        // 4. Empty/whitespace configured editor falls back cleanly to $EDITOR -> $VISUAL
        assert_eq!(
            resolve_editor_with_env("", Some("nvim"), Some("nano")),
            "nvim"
        );
        assert_eq!(
            resolve_editor_with_env("   ", Some("  "), Some("neovim")),
            "neovim"
        );
        assert_eq!(
            resolve_editor_with_env("vim", Some("nvim"), Some("nano")),
            "vim"
        );
        assert_eq!(resolve_editor_with_env("   ", None, None), "");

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

    #[test]
    fn test_expand_tilde_multi_slash_and_invalid_editor_alias_error() {
        let home = Path::new("/home/alice");
        assert_eq!(expand_tilde("~//docs/a.txt", Some(home)), "/home/alice/docs/a.txt");
        assert_eq!(expand_tilde("~/", Some(home)), "/home/alice");

        let temp_dir =
            std::env::temp_dir().join(format!("euler_cfg_alias_bad_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();
        let cfg_path = temp_dir.join("config.yaml");

        fs::write(&cfg_path, "editor: 123\n").unwrap();
        assert!(Config::load_from_path(&cfg_path).is_err());

        fs::write(&cfg_path, "default_editor: hx\neditor: [nvim]\n").unwrap();
        assert!(Config::load_from_path(&cfg_path).is_err());

        // Broken symlink config file returns an error via load_from_path
        #[cfg(unix)]
        {
            let broken_cfg = temp_dir.join("broken_config.yaml");
            std::os::unix::fs::symlink(temp_dir.join("missing.yaml"), &broken_cfg).unwrap();
            assert!(broken_cfg.symlink_metadata().is_ok());
            assert!(Config::load_from_path(&broken_cfg).is_err());
        }

        let _ = fs::remove_dir_all(&temp_dir);
    }
}
