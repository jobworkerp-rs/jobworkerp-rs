//! What the host of this worker instance is and how busy it is, reported
//! through the worker instance registry so that clients can choose a host.

use command_utils::util::datetime;
use proto::jobworkerp::data::{DiskInfo, DiskUsage, GpuInfo, HostInfo, HostStatus};
use std::collections::{BTreeMap, HashSet};
use std::time::Duration;
use sysinfo::{CpuRefreshKind, DiskKind, Disks, System};

/// File systems that hold no data of their own; reporting them would bury
/// the real disks under container and kernel mounts.
const PSEUDO_FILE_SYSTEMS: &[&str] = &[
    "autofs",
    "cgroup",
    "cgroup2",
    "debugfs",
    "devfs",
    "devtmpfs",
    "efivarfs",
    "fuse.snapfuse",
    "nsfs",
    "overlay",
    "proc",
    "ramfs",
    "squashfs",
    "sysfs",
    "tmpfs",
    "tracefs",
];
/// A hung driver must not hold up registration.
const NVIDIA_SMI_TIMEOUT: Duration = Duration::from_secs(5);
const MIB: u64 = 1024 * 1024;

/// Collects the static host description once, at registration.
pub async fn collect_host_info(labels: &BTreeMap<String, String>) -> HostInfo {
    let (gpus, system_info) = tokio::join!(
        detect_gpus("nvidia-smi", NVIDIA_SMI_TIMEOUT),
        tokio::task::spawn_blocking(collect_system_info)
    );
    HostInfo {
        gpus,
        labels: labels.clone().into_iter().collect(),
        ..system_info.unwrap_or_else(|e| {
            tracing::warn!("failed to collect host info: {e}");
            HostInfo::default()
        })
    }
}

/// Collects the changing host state for a heartbeat. Reads mount points, so
/// call it off the async runtime.
pub fn collect_host_status(running_jobs: usize) -> HostStatus {
    let mut system = System::new();
    system.refresh_memory();
    let disks = Disks::new_with_refreshed_list();
    HostStatus {
        memory_available_bytes: system.available_memory(),
        load_average_1m: System::load_average().one,
        disks: physical_disks(&disks)
            .into_iter()
            .map(|disk| DiskUsage {
                mount_point: disk.mount_point,
                available_bytes: disk.available,
            })
            .collect(),
        running_jobs: u32::try_from(running_jobs).unwrap_or(u32::MAX),
        updated_at: datetime::now_millis(),
    }
}

fn collect_system_info() -> HostInfo {
    let mut system = System::new();
    system.refresh_memory();
    system.refresh_cpu_list(CpuRefreshKind::nothing());
    let disks = Disks::new_with_refreshed_list();
    let (run_user, run_as_root) = run_user();
    HostInfo {
        os_name: System::name().unwrap_or_default(),
        os_version: System::os_version().unwrap_or_default(),
        kernel_version: System::kernel_version().unwrap_or_default(),
        arch: System::cpu_arch(),
        cpu_model: system
            .cpus()
            .first()
            .map(|cpu| cpu.brand().trim().to_string())
            .unwrap_or_default(),
        cpu_cores: u32::try_from(system.cpus().len()).unwrap_or(u32::MAX),
        memory_total_bytes: system.total_memory(),
        disks: physical_disks(&disks)
            .into_iter()
            .map(|disk| DiskInfo {
                mount_point: disk.mount_point,
                file_system: disk.file_system,
                kind: disk.kind,
                total_bytes: disk.total,
            })
            .collect(),
        run_user,
        run_as_root,
        ..Default::default()
    }
}

/// The parts of a mounted file system the host report needs.
#[derive(Debug, Clone, Default)]
struct DiskEntry {
    name: String,
    mount_point: String,
    file_system: String,
    kind: String,
    total: u64,
    available: u64,
}

