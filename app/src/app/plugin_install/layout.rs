//! Where installed files go: `<dir>/<plugin_id>/<sha16>/<file_name>`, with
//! `install.json` (the `PluginArtifact`) beside each file.
//!
//! Only real directories whose names follow the rules are treated as
//! installed (`plugin_id` rules, 16 hex digits): symlinks and anything else
//! in the directory (`.lock`, temporary entries, a mount point's
//! `lost+found`) are left alone.

use super::header::{InstallHeader, is_plugin_id, is_sha16};
use super::path::InstalledLocation;
use super::receive::{TEMP_PREFIX, sha256_hex};
use anyhow::{Context, Result, anyhow};
use proto::jobworkerp::data::PluginArtifact;
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

pub const INSTALL_JSON: &str = "install.json";

pub fn version_dir(root: &Path, location: &InstalledLocation) -> PathBuf {
    root.join(&location.plugin_id).join(&location.sha16)
}

/// Puts the received file at its place and returns its path.
///
/// The directory is named after the content, so an existing one is reused
/// (a retry, or the same file under another version label) after checking
/// it holds the same file. A loaded file is never overwritten: the library
/// cache would keep serving the old content for its path.
pub fn place(root: &Path, header: &InstallHeader, received: NamedTempFile) -> Result<PathBuf> {
    let location = InstalledLocation {
        plugin_id: header.plugin_id.clone(),
        sha16: header.sha16().to_string(),
    };
    let plugin_dir = root.join(&location.plugin_id);
    ensure_real_dir(&plugin_dir, root)?;
    let version_dir = version_dir(root, &location);
    let library = version_dir.join(&header.artifact.file_name);
    match fs::symlink_metadata(&version_dir) {
        Ok(meta) if meta.is_dir() => match open_no_follow(&library) {
            Ok(file) => {
                ensure_same_file(file, &library, &header.artifact.sha256)?;
                return Ok(library);
            }
            // Left without any library file (removed by hand, or a removal
            // cut short): nothing loadable to keep, so it is built again.
            // If another library file is still there, keep it intact and fail.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                ensure_no_other_library(root, &location, &version_dir)?;
                fs::remove_dir_all(&version_dir)
                    .with_context(|| format!("cannot remove {}", version_dir.display()))?;
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("the existing {} cannot be reused", library.display())
                });
            }
        },
        Ok(_) => return Err(anyhow!("{} is not a directory", version_dir.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e).with_context(|| format!("cannot read {}", version_dir.display()));
        }
    }
    // Built aside, then renamed in one step, so that a crash leaves either
    // nothing or a complete directory at the place.
    let work = tempfile::Builder::new()
        .prefix(TEMP_PREFIX)
        .tempdir_in(root)
        .context("cannot create a working directory")?;
    received
        .persist(work.path().join(&header.artifact.file_name))
        .map_err(|e| e.error)
        .context("cannot move the received plugin")?;
    write_json(work.path(), &header.artifact)?;
    sync_dir(work.path())?;
    fs::rename(work.path(), &version_dir)
        .with_context(|| format!("cannot create {}", version_dir.display()))?;
    let _ = work.keep();
    sync_dir(&plugin_dir)?;
    Ok(library)
}

fn ensure_real_dir(dir: &Path, parent: &Path) -> Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(anyhow!("{} is not a directory", dir.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(dir).with_context(|| format!("cannot create {}", dir.display()))?;
            sync_dir(parent)
        }
        Err(e) => Err(e).with_context(|| format!("cannot read {}", dir.display())),
    }
}

/// Refuses to remove an existing version directory that still holds another
/// library (a different `file_name` with the same `sha16`, or a prefix
/// collision), so a running runner's file and `install.json` stay intact.
fn ensure_no_other_library(
    root: &Path,
    location: &InstalledLocation,
    version_dir: &Path,
) -> Result<()> {
    let recorded_file_name = read_install_json(root, location).map(|a| a.file_name);
    let suffix = std::env::consts::DLL_SUFFIX.as_bytes();
    for entry in fs::read_dir(version_dir)
        .with_context(|| format!("cannot read {}", version_dir.display()))?
    {
        let entry = entry.with_context(|| format!("cannot read {}", version_dir.display()))?;
        let name = entry.file_name();
        let is_library = name.as_encoded_bytes().ends_with(suffix);
        let is_recorded = recorded_file_name
            .as_deref()
            .is_some_and(|recorded| name == recorded);
        if is_library || is_recorded {
            return Err(anyhow!(
                "{} already holds another library ({})",
                version_dir.display(),
                name.to_string_lossy()
            ));
        }
    }
    Ok(())
}

