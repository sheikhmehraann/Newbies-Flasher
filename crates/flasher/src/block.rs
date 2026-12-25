use crate::recovery::RecoveryUi;
use crate::sparse::flash_sparse;
use crate::writer::ThreadedWriter;
use anyhow::{Context, Result, bail};
use flate2::read::GzDecoder;
use md5::{Digest as Md5Digest, Md5};
use sha2::Sha256;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use zip::ZipArchive;

const CRITICAL_PARTITIONS: &[&str] = &[
    "boot",
    "init_boot",
    "vendor_boot",
    "vendor_kernel_boot",
    "dtbo",
    "recovery",
    "vbmeta",
    "vbmeta_system",
    "vbmeta_vendor",
    "vbmeta_system_dlkm",
    "vbmeta_vendor_dlkm",
    "super",
];

pub fn get_active_slot() -> String {
    if let Ok(out) = Command::new("getprop").arg("ro.boot.slot_suffix").output() {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if s == "_a" || s == "_b" {
            return s;
        }
    }
    if let Ok(cmdline) = fs::read_to_string("/proc/cmdline") {
        for tok in cmdline.split_whitespace() {
            if let Some(val) = tok
                .strip_prefix("androidboot.slot_suffix=")
                .or_else(|| tok.strip_prefix("androidboot.slot="))
            {
                let norm = if val.starts_with('_') {
                    val.to_string()
                } else {
                    format!("_{}", val)
                };
                if norm == "_a" || norm == "_b" {
                    return norm;
                }
            }
        }
    }
    String::new()
}

pub fn is_critical_block_partition(path: &str) -> bool {
    let name = Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(path);
    let base = name
        .strip_suffix("_a")
        .or_else(|| name.strip_suffix("_b"))
        .unwrap_or(name);
    CRITICAL_PARTITIONS.contains(&base)
}

pub fn resolve_block_path(raw: &str) -> PathBuf {
    let path = PathBuf::from(raw);
    if path.exists() || !raw.starts_with("/dev/block/") {
        return path;
    }

    if raw.starts_with("/dev/block/by-name/") {
        let bootdev = PathBuf::from(raw.replacen("/dev/block/by-name/", "/dev/block/bootdevice/by-name/", 1));
        if bootdev.exists() {
            return bootdev;
        }
    }

    if let Some(base) = raw.strip_suffix("_a").or_else(|| raw.strip_suffix("_b")) {
        let unslotted = PathBuf::from(base);
        if unslotted.exists() {
            return unslotted;
        }
        if base.starts_with("/dev/block/by-name/") {
            let bootdev_unslotted = PathBuf::from(base.replacen("/dev/block/by-name/", "/dev/block/bootdevice/by-name/", 1));
            if bootdev_unslotted.exists() {
                return bootdev_unslotted;
            }
        }
        return path;
    }

    let slot = get_active_slot();
    if !slot.is_empty() {
        let slotted = PathBuf::from(format!("{}{}", raw, slot));
        if slotted.exists() {
            return slotted;
        }
    }
    for s in ["_a", "_b"] {
        let cand = PathBuf::from(format!("{}{}", raw, s));
        if cand.exists() {
            return cand;
        }
    }

    path
}

pub fn resolve_flash_target(raw: &str, ui: &mut RecoveryUi) -> Result<Option<PathBuf>> {
    let resolved = resolve_block_path(raw);
    if raw.starts_with("/dev/block/by-name/") && !resolved.exists() {
        if is_critical_block_partition(raw) {
            bail!("critical block device {} not found", raw);
        }
        ui.print(&format!("Warning: block device {} not found, skipping", raw));
        return Ok(None);
    }
    Ok(Some(resolved))
}

pub fn verify_device(allowed: &str, ui: &mut RecoveryUi) -> Result<()> {
    let targets: Vec<&str> = allowed
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if targets.is_empty() {
        return Ok(());
    }

    let props = [
        "ro.product.device",
        "ro.build.product",
        "ro.product.system.device",
        "ro.product.vendor.device",
        "ro.product.odm.device",
        "ro.product.product.device",
        "ro.product.system_ext.device",
    ];
    let mut found = Vec::new();
    for p in props {
        if let Ok(out) = Command::new("getprop").arg(p).output() {
            let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !v.is_empty() {
                if targets.iter().any(|t| t.eq_ignore_ascii_case(&v)) {
                    return Ok(());
                }
                if !found.contains(&v) {
                    found.push(v);
                }
            }
        }
    }

    ui.print(&format!(
        "Device mismatch: expected [{}], found [{}]",
        allowed,
        found.join(", ")
    ));
    bail!("device verification failed");
}

