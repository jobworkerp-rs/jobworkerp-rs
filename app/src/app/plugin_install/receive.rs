//! Receiving an install's file into a temporary file in the install
//! directory, and checking it before anything loads it.

use super::error::{PluginInstallError, PluginInstallErrorReason};
use super::header::InstallHeader;
use anyhow::{Context, Result};
use bytes::Bytes;
use futures::{Stream, StreamExt};
use jobworkerp_runner::runner::plugins::symbols::{PluginFileRejection, check_v2_plugin};
use sha2::{Digest, Sha256};
use std::io::{ErrorKind, Read, Seek, Write};
use std::path::Path;
use std::time::Duration;
use tempfile::NamedTempFile;

/// Prefix of the temporary files and directories in the install directory.
/// Their names do not end with a library extension, so no scan loads them.
pub const TEMP_PREFIX: &str = ".installing-";

/// Receives the file of `header` from `chunks` and checks it: size, SHA-256,
/// and a V2 plugin for this host. The file is deleted when the returned
/// guard drops, including when this future is dropped mid-way (a client
/// that disconnects).
pub async fn receive<S>(
    dir: &Path,
    header: &InstallHeader,
    chunks: S,
    stall_timeout: Duration,
) -> Result<NamedTempFile>
where
    S: Stream<Item = Result<Bytes>> + Send,
{
    futures::pin_mut!(chunks);
    let temp = tempfile::Builder::new()
        .prefix(TEMP_PREFIX)
        .suffix(".part")
        .tempfile_in(dir)
        .with_context(|| format!("cannot create a temporary file in {}", dir.display()))?;
    let expected = header.artifact.size;
    let mut sink = Sink::new(temp.as_file().try_clone()?);
    loop {
        let next = tokio::time::timeout(stall_timeout, chunks.next())
            .await
            .map_err(|_| stalled(stall_timeout))?;
        let Some(chunk) = next else { break };
        let chunk = chunk?;
        sink = tokio::task::spawn_blocking(move || sink.write(&chunk, expected).map(|()| sink))
            .await??;
    }
    let file = sink.finish(expected, &header.artifact.sha256)?;
    let checked = tokio::task::spawn_blocking(move || -> Result<()> {
        // Space may run out only here: file systems allocate on writeback.
        file.sync_all().map_err(write_error)?;
        let mut file = file;
        file.rewind()?;
        check_v2_plugin(file).map_err(rejection_error)
    });
    checked.await??;
    Ok(temp)
}

/// The error of a client that sent nothing for `timeout`.
pub fn stalled(timeout: Duration) -> anyhow::Error {
    PluginInstallError::new(
        PluginInstallErrorReason::ReceiveStalled,
        format!("received nothing for {} seconds", timeout.as_secs_f64()),
    )
    .into()
}

/// Writes the received bytes, counting and hashing them.
struct Sink<W> {
    writer: W,
    hasher: Sha256,
    written: u64,
}

impl<W: Write> Sink<W> {
    fn new(writer: W) -> Self {
        Self {
            writer,
            hasher: Sha256::new(),
            written: 0,
        }
    }

    /// Stops as soon as more than `expected` bytes arrive, rather than
    /// writing whatever a client keeps sending.
    fn write(&mut self, chunk: &[u8], expected: u64) -> Result<()> {
        let total = self.written + chunk.len() as u64;
        if total > expected {
            return Err(PluginInstallError::new(
                PluginInstallErrorReason::SizeMismatch,
                format!("received more than the {expected} bytes of size"),
            )
            .into());
        }
        self.writer.write_all(chunk).map_err(write_error)?;
        self.hasher.update(chunk);
        self.written = total;
        Ok(())
    }

    fn finish(mut self, expected: u64, sha256: &str) -> Result<W> {
        if self.written != expected {
            return Err(PluginInstallError::new(
                PluginInstallErrorReason::SizeMismatch,
                format!("received {} of the {expected} bytes of size", self.written),
            )
            .into());
        }
        self.writer.flush().map_err(write_error)?;
        let actual = to_hex(&self.hasher.finalize());
        if actual != sha256 {
            return Err(PluginInstallError::new(
                PluginInstallErrorReason::Sha256Mismatch,
                format!("the received file's SHA-256 is {actual}, not {sha256}"),
            )
            .into());
        }
        Ok(self.writer)
    }
}

