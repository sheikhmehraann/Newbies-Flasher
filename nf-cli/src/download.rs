use anyhow::{bail, Context, Result};
use regex::Regex;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use crate::{frbox, gofile};

const UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

pub fn download_url(raw_url: &str, dest: &Path) -> Result<()> {
    let url = raw_url.trim();
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let start = Instant::now();

    if frbox::is_frbox_url(url) {
        println!("[download] Detected Transsion FRBox / Aliyun PDS link...");
        let resolved = frbox::resolve_frbox(url)?;
        println!(
            "[download] FRBox file: {} ({:.2} MiB)",
            resolved.name,
            resolved.size as f64 / (1024.0 * 1024.0)
        );
        let referer = format!("{}/", resolved.origin);
        fetch_http(
            &resolved.download_url,
            dest,
            UA,
            &[("Referer", referer.as_str())],
        )?;
    } else if url.contains("gofile.io/d/") || url.contains("gofile.io/?c=") {
        println!("[download] Detected Gofile link...");
        let env_tok = std::env::var("GOFILE_TOKEN").ok();
        let gf = gofile::resolve_link(url, env_tok.as_deref())?;
        println!(
            "[download] Gofile file: {} ({:.2} MiB)",
            gf.name,
            gf.size as f64 / (1024.0 * 1024.0)
        );
        let cookie = format!("accountToken={}", gf.token);
        fetch_http(
            &gf.link,
            dest,
            &gf.ua,
            &[
                ("Cookie", cookie.as_str()),
                ("Referer", "https://gofile.io/"),
                ("Origin", "https://gofile.io"),
            ],
        )?;
    } else if url.contains("pixeldrain.com/u/") {
        let re = Regex::new(r"pixeldrain\.com/u/([^/?#]+)")?;
        let id = re
            .captures(url)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str())
            .ok_or_else(|| anyhow::anyhow!("Invalid Pixeldrain URL: {}", url))?;
        let direct = format!("https://pixeldrain.com/api/file/{}?download", id);
        println!("[download] Detected Pixeldrain link, using direct API...");
        fetch_http(&direct, dest, UA, &[])?;
    } else if url.contains("mediafire.com/file/") {
        println!("[download] Detected MediaFire link, resolving direct URL...");
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(15))
            .timeout_read(Duration::from_secs(20))
            .build();
        let html = agent.get(url).set("User-Agent", UA).call()?.into_string()?;
        let re = Regex::new(r#"https://download[0-9]+\.mediafire\.com/[^"' ]+"#)?;
        let direct = re
            .find(&html)
            .map(|m| m.as_str().to_string())
            .ok_or_else(|| anyhow::anyhow!("Failed to extract MediaFire direct link"))?;
        fetch_http(&direct, dest, UA, &[])?;
    } else if url.contains("dropbox.com/") {
        let direct = rewrite_dropbox_url(url);
        println!("[download] Detected Dropbox link...");
        fetch_http(&direct, dest, UA, &[])?;
    } else if url.contains("sourceforge.net/projects/") {
        println!("[download] Detected SourceForge link, resolving mirror...");
        let direct = resolve_final_url(url)?;
        fetch_http(&direct, dest, UA, &[])?;
    } else if url.contains("drive.google.com") || url.contains("drive.usercontent.google.com") {
        println!("[download] Detected Google Drive link...");
        download_gdrive(url, dest)?;
    } else if url.contains("mega.nz/") || url.contains("mega.co.nz/") {
        println!("[download] Detected Mega.nz link...");
        let status = Command::new("megadl")
            .args(["--path", &dest.to_string_lossy(), url])
            .status()
            .context("megadl is required for mega.nz links (install megatools)")?;
        if !status.success() {
            bail!("megadl failed with status {}", status);
        }
    } else {
        println!("[download] Downloading direct URL...");
        fetch_http(url, dest, UA, &[])?;
    }

    validate_downloaded_file(dest)?;

    let size = fs::metadata(dest)?.len();
    let elapsed = start.elapsed().as_secs().max(1);
    let speed = (size / (1024 * 1024)) / elapsed;
    println!(
        "[download] Complete: {:.2} MiB in {}s (~{} MiB/s)",
        size as f64 / (1024.0 * 1024.0),
        elapsed,
        speed
    );
    Ok(())
}

fn rewrite_dropbox_url(url: &str) -> String {
    if url.contains("dl=0") {
        url.replacen("dl=0", "dl=1", 1)
    } else if url.contains("dl=1") {
        url.to_string()
    } else if url.contains('?') {
        format!("{}&dl=1", url)
    } else {
        format!("{}?dl=1", url)
    }
}

fn resolve_final_url(url: &str) -> Result<String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(15))
        .build();
    let resp = agent.head(url).set("User-Agent", UA).call()?;
    Ok(resp.get_url().to_string())
}

