use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use anyhow::{bail, Context, Result};
use md5::{Digest, Md5};
use sha2::{Digest as Sha2Digest, Sha256};
use zip::ZipArchive;

use crate::recovery::RecoveryUI;
use crate::threaded_writer::ThreadedWriter;

const WRITE_BUFFER_SIZE: usize = 8 * 1024 * 1024;

pub fn resolve_block_path(dest_path: &str) -> String {
    if Path::new(dest_path).exists() {
        return dest_path.to_string();
    }

    let alt = if let Some(name) = dest_path.strip_prefix("/dev/block/by-name/") {
        Some(format!("/dev/block/bootdevice/by-name/{}", name))
    } else if let Some(name) = dest_path.strip_prefix("/dev/block/bootdevice/by-name/") {
        Some(format!("/dev/block/by-name/{}", name))
    } else {
        None
    };

    if let Some(ref candidate) = alt {
        if Path::new(candidate).exists() {
            return candidate.clone();
        }
    }

    // Fallback for non-slotted partitions on A/B devices (e.g., cust_a -> cust)
    for base in [dest_path].into_iter().chain(alt.as_deref()) {
        if let Some(stripped) = base.strip_suffix("_a").or_else(|| base.strip_suffix("_b")) {
            if Path::new(stripped).exists() {
                return stripped.to_string();
            }
        }
    }

    // Fallback for slotted partitions when given an unslotted path on A/B devices (e.g., logo -> logo_a)
    if !dest_path.ends_with("_a") && !dest_path.ends_with("_b") {
        if let Ok(slot) = get_active_slot_suffix() {
            if !slot.is_empty() {
                for base in [dest_path].into_iter().chain(alt.as_deref()) {
                    let slotted = format!("{}{}", base, slot);
                    if Path::new(&slotted).exists() {
                        return slotted;
                    }
                }
            }
        }
    }

    dest_path.to_string()
}