/// A full disk is the client's problem to solve (another server, a smaller
/// variant); the check of free space before receiving races with other
/// installs, so the write itself can still run out.
fn write_error(error: std::io::Error) -> anyhow::Error {
    match error.kind() {
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded => PluginInstallError::new(
            PluginInstallErrorReason::NoSpace,
            format!("no space left for the plugin: {error}"),
        )
        .into(),
        _ => anyhow::Error::new(error).context("cannot write the received plugin"),
    }
}

fn rejection_error(rejection: PluginFileRejection) -> anyhow::Error {
    let reason = match rejection {
        PluginFileRejection::Unreadable(_) => {
            return anyhow::Error::new(rejection).context("cannot check the received plugin");
        }
        PluginFileRejection::ArchMismatch { .. } => PluginInstallErrorReason::ArchMismatch,
        PluginFileRejection::UnsupportedFormat { .. }
        | PluginFileRejection::UniversalBinary
        | PluginFileRejection::Malformed(_)
        | PluginFileRejection::NotSharedLibrary
        | PluginFileRejection::MissingV2Entry
        | PluginFileRejection::HasV1OrLegacyEntry(_) => PluginInstallErrorReason::NotV2Plugin,
    };
    PluginInstallError::new(reason, rejection.to_string()).into()
}

/// Lowercase hex SHA-256 of what `reader` holds.
pub fn sha256_hex(mut reader: impl Read) -> std::io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        match reader.read(&mut buffer)? {
            0 => return Ok(to_hex(&hasher.finalize())),
            n => hasher.update(&buffer[..n]),
        }
    }
}

fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::with_capacity(64), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::app::plugin_install::header::tests::header;
    use futures::stream;
    use jobworkerp_runner::runner::test_common::built_plugin;

    const STALL: Duration = Duration::from_secs(5);

    /// A header for `bytes`, sent as the given chunks.
    pub(crate) fn header_for(bytes: &[u8]) -> InstallHeader {
        let mut h = header();
        h.artifact.size = bytes.len() as u64;
        h.artifact.sha256 = sha256_hex(bytes).unwrap();
        h
    }

    fn chunks(bytes: &[u8], size: usize) -> impl Stream<Item = Result<Bytes>> + Send + use<> {
        let chunks: Vec<Result<Bytes>> = bytes
            .chunks(size)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();
        stream::iter(chunks)
    }

    fn reason(result: Result<NamedTempFile>) -> Option<PluginInstallErrorReason> {
        PluginInstallError::reason_of(&result.expect_err("received"))
    }

    fn is_empty(dir: &Path) -> bool {
        std::fs::read_dir(dir).unwrap().next().is_none()
    }

    fn install_test_plugin() -> Vec<u8> {
        std::fs::read(built_plugin("plugin_runner_install_test_v1")).unwrap()
    }

    #[tokio::test]
    async fn a_v2_plugin_is_received_whole() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = install_test_plugin();
        let temp = receive(
            dir.path(),
            &header_for(&bytes),
            chunks(&bytes, 1 << 20),
            STALL,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(temp.path()).unwrap(), bytes);
        let name = temp.path().file_name().unwrap().to_str().unwrap();
        assert!(
            name.starts_with(TEMP_PREFIX) && name.ends_with(".part"),
            "{name}"
        );
        drop(temp);
        assert!(is_empty(dir.path()));
    }

    #[tokio::test]
    async fn sizes_other_than_the_header_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = install_test_plugin();
        let mut more = header_for(&bytes);
        more.artifact.size -= 1;
        let mut less = header_for(&bytes);
        less.artifact.size += 1;
        for h in [more, less] {
            let result = receive(dir.path(), &h, chunks(&bytes, 4096), STALL).await;
            assert_eq!(reason(result), Some(PluginInstallErrorReason::SizeMismatch));
            assert!(is_empty(dir.path()));
        }
    }

    #[tokio::test]
    async fn a_different_digest_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = install_test_plugin();
        let mut h = header_for(&bytes);
        h.artifact.sha256 = "0".repeat(64);
        let result = receive(dir.path(), &h, chunks(&bytes, 1 << 20), STALL).await;
        assert_eq!(
            reason(result),
            Some(PluginInstallErrorReason::Sha256Mismatch)
        );
        assert!(is_empty(dir.path()));
    }

    #[tokio::test]
    async fn a_silent_client_is_cut_off() {
        let dir = tempfile::tempdir().unwrap();
        let h = header_for(b"never sent");
        let result = receive(
            dir.path(),
            &h,
            stream::pending::<Result<Bytes>>(),
            Duration::from_millis(50),
        )
        .await;
        assert_eq!(
            reason(result),
            Some(PluginInstallErrorReason::ReceiveStalled)
        );
        assert!(is_empty(dir.path()));
    }

    #[tokio::test]
    async fn a_dropped_receive_leaves_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = install_test_plugin();
        let h = header_for(&bytes);
        // The first chunk arrives, then the client goes quiet; dropping the
        // future (as tonic does on a disconnect) must remove the file.
        let first = chunks(&bytes[..4096], 4096);
        let receiving = receive(dir.path(), &h, first.chain(stream::pending()), STALL);
        let timed_out = tokio::time::timeout(Duration::from_millis(200), receiving).await;
        assert!(timed_out.is_err());
        assert!(is_empty(dir.path()));
    }

    #[tokio::test]
    async fn a_library_with_a_v1_entry_point_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = std::fs::read(built_plugin("plugin_runner_install_test_v1_symbol")).unwrap();
        let result = receive(
            dir.path(),
            &header_for(&bytes),
            chunks(&bytes, 1 << 20),
            STALL,
        )
        .await;
        assert_eq!(reason(result), Some(PluginInstallErrorReason::NotV2Plugin));
        assert!(is_empty(dir.path()));
    }

    #[tokio::test]
    async fn a_file_that_is_not_a_library_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = b"not a library".to_vec();
        let result = receive(dir.path(), &header_for(&bytes), chunks(&bytes, 4), STALL).await;
        assert_eq!(reason(result), Some(PluginInstallErrorReason::NotV2Plugin));
    }

    #[test]
    fn rejections_map_to_their_reasons() {
        let reason_of = |r| PluginInstallError::reason_of(&rejection_error(r));
        assert_eq!(
            reason_of(PluginFileRejection::ArchMismatch {
                found: "aarch64".to_string(),
                expected: "x86_64",
            }),
            Some(PluginInstallErrorReason::ArchMismatch)
        );
        for rejection in [
            PluginFileRejection::UnsupportedFormat { expected: "ELF" },
            PluginFileRejection::UniversalBinary,
            PluginFileRejection::Malformed("bad".to_string()),
            PluginFileRejection::NotSharedLibrary,
            PluginFileRejection::MissingV2Entry,
            PluginFileRejection::HasV1OrLegacyEntry(vec!["load_plugin"]),
        ] {
            assert_eq!(
                reason_of(rejection.clone()),
                Some(PluginInstallErrorReason::NotV2Plugin),
                "{rejection:?}"
            );
        }
        assert_eq!(
            reason_of(PluginFileRejection::Unreadable("gone".to_string())),
            None
        );
    }

    struct FullDisk;

    impl Write for FullDisk {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from(ErrorKind::StorageFull))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_full_disk_is_no_space() {
        let mut sink = Sink::new(FullDisk);
        let error = sink.write(b"bytes", 5).unwrap_err();
        assert_eq!(
            PluginInstallError::reason_of(&error),
            Some(PluginInstallErrorReason::NoSpace)
        );
    }

    #[test]
    fn the_digest_is_lowercase_hex() {
        assert_eq!(
            sha256_hex(&b"abc"[..]).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