fn download_gdrive(url: &str, dest: &Path) -> Result<()> {
    // Prefer gdown if available; otherwise use pure-Rust confirmation form bypass
    if let Ok(status) = Command::new("gdown")
        .args(["--fuzzy", url, "-O", &dest.to_string_lossy()])
        .status()
    {
        if status.success() && validate_downloaded_file(dest).is_ok() {
            return Ok(());
        }
    }
    let re = Regex::new(r"(?:file/d/|id=|d/)([a-zA-Z0-9_-]{25,})")?;
    let file_id = re
        .captures(url)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
        .ok_or_else(|| anyhow::anyhow!("Could not extract Google Drive file ID from {}", url))?;
    let direct = format!(
        "https://drive.usercontent.google.com/download?id={}&export=download&confirm=t",
        file_id
    );
    stream_ureq(&direct, dest, UA, &[])
}

fn fetch_http(url: &str, dest: &Path, ua: &str, headers: &[(&str, &str)]) -> Result<()> {
    // Fast path: 16-connection aria2c if installed on PATH
    if try_aria2c(url, dest, ua, headers)? {
        return Ok(());
    }
    println!("[download] Falling back to native Rust HTTP stream...");
    stream_ureq(url, dest, ua, headers)
}

fn try_aria2c(url: &str, dest: &Path, ua: &str, headers: &[(&str, &str)]) -> Result<bool> {
    let out_dir = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let out_file = dest
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow::anyhow!("Invalid output file path: {}", dest.display()))?;

    let mut cmd = Command::new("aria2c");
    cmd.args([
        "--console-log-level=warn",
        "--summary-interval=10",
        "-x",
        "16",
        "-s",
        "16",
        "-j",
        "16",
        "-k",
        "4M",
        "--min-split-size=4M",
        "--disk-cache=128M",
        "--file-allocation=none",
        "--stream-piece-selector=geom",
        "--disable-ipv6=true",
        "--http-accept-gzip=false",
        "--connect-timeout=20",
        "--timeout=60",
        "--max-tries=5",
        "--retry-wait=2",
        "--allow-overwrite=true",
        "--auto-file-renaming=false",
        "--check-certificate=true",
        "-U",
        ua,
    ]);
    for (k, v) in headers {
        cmd.arg(format!("--header={}: {}", k, v));
    }
    cmd.args(["-d", &out_dir.to_string_lossy(), "-o", out_file, url]);

    match cmd.status() {
        Ok(s) if s.success() => Ok(true),
        Ok(_) => {
            let _ = fs::remove_file(dest);
            Ok(false)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(_) => Ok(false),
    }
}

fn stream_ureq(url: &str, dest: &Path, ua: &str, headers: &[(&str, &str)]) -> Result<()> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(20))
        .timeout_read(Duration::from_secs(120))
        .build();

    let mut req = agent.get(url).set("User-Agent", ua);
    for (k, v) in headers {
        req = req.set(k, v);
    }
    let resp = req
        .call()
        .with_context(|| format!("HTTP GET failed for {}", url))?;
    let mut reader = resp.into_reader();
    let file = File::create(dest).with_context(|| format!("create {}", dest.display()))?;
    let mut writer = BufWriter::with_capacity(4 * 1024 * 1024, file);
    io::copy(&mut reader, &mut writer)?;
    writer.flush()?;
    Ok(())
}

pub fn validate_downloaded_file(path: &Path) -> Result<()> {
    let meta = fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
    let size = meta.len();
    if size == 0 {
        bail!("Downloaded file is empty: {}", path.display());
    }
    if size < 65_536 {
        let mut f = File::open(path)?;
        let mut head = [0u8; 512];
        let n = f.read(&mut head)?;
        let low = String::from_utf8_lossy(&head[..n]).to_ascii_lowercase();
        if low.contains("<!doctype html") || low.contains("<html") {
            bail!(
                "URL returned an HTML page instead of an archive ({} bytes)",
                size
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn rewrites_dropbox_urls() {
        assert_eq!(
            rewrite_dropbox_url("https://www.dropbox.com/s/abc/rom.zip?dl=0"),
            "https://www.dropbox.com/s/abc/rom.zip?dl=1"
        );
        assert_eq!(
            rewrite_dropbox_url("https://www.dropbox.com/s/abc/rom.zip"),
            "https://www.dropbox.com/s/abc/rom.zip?dl=1"
        );
        assert_eq!(
            rewrite_dropbox_url("https://www.dropbox.com/s/abc/rom.zip?rlkey=123"),
            "https://www.dropbox.com/s/abc/rom.zip?rlkey=123&dl=1"
        );
    }

    #[test]
    fn rejects_tiny_html_and_accepts_binary_archive() {
        let dir = tempdir().unwrap();
        let html = dir.path().join("bad.zip");
        fs::write(&html, b"<!DOCTYPE html><html><body>Error 403</body></html>").unwrap();
        assert!(validate_downloaded_file(&html).is_err());

        let good = dir.path().join("good.zip");
        fs::write(&good, b"PK\x03\x04\x14\x00\x00\x00").unwrap();
        assert!(validate_downloaded_file(&good).is_ok());
    }
}