fn is_critical_block_partition(dest_path: &str) -> bool {
    if dest_path.starts_with("/dev/block/mapper/") {
        return true;
    }
    let name = Path::new(dest_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let stem = name
        .strip_suffix("_a")
        .or_else(|| name.strip_suffix("_b"))
        .unwrap_or(name);
    matches!(
        stem,
        "boot"
            | "init_boot"
            | "vendor_boot"
            | "dtbo"
            | "vbmeta"
            | "vbmeta_system"
            | "vbmeta_vendor"
            | "super"
    )
}

pub fn verify_device(ui: &mut RecoveryUI, allowed_devices: &str) -> Result<()> {
    let allowed: Vec<String> = allowed_devices
        .split(',')
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    if allowed.is_empty() {
        return Ok(());
    }

    let props = [
        "ro.product.device",
        "ro.build.product",
        "ro.product.vendor.device",
        "ro.product.odm.device",
        "ro.product.name",
    ];

    let mut valid = false;
    for prop in &props {
        if let Ok(output) = Command::new("getprop").arg(prop).output() {
            let val = String::from_utf8_lossy(&output.stdout).trim().to_lowercase();
            if val.is_empty() {
                continue;
            }
            if allowed.iter().any(|d| val == *d || val.contains(d.as_str())) {
                valid = true;
                break;
            }
        }
    }

    if !valid {
        ui.ui_print("This ROM is not compatible with your device! Aborting...")?;
        std::process::exit(1);
    }

    Ok(())
}

pub fn exec_binary(ui: &mut RecoveryUI, binary: &str, args: &[&str]) -> Result<bool> {
    let status = Command::new(binary)
        .args(args)
        .status()
        .context(format!("failed to exec {}", binary))?;

    if !status.success() {
        ui.ui_print(&format!("cmd failed: {} {:?}", binary, args))?;
        return Ok(false);
    }
    Ok(true)
}

fn exec_capture_checked(binary: &str, args: &[&str]) -> Result<(bool, String)> {
    let output = Command::new(binary)
        .args(args)
        .output()
        .with_context(|| format!("Failed to exec {}", binary))?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let combined = if stdout.is_empty() { stderr } else { stdout };
    Ok((output.status.success(), combined))
}

pub fn package_extract_file(
    archive: &mut ZipArchive<File>,
    zip_path: &str,
    dest_path: &str,
) -> Result<()> {
    let mut entry = archive.by_name(zip_path).context("File not found in zip")?;
    let resolved = if dest_path.starts_with("/dev/block/") {
        resolve_block_path(dest_path)
    } else {
        dest_path.to_string()
    };

    if let Some(parent) = Path::new(&resolved).parent() {
        fs::create_dir_all(parent)?;
    }

    let mut writer = ThreadedWriter::new(resolved, WRITE_BUFFER_SIZE);
    io::copy(&mut entry, &mut writer)?;
    writer.finish()?;
    Ok(())
}

pub fn package_extract_file_checked(
    ui: &mut RecoveryUI,
    archive: &mut ZipArchive<File>,
    zip_path: &str,
    dest_path: &str,
) -> Result<()> {
    if dest_path.starts_with("/dev/block/") {
        let resolved = resolve_block_path(dest_path);
        if !Path::new(&resolved).exists() && !is_critical_block_partition(&resolved) {
            ui.ui_print(&format!(
                "Warning: Block device {} not found, skipping",
                resolved
            ))?;
            return Ok(());
        }
    }
    package_extract_file(archive, zip_path, dest_path)
}

pub fn package_extract_targz(
    archive: &mut ZipArchive<File>,
    zip_path: &str,
    dest_dir: &str,
) -> Result<()> {
    let entry = archive.by_name(zip_path)?;
    let buf_reader = io::BufReader::with_capacity(WRITE_BUFFER_SIZE, entry);
    let tar_stream = flate2::read::GzDecoder::new(buf_reader);
    let mut tar_archive = tar::Archive::new(tar_stream);
    fs::create_dir_all(dest_dir)?;
    tar_archive.unpack(dest_dir)?;
    Ok(())
}

pub fn package_flash_partition(
    ui: &mut RecoveryUI,
    archive: &mut ZipArchive<File>,
    args: &[String],
) -> Result<()> {
    if args.is_empty() {
        return Ok(());
    }

    let method = &args[0];
    let zip_entry = args.get(1).context("Missing zip entry arg")?;
    match method.as_str() {
        "0" => {
            let dest_path = resolve_block_path(args.get(2).context("Missing destination arg")?);
            let mut source = archive.by_name(zip_entry)?;
            let mut writer = ThreadedWriter::new(dest_path, WRITE_BUFFER_SIZE);
            zstd::stream::copy_decode(&mut source, &mut writer)?;
            writer.finish()?;
        }
        "1" => {
            let dest_path = resolve_block_path(args.get(2).context("Missing destination arg")?);
            let source = archive.by_name(zip_entry)?;
            let mut writer = ThreadedWriter::new(dest_path, WRITE_BUFFER_SIZE);
            let mut decoder = flate2::read::GzDecoder::new(source);
            io::copy(&mut decoder, &mut writer)?;
            writer.finish()?;
        }
        "2" => {
            crate::sparse::flash_sparse(ui, archive, args)?;
        }
        _ => {
            ui.ui_print(&format!("Unknown flash method: {}", method))?;
        }
    }
    Ok(())
}

fn patch_vbmeta_flags_direct(ui: &mut RecoveryUI, disable: bool) -> Result<()> {
    let slot = get_active_slot_suffix().unwrap_or_default();
    let raw_path = format!("/dev/block/by-name/vbmeta{}", slot);
    let dev_path = resolve_block_path(&raw_path);

    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&dev_path)
        .with_context(|| format!("Failed to open vbmeta partition: {}", dev_path))?;

    let mut buf = [0u8; 4096];
    file.read_exact(&mut buf)
        .with_context(|| format!("Failed to read vbmeta header from {}", dev_path))?;

    if &buf[0..4] != b"AVB0" {
        bail!("Invalid vbmeta header magic on {}", dev_path);
    }

    // AvbVBMetaImageHeader.flags is a big-endian uint32 at offset 120 (0x78):
    // bit 0 (0x1) = HASHTREE_DISABLED, bit 1 (0x2) = VERIFICATION_DISABLED
    let old_flags = u32::from_be_bytes([buf[120], buf[121], buf[122], buf[123]]);
    let new_flags = if disable {
        old_flags | 0x03
    } else {
        old_flags & !0x03
    };

    if old_flags == new_flags {
        let state = if disable { "disabled" } else { "enabled" };
        ui.ui_print(&format!("AVB vbmeta already {}, skipping", state))?;
        return Ok(());
    }

    buf[120..124].copy_from_slice(&new_flags.to_be_bytes());
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&buf)?;
    file.sync_all()?;

    let action = if disable { "Disabled" } else { "Enabled" };
    ui.ui_print(&format!(
        "{} AVB vbmeta directly on {} (flags: 0x{:08x} -> 0x{:08x})",
        action, dev_path, old_flags, new_flags
    ))?;
    Ok(())
}

