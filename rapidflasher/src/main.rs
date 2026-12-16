use std::collections::HashMap;
use std::env;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::path::Path;
use anyhow::{bail, Context, Result};
use zip::ZipArchive;

mod dynamic_partitions;
mod func;
mod recovery;
mod sparse;
mod threaded_writer;

use func::{
    get_active_slot_suffix, package_extract_file_checked, package_extract_targz,
    package_flash_partition, set_slot, verify_device,
};
use recovery::RecoveryUI;

fn main() {
    if let Err(err) = run() {
        eprintln!("RapidFlasher error: {:#}", err);
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = env::args().collect();
    if args.len() < 4 {
        bail!("Usage: update-binary <api> <fd> <zipfile>");
    }

    let pipe_fd: i32 = args[2].parse().context("Invalid FD")?;
    let zip_path = &args[3];

    let mut ui = unsafe { RecoveryUI::new(pipe_fd)? };

    let res = execute_package(&mut ui, zip_path);
    if let Err(ref e) = res {
        let _ = ui.ui_print(&format!("Error: {:#}", e));
    }
    res
}

fn execute_package(ui: &mut RecoveryUI, zip_path: &str) -> Result<()> {
    let file = File::open(zip_path).context("Failed to open zip")?;
    let mut archive = ZipArchive::new(file)?;

    let mut vars: HashMap<String, String> = HashMap::new();
    let slot_suffix = get_active_slot_suffix().unwrap_or_default();
    let other_slot = match slot_suffix.as_str() {
        "_a" => "_b".to_string(),
        "_b" => "_a".to_string(),
        _ => String::new(),
    };
    vars.insert("SLOT".to_string(), slot_suffix);
    vars.insert("OTHER_SLOT".to_string(), other_slot);

    let script_path = Path::new("/tmp/updater-script");
    {
        let mut script_entry = archive
            .by_name("META-INF/com/google/android/updater-script")
            .context("Could not find updater-script in ZIP")?;
        let mut out = File::create(script_path)?;
        io::copy(&mut script_entry, &mut out)?;
    }

    let script_file = File::open(script_path)?;
    let reader = BufReader::new(script_file);

    for line_result in reader.lines() {
        let line = line_result?;
        let trimmed = line.trim();

        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let parts = match shell_words::split(trimmed) {
            Ok(p) => p,
            Err(_) => {
                ui.ui_print(&format!("Syntax error in line: {}", trimmed))?;
                continue;
            }
        };

        if parts.is_empty() {
            continue;
        }

        let cmd = &parts[0];
        let raw_args = &parts[1..];

        let args: Vec<String> = raw_args
            .iter()
            .map(|arg| expand_vars(arg, &vars))
            .collect();

        match cmd.as_str() {
            "set" => {
                if args.len() >= 2 {
                    vars.insert(args[0].clone(), args[1].clone());
                }
            }
            "ui_print" => {
                let msg = args.first().cloned().unwrap_or_default();
                ui.ui_print(&msg)?;
            }
            "show_progress" => {
                let fraction = args.first().cloned().unwrap_or_else(|| "0.0".to_string());
                let seconds = args.get(1).cloned().unwrap_or_else(|| "0".to_string());
                ui.show_progress(&fraction, &seconds)?;
            }
            "verify_device" => {
                let devices = args.first().context("verify_device missing args")?;
                verify_device(ui, devices)?;
            }
            "verify_md5sum" => {
                if args.len() < 2 {
                    ui.ui_print("Error: verify_md5sum requires <file> <md5_file>")?;
                    continue;
                }
                crate::func::verify_md5sum(ui, &mut archive, &args[0], &args[1])?;
            }
            "verify_sha256" => {
                if args.len() < 2 {
                    ui.ui_print("Error: verify_sha256 requires <file> <sha256_or_file>")?;
                    continue;
                }
                crate::func::verify_sha256(ui, &mut archive, &args[0], &args[1])?;
            }
            "package_extract_file" => {
                if args.len() < 2 {
                    continue;
                }
                package_extract_file_checked(ui, &mut archive, &args[0], &args[1])?;
            }
            "package_extract_targz" => {
                if args.len() < 2 {
                    continue;
                }
                package_extract_targz(&mut archive, &args[0], &args[1])?;
            }
            "package_flash_partition" => {
                package_flash_partition(ui, &mut archive, &args)?;
            }
            "update_dynamic_partitions" => {
                if args.is_empty() {
                    continue;
                }
                let op_list_file = &args[0];

                if let Err(e) =
                    dynamic_partitions::update_dynamic_partitions(ui, &mut archive, op_list_file)
                {
                    ui.ui_print(&format!("Error updating partitions: {:?}", e))?;
                    return Err(e);
                }
            }
            "remap_dynamic_partitions" => {
                if args.is_empty() {
                    continue;
                }
                dynamic_partitions::remap_dynamic_partitions(ui, &mut archive, &args[0])?;
            }
            "disable_vbmeta" => {
                crate::func::disable_vbmeta(ui, &mut archive)?;
            }
            "enable_vbmeta" => {
                crate::func::enable_vbmeta(ui, &mut archive)?;
            }
            "set_slot" => {
                let slot = args.first().cloned().unwrap_or_else(|| "0".to_string());
                set_slot(ui, &slot)?;
            }
            "run_program" => {
                crate::func::run_program(ui, &args)?;
            }
            "sync" => {
                unsafe { libc::sync() };
            }
            _ => {}
        }
    }

    unsafe { libc::sync() };
    let _ = fs::remove_file(script_path);
    let _ = fs::remove_dir_all("/tmp/lptools");
    Ok(())
}

fn expand_vars(arg: &str, vars: &HashMap<String, String>) -> String {
    let mut out = arg.to_string();
    // Expand longer keys first so $OTHER_SLOT is not shadowed by a shorter prefix
    let mut keys: Vec<&String> = vars.keys().collect();
    keys.sort_by(|a, b| b.len().cmp(&a.len()));
    for key in keys {
        let val = &vars[key];
        out = out.replace(&format!("${{{}}}", key), val);
        out = out.replace(&format!("${}", key), val);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_slot_and_other_slot_without_prefix_collision() {
        let mut vars = HashMap::new();
        vars.insert("SLOT".to_string(), "_a".to_string());
        vars.insert("OTHER_SLOT".to_string(), "_b".to_string());
        assert_eq!(
            expand_vars("/dev/block/by-name/boot${SLOT}", &vars),
            "/dev/block/by-name/boot_a"
        );
        assert_eq!(
            expand_vars("/dev/block/by-name/boot${OTHER_SLOT}", &vars),
            "/dev/block/by-name/boot_b"
        );
        assert_eq!(
            expand_vars("/dev/block/by-name/logo$SLOT", &vars),
            "/dev/block/by-name/logo_a"
        );
    }
}
