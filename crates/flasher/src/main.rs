mod block;
mod dynamic;
mod recovery;
mod sparse;
mod writer;

use anyhow::{Context, Result, bail};
use recovery::RecoveryUi;
use std::collections::HashMap;
use std::env;
use std::fs::File;
use std::io::Read;
use std::process;
use zip::ZipArchive;

fn expand_vars(input: &str, vars: &HashMap<String, String>) -> String {
    let mut keys: Vec<&String> = vars.keys().collect();
    keys.sort_by_key(|k| std::cmp::Reverse(k.len()));
    let mut out = input.to_string();
    for k in keys {
        if let Some(v) = vars.get(k) {
            out = out.replace(&format!("${{{}}}", k), v);
            out = out.replace(&format!("${}", k), v);
        }
    }
    out
}

fn execute_script(
    archive: &mut ZipArchive<File>,
    script: &str,
    ui: &mut RecoveryUi,
) -> Result<()> {
    let mut vars = HashMap::new();
    let active_slot = block::get_active_slot();
    let slot_name = if active_slot == "_b" { "B" } else { "A" };
    vars.insert("SLOT".to_string(), active_slot.clone());
    vars.insert("SLOT_NAME".to_string(), slot_name.to_string());

    for (idx, raw_line) in script.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let expanded = expand_vars(line, &vars);
        let tokens = shell_words::split(&expanded)
            .with_context(|| format!("syntax error on line {}", idx + 1))?;
        if tokens.is_empty() {
            continue;
        }

        match tokens[0].as_str() {
            "ui_print" => {
                let msg = if tokens.len() > 1 {
                    tokens[1..].join(" ")
                } else {
                    String::new()
                };
                ui.print(&msg);
            }
            "show_progress" if tokens.len() >= 3 => {
                let frac: f32 = tokens[1].parse().unwrap_or(0.0);
                let secs: i32 = tokens[2].parse().unwrap_or(0);
                ui.show_progress(frac, secs);
            }
            "set_progress" if tokens.len() >= 2 => {
                let frac: f32 = tokens[1].parse().unwrap_or(0.0);
                ui.set_progress(frac);
            }
            "set" if tokens.len() >= 3 => {
                vars.insert(tokens[1].clone(), tokens[2].clone());
            }
            "verify_device" if tokens.len() >= 2 => {
                block::verify_device(&tokens[1], ui)?;
            }
            "verify_md5sum" if tokens.len() >= 3 => {
                block::verify_md5sum(archive, &tokens[1], &tokens[2])?;
            }
            "verify_sha256" if tokens.len() >= 3 => {
                block::verify_sha256(archive, &tokens[1], &tokens[2])?;
            }
            "verify_block_sha256" if tokens.len() >= 4 => {
                let expected_bytes: u64 = tokens[2]
                    .parse()
                    .with_context(|| format!("invalid byte count '{}'", tokens[2]))?;
                block::verify_block_sha256(&tokens[1], expected_bytes, &tokens[3], ui)?;
            }
            "verify_block_size" if tokens.len() >= 3 => {
                let min_bytes: u64 = tokens[2]
                    .parse()
                    .with_context(|| format!("invalid byte count '{}'", tokens[2]))?;
                block::verify_block_size(&tokens[1], min_bytes, ui)?;
            }
            "package_extract_file" if tokens.len() >= 3 => {
                block::package_extract_file(archive, &tokens[1], &tokens[2], ui)?;
            }
            "package_flash_partition" if tokens.len() >= 4 => {
                block::package_flash_partition(archive, &tokens[1], &tokens[2], &tokens[3], ui)?;
            }
            "update_dynamic_partitions" if tokens.len() >= 2 => {
                let slot = vars.get("SLOT").cloned().unwrap_or_else(|| active_slot.clone());
                dynamic::update_dynamic_partitions(archive, &tokens[1], &slot, ui)?;
            }
            "remap_dynamic_partitions" if tokens.len() >= 2 => {
                let slot = vars.get("SLOT").cloned().unwrap_or_else(|| active_slot.clone());
                dynamic::remap_dynamic_partitions(archive, &tokens[1], &slot)?;
            }
            "avb_disable" => {
                block::set_avb(archive, false, ui)?;
            }
            "avb_enable" => {
                block::set_avb(archive, true, ui)?;
            }
            "run_program" if tokens.len() >= 2 => {
                block::run_program(&tokens[1], &tokens[2..])?;
            }
            "sync" => unsafe {
                libc::sync();
            },
            other => bail!("unknown command '{}' on line {}", other, idx + 1),
        }
    }

    unsafe {
        libc::sync();
    }
    Ok(())
}

fn run() -> Result<()> {
    let args: Vec<String> = env::args().collect();
    if args.len() < 4 {
        bail!("usage: update-binary <api_version> <out_fd> <zip_path>");
    }

    let out_fd: i32 = args[2].parse().context("invalid output fd")?;
    let zip_path = &args[3];
    let mut ui = RecoveryUi::from_fd(out_fd);

    let file = File::open(zip_path).with_context(|| format!("failed to open {}", zip_path))?;
    let mut archive = ZipArchive::new(file).context("invalid zip archive")?;

    let mut script = String::new();
    archive
        .by_name("META-INF/com/google/android/updater-script")
        .context("missing META-INF/com/google/android/updater-script")?
        .read_to_string(&mut script)?;

    if let Err(err) = execute_script(&mut archive, &script, &mut ui) {
        ui.print(&format!("Error: {:#}", err));
        return Err(err);
    }

    Ok(())
}

fn main() {
    if let Err(err) = run() {
        eprintln!("{:#}", err);
        process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_long_and_braced_vars_first() {
        let mut vars = HashMap::new();
        vars.insert("SLOT".to_string(), "_a".to_string());
        vars.insert("SLOT_OTHER".to_string(), "_b".to_string());
        assert_eq!(
            expand_vars("/dev/block/mapper/system${SLOT} $SLOT_OTHER", &vars),
            "/dev/block/mapper/system_a _b"
        );
    }
}
