//! Disk detection and enumeration

use crate::utils::error::Result;
use std::fs;
use std::path::Path;

/// Information about a block device
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct BlockDevice {
    /// Device path (e.g., /dev/sda)
    pub path: String,
    /// Device name (e.g., sda)
    pub name: String,
    /// Size in bytes
    pub size_bytes: u64,
    /// Device model (if available)
    pub model: Option<String>,
    /// Device type (disk, usb, nvme, etc.)
    pub device_type: String,
    /// Whether device is removable
    pub removable: bool,
    /// Whether device is read-only
    pub read_only: bool,
}

impl BlockDevice {
    /// Get human-readable size
    pub fn size_human(&self) -> String {
        human_bytes(self.size_bytes)
    }

    /// Get size in MiB
    pub fn size_mib(&self) -> u64 {
        self.size_bytes / (1024 * 1024)
    }
}

/// Read a sysfs attribute, returning None if not available
fn read_sysfs_attr(device: &str, attr: &str) -> Option<String> {
    let path = format!("/sys/block/{}/{}", device, attr);
    fs::read_to_string(&path).ok().map(|s| s.trim().to_string())
}

/// Read a numeric sysfs attribute
fn read_sysfs_u64(device: &str, attr: &str) -> Option<u64> {
    read_sysfs_attr(device, attr).and_then(|s| s.parse().ok())
}

/// Determine device type from sysfs
fn determine_device_type(device: &str) -> String {
    // Check if NVMe
    if device.starts_with("nvme") {
        return "nvme".to_string();
    }

    // Check if MMC/SD card
    if device.starts_with("mmcblk") {
        return "mmc".to_string();
    }

    // Check if loop device
    if device.starts_with("loop") {
        return "loop".to_string();
    }

    // Check if removable (USB drives, SD card readers, etc.)
    let removable = read_sysfs_u64(device, "removable").unwrap_or(0);
    if removable == 1 {
        return "removable".to_string();
    }

    // Check transport type
    if let Some(rotation) = read_sysfs_u64(device, "queue/rotational") {
        if rotation == 0 {
            return "ssd".to_string();
        } else {
            return "hdd".to_string();
        }
    }

    "disk".to_string()
}

/// Check if a block device name represents a physical whole-disk.
///
/// Only known real disk types are accepted: SCSI/SATA/USB (`sd*`),
/// NVMe (`nvme*`), MMC/SD (`mmcblk*`), virtio (`vd*`), Xen (`xvd*`),
/// and IDE (`hd*`).  Everything else — device-mapper (`dm-*`), ZRAM,
/// loop, software RAID (`md*`), optical (`sr*`), network block devices
/// (`nbd*`) — returns `false`.
fn is_physical_disk(name: &str) -> bool {
    name.starts_with("sd")
        || name.starts_with("nvme")
        || name.starts_with("mmcblk")
        || name.starts_with("vd")
        || name.starts_with("xvd")
        || name.starts_with("hd")
}

/// Check if a device (or any of its partitions) is mounted.
///
/// Matches both the whole-disk device (e.g. `/dev/sda`) and any partition
/// derived from it (e.g. `/dev/sda1`, `/dev/nvme0n1p2`), and anything stacked
/// on top of them (dm-crypt, LVM). `/dev/sda` does not match `/dev/sdaa1`.
fn is_device_mounted(device: &str) -> bool {
    !device_users(device).is_empty()
}

/// True when `dev` is `disk` itself or one of its numbered partitions.
///
/// The suffix after the partition prefix must be all digits, so `/dev/sda`
/// matches `/dev/sda1` but not `/dev/sdaa1`, and `/dev/nvme0n1` matches
/// `/dev/nvme0n1p2` but not `/dev/nvme0n10p1`.
pub fn is_disk_or_partition(dev: &str, disk: &str) -> bool {
    if dev == disk {
        return true;
    }
    let prefix = partition_prefix(disk);
    match dev.strip_prefix(&prefix) {
        Some(rest) => !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()),
        None => false,
    }
}

