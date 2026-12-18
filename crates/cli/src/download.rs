use crate::{hosts, http};
use anyhow::{Context, Result, bail};
use std::fs;
use std::path::Path;
use std::process::Command;

pub fn download_url(url: &str, out_path: &Path, connections: usize) -> Result<()> {
    let trimmed = url.trim();
    if trimmed.contains("mega.nz/") {
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let status = Command::new("megadl")
            .arg("--path")
            .arg(out_path)
            .arg(trimmed)
            .status()
            .context("mega.nz links require megadl installed")?;
        if !status.success() {
            bail!("megadl failed with {}", status);
        }
        return Ok(());
    }

    let target = hosts::resolve_url(trimmed)?;
    let report = http::download_to_path(&target, out_path, connections.clamp(1, 64), false)?;
    if let Some(sha) = &report.sha256 {
        println!("[download] SHA-256: {}", sha);
    }
    println!(
        "[download] Ready {} ({} bytes, {} in {:.2}s)",
        report.filename,
        report.bytes,
        report.path.display(),
        report.elapsed_secs
    );
    Ok(())
}