/// Two different files whose SHA-256 share the first 16 digits (or a
/// directory changed by hand) must not pass as the same.
fn ensure_same_file(file: File, library: &Path, sha256: &str) -> Result<()> {
    let actual = sha256_hex(file)?;
    if actual != sha256 {
        return Err(anyhow!(
            "{} exists with SHA-256 {actual}, not {sha256}",
            library.display()
        ));
    }
    Ok(())
}

fn open_no_follow(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(path)
}

/// Replaces `install.json` of the installed file at `location`.
pub fn write_install_json(
    root: &Path,
    location: &InstalledLocation,
    artifact: &PluginArtifact,
) -> Result<()> {
    let dir = version_dir(root, location);
    write_json(&dir, artifact)?;
    sync_dir(&dir)
}

fn write_json(dir: &Path, artifact: &PluginArtifact) -> Result<()> {
    let mut temp = tempfile::Builder::new()
        .prefix(TEMP_PREFIX)
        .tempfile_in(dir)
        .context("cannot create install.json")?;
    temp.write_all(&serde_json::to_vec_pretty(artifact)?)?;
    temp.as_file().sync_all()?;
    temp.persist(dir.join(INSTALL_JSON))
        .map_err(|e| e.error)
        .context("cannot write install.json")?;
    Ok(())
}

/// The artifact recorded beside the installed file, if readable.
pub fn read_install_json(root: &Path, location: &InstalledLocation) -> Option<PluginArtifact> {
    let path = version_dir(root, location).join(INSTALL_JSON);
    let bytes = fs::read(&path).ok()?;
    serde_json::from_slice(&bytes)
        .inspect_err(|e| tracing::warn!("cannot read {}: {e}", path.display()))
        .ok()
}

/// The installed files on disk: `<sha16>` names by `plugin_id`.
pub fn installed(root: &Path) -> Result<BTreeMap<String, Vec<String>>> {
    let mut found = BTreeMap::new();
    for plugin_id in real_dirs(root, is_plugin_id)? {
        let versions = match real_dirs(&root.join(&plugin_id), is_sha16) {
            Ok(versions) => versions,
            // Removed meanwhile by a cleanup.
            Err(e) if is_not_found(&e) => continue,
            Err(e) => return Err(e),
        };
        found.insert(plugin_id, versions);
    }
    Ok(found)
}

/// Removes the installed files no runner row points to, and the plugin
/// directories that are then empty. Old versions stay loaded in memory, so
/// removing their files does not affect running jobs.
pub fn remove_unreferenced(root: &Path, referenced: &HashSet<InstalledLocation>) -> Result<()> {
    for (plugin_id, versions) in installed(root)? {
        for sha16 in versions {
            let location = InstalledLocation {
                plugin_id: plugin_id.clone(),
                sha16,
            };
            if !referenced.contains(&location) {
                let dir = version_dir(root, &location);
                // Logged: a database other than the one the directory was
                // used with references none of its files.
                tracing::info!("removing {}: no runner row points to it", dir.display());
                fs::remove_dir_all(&dir)
                    .with_context(|| format!("cannot remove {}", dir.display()))?;
            }
        }
        let plugin_dir = root.join(&plugin_id);
        // Only when empty: something unexpected inside stays.
        if fs::read_dir(&plugin_dir)?.next().is_none() {
            fs::remove_dir(&plugin_dir)
                .with_context(|| format!("cannot remove {}", plugin_dir.display()))?;
        }
    }
    Ok(())
}

/// Removes what an install cut short left behind: the temporary entries at
/// the top (received files, working directories) and in the installed
/// versions (an `install.json` being replaced).
pub fn remove_temporary(root: &Path) -> Result<()> {
    // One directory failing does not keep the others as they are.
    let mut result = remove_temporary_in(root);
    for (plugin_id, versions) in installed(root)? {
        for sha16 in versions {
            let location = InstalledLocation {
                plugin_id: plugin_id.clone(),
                sha16,
            };
            result = result.and(remove_temporary_in(&version_dir(root, &location)));
        }
    }
    result
}