/// Every kernel block-device name that lives on `disk`: the disk, its
/// partitions, and, transitively, every holder stacked on them (dm-crypt,
/// LVM, dm-verity, md). Read from sysfs.
fn disk_tree(disk_name: &str) -> std::collections::HashSet<String> {
    let mut seen = std::collections::HashSet::new();
    let mut queue = vec![disk_name.to_string()];
    // Partitions are subdirectories of /sys/block/<disk> holding a `partition` file.
    if let Ok(entries) = fs::read_dir(format!("/sys/block/{}", disk_name)) {
        for e in entries.flatten() {
            if e.path().join("partition").exists() {
                queue.push(e.file_name().to_string_lossy().to_string());
            }
        }
    }
    while let Some(name) = queue.pop() {
        if !seen.insert(name.clone()) {
            continue;
        }
        if let Ok(holders) = fs::read_dir(format!("/sys/class/block/{}/holders", name)) {
            for h in holders.flatten() {
                queue.push(h.file_name().to_string_lossy().to_string());
            }
        }
    }
    seen
}

/// Kernel name (`sda1`, `dm-3`) of a device path from /proc/mounts or
/// /proc/swaps, following `/dev/mapper/*` and `/dev/disk/by-*` symlinks.
fn kernel_name(dev: &str) -> Option<String> {
    if !dev.starts_with("/dev/") {
        return None;
    }
    let resolved = fs::canonicalize(dev).unwrap_or_else(|_| Path::new(dev).to_path_buf());
    resolved
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
}

/// Pure core of [`device_users`]: given the names that live on the disk and
/// the (source, use) pairs from /proc/mounts and /proc/swaps, list each use
/// whose source resolves into the tree. Sources whose kernel name cannot be
/// resolved fall back to a digit-suffix match against the disk path.
pub fn users_in_tree(
    disk: &str,
    tree: &std::collections::HashSet<String>,
    sources: &[(String, String)],
    resolve: impl Fn(&str) -> Option<String>,
) -> Vec<String> {
    let mut hits = Vec::new();
    for (src, used_as) in sources {
        let inside = match resolve(src) {
            Some(name) => tree.contains(&name),
            None => is_disk_or_partition(src, disk),
        };
        if inside && !hits.contains(used_as) {
            hits.push(used_as.clone());
        }
    }
    hits
}

/// One entry of /proc/mounts or /proc/swaps: the source device, the mount
/// point (`None` for swap), and a human-readable description.
struct DeviceUse {
    source: String,
    mount_point: Option<String>,
    desc: String,
}

fn current_device_uses() -> Vec<DeviceUse> {
    let mut uses = Vec::new();
    let mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
    for line in mounts.lines() {
        let mut f = line.split_whitespace();
        if let (Some(dev), Some(mnt)) = (f.next(), f.next()) {
            // /proc/mounts octal-escapes spaces in mount points.
            let mnt = mnt.replace("\\040", " ");
            uses.push(DeviceUse {
                source: dev.to_string(),
                desc: format!("{} mounted on {}", dev, mnt),
                mount_point: Some(mnt),
            });
        }
    }
    let swaps = fs::read_to_string("/proc/swaps").unwrap_or_default();
    for line in swaps.lines().skip(1) {
        if let Some(dev) = line.split_whitespace().next() {
            uses.push(DeviceUse {
                source: dev.to_string(),
                mount_point: None,
                desc: format!("{} used as swap", dev),
            });
        }
    }
    uses
}

fn basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default()
}

/// Everything on the host that is currently using `disk` (or a partition of
/// it, or a device stacked on one): mount points and active swap. Each entry
/// reads like `"/dev/sda2 mounted on /"` or `"/dev/sda3 used as swap"`.
///
/// An empty list means the disk is free to repartition.
pub fn device_users(disk: &str) -> Vec<String> {
    let tree = disk_tree(&basename(disk));
    let sources: Vec<(String, String)> = current_device_uses()
        .into_iter()
        .map(|u| (u.source, u.desc))
        .collect();
    users_in_tree(disk, &tree, &sources, kernel_name)
}

/// Whether the host uses `dev` (a `/dev/mapper/*` path or any block device),
/// or anything stacked on it, *outside* `root`: mounted somewhere not at or
/// under `root`, or active as swap. Used by cleanup so it never closes the
/// host's own mappings (a deploytix-installed host has its own `Crypt-Root`).
pub fn used_outside(dev: &str, root: &str) -> bool {
    let Some(name) = kernel_name(dev) else {
        return false;
    };
    let tree = disk_tree(&name);
    current_device_uses().into_iter().any(|u| {
        let inside_root = match &u.mount_point {
            Some(mp) => mp == root || mp.starts_with(&format!("{root}/")),
            None => false,
        };
        !inside_root && kernel_name(&u.source).is_some_and(|n| tree.contains(&n))
    })
}