fn set_vbmeta(ui: &mut RecoveryUI, archive: &mut ZipArchive<File>, disable: bool) -> Result<()> {
    let mut extracted_tmp = false;
    let bin_path = if Path::new("/system/bin/avbctl").exists() {
        "/system/bin/avbctl".to_string()
    } else if Path::new("/sbin/avbctl").exists() {
        "/sbin/avbctl".to_string()
    } else {
        let tmp_path = "/tmp/avbctl";
        if package_extract_file(archive, "META-INF/bin/avbctl", tmp_path).is_ok() {
            if let Ok(meta) = fs::metadata(tmp_path) {
                let mut perms = meta.permissions();
                perms.set_mode(0o755);
                let _ = fs::set_permissions(tmp_path, perms);
            }
            extracted_tmp = true;
            tmp_path.to_string()
        } else {
            String::new()
        }
    };

    let result = (|| -> Result<()> {
        if bin_path.is_empty() {
            return patch_vbmeta_flags_direct(ui, disable);
        }

        ui.ui_print("Checking AVB vbmeta status...")?;
        let (v_ok, verity) = match exec_capture_checked(&bin_path, &["get-verity"]) {
            Ok(res) => res,
            Err(_) => return patch_vbmeta_flags_direct(ui, disable),
        };
        let (f_ok, verification) = match exec_capture_checked(&bin_path, &["get-verification"]) {
            Ok(res) => res,
            Err(_) => return patch_vbmeta_flags_direct(ui, disable),
        };

        if !v_ok || !f_ok {
            ui.ui_print("avbctl unavailable on this recovery, patching vbmeta header directly...")?;
            return patch_vbmeta_flags_direct(ui, disable);
        }

        ui.ui_print(&format!("- {}", verity))?;
        ui.ui_print(&format!("- {}", verification))?;

        let target_word = if disable { "disabled" } else { "enabled" };
        let verity_done = verity.to_lowercase().contains(target_word);
        let verify_done = verification.to_lowercase().contains(target_word);

        if verity_done && verify_done {
            ui.ui_print(&format!("AVB vbmeta already {}, skipping", target_word))?;
            return Ok(());
        }

        let (verity_cmd, verify_cmd, verb) = if disable {
            ("disable-verity", "disable-verification", "Disabling")
        } else {
            ("enable-verity", "enable-verification", "Enabling")
        };

        ui.ui_print(&format!("{} AVB vbmeta...", verb))?;
        let (dv_ok, dv_out) = exec_capture_checked(&bin_path, &["--force", verity_cmd])?;
        let (df_ok, df_out) = exec_capture_checked(&bin_path, &["--force", verify_cmd])?;

        if !dv_ok || !df_ok {
            ui.ui_print("avbctl write failed, falling back to direct vbmeta header patch...")?;
            return patch_vbmeta_flags_direct(ui, disable);
        }

        ui.ui_print(&format!("- {}", dv_out.split('.').next().unwrap_or(&dv_out)))?;
        ui.ui_print(&format!("- {}", df_out.split('.').next().unwrap_or(&df_out)))?;
        Ok(())
    })();

    if extracted_tmp {
        let _ = fs::remove_file("/tmp/avbctl");
    }
    result
}