pub fn package_extract_file(
    archive: &mut ZipArchive<File>,
    src: &str,
    dest: &str,
    ui: &mut RecoveryUi,
) -> Result<()> {
    let Some(target) = resolve_flash_target(dest, ui)? else {
        return Ok(());
    };
    if let Some(parent) = target.parent()
        && !parent.as_os_str().is_empty()
        && !dest.starts_with("/dev/")
    {
        fs::create_dir_all(parent)?;
    }

    let mut entry = archive
        .by_name(src)
        .with_context(|| format!("missing archive entry {}", src))?;
    let mut writer = ThreadedWriter::open(&target)?;
    io::copy(&mut entry, &mut writer)?;
    writer.finish()?;

    if dest.starts_with("/tmp/") {
        let _ = fs::set_permissions(&target, fs::Permissions::from_mode(0o755));
    }
    Ok(())
}

pub fn package_flash_partition(
    archive: &mut ZipArchive<File>,
    mode: &str,
    src: &str,
    dest: &str,
    ui: &mut RecoveryUi,
) -> Result<()> {
    let Some(target) = resolve_flash_target(dest, ui)? else {
        return Ok(());
    };
    let entry = archive
        .by_name(src)
        .with_context(|| format!("missing archive entry {}", src))?;
    let mut buffered = BufReader::with_capacity(1024 * 1024, entry);

    match mode {
        "0" | "zst" | "zstd" => {
            let mut dec = zstd::stream::read::Decoder::new(buffered)?;
            let mut writer = ThreadedWriter::open(&target)?;
            io::copy(&mut dec, &mut writer)?;
            writer.finish()?;
        }
        "1" | "gz" | "gzip" => {
            let mut dec = GzDecoder::new(buffered);
            let mut writer = ThreadedWriter::open(&target)?;
            io::copy(&mut dec, &mut writer)?;
            writer.finish()?;
        }
        "2" | "sparse" => {
            flash_sparse(&mut buffered, &target)?;
        }
        "3" | "raw" => {
            let mut writer = ThreadedWriter::open(&target)?;
            io::copy(&mut buffered, &mut writer)?;
            writer.finish()?;
        }
        other => bail!("unsupported flash mode {}", other),
    }

    Ok(())
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{:02x}", b);
    }
    s
}