/// The whole disks (`sda`, `nvme0n1`) underneath a block device, following
/// `/sys/class/block/*/slaves` through dm-crypt/LVM down to partitions and
/// then to their parent disk.
pub fn backing_disks(dev: &str) -> std::collections::HashSet<String> {
    let mut disks = std::collections::HashSet::new();
    let Some(start) = kernel_name(dev) else {
        return disks;
    };
    let mut seen = std::collections::HashSet::new();
    let mut queue = vec![start];
    while let Some(name) = queue.pop() {
        if !seen.insert(name.clone()) {
            continue;
        }
        let sys = format!("/sys/class/block/{}", name);
        let slaves: Vec<String> = fs::read_dir(format!("{sys}/slaves"))
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .collect()
            })
            .unwrap_or_default();
        if !slaves.is_empty() {
            queue.extend(slaves);
        } else if Path::new(&format!("{sys}/partition")).exists() {
            // /sys/class/block/sda1 -> ../../devices/.../sda/sda1
            if let Some(parent) = fs::canonicalize(&sys)
                .ok()
                .and_then(|p| p.parent().map(|p| p.to_path_buf()))
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
            {
                disks.insert(parent);
            }
        } else {
            disks.insert(name);
        }
    }
    disks
}

/// Whether `dev` sits (directly or through stacked devices) on `disk`.
pub fn is_on_disk(dev: &str, disk: &str) -> bool {
    backing_disks(dev).contains(&basename(disk))
}

/// List available block devices
///
/// If `all` is false, filters to only show suitable installation targets:
/// physical whole-disks (SCSI/SATA/USB, NVMe, MMC/SD, virtio, Xen, IDE).
/// Device-mapper devices (dm-crypt, LVM), ZRAM, loop, software RAID, optical
/// drives, and other virtual block devices are excluded.
/// Format a byte count as a short human-readable size (e.g. `324.4G`).
pub fn human_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;
    const TIB: u64 = GIB * 1024;

    if bytes >= TIB {
        format!("{:.1}T", bytes as f64 / TIB as f64)
    } else if bytes >= GIB {
        format!("{:.1}G", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1}M", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1}K", bytes as f64 / KIB as f64)
    } else {
        format!("{}B", bytes)
    }
}

pub fn list_block_devices(all: bool) -> Result<Vec<BlockDevice>> {
    let mut devices = Vec::new();

    for entry in fs::read_dir("/sys/block")? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();

        // Skip partitions (they show up in /sys/block for nvme)
        if name.contains('p') && name.starts_with("nvme") && name.len() > 7 {
            continue;
        }

        // When filtering for installation targets, only include physical
        // whole-disks.  This excludes device-mapper (dm-*), ZRAM, loop,
        // software RAID (md*), optical drives (sr*), network block
        // devices (nbd*), and any other virtual block device.
        if !all && !is_physical_disk(&name) {
            continue;
        }

        // Get device info
        let device_type = determine_device_type(&name);

        // Get size
        // /sys/block/<dev>/size always reports in 512-byte sectors
        // regardless of the device's logical block size.
        let size_sectors = read_sysfs_u64(&name, "size").unwrap_or(0);
        if size_sectors == 0 {
            continue;
        }

        let size_bytes = size_sectors * 512;

        // Skip very small devices (< 1GB) unless showing all
        if !all && size_bytes < 1024 * 1024 * 1024 {
            continue;
        }

        let removable = read_sysfs_u64(&name, "removable").unwrap_or(0) == 1;
        let read_only = read_sysfs_u64(&name, "ro").unwrap_or(0) == 1;

        // Skip read-only devices unless showing all
        if !all && read_only {
            continue;
        }

        // Get model
        let model = read_sysfs_attr(&name, "device/model")
            .or_else(|| read_sysfs_attr(&name, "device/name"));

        let path = format!("/dev/{}", name);

        // Skip mounted devices unless showing all
        if !all && is_device_mounted(&path) {
            continue;
        }

        devices.push(BlockDevice {
            path,
            name,
            size_bytes,
            model,
            device_type,
            removable,
            read_only,
        });
    }

    // Sort by path
    devices.sort_by(|a, b| a.path.cmp(&b.path));

    Ok(devices)
}

