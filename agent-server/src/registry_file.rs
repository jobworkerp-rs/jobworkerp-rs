//! File storage shared by the admin-owned registries: a bounded read and an atomic replace of a
//! versioned JSON document.

use serde::Serialize;
use serde::de::DeserializeOwned;
use std::error::Error as StdError;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// The most a registry file may take, read or written.
pub const MAX_REGISTRY_FILE_BYTES: usize = 1024 * 1024;
const TEMP_FILE_ATTEMPTS: usize = 32;

static NEXT_TEMP_FILE_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub enum RegistryFileError {
    Io {
        operation: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    Json(serde_json::Error),
    /// The file on disk is larger than the read limit.
    FileTooLarge {
        limit: usize,
    },
    /// The contents to write are larger than the limit.
    ContentsTooLarge {
        limit: usize,
    },
    UnsupportedVersion {
        version: u32,
    },
}

impl fmt::Display for RegistryFileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io {
                operation,
                path,
                source,
            } => write!(
                formatter,
                "failed to {operation} {}: {source}",
                path.display()
            ),
            Self::Json(source) => write!(formatter, "invalid registry JSON: {source}"),
            Self::FileTooLarge { limit } => {
                write!(
                    formatter,
                    "registry file exceeds the {limit}-byte read limit"
                )
            }
            Self::ContentsTooLarge { limit } => {
                write!(formatter, "registry exceeds the {limit}-byte write limit")
            }
            Self::UnsupportedVersion { version } => {
                write!(formatter, "unsupported registry file version {version}")
            }
        }
    }
}

impl StdError for RegistryFileError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Json(source) => Some(source),
            _ => None,
        }
    }
}

/// A registry document with its format version.
pub(crate) trait Versioned {
    fn version(&self) -> u32;
}

/// The document in the file, or `None` when the file does not exist yet.
pub(crate) fn read_json<T: DeserializeOwned + Versioned>(
    path: &Path,
    version: u32,
) -> Result<Option<T>, RegistryFileError> {
    let Some(contents) = read(path)? else {
        return Ok(None);
    };
    let document: T = serde_json::from_slice(&contents).map_err(RegistryFileError::Json)?;
    if document.version() != version {
        return Err(RegistryFileError::UnsupportedVersion {
            version: document.version(),
        });
    }
    Ok(Some(document))
}

/// Writes the document through `replace`.
pub(crate) fn write_json<T: Serialize>(
    path: &Path,
    document: &T,
    temp_stem: &str,
) -> Result<(), RegistryFileError> {
    let contents = serde_json::to_vec(document).map_err(RegistryFileError::Json)?;
    replace(path, &contents, temp_stem)
}

fn read(path: &Path) -> Result<Option<Vec<u8>>, RegistryFileError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(RegistryFileError::Io {
                operation: "open registry file",
                path: path.to_path_buf(),
                source,
            });
        }
    };

    let mut contents = Vec::new();
    file.take(MAX_REGISTRY_FILE_BYTES as u64 + 1)
        .read_to_end(&mut contents)
        .map_err(|source| RegistryFileError::Io {
            operation: "read registry file",
            path: path.to_path_buf(),
            source,
        })?;
    if contents.len() > MAX_REGISTRY_FILE_BYTES {
        return Err(RegistryFileError::FileTooLarge {
            limit: MAX_REGISTRY_FILE_BYTES,
        });
    }
    Ok(Some(contents))
}

/// Replaces the file through a synced temporary file and a rename, so a failure leaves the
/// previous file whole. `temp_stem` names the temporary files, which share the directory.
fn replace(path: &Path, contents: &[u8], temp_stem: &str) -> Result<(), RegistryFileError> {
    if contents.len() > MAX_REGISTRY_FILE_BYTES {
        return Err(RegistryFileError::ContentsTooLarge {
            limit: MAX_REGISTRY_FILE_BYTES,
        });
    }

    let parent = parent_directory(path);
    fs::create_dir_all(parent).map_err(|source| RegistryFileError::Io {
        operation: "create registry directory",
        path: parent.to_path_buf(),
        source,
    })?;

    let (temporary_path, mut temporary_file) = create_temporary_file(parent, temp_stem)?;
    let written = temporary_file
        .write_all(contents)
        .map_err(|source| ("write temporary registry", source))
        .and_then(|()| {
            temporary_file
                .sync_all()
                .map_err(|source| ("sync temporary registry", source))
        });
    drop(temporary_file);
    if let Err((operation, source)) = written {
        let _ = fs::remove_file(&temporary_path);
        return Err(RegistryFileError::Io {
            operation,
            path: temporary_path,
            source,
        });
    }

    if let Err(source) = fs::rename(&temporary_path, path) {
        let _ = fs::remove_file(&temporary_path);
        return Err(RegistryFileError::Io {
            operation: "replace registry file",
            path: path.to_path_buf(),
            source,
        });
    }
    Ok(())
}

fn create_temporary_file(
    parent: &Path,
    temp_stem: &str,
) -> Result<(PathBuf, File), RegistryFileError> {
    let mut last_collision_path = parent.join(format!(".{temp_stem}.tmp"));
    for _ in 0..TEMP_FILE_ATTEMPTS {
        let id = NEXT_TEMP_FILE_ID.fetch_add(1, Ordering::Relaxed);
        let temporary_path = parent.join(format!(".{temp_stem}-{}-{id}.tmp", std::process::id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary_path)
        {
            Ok(file) => return Ok((temporary_path, file)),
            Err(source) if source.kind() == io::ErrorKind::AlreadyExists => {
                last_collision_path = temporary_path;
            }
            Err(source) => {
                return Err(RegistryFileError::Io {
                    operation: "create temporary registry",
                    path: temporary_path,
                    source,
                });
            }
        }
    }

    Err(RegistryFileError::Io {
        operation: "create temporary registry",
        path: last_collision_path,
        source: io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a unique temporary file",
        ),
    })
}

fn parent_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}