fn physical_disks(disks: &Disks) -> Vec<DiskEntry> {
    let entries: Vec<DiskEntry> = disks
        .list()
        .iter()
        .map(|disk| DiskEntry {
            name: disk.name().to_string_lossy().into_owned(),
            mount_point: disk.mount_point().to_string_lossy().into_owned(),
            file_system: disk.file_system().to_string_lossy().into_owned(),
            kind: match disk.kind() {
                DiskKind::SSD => "ssd",
                DiskKind::HDD => "hdd",
                DiskKind::Unknown(_) => "unknown",
            }
            .to_string(),
            total: disk.total_space(),
            available: disk.available_space(),
        })
        .collect();
    select_physical(entries)
}

/// File systems backed by storage, each device once. Bind mounts and
/// subvolumes show one device under several mount points; the shortest is
/// kept. Only a device path identifies a device: network and FUSE mounts
/// carry an empty or shared name, so they are told apart by mount point.
fn select_physical(entries: Vec<DiskEntry>) -> Vec<DiskEntry> {
    let mut candidates: Vec<DiskEntry> = entries
        .into_iter()
        .filter(|disk| disk.total > 0 && !PSEUDO_FILE_SYSTEMS.contains(&disk.file_system.as_str()))
        .collect();
    candidates.sort_by_key(|disk| disk.mount_point.len());
    let mut seen = HashSet::new();
    candidates.retain(|disk| {
        let key = if disk.name.starts_with('/') {
            &disk.name
        } else {
            &disk.mount_point
        };
        seen.insert(key.clone())
    });
    candidates
}

fn run_user() -> (String, bool) {
    let uid = nix::unistd::geteuid();
    let name = nix::unistd::User::from_uid(uid)
        .ok()
        .flatten()
        .map(|user| user.name)
        .unwrap_or_else(|| uid.to_string());
    (name, uid.is_root())
}

/// The nvidia-smi queries, tried in order. Each lists `memory.total` first and
/// `name` last: model names may contain commas, so a line is split only at its
/// leading commas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GpuQuery {
    Current,
    /// Drivers that do not know a field reject the whole query, so the fields
    /// every driver supports are asked again on their own.
    Legacy,
}

impl GpuQuery {
    fn arg(self) -> &'static str {
        match self {
            Self::Current => "--query-gpu=memory.total,compute_cap,driver_version,name",
            Self::Legacy => "--query-gpu=memory.total,name",
        }
    }

    fn field_count(self) -> usize {
        match self {
            Self::Current => 4,
            Self::Legacy => 2,
        }
    }
}

enum NvidiaSmiOutcome {
    Output(String),
    /// The tool ran and exited non-zero, as an old driver does for an
    /// unknown field.
    Failed,
    /// The tool is missing; asking again would fail the same way.
    Unavailable,
    /// The tool hung, and the shared deadline has passed.
    TimedOut,
}

/// Lists NVIDIA GPUs through `program` (nvidia-smi). Any failure means no
/// GPU to report: most hosts have none, and the driver tool is optional.
async fn detect_gpus(program: &str, timeout: Duration) -> Vec<GpuInfo> {
    // One deadline for both queries keeps the registration delay bounded by
    // `timeout` even when the first query fails slowly.
    let deadline = tokio::time::Instant::now() + timeout;
    for query in [GpuQuery::Current, GpuQuery::Legacy] {
        match query_nvidia_smi(program, query, deadline).await {
            NvidiaSmiOutcome::Output(output) => return parse_nvidia_smi(&output, query),
            NvidiaSmiOutcome::Failed => continue,
            NvidiaSmiOutcome::Unavailable => break,
            NvidiaSmiOutcome::TimedOut => {
                tracing::warn!("{program} did not answer within {timeout:?}");
                break;
            }
        }
    }
    Vec::new()
}

