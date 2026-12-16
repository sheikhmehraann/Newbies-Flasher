use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;
use anyhow::{bail, Context, Result};
use regex::Regex;

use crate::func::{exec_binary, get_active_slot_suffix, package_extract_file, resolve_block_path};
use crate::recovery::RecoveryUI;

#[derive(Debug, Default)]
struct SuperInfo {
    metadata_size: u64,
    metadata_slots: u32,
    size: u64,
    first_sector: u64,
    is_virtual_ab: bool,
}

#[derive(Clone)]
struct OpList {
    groups: HashMap<String, String>,
    partitions: HashMap<String, String>,
    sizes: HashMap<String, String>,
    remove_all_groups: bool,
    auto_detect_active_slot: bool,
}

pub fn update_dynamic_partitions(
    ui: &mut RecoveryUI,
    archive: &mut zip::ZipArchive<File>,
    op_list_file: &str,
) -> Result<()> {
    extract_tools(archive)?;

    let op_list_path = "/tmp/op_list";
    package_extract_file(archive, op_list_file, op_list_path)?;
    let default_ops = parse_op_list(op_list_path)?;

    let ops = if default_ops.auto_detect_active_slot {
        ui.ui_print("Auto-detecting active slot...")?;
        process_auto_op_list(ui, default_ops)?
    } else {
        default_ops
    };

    if !ops.remove_all_groups && ops.groups.is_empty() {
        incremental_update(ui, &ops)?;
    } else {
        unmount_known_partitions();
        let info = parse_lpdump()?;
        full_flash(ui, &info, &ops)?;
        let tool_path = "/tmp/lptools/lptools";
        for part in ops.sizes.keys() {
            let _ = exec_binary(ui, tool_path, &["map", part]);
            wait_for_path(&format!("/dev/block/mapper/{}", part), 3);
        }
    }

    Ok(())
}

pub fn remap_dynamic_partitions(
    ui: &mut RecoveryUI,
    archive: &mut zip::ZipArchive<File>,
    op_list_file: &str,
) -> Result<()> {
    extract_tools(archive)?;
    let op_list_path = "/tmp/op_list_remap";
    package_extract_file(archive, op_list_file, op_list_path)?;
    let default_ops = parse_op_list(op_list_path)?;
    let _ = fs::remove_file(op_list_path);

    let ops = if default_ops.auto_detect_active_slot {
        process_auto_op_list(ui, default_ops)?
    } else {
        default_ops
    };

    let tool = "/tmp/lptools/lptools";
    let mut parts: Vec<String> = ops.sizes.keys().cloned().collect();
    parts.sort();
    for part in &parts {
        let _ = Command::new(tool)
            .args(["unmap", part])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let ok = exec_binary(ui, tool, &["map", part])?;
        if !ok {
            ui.ui_print(&format!("Warning: remap failed for {}", part))?;
        } else {
            wait_for_path(&format!("/dev/block/mapper/{}", part), 3);
        }
    }
    Ok(())
}

