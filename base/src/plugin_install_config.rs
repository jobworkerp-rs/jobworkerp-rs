use anyhow::{Result, anyhow};
use std::env::VarError;
use std::ffi::OsStr;
use std::path::PathBuf;

/// Configuration of installing plugins through the gRPC `PluginService`.
///
/// # Environment Variables
/// - `PLUGIN_INSTALL_ENABLED`: `true`/`1` to enable (default: disabled)
/// - `PLUGIN_INSTALL_DIR`: Absolute path of the directory installed plugins
///   are kept in; required when enabled
/// - `PLUGIN_INSTALL_MAX_BYTES`: Largest plugin file accepted (default: 1 GiB)
///
/// Unlike most settings, an invalid value is an error instead of falling
/// back to the default: installing plugins runs code sent over the network,
/// so a typo must not leave it running in an unintended state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginInstallConfig {
    pub enabled: bool,
    pub dir: Option<PathBuf>,
    pub max_bytes: u64,
}

impl PluginInstallConfig {
    pub const DEFAULT_MAX_BYTES: u64 = 1 << 30;

    const ENABLED_ENV: &str = "PLUGIN_INSTALL_ENABLED";
    const DIR_ENV: &str = "PLUGIN_INSTALL_DIR";
    const MAX_BYTES_ENV: &str = "PLUGIN_INSTALL_MAX_BYTES";

    pub fn from_env() -> Result<Self> {
        let utf8 = |name| utf8_value(name, std::env::var(name));
        Self::parse(
            utf8(Self::ENABLED_ENV)?.as_deref(),
            std::env::var_os(Self::DIR_ENV).as_deref(),
            utf8(Self::MAX_BYTES_ENV)?.as_deref(),
        )
    }

    /// `PLUGIN_INSTALL_DIR` alone, read as [`Self::from_env`] reads it. Every
    /// process that sets it refuses to create plugin runners inside it and
    /// leaves the files there (or symlinks to them) out of its plugin
    /// directory scan, whether or not installing is enabled.
    pub fn dir_from_env() -> Option<PathBuf> {
        Self::parse_dir(std::env::var_os(Self::DIR_ENV).as_deref())
    }

    fn parse(enabled: Option<&str>, dir: Option<&OsStr>, max_bytes: Option<&str>) -> Result<Self> {
        let enabled = match set(enabled) {
            None => false,
            Some(v) if v.eq_ignore_ascii_case("true") || v == "1" => true,
            Some(v) if v.eq_ignore_ascii_case("false") || v == "0" => false,
            Some(v) => {
                return Err(anyhow!(
                    "{}={v:?} is not true, false, 1 or 0",
                    Self::ENABLED_ENV
                ));
            }
        };
        let max_bytes = match set(max_bytes) {
            Some(v) if enabled => v
                .parse::<u64>()
                .ok()
                .filter(|bytes| *bytes > 0)
                .ok_or_else(|| anyhow!("{}={v:?} is not a positive number", Self::MAX_BYTES_ENV))?,
            _ => Self::DEFAULT_MAX_BYTES,
        };
        Ok(Self {
            enabled,
            dir: Self::parse_dir(dir),
            max_bytes,
        })
    }

    // Read as an OsStr, as paths need not be UTF-8: a value read as unset
    // would silently lift the refusal of runners inside the directory.
    // Not trimmed: the plugin directory scan does not trim its paths either.
    fn parse_dir(dir: Option<&OsStr>) -> Option<PathBuf> {
        dir.filter(|d| !d.is_empty()).map(PathBuf::from)
    }
}

/// An empty variable counts as unset, as when it is commented out.
fn set(value: Option<&str>) -> Option<&str> {
    value.filter(|v| !v.is_empty())
}