fn remove_temporary_in(dir: &Path) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        // Removed meanwhile.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", dir.display())),
    };
    for entry in entries {
        let entry = entry?;
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(TEMP_PREFIX))
        {
            continue;
        }
        let path = entry.path();
        // `file_type` does not follow symlinks: a link goes, not its target.
        let removed = if entry.file_type()?.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        removed.with_context(|| format!("cannot remove {}", path.display()))?;
    }
    Ok(())
}

/// Whether `plugin_id` has a directory here (a real one, as everywhere in
/// this module).
pub fn has_plugin_dir(root: &Path, plugin_id: &str) -> bool {
    fs::symlink_metadata(root.join(plugin_id)).is_ok_and(|meta| meta.is_dir())
}

/// Removes the directory of `plugin_id` with everything in it; a symlink in
/// its place is left alone.
pub fn remove_plugin_dir(root: &Path, plugin_id: &str) -> Result<()> {
    if !has_plugin_dir(root, plugin_id) {
        return Ok(());
    }
    let dir = root.join(plugin_id);
    fs::remove_dir_all(&dir).with_context(|| format!("cannot remove {}", dir.display()))
}

fn real_dirs(dir: &Path, name_rule: fn(&str) -> bool) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        // `file_type` does not follow symlinks.
        if name_rule(&name) && entry.file_type().is_ok_and(|t| t.is_dir()) {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

fn is_not_found(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir)
        .and_then(|d| d.sync_all())
        .with_context(|| format!("cannot sync {}", dir.display()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::app::plugin_install::receive::tests::header_for;

    fn received(root: &Path, bytes: &[u8]) -> NamedTempFile {
        let mut temp = tempfile::Builder::new()
            .prefix(TEMP_PREFIX)
            .tempfile_in(root)
            .unwrap();
        temp.write_all(bytes).unwrap();
        temp
    }

    fn location(h: &InstallHeader) -> InstalledLocation {
        InstalledLocation {
            plugin_id: h.plugin_id.clone(),
            sha16: h.sha16().to_string(),
        }
    }

    /// The names in `dir`, sorted.
    pub(crate) fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_new_file_gets_its_directory_and_install_json() {
        let root = tempfile::tempdir().unwrap();
        let h = header_for(b"library");
        let library = place(root.path(), &h, received(root.path(), b"library")).unwrap();

        assert_eq!(
            library,
            version_dir(root.path(), &location(&h)).join(&h.artifact.file_name)
        );
        assert_eq!(fs::read(&library).unwrap(), b"library");
        assert_eq!(
            read_install_json(root.path(), &location(&h)),
            Some(h.artifact.clone())
        );
        // No working entries are left at the top.
        assert_eq!(entries(root.path()), vec![h.plugin_id.clone()]);
    }

    #[test]
    fn an_existing_directory_with_the_same_file_is_reused() {
        let root = tempfile::tempdir().unwrap();
        let h = header_for(b"library");
        let first = place(root.path(), &h, received(root.path(), b"library")).unwrap();
        let mut relabeled = h.clone();
        relabeled.artifact.version = "9.9.9".to_string();
        let second = place(root.path(), &relabeled, received(root.path(), b"library")).unwrap();

        assert_eq!(first, second);
        // install.json is rewritten only after the runner accepted the file.
        assert_eq!(
            read_install_json(root.path(), &location(&h)),
            Some(h.artifact)
        );
        assert_eq!(entries(root.path()), vec![relabeled.plugin_id]);
    }

    #[test]
    fn an_existing_directory_with_another_file_is_an_error() {
        let root = tempfile::tempdir().unwrap();
        let h = header_for(b"library");
        let library = place(root.path(), &h, received(root.path(), b"library")).unwrap();
        fs::write(&library, b"changed").unwrap();

        assert!(place(root.path(), &h, received(root.path(), b"library")).is_err());
        assert_eq!(fs::read(&library).unwrap(), b"changed");
    }

    #[test]
    fn an_existing_directory_with_another_file_name_is_an_error() {
        let root = tempfile::tempdir().unwrap();
        let h = header_for(b"library");
        let library = place(root.path(), &h, received(root.path(), b"library")).unwrap();

        let mut renamed = h.clone();
        renamed.artifact.version = "1.0.1".to_string();
        renamed.artifact.file_name = format!("libother{}", std::env::consts::DLL_SUFFIX);

        assert!(place(root.path(), &renamed, received(root.path(), b"library")).is_err());
        assert_eq!(fs::read(&library).unwrap(), b"library");
        assert!(!library.with_file_name(&renamed.artifact.file_name).exists());
        assert_eq!(
            read_install_json(root.path(), &location(&h)),
            Some(h.artifact)
        );

        // Even without install.json (e.g. sha16 prefix collision with another
        // file name), the existing library must not be removed.
        fs::remove_file(library.with_file_name(INSTALL_JSON)).unwrap();
        assert!(place(root.path(), &renamed, received(root.path(), b"library")).is_err());
        assert_eq!(fs::read(&library).unwrap(), b"library");
    }

    #[test]
    fn a_symlink_in_place_of_the_version_dir_is_not_followed_or_removed() {
        let root = tempfile::tempdir().unwrap();
        let h = header_for(b"library");
        let plugin_dir = root.path().join(&h.plugin_id);
        fs::create_dir(&plugin_dir).unwrap();
        let vdir = version_dir(root.path(), &location(&h));

        // Target holds a matching library: must not be followed or receive install.json.
        let elsewhere = tempfile::tempdir().unwrap();
        fs::write(elsewhere.path().join(&h.artifact.file_name), b"library").unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), &vdir).unwrap();

        assert!(place(root.path(), &h, received(root.path(), b"library")).is_err());
        assert!(
            fs::symlink_metadata(&vdir)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!elsewhere.path().join(INSTALL_JSON).exists());

        // Target without the library: must not remove the symlink either.
        fs::remove_file(elsewhere.path().join(&h.artifact.file_name)).unwrap();

        assert!(place(root.path(), &h, received(root.path(), b"library")).is_err());
        assert!(
            fs::symlink_metadata(&vdir)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(elsewhere.path().is_dir());
    }

    #[test]
    fn an_existing_directory_without_its_file_is_built_again() {
        let root = tempfile::tempdir().unwrap();
        let h = header_for(b"library");
        let library = place(root.path(), &h, received(root.path(), b"library")).unwrap();
        fs::remove_file(&library).unwrap();
        fs::remove_file(library.with_file_name(INSTALL_JSON)).unwrap();
        fs::write(library.with_file_name("left-over"), b"x").unwrap();

        let again = place(root.path(), &h, received(root.path(), b"library")).unwrap();

        assert_eq!(again, library);
        assert_eq!(fs::read(&library).unwrap(), b"library");
        let mut expected = vec![h.artifact.file_name.clone(), INSTALL_JSON.to_string()];
        expected.sort();
        assert_eq!(entries(library.parent().unwrap()), expected);
        assert_eq!(entries(root.path()), vec![h.plugin_id.clone()]);
    }

    #[test]
    fn a_symlink_in_place_of_the_file_is_not_followed() {
        let root = tempfile::tempdir().unwrap();
        let h = header_for(b"library");
        let library = place(root.path(), &h, received(root.path(), b"library")).unwrap();
        let elsewhere = root.path().join("elsewhere.so");
        fs::write(&elsewhere, b"library").unwrap();
        fs::remove_file(&library).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &library).unwrap();

        assert!(place(root.path(), &h, received(root.path(), b"library")).is_err());
    }

    #[test]
    fn install_json_is_replaced() {
        let root = tempfile::tempdir().unwrap();
        let h = header_for(b"library");
        place(root.path(), &h, received(root.path(), b"library")).unwrap();
        let mut artifact = h.artifact.clone();
        artifact.variant = "cpu".to_string();
        write_install_json(root.path(), &location(&h), &artifact).unwrap();

        assert_eq!(
            read_install_json(root.path(), &location(&h)),
            Some(artifact)
        );
        assert_eq!(
            entries(&version_dir(root.path(), &location(&h))),
            vec![INSTALL_JSON.to_string(), h.artifact.file_name.clone()]
        );
    }

    #[test]
    fn only_unreferenced_versions_and_then_empty_plugins_are_removed() {
        let root = tempfile::tempdir().unwrap();
        let kept = header_for(b"kept");
        let dropped = header_for(b"dropped");
        let mut other = header_for(b"other");
        other.plugin_id = "other".to_string();
        for (h, bytes) in [
            (&kept, b"kept".as_slice()),
            (&dropped, b"dropped"),
            (&other, b"other"),
        ] {
            place(root.path(), h, received(root.path(), bytes)).unwrap();
        }
        remove_unreferenced(root.path(), &HashSet::from([location(&kept)])).unwrap();

        assert_eq!(
            installed(root.path()).unwrap(),
            BTreeMap::from([(kept.plugin_id.clone(), vec![kept.sha16().to_string()])])
        );
    }

    #[test]
    fn entries_outside_the_rules_are_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        fs::write(root.path().join(".lock"), b"").unwrap();
        fs::create_dir(root.path().join(".installing-left")).unwrap();
        fs::create_dir(root.path().join("lost+found")).unwrap();
        fs::create_dir(root.path().join("Upper")).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), root.path().join("linked")).unwrap();
        let plugin = root.path().join("plugin");
        fs::create_dir_all(plugin.join("not-a-sha16")).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), plugin.join("0123456789abcdef")).unwrap();

        assert_eq!(
            installed(root.path()).unwrap(),
            BTreeMap::from([("plugin".to_string(), Vec::new())])
        );
        remove_unreferenced(root.path(), &HashSet::new()).unwrap();

        assert_eq!(
            entries(root.path()),
            [
                ".installing-left",
                ".lock",
                "Upper",
                "linked",
                "lost+found",
                "plugin"
            ]
        );
        assert_eq!(entries(&plugin), ["0123456789abcdef", "not-a-sha16"]);
        assert!(elsewhere.path().exists());
    }

    #[test]
    fn temporary_entries_are_removed_without_following_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        fs::write(elsewhere.path().join(".installing-kept"), b"x").unwrap();
        fs::write(root.path().join(".lock"), b"").unwrap();
        fs::write(root.path().join(".installing-a.part"), b"x").unwrap();
        fs::create_dir_all(root.path().join(".installing-work").join("inner")).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), root.path().join(".installing-link")).unwrap();
        fs::write(root.path().join("installing-not-temporary"), b"x").unwrap();
        let h = header_for(b"library");
        let library = place(root.path(), &h, received(root.path(), b"library")).unwrap();
        let version = library.parent().unwrap().to_path_buf();
        fs::write(version.join(".installing-json"), b"{").unwrap();
        // A version that is a symlink is not walked into.
        std::os::unix::fs::symlink(
            elsewhere.path(),
            root.path().join(&h.plugin_id).join("fedcba9876543210"),
        )
        .unwrap();

        remove_temporary(root.path()).unwrap();

        assert_eq!(
            entries(root.path()),
            [".lock", h.plugin_id.as_str(), "installing-not-temporary"]
        );
        let mut expected = vec![h.artifact.file_name.clone(), INSTALL_JSON.to_string()];
        expected.sort();
        assert_eq!(entries(&version), expected);
        assert!(elsewhere.path().join(".installing-kept").exists());
    }

    #[test]
    fn a_plugin_directory_is_removed_only_when_real() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        fs::write(elsewhere.path().join("kept"), b"x").unwrap();
        let h = header_for(b"library");
        place(root.path(), &h, received(root.path(), b"library")).unwrap();
        fs::write(root.path().join(&h.plugin_id).join("extra"), b"x").unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), root.path().join("linked")).unwrap();

        assert!(has_plugin_dir(root.path(), &h.plugin_id));
        assert!(!has_plugin_dir(root.path(), "linked"));
        assert!(!has_plugin_dir(root.path(), "missing"));

        remove_plugin_dir(root.path(), &h.plugin_id).unwrap();
        remove_plugin_dir(root.path(), "linked").unwrap();
        remove_plugin_dir(root.path(), "missing").unwrap();

        assert_eq!(entries(root.path()), ["linked"]);
        assert!(elsewhere.path().join("kept").exists());
    }
}