async fn query_nvidia_smi(
    program: &str,
    query: GpuQuery,
    deadline: tokio::time::Instant,
) -> NvidiaSmiOutcome {
    let command = tokio::process::Command::new(program)
        .args([query.arg(), "--format=csv,noheader,nounits"])
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout_at(deadline, command).await {
        Ok(Ok(output)) if output.status.success() => {
            NvidiaSmiOutcome::Output(String::from_utf8_lossy(&output.stdout).into_owned())
        }
        Ok(Ok(output)) => {
            tracing::debug!("{program} {} exited with {}", query.arg(), output.status);
            NvidiaSmiOutcome::Failed
        }
        Ok(Err(e)) => {
            tracing::debug!("{program} is not available: {e}");
            NvidiaSmiOutcome::Unavailable
        }
        Err(_) => NvidiaSmiOutcome::TimedOut,
    }
}

/// Parses the output of `query` with memory in MiB. Lines without every
/// field are skipped.
fn parse_nvidia_smi(output: &str, query: GpuQuery) -> Vec<GpuInfo> {
    let field_count = query.field_count();
    output
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.splitn(field_count, ',').collect();
            let [memory, driver_fields @ .., name] = fields.as_slice() else {
                return None;
            };
            let name = name.trim();
            (fields.len() == field_count && !name.is_empty()).then(|| GpuInfo {
                name: name.to_string(),
                memory_total_bytes: memory_bytes(memory),
                compute_capability: driver_fields.first().and_then(|v| reported(v)),
                driver_version: driver_fields.get(1).and_then(|v| reported(v)),
            })
        })
        .collect()
}

fn memory_bytes(mib: &str) -> Option<u64> {
    reported(mib)?.parse::<u64>().ok().map(|mib| mib * MIB)
}

