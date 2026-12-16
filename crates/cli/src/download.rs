use crate::{frbox, gofile};
use anyhow::{Context, Result, bail};
use regex::Regex;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

fn has_cmd(cmd: &str) -> bool {
    Command::new("which")
        .arg(cmd)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn verify_not_html(path: &Path) -> Result<()> {
    let mut f = File::open(path)?;
    let mut head = [0u8; 512];
    let n = f.read(&mut head)?;
    let sample = String::from_utf8_lossy(&head[..n]).to_ascii_lowercase();
    let trimmed = sample.trim_start();
    if trimmed.starts_with("<!doctype html") || trimmed.starts_with("<html") {
        let _ = fs::remove_file(path);
        bail!("downloaded file is an HTML error page instead of a binary archive");
    }
    Ok(())
}

fn fetch_with_aria2(url: &str, out_path: &Path, cookie: Option<&str>, referer: Option<&str>) -> Result<bool> {
    if !has_cmd("aria2c") {
        return Ok(false);
    }
    let dir = out_path.parent().unwrap_or_else(|| Path::new("."));
    let name = out_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("archive.bin");

    let mut cmd = Command::new("aria2c");
    cmd.args([
        "-x16",
        "-s16",
        "-j16",
        "-k4M",
        "--min-split-size=4M",
        "--file-allocation=none",
        "--disable-ipv6=true",
        "--allow-overwrite=true",
        "--auto-file-renaming=false",
        "--max-tries=5",
        "--retry-wait=3",
        "--summary-interval=10",
        "--user-agent",
        UA,
        "-d",
    ])
    .arg(dir)
    .args(["-o", name]);
    if let Some(c) = cookie {
        cmd.args(["--header", &format!("Cookie: {}", c)]);
    }
    if let Some(r) = referer {
        cmd.args(["--header", &format!("Referer: {}", r)]);
    }
    cmd.arg(url);

    let status = cmd.status().context("failed to spawn aria2c")?;
    Ok(status.success() && out_path.exists() && out_path.metadata()?.len() > 0)
}

fn fetch_streaming(url: &str, out_path: &Path, cookie: Option<&str>, referer: Option<&str>) -> Result<()> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(20))
        .timeout_read(Duration::from_secs(300))
        .build();
    let mut req = agent.get(url).set("User-Agent", UA);
    if let Some(c) = cookie {
        req = req.set("Cookie", c);
    }
    if let Some(r) = referer {
        req = req.set("Referer", r);
    }
    let resp = req
        .call()
        .with_context(|| format!("HTTP GET failed for {}", url))?;
    let mut reader = resp.into_reader();
    let mut out = File::create(out_path)?;
    io::copy(&mut reader, &mut out)?;
    out.flush()?;
    Ok(())
}

fn transform_host_url(raw: &str) -> Result<(String, Option<String>)> {
    if raw.contains("pixeldrain.com/u/") {
        let id = raw.rsplit('/').next().unwrap_or("");
        return Ok((format!("https://pixeldrain.com/api/file/{}?download", id), None));
    }
    if raw.contains("dropbox.com") {
        let direct = if raw.contains("dl=0") {
            raw.replace("dl=0", "dl=1")
        } else if raw.contains('?') {
            format!("{}&dl=1", raw)
        } else {
            format!("{}?dl=1", raw)
        };
        return Ok((direct, None));
    }
    if raw.contains("sourceforge.net/projects/") && !raw.ends_with("/download") {
        return Ok((format!("{}/download", raw.trim_end_matches('/')), None));
    }
    if raw.contains("mediafire.com/file/") {
        let html = ureq::get(raw).set("User-Agent", UA).call()?.into_string()?;
        let re = Regex::new(r#"href="(https://download[0-9]*\.mediafire\.com/[^"]+)""#)?;
        if let Some(cap) = re.captures(&html) {
            return Ok((cap[1].to_string(), None));
        }
        bail!("failed to extract direct MediaFire link");
    }
    if raw.contains("drive.google.com") {
        let re = Regex::new(r"(?:/d/|id=)([A-Za-z0-9_-]{10,})")?;
        if let Some(cap) = re.captures(raw) {
            let id = &cap[1];
            return Ok((
                format!(
                    "https://drive.usercontent.google.com/download?id={}&export=download&confirm=t",
                    id
                ),
                None,
            ));
        }
    }
    Ok((raw.to_string(), None))
}

pub fn download_url(raw_url: &str, out_path: &Path) -> Result<()> {
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    if raw_url.contains("mega.nz") {
        if !has_cmd("megadl") {
            bail!("megadl is required for mega.nz links");
        }
        let status = Command::new("megadl")
            .args(["--path"])
            .arg(out_path)
            .arg(raw_url)
            .status()?;
        if !status.success() {
            bail!("megadl failed");
        }
        return Ok(());
    }

    let (direct_url, cookie, referer) = if frbox::is_frbox_url(raw_url) {
        let resolved = frbox::resolve_largest_archive(raw_url)?;
        println!(
            "[download] FRBox resolved {} ({:.2} MiB)",
            resolved.name,
            resolved.size as f64 / (1024.0 * 1024.0)
        );
        (resolved.download_url, None, Some(format!("{}/", resolved.origin)))
    } else if raw_url.contains("gofile.io/d/") {
        let (link, name, token) = gofile::resolve_download(raw_url)?;
        println!("[download] Gofile resolved {}", name);
        (link, Some(format!("accountToken={}", token)), None)
    } else {
        let (u, c) = transform_host_url(raw_url)?;
        (u, c, None)
    };

    if !fetch_with_aria2(&direct_url, out_path, cookie.as_deref(), referer.as_deref())? {
        fetch_streaming(&direct_url, out_path, cookie.as_deref(), referer.as_deref())?;
    }
    verify_not_html(out_path)?;
    let size = out_path.metadata()?.len();
    println!(
        "[download] Saved {} ({:.2} MiB)",
        out_path.display(),
        size as f64 / (1024.0 * 1024.0)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_known_host_urls() {
        let (u, _) = transform_host_url("https://pixeldrain.com/u/abc123").unwrap();
        assert_eq!(u, "https://pixeldrain.com/api/file/abc123?download");
        let (u2, _) = transform_host_url("https://www.dropbox.com/s/x/rom.zip?dl=0").unwrap();
        assert_eq!(u2, "https://www.dropbox.com/s/x/rom.zip?dl=1");
    }
}