fn unmount_known_partitions() {
    const MOUNT_POINTS: &[&str] = &[
        "/system",
        "/system_root",
        "/system_ext",
        "/product",
        "/vendor",
        "/odm",
        "/system_dlkm",
        "/vendor_dlkm",
        "/odm_dlkm",
        "/vendor_ext",
        "/mi_ext",
        "/my_bigball",
        "/my_carrier",
        "/my_company",
        "/my_engineering",
        "/my_heytap",
        "/my_manifest",
        "/my_preload",
        "/my_product",
        "/my_region",
        "/my_stock",
        "/my_version",
        "/tr_carrier",
        "/tr_company",
        "/tr_mi",
        "/tr_overlayfs",
        "/tr_preload",
        "/tr_product",
        "/tr_region",
        "/tr_theme",
        "/tr_manifest",
        "/tr_misc",
    ];
    for mp in MOUNT_POINTS {
        let _ = Command::new("umount")
            .arg(mp)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn wait_for_path(path: &str, max_secs: u64) -> bool {
    let p = Path::new(path);
    if p.exists() {
        return true;
    }
    let steps = max_secs * 10;
    for _ in 0..steps {
        thread::sleep(Duration::from_millis(100));
        if p.exists() {
            return true;
        }
    }
    false
}

fn create_mountable_placeholder(tool: &str, name: &str) {
    let ok = Command::new(tool)
        .args(["create", name, "262144"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        return;
    }
    let dev = format!("/dev/block/mapper/{}", name);
    if !Path::new(&dev).exists() {
        return;
    }
    for bin in ["/system/bin/mke2fs", "/sbin/mke2fs", "mke2fs"] {
        if Command::new(bin)
            .args(["-t", "ext4", "-b", "4096", "-O", "^has_journal", "-q", "-F", &dev])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            break;
        }
    }
}

fn reclaim_unused_oem_partitions(ui: &mut RecoveryUI, tool: &str, keep: &HashMap<String, String>) -> Result<bool> {
    let oem_prefixes = ["tr_", "my_", "mi_ext", "vendor_ext"];
    // Only shrink large (> 16 MiB = 32768 512-byte sectors) unused OEM partitions so
    // tiny critical stock OEM partitions (like tr_manifest_a at 348 KB) stay untouched.
    const MIN_RECLAIM_SECTORS: u64 = 32768;

    let mut sector_totals: HashMap<String, u64> = HashMap::new();
    let super_dev = resolve_block_path("/dev/block/by-name/super");
    let re_extent = Regex::new(r"^super:\s+\d+\s+\.\.\s+\d+:\s+(\S+)\s+\((\d+)\s+sectors\)")?;

    if let Ok(output) = Command::new("/tmp/lptools/lpdump").arg(&super_dev).output() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            if let Some(caps) = re_extent.captures(line.trim()) {
                let name = caps[1].to_string();
                let sectors: u64 = caps[2].parse().unwrap_or(0);
                *sector_totals.entry(name).or_insert(0) += sectors;
            }
        }
    }

    let mut candidates: Vec<String> = sector_totals
        .into_iter()
        .filter(|(name, sectors)| {
            *sectors > MIN_RECLAIM_SECTORS
                && !keep.contains_key(name)
                && oem_prefixes.iter().any(|p| name.starts_with(p))
        })
        .map(|(name, _)| name)
        .collect();
    candidates.sort();

    if candidates.is_empty() {
        return Ok(false);
    }

    // Track which OEM partitions were mapped at recovery boot so we leave valid 256KB
    // mountable ext4 placeholders behind (keeps both first-stage mount and recovery Format Data happy).
    let was_mapped: Vec<String> = candidates
        .iter()
        .filter(|name| Path::new(&format!("/dev/block/mapper/{}", name)).exists())
        .cloned()
        .collect();

    ui.ui_print("- Insufficient free space in super, shrinking large unused OEM partitions...")?;
    for name in &candidates {
        let _ = Command::new(tool)
            .args(["unmap", name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = Command::new(tool)
            .args(["remove", name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    for name in &was_mapped {
        create_mountable_placeholder(tool, name);
    }
    Ok(true)
}

fn ensure_recovery_logical_placeholders(tool: &str) {
    let Ok(contents) = fs::read_to_string("/etc/twrp.flags") else {
        return;
    };
    let slot = get_active_slot_suffix().unwrap_or_default();

    for line in contents.lines() {
        let trimmed = line.split('#').next().unwrap_or("").trim();
        if trimmed.is_empty() || !trimmed.contains(";logical") {
            continue;
        }
        let Some(first) = trimmed.split_whitespace().next() else {
            continue;
        };
        let base = first.trim_start_matches('/');
        if base.is_empty() || base.ends_with("_image") {
            continue;
        }
        let part = format!("{}{}", base, slot);
        if !Path::new(&format!("/dev/block/mapper/{}", part)).exists() {
            create_mountable_placeholder(tool, &part);
        }
    }
}

fn incremental_update(ui: &mut RecoveryUI, ops: &OpList) -> Result<()> {
    let tool = "/tmp/lptools/lptools";

    // Unmount logical mountpoints natively before touching super metadata
    unmount_known_partitions();

    // Clear Virtual A/B COW snapshots first so extents are freed
    let _ = Command::new(tool)
        .arg("clear-cow")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    let mut entries: Vec<(String, String)> = ops
        .sizes
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    // Unmap and remove old partitions (including opposite slot on A/B) before creating new sizes
    for (part, _) in &entries {
        let _ = Command::new(tool)
            .args(["unmap", part])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = Command::new(tool)
            .args(["remove", part])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();

        if let Some(base) = part.strip_suffix("_a").or_else(|| part.strip_suffix("_b")) {
            let other = if part.ends_with("_a") {
                format!("{}_b", base)
            } else {
                format!("{}_a", base)
            };
            let _ = Command::new(tool)
                .args(["unmap", &other])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = Command::new(tool)
                .args(["remove", &other])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    let mut reclaimed_oem = false;
    for (part, size) in &entries {
        let mut created = exec_binary(ui, tool, &["create", part, size])?;
        if !created && !reclaimed_oem {
            reclaimed_oem = true;
            if reclaim_unused_oem_partitions(ui, tool, &ops.sizes)? {
                let _ = Command::new(tool)
                    .args(["unmap", part])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                let _ = Command::new(tool)
                    .args(["remove", part])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                created = exec_binary(ui, tool, &["create", part, size])?;
            }
        }
        if !created {
            bail!("Failed to create logical partition {} ({} bytes)", part, size);
        }

        if let Some(base) = part.strip_suffix("_a").or_else(|| part.strip_suffix("_b")) {
            let other = if part.ends_with("_a") {
                format!("{}_b", base)
            } else {
                format!("{}_a", base)
            };
            let _ = Command::new(tool)
                .args(["create", &other, "0"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }

        // lptools create already maps the dm device; only call map if the node isn't present yet
        let mapper_path = format!("/dev/block/mapper/{}", part);
        if !wait_for_path(&mapper_path, 1) {
            let _ = Command::new(tool)
                .args(["map", part])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        if !wait_for_path(&mapper_path, 3) {
            bail!("Logical partition device missing after create/map: {}", mapper_path);
        }
    }

    ensure_recovery_logical_placeholders(tool);

    Ok(())
}

fn full_flash(ui: &mut RecoveryUI, info: &SuperInfo, ops: &OpList) -> Result<()> {
    let lptools_bin = "/tmp/lptools/lptools";
    let lpmake_bin = "/tmp/lptools/lpmake";

    if ops.remove_all_groups {
        let _ = exec_binary(ui, lptools_bin, &["clear-cow"]);

        if let Ok(entries) = fs::read_dir("/dev/block/mapper") {
            for entry in entries.flatten() {
                if let Ok(ft) = entry.file_type() {
                    if !ft.is_dir() {
                        let path = entry.path();
                        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                            if matches!(name, "control" | "userdata" | "metadata") {
                                continue;
                            }
                            let _ = exec_binary(ui, lptools_bin, &["unmap", name]);
                            let _ = exec_binary(ui, lptools_bin, &["remove", name]);
                        }
                    }
                }
            }
        }
    }

    let placeholder = "/tmp/placeholder.img";
    if !Path::new(placeholder).exists() {
        Command::new("dd")
            .args(["if=/dev/zero", &format!("of={}", placeholder), "bs=1M", "count=1"])
            .status()?;
    }

    let mut args = Vec::new();
    args.push(format!("--metadata-size={}", info.metadata_size));
    args.push("--super-name=super".to_string());
    args.push(format!("--metadata-slots={}", info.metadata_slots));
    args.push(format!("--device=super:{}:{}", info.size, info.first_sector));

    if info.is_virtual_ab {
        args.push("--virtual-ab".to_string());
    }

    let resolve_size = |s: &str| -> String {
        if s == "auto" {
            info.size.to_string()
        } else {
            s.to_string()
        }
    };

    if info.metadata_slots == 1 || info.metadata_slots == 2 {
        for (g_name, g_size) in &ops.groups {
            let size = resolve_size(g_size);
            args.push(format!("--group={}:{}", g_name, size));
        }
        for (p_name, group) in &ops.partitions {
            if let Some(size) = ops.sizes.get(p_name) {
                args.push(format!("--partition={}:none:{}:{}", p_name, size, group));
                args.push(format!("--image={}={}", p_name, placeholder));
            }
        }
    } else if info.metadata_slots == 3 {
        let mut slot = "_a";
        let mut empty_slot = "_b";

        for key in ops.sizes.keys() {
            if key.ends_with("_b") {
                slot = "_b";
                empty_slot = "_a";
                break;
            }
        }

        let mut group_tbl_active = String::new();
        let mut group_tbl_inactive = String::new();

        for g_name in ops.groups.keys() {
            if g_name.ends_with(slot) {
                group_tbl_active = g_name.clone();
            } else {
                group_tbl_inactive = g_name.clone();
            }
        }

        if let Some(g_size) = ops.groups.get(&group_tbl_active) {
            let size = resolve_size(g_size);
            args.push(format!("--group={}:{}", group_tbl_active, size));
        }
        if !group_tbl_inactive.is_empty() {
            if let Some(g_size) = ops.groups.get(&group_tbl_inactive) {
                let size = resolve_size(g_size);
                args.push(format!("--group={}:{}", group_tbl_inactive, size));
            }
        }

        for (p_name, group) in &ops.partitions {
            if p_name.ends_with(slot) {
                if let Some(size) = ops.sizes.get(p_name) {
                    args.push(format!("--partition={}:none:{}:{}", p_name, size, group));
                    args.push(format!("--image={}={}", p_name, placeholder));
                }
            }
        }

        if !group_tbl_inactive.is_empty() {
            for (p_name, group) in &ops.partitions {
                if p_name.ends_with(empty_slot) {
                    args.push(format!("--partition={}:none:0:{}", p_name, group));
                }
            }
        }
    } else {
        bail!("Meta slot count {} is not supported!", info.metadata_slots);
    }

    let super_dev = resolve_block_path("/dev/block/by-name/super");
    args.push(format!("--output={}", super_dev));

    let status = Command::new(lpmake_bin)
        .args(&args)
        .status()
        .context("Failed to run lpmake")?;
    if !status.success() {
        bail!("lpmake exec failed");
    }

    Ok(())
}

fn extract_tools(archive: &mut zip::ZipArchive<File>) -> Result<()> {
    let tools = ["lpdump", "lpmake", "lptools"];
    let base_out = "/tmp/lptools";
    fs::create_dir_all(base_out)?;

    for tool in tools {
        let zip_path = format!("META-INF/bin/lptools/{}", tool);
        let out_path = format!("{}/{}", base_out, tool);
        if !Path::new(&out_path).exists() {
            package_extract_file(archive, &zip_path, &out_path)?;
            let mut perms = fs::metadata(&out_path)?.permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&out_path, perms)?;
        }
    }
    Ok(())
}

fn parse_lpdump() -> Result<SuperInfo> {
    let super_dev = resolve_block_path("/dev/block/by-name/super");
    let output = Command::new("/tmp/lptools/lpdump").arg(&super_dev).output()?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let mut info = SuperInfo::default();

    let re_meta_size = Regex::new(r"Metadata max size:\s+(\d+)")?;
    let re_meta_slot = Regex::new(r"Metadata slot count:\s+(\d+)")?;
    let re_first_sec = Regex::new(r"First sector:\s+(\d+)")?;
    let re_size = Regex::new(r"Size:\s+(\d+)")?;
    let re_flags = Regex::new(r"Header flags:\s+(\w+)")?;

    if let Some(caps) = re_meta_size.captures(&stdout) {
        info.metadata_size = caps[1].parse()?;
    }
    if let Some(caps) = re_meta_slot.captures(&stdout) {
        info.metadata_slots = caps[1].parse()?;
    }
    if let Some(caps) = re_first_sec.captures(&stdout) {
        let sector: u64 = caps[1].parse()?;
        info.first_sector = sector * 512;
    }
    if let Some(caps) = re_size.captures(&stdout) {
        info.size = caps[1].parse()?;
    }
    if let Some(caps) = re_flags.captures(&stdout) {
        if &caps[1] == "virtual_ab_device" {
            info.is_virtual_ab = true;
        }
    }
    Ok(info)
}

fn parse_op_list(path: &str) -> Result<OpList> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);

    let mut ops = OpList {
        groups: HashMap::new(),
        partitions: HashMap::new(),
        sizes: HashMap::new(),
        remove_all_groups: false,
        auto_detect_active_slot: false,
    };

    for line in reader.lines() {
        let line = line?;
        let trimmed = line.split('#').next().unwrap_or("").trim();
        if trimmed.is_empty() {
            continue;
        }

        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        match parts[0] {
            "auto_detect_active_slot" => {
                ops.auto_detect_active_slot = true;
            }
            "add_group" if parts.len() >= 3 => {
                ops.groups.insert(parts[1].to_string(), parts[2].to_string());
            }
            "add" if parts.len() >= 3 => {
                ops.partitions
                    .insert(parts[1].to_string(), parts[2].to_string());
            }
            "resize" if parts.len() >= 3 => {
                ops.sizes.insert(parts[1].to_string(), parts[2].to_string());
            }
            "remove_all_groups" => {
                ops.remove_all_groups = true;
            }
            _ => {}
        }
    }
    Ok(ops)
}

fn process_auto_op_list(ui: &mut RecoveryUI, raw: OpList) -> Result<OpList> {
    let suffix = get_active_slot_suffix()?;

    if suffix.is_empty() {
        ui.ui_print("Device is A-only, using unsuffixed partition names.")?;
        return Ok(raw);
    }

    ui.ui_print(&format!("Active slot: {}", suffix))?;

    let active = suffix.as_str();
    let inactive = if active == "_a" { "_b" } else { "_a" };

    let mut new_ops = raw.clone();

    new_ops.groups.clear();
    for (group_base, size) in &raw.groups {
        new_ops
            .groups
            .insert(format!("{}{}", group_base, active), size.clone());
        new_ops
            .groups
            .insert(format!("{}{}", group_base, inactive), size.clone());
    }

    new_ops.partitions.clear();
    for (part_base, group_base) in &raw.partitions {
        new_ops.partitions.insert(
            format!("{}{}", part_base, active),
            format!("{}{}", group_base, active),
        );
        new_ops.partitions.insert(
            format!("{}{}", part_base, inactive),
            format!("{}{}", group_base, inactive),
        );
    }

    new_ops.sizes.clear();
    for (part_base, size) in &raw.sizes {
        new_ops
            .sizes
            .insert(format!("{}{}", part_base, active), size.clone());
    }

    Ok(new_ops)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn parses_auto_incremental_op_list() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, "# comment").unwrap();
        writeln!(f, "auto_detect_active_slot").unwrap();
        writeln!(f, "resize system 1048576").unwrap();
        writeln!(f, "resize tr_product 2097152 # trailing comment").unwrap();
        let ops = parse_op_list(f.path().to_str().unwrap()).unwrap();
        assert!(ops.auto_detect_active_slot);
        assert!(!ops.remove_all_groups);
        assert_eq!(ops.sizes.get("system").map(String::as_str), Some("1048576"));
        assert_eq!(ops.sizes.get("tr_product").map(String::as_str), Some("2097152"));
    }
}