/// A value that is not UTF-8 is an error rather than unset, like any other
/// invalid value.
fn utf8_value(name: &str, value: Result<String, VarError>) -> Result<Option<String>> {
    match value {
        Ok(value) => Ok(Some(value)),
        Err(VarError::NotPresent) => Ok(None),
        Err(VarError::NotUnicode(value)) => Err(anyhow!("{name}={value:?} is not valid UTF-8")),
    }
}

impl Default for PluginInstallConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            dir: None,
            max_bytes: Self::DEFAULT_MAX_BYTES,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_set_means_disabled_with_the_default_limit() {
        assert_eq!(
            PluginInstallConfig::parse(None, None, None).unwrap(),
            PluginInstallConfig::default()
        );
        assert_eq!(PluginInstallConfig::default().max_bytes, 1 << 30);
    }

    #[test]
    fn all_values_are_read() {
        assert_eq!(
            PluginInstallConfig::parse(
                Some("true"),
                Some(OsStr::new("/var/lib/plugins")),
                Some("4096")
            )
            .unwrap(),
            PluginInstallConfig {
                enabled: true,
                dir: Some(PathBuf::from("/var/lib/plugins")),
                max_bytes: 4096,
            }
        );
    }

    #[test]
    fn enabled_accepts_true_false_one_and_zero_in_any_case() {
        for (value, expected) in [
            ("true", true),
            ("TRUE", true),
            ("1", true),
            ("false", false),
            ("False", false),
            ("0", false),
        ] {
            assert_eq!(
                PluginInstallConfig::parse(Some(value), None, None)
                    .unwrap()
                    .enabled,
                expected,
                "{value}"
            );
        }
    }

    #[test]
    fn an_unknown_enabled_value_is_an_error() {
        for value in ["yes", "on", " true"] {
            assert!(
                PluginInstallConfig::parse(Some(value), None, None).is_err(),
                "{value}"
            );
        }
    }

    #[test]
    fn empty_values_are_unset() {
        assert_eq!(
            PluginInstallConfig::parse(Some(""), Some(OsStr::new("")), Some("")).unwrap(),
            PluginInstallConfig::default()
        );
    }

    #[test]
    fn the_limit_must_be_a_positive_number_when_enabled() {
        for value in ["0", "-1", "1GiB", "huge"] {
            assert!(
                PluginInstallConfig::parse(Some("true"), None, Some(value)).is_err(),
                "{value}"
            );
        }
        assert_eq!(
            PluginInstallConfig::parse(Some("true"), None, Some(&u64::MAX.to_string()))
                .unwrap()
                .max_bytes,
            u64::MAX
        );
    }

    #[test]
    fn a_stale_limit_does_not_matter_while_disabled() {
        assert_eq!(
            PluginInstallConfig::parse(Some("false"), None, Some("huge")).unwrap(),
            PluginInstallConfig::default()
        );
    }

    #[test]
    fn the_directory_is_kept_as_written() {
        assert_eq!(
            PluginInstallConfig::parse(None, Some(OsStr::new(" ./plugins ")), None)
                .unwrap()
                .dir,
            Some(PathBuf::from(" ./plugins "))
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_that_is_not_utf8_is_kept() {
        use std::os::unix::ffi::OsStrExt;
        let dir = OsStr::from_bytes(b"/var/lib/plugins-\xff");
        assert_eq!(
            PluginInstallConfig::parse(None, Some(dir), None)
                .unwrap()
                .dir,
            Some(PathBuf::from(dir))
        );
    }

    #[cfg(unix)]
    #[test]
    fn other_values_that_are_not_utf8_are_errors() {
        use std::os::unix::ffi::OsStrExt;
        let value = OsStr::from_bytes(b"true\xff").to_os_string();
        assert!(utf8_value("PLUGIN_INSTALL_ENABLED", Err(VarError::NotUnicode(value))).is_err());
        assert_eq!(utf8_value("X", Err(VarError::NotPresent)).unwrap(), None);
        assert_eq!(
            utf8_value("X", Ok("1".to_string())).unwrap(),
            Some("1".to_string())
        );
    }
}
