//! What a client says it is installing, and the checks on it.

use super::error::{PluginInstallError, PluginInstallErrorReason};
use proto::jobworkerp::data::PluginArtifact;

/// The header of an install: the plugin, its runner, and the file that
/// follows.
#[derive(Debug, Clone, PartialEq)]
pub struct InstallHeader {
    pub plugin_id: String,
    pub runner_name: String,
    pub description: String,
    pub artifact: PluginArtifact,
}

const NAME_MAX_LEN: usize = 64;
/// The usual file name limit; a longer name would fail as an I/O error.
const FILE_NAME_MAX_BYTES: usize = 255;
const SHA256_HEX_LEN: usize = 64;
/// Length of the SHA-256 prefix naming an installed file's directory.
pub(crate) const SHA16_LEN: usize = 16;

impl InstallHeader {
    pub fn validate(&self) -> Result<(), PluginInstallError> {
        let artifact = &self.artifact;
        let problem = if !is_plugin_id(&self.plugin_id) {
            Some(format!(
                "plugin_id {:?} is not 1 to {NAME_MAX_LEN} characters of [a-z0-9._-] \
                 not starting with \".\"",
                self.plugin_id
            ))
        } else if self.runner_name.is_empty() {
            Some("runner_name is empty".to_string())
        } else if !is_release_name(&artifact.version) {
            Some(release_name_problem("version", &artifact.version))
        } else if !is_release_name(&artifact.variant) {
            Some(release_name_problem("variant", &artifact.variant))
        } else if let Some(problem) = file_name_problem(&artifact.file_name) {
            Some(problem)
        } else if artifact.size == 0 {
            Some("size is 0".to_string())
        } else if !is_sha256(&artifact.sha256) {
            Some(format!(
                "sha256 {:?} is not {SHA256_HEX_LEN} lowercase hex digits",
                artifact.sha256
            ))
        } else {
            None
        };
        match problem {
            Some(problem) => Err(PluginInstallError::new(
                PluginInstallErrorReason::InvalidHeader,
                problem,
            )),
            None => Ok(()),
        }
    }

    /// The SHA-256 prefix naming the file's directory; only after
    /// [`Self::validate`].
    pub fn sha16(&self) -> &str {
        &self.artifact.sha256[..SHA16_LEN]
    }
}

/// `plugin_id`: it names a directory beside the temporary entries
/// (`.installing-*`) and `.lock`, hence no leading `.`.
pub(crate) fn is_plugin_id(id: &str) -> bool {
    (1..=NAME_MAX_LEN).contains(&id.len())
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
}

pub(crate) fn is_sha16(name: &str) -> bool {
    name.len() == SHA16_LEN && is_lower_hex(name)
}

fn is_release_name(name: &str) -> bool {
    (1..=NAME_MAX_LEN).contains(&name.len())
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
}

fn release_name_problem(field: &str, value: &str) -> String {
    format!(
        "{field} {value:?} is not 1 to {NAME_MAX_LEN} characters of [A-Za-z0-9._+-] \
         other than \".\" and \"..\""
    )
}

/// `file_name`: the file sits beside the temporary entries the startup
/// cleanup removes (`.installing-*`), hence no leading `.`.
fn file_name_problem(name: &str) -> Option<String> {
    let suffix = std::env::consts::DLL_SUFFIX;
    if name.is_empty() || name == "." || name == ".." {
        Some(format!("file_name {name:?} is not a file name"))
    } else if name.starts_with('.') {
        Some(format!("file_name {name:?} starts with \".\""))
    } else if name.contains(['/', '\0']) {
        Some(format!("file_name {name:?} contains \"/\" or NUL"))
    } else if name.len() > FILE_NAME_MAX_BYTES {
        Some(format!(
            "file_name is longer than {FILE_NAME_MAX_BYTES} bytes"
        ))
    } else if !name.ends_with(suffix) || name.len() == suffix.len() {
        Some(format!(
            "file_name {name:?} does not end with {suffix}, the library extension of this host"
        ))
    } else {
        None
    }
}