pub fn disable_vbmeta(ui: &mut RecoveryUI, archive: &mut ZipArchive<File>) -> Result<()> {
    set_vbmeta(ui, archive, true)
}

pub fn enable_vbmeta(ui: &mut RecoveryUI, archive: &mut ZipArchive<File>) -> Result<()> {
    set_vbmeta(ui, archive, false)
}

pub fn get_active_slot_suffix() -> Result<String> {
    let output = Command::new("getprop")
        .arg("ro.boot.slot_suffix")
        .output()?;
    let mut suffix = String::from_utf8(output.stdout)?.trim().to_string();

    if suffix.is_empty() {
        let output2 = Command::new("getprop").arg("ro.boot.slot").output()?;
        let s = String::from_utf8(output2.stdout)?.trim().to_string();
        if !s.is_empty() {
            suffix = format!("_{}", s);
        }
    }

    Ok(suffix)
}

pub fn set_slot(ui: &mut RecoveryUI, slot_mode: &str) -> Result<()> {
    let status = Command::new("bootctl")
        .arg("set-active-boot-slot")
        .arg(slot_mode)
        .status();

    match status {
        Ok(s) => {
            if !s.success() {
                ui.ui_print("Warning: bootctl returned error.")?;
            }
        }
        Err(_) => {
            ui.ui_print("Warning: bootctl binary not found.")?;
        }
    }
    Ok(())
}

pub fn run_program(ui: &mut crate::recovery::RecoveryUI, args: &[String]) -> Result<()> {
    if args.is_empty() {
        return Ok(());
    }

    let program = &args[0];
    if let Ok(meta) = fs::metadata(program) {
        let mut perms = meta.permissions();
        perms.set_mode(0o755);
        if let Err(e) = fs::set_permissions(program, perms) {
            let _ = ui.ui_print(&format!("Warning: Could not auto-chmod {}: {}", program, e));
        }
    }

    let mut cmd = Command::new(program);
    if args.len() > 1 {
        cmd.args(&args[1..]);
    }

    match cmd.status() {
        Ok(status) => {
            if !status.success() {
                let _ = ui.ui_print(&format!(
                    "Warning: {} exited with code {}",
                    program,
                    status.code().unwrap_or(-1)
                ));
            }
        }
        Err(e) => {
            let _ = ui.ui_print(&format!("Failed to execute {}: {}", program, e));
        }
    }
    Ok(())
}