/// Get information about a specific device
pub fn get_device_info(device_path: &str) -> Result<BlockDevice> {
    let path = Path::new(device_path);
    let name = path
        .file_name()
        .ok_or_else(|| {
            crate::utils::error::DeploytixError::DeviceNotFound(device_path.to_string())
        })?
        .to_string_lossy()
        .to_string();

    let device_type = determine_device_type(&name);
    // /sys/block/<dev>/size always reports in 512-byte sectors
    // regardless of the device's logical block size.
    let size_sectors = read_sysfs_u64(&name, "size").unwrap_or(0);
    let size_bytes = size_sectors * 512;

    let removable = read_sysfs_u64(&name, "removable").unwrap_or(0) == 1;
    let read_only = read_sysfs_u64(&name, "ro").unwrap_or(0) == 1;
    let model =
        read_sysfs_attr(&name, "device/model").or_else(|| read_sysfs_attr(&name, "device/name"));

    Ok(BlockDevice {
        path: device_path.to_string(),
        name,
        size_bytes,
        model,
        device_type,
        removable,
        read_only,
    })
}

/// Get the partition naming prefix for a device.
///
/// Mirrors the kernel's partition-naming rule (see `disk_name()` in
/// `block/genhd.c`): if the disk name ends in a digit, append a `p`
/// separator so the partition number can't be concatenated ambiguously.
///
/// Examples:
///   /dev/sda      -> /dev/sda        (sda1, sda2, ...)
///   /dev/vda      -> /dev/vda        (vda1, vda2, ...)
///   /dev/nvme0n1  -> /dev/nvme0n1p   (nvme0n1p1, ...)
///   /dev/mmcblk0  -> /dev/mmcblk0p   (mmcblk0p1, ...)
///   /dev/loop0    -> /dev/loop0p     (loop0p1, ...)
///   /dev/nbd0     -> /dev/nbd0p      (nbd0p1, ...)
///   /dev/md0      -> /dev/md0p       (md0p1, ...)
pub fn partition_prefix(device: &str) -> String {
    match device.chars().last() {
        Some(c) if c.is_ascii_digit() => format!("{}p", device),
        _ => device.to_string(),
    }
}

/// Get partition path for a device and partition number
pub fn partition_path(device: &str, partition_num: u32) -> String {
    format!("{}{}", partition_prefix(device), partition_num)
}

