use crate::recovery::RecoveryUi;
use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use zip::ZipArchive;

const LPTOOLS_BIN: &str = "/tmp/lptools";

fn ensure_lptools(archive: &mut ZipArchive<File>) -> Result<()> {
    let dest = Path::new(LPTOOLS_BIN);
    if dest.exists() {
        return Ok(());
    }
    let mut entry = archive
        .by_name("META-INF/bin/lptools/lptools")
        .context("missing META-INF/bin/lptools/lptools")?;
    let mut out = File::create(dest)?;
    io::copy(&mut entry, &mut out)?;
    out.flush()?;
    fs::set_permissions(dest, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

fn unmount_known_partitions() {
    let prefixes = [
        "/system",
        "/system_root",
        "/system_ext",
        "/vendor",
        "/product",
        "/odm",
        "/my_",
        "/mi_ext",
        "/tr_",
    ];
    let Ok(mounts) = fs::read_to_string("/proc/mounts") else {
        return;
    };
    let mut targets: Vec<String> = mounts
        .lines()
        .filter_map(|l| l.split_whitespace().nth(1))
        .filter(|mp| {
            prefixes
                .iter()
                .any(|p| *mp == *p || mp.starts_with(&format!("{}/", p)) || mp.starts_with(p))
        })
        .map(String::from)
        .collect();
    targets.sort_by_key(|b| std::cmp::Reverse(b.len()));
    targets.dedup();

    for mp in targets {
        if let Ok(cstr) = CString::new(mp.as_str()) {
            unsafe {
                if libc::umount2(cstr.as_ptr(), libc::MNT_DETACH) != 0 {
                    let _ = libc::umount2(cstr.as_ptr(), libc::MNT_FORCE);
                }
            }
        }
    }
}

fn wait_for_path(path: &Path, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if path.exists() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    path.exists()
}

fn run_lptools(args: &[&str]) -> Result<String> {
    let out = Command::new(LPTOOLS_BIN)
        .args(args)
        .output()
        .with_context(|| format!("failed to exec lptools {:?}", args))?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if !out.status.success() {
        bail!("lptools {:?} failed: {}", args, combined.trim());
    }
    Ok(combined)
}

fn parse_op_list(raw: &str, slot: &str) -> Vec<Vec<String>> {
    raw.lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| {
            l.replace("${SLOT}", slot)
                .replace("$SLOT", slot)
                .split_whitespace()
                .map(String::from)
                .collect()
        })
        .collect()
}

pub fn update_dynamic_partitions(
    archive: &mut ZipArchive<File>,
    op_list_entry: &str,
    slot: &str,
    ui: &mut RecoveryUi,
) -> Result<()> {
    ensure_lptools(archive)?;
    unmount_known_partitions();

    let mut content = String::new();
    archive
        .by_name(op_list_entry)
        .with_context(|| format!("missing {}", op_list_entry))?
        .read_to_string(&mut content)?;

    let ops = parse_op_list(&content, slot);
    let mut created_parts = HashSet::new();

    for tokens in &ops {
        if tokens.is_empty() {
            continue;
        }
        match tokens[0].as_str() {
            "remove_all_groups" => {
                let _ = run_lptools(&["unmap-all"]);
                let _ = run_lptools(&["clear-cow"]);
            }
            "remove_group" if tokens.len() >= 2 => {
                let _ = run_lptools(&["remove-group", &tokens[1]]);
            }
            "add_group" if tokens.len() >= 3 => {
                let _ = run_lptools(&["remove-group", &tokens[1]]);
                run_lptools(&["add-group", &tokens[1], &tokens[2]])?;
            }
            "resize_group" if tokens.len() >= 3 => {
                run_lptools(&["resize-group", &tokens[1], &tokens[2]])?;
            }
            "remove" if tokens.len() >= 2 => {
                let _ = run_lptools(&["unmap", &tokens[1]]);
                let _ = run_lptools(&["remove", &tokens[1]]);
            }
            "add" if tokens.len() >= 3 => {
                let _ = run_lptools(&["unmap", &tokens[1]]);
                let _ = run_lptools(&["remove", &tokens[1]]);
                run_lptools(&["create", &tokens[1], "0", &tokens[2]])?;
                created_parts.insert(tokens[1].clone());
            }
            "resize" if tokens.len() >= 3 => {
                run_lptools(&["resize", &tokens[1], &tokens[2]])?;
                run_lptools(&["map", &tokens[1]])?;
                let dev = Path::new("/dev/block/mapper").join(&tokens[1]);
                if !wait_for_path(&dev, Duration::from_secs(5)) {
                    ui.print(&format!("Warning: {} did not appear within 5s", dev.display()));
                }
                created_parts.insert(tokens[1].clone());
            }
            _ => {}
        }
    }

    Ok(())
}

pub fn remap_dynamic_partitions(
    archive: &mut ZipArchive<File>,
    op_list_entry: &str,
    slot: &str,
) -> Result<()> {
    ensure_lptools(archive)?;
    let mut content = String::new();
    archive.by_name(op_list_entry)?.read_to_string(&mut content)?;

    let mut seen = HashSet::new();
    for tokens in parse_op_list(&content, slot) {
        if matches!(tokens.first().map(|s| s.as_str()), Some("add" | "resize"))
            && tokens.len() >= 2
            && seen.insert(tokens[1].clone())
        {
            let _ = run_lptools(&["unmap", &tokens[1]]);
            let _ = run_lptools(&["map", &tokens[1]]);
            let dev = Path::new("/dev/block/mapper").join(&tokens[1]);
            let _ = wait_for_path(&dev, Duration::from_secs(3));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_slot_in_op_list() {
        let raw = "# comment\nadd system${SLOT} main\nresize system$SLOT 4096\n";
        let ops = parse_op_list(raw, "_a");
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0], vec!["add", "system_a", "main"]);
        assert_eq!(ops[1], vec!["resize", "system_a", "4096"]);
    }
}