fn is_sha256(hex: &str) -> bool {
    hex.len() == SHA256_HEX_LEN && is_lower_hex(hex)
}

fn is_lower_hex(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn header() -> InstallHeader {
        InstallHeader {
            plugin_id: "hello.world-1_x".to_string(),
            runner_name: "Hello".to_string(),
            description: "hello".to_string(),
            artifact: PluginArtifact {
                version: "1.2.0+build.1".to_string(),
                variant: "cuda12".to_string(),
                file_name: format!("libhello{}", std::env::consts::DLL_SUFFIX),
                size: 1,
                sha256: "0123456789abcdef".repeat(4),
                installed_at: 0,
            },
        }
    }

    fn is_invalid(header: &InstallHeader) -> bool {
        header
            .validate()
            .is_err_and(|e| e.reason == PluginInstallErrorReason::InvalidHeader)
    }

    #[test]
    fn a_valid_header_passes() {
        assert_eq!(header().validate(), Ok(()));
        assert_eq!(header().sha16(), "0123456789abcdef");
    }

    #[test]
    fn plugin_ids_outside_the_rules_are_refused() {
        for id in [
            "",
            ".",
            "..",
            ".hidden",
            ".installing-x",
            "Upper",
            "a/b",
            "a b",
            &"a".repeat(65),
        ] {
            let mut h = header();
            h.plugin_id = id.to_string();
            assert!(is_invalid(&h), "{id:?}");
        }
        let mut h = header();
        h.plugin_id = "a".repeat(64);
        assert_eq!(h.validate(), Ok(()));
    }

    #[test]
    fn versions_and_variants_outside_the_rules_are_refused() {
        for value in ["", ".", "..", "1/2", "1 2", &"1".repeat(65)] {
            let mut h = header();
            h.artifact.version = value.to_string();
            assert!(is_invalid(&h), "version {value:?}");
            let mut h = header();
            h.artifact.variant = value.to_string();
            assert!(is_invalid(&h), "variant {value:?}");
        }
    }

    #[test]
    fn file_names_outside_the_rules_are_refused() {
        let suffix = std::env::consts::DLL_SUFFIX;
        let other_suffix = if suffix == ".so" { ".dylib" } else { ".so" };
        let long = format!("{}{suffix}", "a".repeat(256));
        for name in [
            "",
            ".",
            "..",
            "a/b.so",
            "a\0b.so",
            &format!(
                "{}x{suffix}",
                crate::app::plugin_install::receive::TEMP_PREFIX
            ),
            &format!(".hidden{suffix}"),
            "libhello.txt",
            suffix,
            &format!("libhello{other_suffix}"),
            &long,
        ] {
            let mut h = header();
            h.artifact.file_name = name.to_string();
            assert!(is_invalid(&h), "{name:?}");
        }
    }

    #[test]
    fn the_size_and_digest_must_be_well_formed() {
        let mut h = header();
        h.artifact.size = 0;
        assert!(is_invalid(&h));
        for sha256 in ["", "0123", &"0123456789ABCDEF".repeat(4), &"g".repeat(64)] {
            let mut h = header();
            h.artifact.sha256 = sha256.to_string();
            assert!(is_invalid(&h), "{sha256:?}");
        }
    }

    #[test]
    fn an_empty_runner_name_is_refused() {
        let mut h = header();
        h.runner_name.clear();
        assert!(is_invalid(&h));
    }

    #[test]
    fn sha16_names_are_16_lowercase_hex_digits() {
        assert!(is_sha16("0123456789abcdef"));
        assert!(!is_sha16("0123456789abcde"));
        assert!(!is_sha16("0123456789ABCDEF"));
        assert!(!is_sha16("lost+found"));
    }
}
