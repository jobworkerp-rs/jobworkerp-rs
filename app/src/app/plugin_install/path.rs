//! Telling whether a path is inside the plugin install directory.

use super::header::{is_plugin_id, is_sha16};
use anyhow::Result;
use jobworkerp_base::error::JobWorkerError;
use std::path::{Component, Path, PathBuf};

/// `path` made absolute against the working directory, with `.` and `..`
/// removed by their spelling alone. Works for paths that do not exist,
/// such as the recorded file of a runner whose file is gone.
fn lexical_absolute(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        // An unreadable working directory leaves the path relative, which
        // then matches no absolute directory.
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other),
        }
    }
    normalized
}

/// `path` with symlinks followed when it exists. Else its longest existing
/// ancestor is resolved and the rest of [`lexical_absolute`] appended, so a
/// missing file under a symlinked directory (macOS puts temporary
/// directories under the `/var` symlink) compares like an existing one.
fn resolved(path: &Path) -> PathBuf {
    if let Ok(real) = path.canonicalize() {
        return real;
    }
    let absolute = lexical_absolute(path);
    absolute
        .ancestors()
        .find_map(|ancestor| {
            let rest = absolute.strip_prefix(ancestor).ok()?;
            Some(ancestor.canonicalize().ok()?.join(rest))
        })
        .unwrap_or(absolute)
}

/// The plugin install directory (`PLUGIN_INSTALL_DIR`), resolved once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallDir(PathBuf);

impl InstallDir {
    /// Processes that only refuse runners inside the directory may run
    /// where it does not exist, so this does not fail.
    pub fn resolve(raw: &Path) -> Self {
        Self(resolved(raw))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// Whether `path` is the directory or inside it. A symlink pointing
    /// into it counts as inside.
    pub fn contains(&self, path: &Path) -> bool {
        resolved(path).starts_with(&self.0)
    }
}

/// Where an installed plugin's file is: `<dir>/<plugin_id>/<sha16>/<file>`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InstalledLocation {
    pub plugin_id: String,
    pub sha16: String,
}

impl InstallDir {
    /// The installed plugin a runner row's `definition` belongs to. Compared
    /// by spelling only, so that a row whose file is gone still belongs to
    /// its plugin, and a path through a symlink does not: the install service
    /// registers the resolved path it created.
    pub fn installed_location(&self, definition: &str) -> Option<InstalledLocation> {
        let path = lexical_absolute(Path::new(definition));
        let mut parts = path
            .strip_prefix(&self.0)
            .ok()?
            .components()
            .map(|c| match c {
                Component::Normal(part) => part.to_str(),
                _ => None,
            });
        match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some(Some(plugin_id)), Some(Some(sha16)), Some(Some(_file)), None)
                if is_plugin_id(plugin_id) && is_sha16(sha16) =>
            {
                Some(InstalledLocation {
                    plugin_id: plugin_id.to_string(),
                    sha16: sha16.to_string(),
                })
            }
            _ => None,
        }
    }
}

/// Refuses a plugin runner whose file is inside the install directory: the
/// runners there are told apart by their path and managed only by
/// `PluginService`.
pub fn ensure_outside_install_dir(dir: Option<&InstallDir>, definition: &str) -> Result<()> {
    match dir {
        Some(dir) if dir.contains(Path::new(definition)) => {
            Err(JobWorkerError::InvalidParameter(format!(
                "plugin file {definition} is inside PLUGIN_INSTALL_DIR ({}); \
                 plugins there are installed through PluginService",
                dir.path().display()
            ))
            .into())
        }
        _ => Ok(()),
    }
}

