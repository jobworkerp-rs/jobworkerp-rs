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
        detect_gpus("nvidia-smi"),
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

/// Lists NVIDIA GPUs through `program` (nvidia-smi). Any failure means no
/// GPU to report: most hosts have none, and the driver tool is optional.
async fn detect_gpus(program: &str) -> Vec<GpuInfo> {
    let query = tokio::process::Command::new(program)
        .args([
            "--query-gpu=name,memory.total",
            "--format=csv,noheader,nounits",
        ])
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(NVIDIA_SMI_TIMEOUT, query).await {
        Ok(Ok(output)) if output.status.success() => {
            parse_nvidia_smi(&String::from_utf8_lossy(&output.stdout))
        }
        Ok(Ok(output)) => {
            tracing::debug!("{program} exited with {}", output.status);
            Vec::new()
        }
        Ok(Err(e)) => {
            tracing::debug!("{program} is not available: {e}");
            Vec::new()
        }
        Err(_) => {
            tracing::warn!("{program} did not answer within {NVIDIA_SMI_TIMEOUT:?}");
            Vec::new()
        }
    }
}

/// Parses `name, memory.total` lines with memory in MiB; a memory value the
/// driver cannot report ("[N/A]") leaves it unset.
fn parse_nvidia_smi(output: &str) -> Vec<GpuInfo> {
    output
        .lines()
        .filter_map(|line| {
            let (name, memory) = line.rsplit_once(',')?;
            let name = name.trim();
            (!name.is_empty()).then(|| GpuInfo {
                name: name.to_string(),
                memory_total_bytes: memory.trim().parse::<u64>().ok().map(|mib| mib * MIB),
            })
        })
        .collect()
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

    #[test]
    fn nvidia_smi_output_lists_each_gpu() {
        let gpus = parse_nvidia_smi("NVIDIA GeForce RTX 4090, 24564\nNVIDIA RTX A4000, [N/A]\n\n");
        assert_eq!(
            gpus,
            vec![
                GpuInfo {
                    name: "NVIDIA GeForce RTX 4090".to_string(),
                    memory_total_bytes: Some(24564 * 1024 * 1024),
                },
                GpuInfo {
                    name: "NVIDIA RTX A4000".to_string(),
                    memory_total_bytes: None,
                },
            ]
        );
        assert!(parse_nvidia_smi("").is_empty());
    }

    #[tokio::test]
    async fn no_gpu_is_reported_without_nvidia_smi() {
        assert!(
            detect_gpus("jobworkerp-test-no-such-nvidia-smi")
                .await
                .is_empty()
        );
    }
}