/// Get the amount of RAM in MiB
pub fn get_ram_mib() -> u64 {
    let meminfo = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    for line in meminfo.lines() {
        if line.starts_with("MemTotal:") {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 2 {
                if let Ok(kb) = parts[1].parse::<u64>() {
                    return kb / 1024;
                }
            }
        }
    }
    // Fallback: 8GB
    8192
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── is_disk_or_partition / users_in_tree ─────────────────────────────────

    #[test]
    fn disk_or_partition_requires_digit_suffix() {
        assert!(is_disk_or_partition("/dev/sda", "/dev/sda"));
        assert!(is_disk_or_partition("/dev/sda1", "/dev/sda"));
        assert!(is_disk_or_partition("/dev/sda12", "/dev/sda"));
        assert!(!is_disk_or_partition("/dev/sdaa1", "/dev/sda"));
        assert!(!is_disk_or_partition("/dev/sdb1", "/dev/sda"));
        assert!(is_disk_or_partition("/dev/nvme0n1p2", "/dev/nvme0n1"));
        assert!(!is_disk_or_partition("/dev/nvme0n10p1", "/dev/nvme0n1"));
        assert!(!is_disk_or_partition("/dev/nvme0n1p", "/dev/nvme0n1"));
    }

    #[test]
    fn users_in_tree_follows_stacked_devices() {
        let tree: std::collections::HashSet<String> = ["sda", "sda1", "sda2", "dm-0"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let sources = vec![
            (
                "/dev/mapper/Crypt-Root".to_string(),
                "root on /".to_string(),
            ),
            ("/dev/sdb1".to_string(), "usb on /mnt".to_string()),
            ("/dev/sdaa1".to_string(), "other on /srv".to_string()),
            (
                "/dev/sda1".to_string(),
                "/dev/sda1 used as swap".to_string(),
            ),
        ];
        let resolve = |s: &str| match s {
            "/dev/mapper/Crypt-Root" => Some("dm-0".to_string()),
            "/dev/sdb1" => Some("sdb1".to_string()),
            "/dev/sdaa1" => Some("sdaa1".to_string()),
            _ => None,
        };
        let hits = users_in_tree("/dev/sda", &tree, &sources, resolve);
        assert_eq!(hits, vec!["root on /", "/dev/sda1 used as swap"]);
    }

    // ── partition_prefix ─────────────────────────────────────────────────────

    #[test]
    fn partition_prefix_appends_p_for_nvme_device() {
        assert_eq!(partition_prefix("/dev/nvme0n1"), "/dev/nvme0n1p");
        assert_eq!(partition_prefix("/dev/nvme1n2"), "/dev/nvme1n2p");
    }

    #[test]
    fn partition_prefix_appends_p_for_mmcblk_device() {
        assert_eq!(partition_prefix("/dev/mmcblk0"), "/dev/mmcblk0p");
    }

    #[test]
    fn partition_prefix_appends_p_for_loop_device() {
        assert_eq!(partition_prefix("/dev/loop0"), "/dev/loop0p");
    }

    #[test]
    fn partition_prefix_no_suffix_for_sata_drive() {
        assert_eq!(partition_prefix("/dev/sda"), "/dev/sda");
        assert_eq!(partition_prefix("/dev/sdb"), "/dev/sdb");
    }

    #[test]
    fn partition_prefix_no_suffix_for_virtio_drive() {
        assert_eq!(partition_prefix("/dev/vda"), "/dev/vda");
    }

    // ── partition_path ───────────────────────────────────────────────────────

    #[test]
    fn partition_path_sata_uses_direct_numbering() {
        assert_eq!(partition_path("/dev/sda", 1), "/dev/sda1");
        assert_eq!(partition_path("/dev/sda", 3), "/dev/sda3");
    }

    #[test]
    fn partition_path_nvme_uses_p_separator() {
        assert_eq!(partition_path("/dev/nvme0n1", 1), "/dev/nvme0n1p1");
        assert_eq!(partition_path("/dev/nvme0n1", 2), "/dev/nvme0n1p2");
    }

    #[test]
    fn partition_path_mmcblk_uses_p_separator() {
        assert_eq!(partition_path("/dev/mmcblk0", 1), "/dev/mmcblk0p1");
    }

    #[test]
    fn partition_prefix_appends_p_for_nbd_device() {
        // Regression: NBD devices end in a digit, so they require the `p`
        // separator just like nvme/mmcblk/loop.  Previously the installer
        // built `/dev/nbd03` for partition 3 on /dev/nbd0 and crashed with
        // `Device /dev/nbd03 does not exist or access denied.`
        assert_eq!(partition_prefix("/dev/nbd0"), "/dev/nbd0p");
        assert_eq!(partition_prefix("/dev/nbd15"), "/dev/nbd15p");
    }

    #[test]
    fn partition_path_nbd_uses_p_separator() {
        assert_eq!(partition_path("/dev/nbd0", 1), "/dev/nbd0p1");
        assert_eq!(partition_path("/dev/nbd0", 3), "/dev/nbd0p3");
        assert_eq!(partition_path("/dev/nbd15", 2), "/dev/nbd15p2");
    }

    #[test]
    fn partition_prefix_appends_p_for_md_device() {
        assert_eq!(partition_prefix("/dev/md0"), "/dev/md0p");
        assert_eq!(partition_prefix("/dev/md127"), "/dev/md127p");
    }

    #[test]
    fn partition_path_multi_digit_partition_number_on_nbd() {
        // Make sure the `p` separator keeps partition numbers unambiguous
        // even with two-digit partition numbers.
        assert_eq!(partition_path("/dev/nbd1", 10), "/dev/nbd1p10");
    }

    // ── is_physical_disk ──────────────────────────────────────────────────────

    #[test]
    fn physical_disk_accepts_real_disk_types() {
        assert!(is_physical_disk("sda"));
        assert!(is_physical_disk("sdb"));
        assert!(is_physical_disk("nvme0n1"));
        assert!(is_physical_disk("mmcblk0"));
        assert!(is_physical_disk("vda"));
        assert!(is_physical_disk("xvda"));
        assert!(is_physical_disk("hda"));
    }

    #[test]
    fn physical_disk_rejects_virtual_devices() {
        assert!(!is_physical_disk("dm-0"));
        assert!(!is_physical_disk("dm-1"));
        assert!(!is_physical_disk("loop0"));
        assert!(!is_physical_disk("loop1"));
        assert!(!is_physical_disk("zram0"));
        assert!(!is_physical_disk("md0"));
        assert!(!is_physical_disk("sr0"));
        assert!(!is_physical_disk("nbd0"));
        assert!(!is_physical_disk("ram0"));
    }
}