/// Whether the directory scan of `PLUGINS_RUNNER_DIR` loads `path`: not a
/// file inside the install directory, a symlink to one included, for the
/// reason of [`ensure_outside_install_dir`].
pub fn scanned_outside_install_dir(dir: Option<&InstallDir>, path: &Path) -> bool {
    match dir {
        Some(dir) if dir.contains(path) => {
            tracing::warn!(
                "skipping plugin file {}: it is inside PLUGIN_INSTALL_DIR ({}), \
                 where plugins are installed through PluginService",
                path.display(),
                dir.path().display()
            );
            false
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relative_path_is_made_absolute_against_the_working_directory() {
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(lexical_absolute(Path::new("a/b")), cwd.join("a/b"));
        assert_eq!(lexical_absolute(Path::new("./a/./b")), cwd.join("a/b"));
    }

    #[test]
    fn dot_dot_removes_the_previous_component() {
        assert_eq!(
            lexical_absolute(Path::new("/x/plugins/../other/libp.so")),
            PathBuf::from("/x/other/libp.so")
        );
        assert_eq!(lexical_absolute(Path::new("/..")), PathBuf::from("/"));
    }

    #[test]
    fn a_missing_path_resolves_by_its_spelling() {
        assert_eq!(
            resolved(Path::new("/no/such/dir/../libp.so")),
            PathBuf::from("/no/such/libp.so")
        );
    }

    #[test]
    fn a_sibling_with_a_longer_name_is_not_inside() {
        let dir = InstallDir::resolve(Path::new("/no/such/foo"));
        assert!(dir.contains(Path::new("/no/such/foo")));
        assert!(dir.contains(Path::new("/no/such/foo/p/abc/libp.so")));
        assert!(!dir.contains(Path::new("/no/such/foobar/libp.so")));
        assert!(!dir.contains(Path::new("/no/such")));
    }

    #[test]
    fn dot_dot_cannot_hide_a_path_inside_or_fake_one() {
        let dir = InstallDir::resolve(Path::new("/no/such/foo"));
        assert!(dir.contains(Path::new("/no/such/other/../foo/libp.so")));
        assert!(!dir.contains(Path::new("/no/such/foo/../libp.so")));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_into_the_directory_is_inside() {
        let root = tempfile::tempdir().unwrap();
        let installed = root.path().join("installed");
        std::fs::create_dir(&installed).unwrap();
        std::fs::write(installed.join("libp.so"), b"").unwrap();
        let link = root.path().join("liblink.so");
        std::os::unix::fs::symlink(installed.join("libp.so"), &link).unwrap();

        let dir = InstallDir::resolve(&installed);
        assert!(dir.contains(&link));
        assert!(!dir.contains(root.path()));
    }

    #[cfg(unix)]
    #[test]
    fn the_directory_given_through_a_symlink_is_resolved() {
        let root = tempfile::tempdir().unwrap();
        let installed = root.path().join("installed");
        std::fs::create_dir(&installed).unwrap();
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(&installed, &alias).unwrap();

        let dir = InstallDir::resolve(&alias);
        assert!(dir.contains(&installed.join("libp.so")));
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_file_through_a_symlinked_directory_is_inside() {
        let root = tempfile::tempdir().unwrap();
        let installed = root.path().join("installed");
        std::fs::create_dir(&installed).unwrap();
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(&installed, &alias).unwrap();

        let dir = InstallDir::resolve(&installed);
        assert!(dir.contains(&alias.join("p/abc/libp.so")));
        assert!(!dir.contains(&root.path().join("other/libp.so")));
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_directory_under_a_symlink_matches_once_created() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();

        let dir = InstallDir::resolve(&alias.join("installed"));
        std::fs::create_dir_all(real.join("installed/p")).unwrap();
        std::fs::write(real.join("installed/p/libp.so"), b"").unwrap();
        assert!(dir.contains(&real.join("installed/p/libp.so")));
    }

    #[test]
    fn an_installed_file_is_located_by_its_spelling() {
        let dir = InstallDir::resolve(Path::new("/no/such/installed"));
        let at = |definition: &str| dir.installed_location(definition);
        let expected = Some(InstalledLocation {
            plugin_id: "hello".to_string(),
            sha16: "0123456789abcdef".to_string(),
        });
        // The file need not exist.
        assert_eq!(
            at("/no/such/installed/hello/0123456789abcdef/libp.so"),
            expected
        );
        assert_eq!(
            at("/no/such/installed/other/../hello/0123456789abcdef/./libp.so"),
            expected
        );
        for outside in [
            "/no/such/installedx/hello/0123456789abcdef/libp.so",
            "/no/such/installed/libp.so",
            "/no/such/installed/hello/libp.so",
            "/no/such/installed/hello/0123456789abcdef/sub/libp.so",
            "/no/such/installed/Hello/0123456789abcdef/libp.so",
            "/no/such/installed/.installing-x/0123456789abcdef/libp.so",
            "/no/such/installed/hello/0123456789abcdeg/libp.so",
            "/no/such/installed/hello/0123456789abcdef/../../x/0123456789abcdef",
            "/no/such/plugins/libp.so",
        ] {
            assert_eq!(at(outside), None, "{outside}");
        }
    }

    #[test]
    fn a_runner_inside_is_refused_and_outside_or_unset_is_not() {
        let dir = InstallDir::resolve(Path::new("/no/such/installed"));
        let refused = ensure_outside_install_dir(Some(&dir), "/no/such/installed/p/a/libp.so");
        assert!(matches!(
            refused
                .as_ref()
                .map_err(|e| e.downcast_ref::<JobWorkerError>()),
            Err(Some(JobWorkerError::InvalidParameter(_)))
        ));
        assert!(ensure_outside_install_dir(Some(&dir), "/no/such/plugins/libp.so").is_ok());
        assert!(ensure_outside_install_dir(None, "/no/such/installed/p/a/libp.so").is_ok());
    }
}