pub fn verify_md5sum(
    ui: &mut crate::recovery::RecoveryUI,
    archive: &mut ZipArchive<File>,
    file_path: &str,
    md5_path: &str,
) -> Result<()> {
    let mut expected_md5 = String::new();
    {
        let mut md5_entry = match archive.by_name(md5_path) {
            Ok(entry) => entry,
            Err(_) => {
                let msg = format!("Verification failed: {} is missing from the ZIP.", md5_path);
                let _ = ui.ui_print(&msg);
                bail!("{}", msg);
            }
        };
        md5_entry.read_to_string(&mut expected_md5)?;
    }

    let expected_md5 = expected_md5
        .trim()
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_lowercase();

    if expected_md5.is_empty() {
        let msg = format!("Verification failed: {} is empty or invalid.", md5_path);
        let _ = ui.ui_print(&msg);
        bail!("{}", msg);
    }

    let mut hasher = Md5::new();
    {
        let mut file_entry = match archive.by_name(file_path) {
            Ok(entry) => entry,
            Err(_) => {
                let msg = format!("Verification failed: {} not found in ZIP", file_path);
                let _ = ui.ui_print(&msg);
                bail!("{}", msg);
            }
        };

        let mut buffer = vec![0u8; 2 * 1024 * 1024];
        loop {
            let bytes_read = file_entry.read(&mut buffer)?;
            if bytes_read == 0 {
                break;
            }
            hasher.update(&buffer[..bytes_read]);
        }
    }

    let result = hasher.finalize();

    let mut actual_md5 = String::with_capacity(32);
    for byte in result {
        actual_md5.push_str(&format!("{:02x}", byte));
    }

    if expected_md5 != actual_md5 {
        let msg = format!(
            "MD5 mismatch for {}. ZIP is corrupted! Aborting...",
            file_path
        );
        let _ = ui.ui_print(&msg);
        bail!("{}", msg);
    }
    Ok(())
}

pub fn verify_sha256(
    ui: &mut crate::recovery::RecoveryUI,
    archive: &mut ZipArchive<File>,
    file_path: &str,
    expected_or_zip_path: &str,
) -> Result<()> {
    let expected = if expected_or_zip_path.len() == 64
        && expected_or_zip_path.chars().all(|c| c.is_ascii_hexdigit())
    {
        expected_or_zip_path.to_lowercase()
    } else {
        let mut raw = String::new();
        let mut entry = archive
            .by_name(expected_or_zip_path)
            .with_context(|| format!("SHA256 file {} missing from ZIP", expected_or_zip_path))?;
        entry.read_to_string(&mut raw)?;
        raw.trim()
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_lowercase()
    };

    if expected.len() != 64 || !expected.chars().all(|c| c.is_ascii_hexdigit()) {
        let msg = format!("Invalid expected SHA256 for {}", file_path);
        let _ = ui.ui_print(&msg);
        bail!("{}", msg);
    }

    let mut hasher = Sha256::new();
    let mut entry = archive
        .by_name(file_path)
        .with_context(|| format!("Verification failed: {} not found in ZIP", file_path))?;
    let mut buffer = vec![0u8; 2 * 1024 * 1024];
    loop {
        let n = entry.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    let actual = format!("{:x}", hasher.finalize());
    if actual != expected {
        let msg = format!(
            "SHA256 mismatch for {} (expected {}, got {})",
            file_path, expected, actual
        );
        let _ = ui.ui_print(&msg);
        bail!("{}", msg);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn critical_partition_classification() {
        assert!(is_critical_block_partition("/dev/block/by-name/boot_a"));
        assert!(is_critical_block_partition("/dev/block/by-name/vbmeta_b"));
        assert!(is_critical_block_partition("/dev/block/by-name/dtbo_a"));
        assert!(is_critical_block_partition("/dev/block/by-name/vendor_boot_a"));
        assert!(is_critical_block_partition("/dev/block/by-name/super"));
        assert!(is_critical_block_partition("/dev/block/mapper/system_a"));
        assert!(!is_critical_block_partition("/dev/block/by-name/preloader_raw_a"));
        assert!(!is_critical_block_partition("/dev/block/by-name/logo_a"));
        assert!(!is_critical_block_partition("/dev/block/by-name/tkv_b"));
    }

    #[test]
    fn resolve_block_path_preserves_existing_path() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("fake_block");
        fs::write(&file, b"ok").unwrap();
        let s = file.to_string_lossy().to_string();
        assert_eq!(resolve_block_path(&s), s);
    }

    #[test]
    fn resolve_block_path_strips_slot_for_unslotted_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let unslotted = dir.path().join("cust");
        fs::write(&unslotted, b"ok").unwrap();
        let slotted = format!("{}_a", unslotted.to_string_lossy());
        assert_eq!(resolve_block_path(&slotted), unslotted.to_string_lossy());
    }
}