/// nvidia-smi prints a bracketed placeholder ("[N/A]", "[Not Supported]")
/// for a value the driver cannot report.
fn reported(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty() && !value.starts_with('[')).then(|| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn host_info_describes_this_host_and_carries_the_labels() {
        let labels = BTreeMap::from([("role".to_string(), "gpu".to_string())]);
        let info = collect_host_info(&labels).await;
        assert!(!info.os_name.is_empty(), "{info:?}");
        assert!(!info.arch.is_empty(), "{info:?}");
        assert!(info.cpu_cores > 0, "{info:?}");
        assert!(info.memory_total_bytes > 0, "{info:?}");
        assert!(!info.run_user.is_empty(), "{info:?}");
        assert_eq!(info.labels.get("role").map(String::as_str), Some("gpu"));
        #[cfg(target_os = "linux")]
        {
            assert!(!info.disks.is_empty(), "{info:?}");
            for disk in &info.disks {
                assert!(disk.total_bytes > 0, "{disk:?}");
                assert!(["ssd", "hdd", "unknown"].contains(&disk.kind.as_str()));
                assert!(!PSEUDO_FILE_SYSTEMS.contains(&disk.file_system.as_str()));
            }
            let mounts: Vec<_> = info.disks.iter().map(|d| &d.mount_point).collect();
            let unique: HashSet<_> = mounts.iter().collect();
            assert_eq!(mounts.len(), unique.len(), "{mounts:?}");
        }
    }

    #[test]
    fn host_status_reports_load_memory_and_running_jobs() {
        let before = datetime::now_millis();
        let status = collect_host_status(3);
        assert_eq!(status.running_jobs, 3);
        assert!(status.updated_at >= before);
        assert!(status.memory_available_bytes > 0, "{status:?}");
        #[cfg(target_os = "linux")]
        assert!(!status.disks.is_empty(), "{status:?}");
    }

    fn disk(name: &str, mount_point: &str, file_system: &str, total: u64) -> DiskEntry {
        DiskEntry {
            name: name.to_string(),
            mount_point: mount_point.to_string(),
            file_system: file_system.to_string(),
            total,
            ..Default::default()
        }
    }

    #[test]
    fn a_device_mounted_twice_is_reported_once_under_its_shortest_path() {
        let entries = vec![
            disk("/dev/sda2", "/var/lib/docker/btrfs", "btrfs", 100),
            disk("/dev/sda2", "/", "btrfs", 100),
            disk("/dev/sdb1", "/data", "ext4", 200),
        ];
        let kept: Vec<_> = select_physical(entries)
            .into_iter()
            .map(|d| d.mount_point)
            .collect();
        assert_eq!(kept, ["/", "/data"]);
    }

    #[test]
    fn mounts_without_a_device_path_are_told_apart_by_mount_point() {
        let entries = vec![
            disk("", "/mnt/a", "fuse.sshfs", 10),
            disk("", "/mnt/b", "fuse.sshfs", 20),
            disk("none", "/mnt/c", "fuse.rclone", 30),
            disk("none", "/mnt/d", "fuse.rclone", 40),
            disk("nas:/export", "/mnt/nas", "nfs4", 50),
        ];
        assert_eq!(select_physical(entries).len(), 5);
    }

    #[test]
    fn pseudo_and_empty_file_systems_are_left_out() {
        let entries = vec![
            disk("tmpfs", "/run", "tmpfs", 10),
            disk(
                "overlay",
                "/var/lib/docker/overlay2/x/merged",
                "overlay",
                10,
            ),
            disk("/dev/loop0", "/snap/core/1", "squashfs", 0),
            disk("/dev/sda1", "/", "ext4", 10),
        ];
        let kept: Vec<_> = select_physical(entries)
            .into_iter()
            .map(|d| d.mount_point)
            .collect();
        assert_eq!(kept, ["/"]);
    }

    fn gpu(
        name: &str,
        memory_mib: Option<u64>,
        compute_capability: Option<&str>,
        driver_version: Option<&str>,
    ) -> GpuInfo {
        GpuInfo {
            name: name.to_string(),
            memory_total_bytes: memory_mib.map(|mib| mib * 1024 * 1024),
            compute_capability: compute_capability.map(str::to_string),
            driver_version: driver_version.map(str::to_string),
        }
    }

    #[test]
    fn nvidia_smi_output_lists_each_gpu_with_compute_capability_and_driver() {
        let gpus = parse_nvidia_smi(
            "24564, 8.9, 570.86.15, NVIDIA GeForce RTX 4090\n\
             [N/A], [N/A], [Not Supported], NVIDIA RTX A4000\n\
             \n\
             16384, 7.5, 535.104.05, Tesla T4, PCIe\n\
             8192, 8.6\n\
             8192, 8.6, 550.1,  \n",
            GpuQuery::Current,
        );
        assert_eq!(
            gpus,
            vec![
                gpu(
                    "NVIDIA GeForce RTX 4090",
                    Some(24564),
                    Some("8.9"),
                    Some("570.86.15")
                ),
                gpu("NVIDIA RTX A4000", None, None, None),
                gpu(
                    "Tesla T4, PCIe",
                    Some(16384),
                    Some("7.5"),
                    Some("535.104.05")
                ),
            ]
        );
        assert!(parse_nvidia_smi("", GpuQuery::Current).is_empty());
    }

    #[test]
    fn legacy_nvidia_smi_output_lists_name_and_memory() {
        let gpus = parse_nvidia_smi(
            "24564, NVIDIA GeForce RTX 4090\n[N/A], NVIDIA RTX A4000\n16384, Tesla T4, PCIe\n8192\n\n",
            GpuQuery::Legacy,
        );
        assert_eq!(
            gpus,
            vec![
                gpu("NVIDIA GeForce RTX 4090", Some(24564), None, None),
                gpu("NVIDIA RTX A4000", None, None, None),
                gpu("Tesla T4, PCIe", Some(16384), None, None),
            ]
        );
        assert!(parse_nvidia_smi("", GpuQuery::Legacy).is_empty());
    }

    #[tokio::test]
    async fn no_gpu_is_reported_without_nvidia_smi() {
        assert!(
            detect_gpus("jobworkerp-test-no-such-nvidia-smi", NVIDIA_SMI_TIMEOUT)
                .await
                .is_empty()
        );
    }

    #[cfg(unix)]
    mod with_a_fake_nvidia_smi {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        use std::path::Path;

        /// Writes an executable stand-in for nvidia-smi that appends each
        /// query it receives to `calls` next to it, then runs `body`.
        fn fake_nvidia_smi(dir: &Path, body: &str) -> String {
            let path = dir.join("nvidia-smi");
            std::fs::write(
                &path,
                format!("#!/bin/sh\necho \"$1\" >> \"$(dirname \"$0\")/calls\"\n{body}\n"),
            )
            .expect("write fake nvidia-smi");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("make fake nvidia-smi executable");
            path.to_str().expect("utf-8 temp path").to_string()
        }

        fn recorded_queries(dir: &Path) -> Vec<String> {
            std::fs::read_to_string(dir.join("calls"))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }

        #[tokio::test]
        async fn a_current_driver_reports_compute_capability_and_driver_in_one_query() {
            let dir = tempfile::tempdir().expect("create temp dir");
            let program = fake_nvidia_smi(
                dir.path(),
                "echo '24564, 8.9, 570.86.15, NVIDIA GeForce RTX 4090'",
            );
            assert_eq!(
                detect_gpus(&program, NVIDIA_SMI_TIMEOUT).await,
                vec![gpu(
                    "NVIDIA GeForce RTX 4090",
                    Some(24564),
                    Some("8.9"),
                    Some("570.86.15")
                )]
            );
            assert_eq!(recorded_queries(dir.path()), [GpuQuery::Current.arg()]);
        }

        #[tokio::test]
        async fn an_old_driver_that_rejects_the_new_fields_falls_back_to_name_and_memory() {
            let dir = tempfile::tempdir().expect("create temp dir");
            let program = fake_nvidia_smi(
                dir.path(),
                "case \"$1\" in *compute_cap*) \
                   echo 'Field \"compute_cap\" is not a valid field to query.' >&2; exit 2;; \
                 esac\n\
                 echo '8192, NVIDIA GeForce GTX 1080'",
            );
            assert_eq!(
                detect_gpus(&program, NVIDIA_SMI_TIMEOUT).await,
                vec![gpu("NVIDIA GeForce GTX 1080", Some(8192), None, None)]
            );
            assert_eq!(
                recorded_queries(dir.path()),
                [GpuQuery::Current.arg(), GpuQuery::Legacy.arg()]
            );
        }

        #[tokio::test]
        async fn the_fallback_query_gets_only_the_time_the_first_one_left() {
            let dir = tempfile::tempdir().expect("create temp dir");
            let timeout = std::time::Duration::from_secs(1);
            // Each query alone fits in the timeout; both together do not.
            let program = fake_nvidia_smi(
                dir.path(),
                "sleep 0.8\n\
                 case \"$1\" in *compute_cap*) exit 2;; esac\n\
                 echo '8192, NVIDIA GeForce GTX 1080'",
            );
            let started = std::time::Instant::now();
            assert!(detect_gpus(&program, timeout).await.is_empty());
            // Under the 1.6 s two full queries would take, with room for
            // process start-up and kill on a loaded machine.
            assert!(
                started.elapsed() < timeout + std::time::Duration::from_millis(400),
                "took {:?}",
                started.elapsed()
            );
        }

        #[tokio::test]
        async fn no_gpu_is_reported_when_both_queries_fail() {
            let dir = tempfile::tempdir().expect("create temp dir");
            let program = fake_nvidia_smi(dir.path(), "exit 9");
            assert!(detect_gpus(&program, NVIDIA_SMI_TIMEOUT).await.is_empty());
            assert_eq!(
                recorded_queries(dir.path()),
                [GpuQuery::Current.arg(), GpuQuery::Legacy.arg()]
            );
        }
    }
}