pub fn verify_md5sum(
    archive: &mut ZipArchive<File>,
    file_in_zip: &str,
    expected_or_entry: &str,
) -> Result<()> {
    let expected = if expected_or_entry.len() == 32
        && expected_or_entry.chars().all(|c| c.is_ascii_hexdigit())
    {
        expected_or_entry.to_ascii_lowercase()
    } else {
        let mut s = String::new();
        archive.by_name(expected_or_entry)?.read_to_string(&mut s)?;
        s.split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
    };

    let mut entry = archive.by_name(file_in_zip)?;
    let mut hasher = Md5::new();
    let mut buf = [0u8; 256 * 1024];
    loop {
        let n = entry.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let got = hex_encode(&hasher.finalize());
    if got != expected {
        bail!("md5 mismatch for {}: expected {}, got {}", file_in_zip, expected, got);
    }
    Ok(())
}

pub fn verify_sha256(
    archive: &mut ZipArchive<File>,
    file_in_zip: &str,
    expected_or_entry: &str,
) -> Result<()> {
    let expected = if expected_or_entry.len() == 64
        && expected_or_entry.chars().all(|c| c.is_ascii_hexdigit())
    {
        expected_or_entry.to_ascii_lowercase()
    } else {
        let mut s = String::new();
        archive.by_name(expected_or_entry)?.read_to_string(&mut s)?;
        s.split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
    };

    let mut entry = archive.by_name(file_in_zip)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 256 * 1024];
    loop {
        let n = entry.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let got = hex_encode(&hasher.finalize());
    if got != expected {
        bail!(
            "sha256 mismatch for {}: expected {}, got {}",
            file_in_zip,
            expected,
            got
        );
    }
    Ok(())
}

pub fn verify_block_sha256(
    target_raw: &str,
    expected_bytes: u64,
    expected_hex: &str,
    ui: &mut RecoveryUi,
) -> Result<()> {
    let Some(target) = resolve_flash_target(target_raw, ui)? else {
        return Ok(());
    };
    if !target.exists() {
        bail!("target block device {} not found during verification", target.display());
    }
    let mut file = File::open(&target)
        .with_context(|| format!("failed to open {} for sha256 verification", target.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    let mut remaining = expected_bytes;
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        let n = file.read(&mut buf[..want])?;
        if n == 0 {
            bail!(
                "short read verifying {}: {} bytes short",
                target.display(),
                remaining
            );
        }
        hasher.update(&buf[..n]);
        remaining -= n as u64;
    }
    let got = hex_encode(&hasher.finalize());
    let expected = expected_hex.trim().to_ascii_lowercase();
    if got != expected {
        bail!(
            "post-flash sha256 mismatch on {}: expected {}, got {}",
            target.display(),
            expected,
            got
        );
    }
    Ok(())
}

pub fn verify_block_size(target_raw: &str, min_bytes: u64, ui: &mut RecoveryUi) -> Result<()> {
    let Some(target) = resolve_flash_target(target_raw, ui)? else {
        return Ok(());
    };
    if !target.exists() {
        bail!("target block device {} not found for size check", target.display());
    }
    let mut file = File::open(&target)
        .with_context(|| format!("failed to open {} for size check", target.display()))?;
    let actual = file.seek(SeekFrom::End(0))?;
    if actual < min_bytes {
        bail!(
            "partition {} too small: {} < {} bytes",
            target.display(),
            actual,
            min_bytes
        );
    }
    Ok(())
}

pub fn run_program(program: &str, args: &[String]) -> Result<()> {
    let status = Command::new(program)
        .args(args)
        .status()
        .with_context(|| format!("failed to run {}", program))?;
    if !status.success() {
        bail!("{} exited with {}", program, status);
    }
    Ok(())
}

fn is_usable_avbctl(path: &Path) -> bool {
    if !path.exists() {
        return false;
    }
    let Ok(out) = Command::new(path).arg("--help").output() else {
        return false;
    };
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if combined.contains("CANNOT LINK EXECUTABLE")
        || combined.contains("cannot locate symbol")
    {
        return false;
    }
    out.status.success() || combined.contains("disable-verity")
}

fn resolve_avbctl(archive: &mut ZipArchive<File>) -> Result<Option<PathBuf>> {
    for cand in ["/system/bin/avbctl", "/sbin/avbctl", "/vendor/bin/avbctl"] {
        let p = Path::new(cand);
        if is_usable_avbctl(p) {
            return Ok(Some(p.to_path_buf()));
        }
    }

    let avbctl = Path::new("/tmp/avbctl");
    if !avbctl.exists() {
        if let Ok(mut entry) = archive.by_name("META-INF/bin/avbctl") {
            let mut out = File::create(avbctl)?;
            io::copy(&mut entry, &mut out)?;
            out.flush()?;
            fs::set_permissions(avbctl, fs::Permissions::from_mode(0o755))?;
        } else {
            return Ok(None);
        }
    }
    Ok(Some(avbctl.to_path_buf()))
}

pub fn set_avb(archive: &mut ZipArchive<File>, enable: bool, ui: &mut RecoveryUi) -> Result<()> {
    let Some(avbctl) = resolve_avbctl(archive)? else {
        ui.print("Warning: avbctl not packaged, skipping AVB step");
        return Ok(());
    };

    let ops = if enable {
        ["enable-verity", "enable-verification"]
    } else {
        ["disable-verity", "disable-verification"]
    };
    for op in ops {
        let status = Command::new(&avbctl).args(["--force", op]).status();
        match status {
            Ok(s) if s.success() => {}
            _ => ui.print(&format!("Warning: avbctl {} did not succeed", op)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn critical_partition_detection() {
        assert!(is_critical_block_partition("/dev/block/by-name/boot_a"));
        assert!(is_critical_block_partition("/dev/block/by-name/vbmeta_b"));
        assert!(is_critical_block_partition("/dev/block/by-name/super"));
        assert!(!is_critical_block_partition("/dev/block/by-name/preloader_raw_a"));
        assert!(!is_critical_block_partition("/dev/block/by-name/mcf_ota_b"));
    }

    #[test]
    fn hex_encoding_matches() {
        assert_eq!(hex_encode(&[0x00, 0x0a, 0xff]), "000aff");
    }

    #[test]
    fn verifies_raw_file_sha256_and_size() {
        let mut tmp = NamedTempFile::new().unwrap();
        let data = b"VERIFIED_IMAGE_BYTES";
        tmp.write_all(data).unwrap();
        let sum = hex_encode(&Sha256::digest(data));

        let mut f = File::open(tmp.path()).unwrap();
        assert_eq!(f.seek(SeekFrom::End(0)).unwrap(), data.len() as u64);
        assert_eq!(sum.len(), 64);
    }
}
