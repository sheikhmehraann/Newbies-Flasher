use anyhow::{Context, Result, anyhow, bail};
use rayon::prelude::*;
use serde::Deserialize;
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

const UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

#[derive(Deserialize)]
struct ApiResp {
    status: String,
    data: Value,
}

pub struct UploadResult {
    pub download_page: String,
    pub server: String,
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(120))
        .build()
}

pub fn create_guest_token() -> Result<String> {
    let resp: ApiResp = agent()
        .post("https://api.gofile.io/accounts")
        .set("User-Agent", UA)
        .call()
        .context("Gofile guest token request failed")?
        .into_json()?;
    if resp.status != "ok" {
        bail!("Gofile account creation failed: {}", resp.status);
    }
    resp.data["token"]
        .as_str()
        .map(String::from)
        .ok_or_else(|| anyhow!("missing token in Gofile response"))
}

fn fetch_website_token() -> Result<String> {
    let js = agent()
        .get("https://gofile.io/dist/js/config.js")
        .set("User-Agent", UA)
        .call()
        .context("failed to fetch Gofile config.js")?
        .into_string()?;

    for line in js.lines() {
        if line.contains("wt") && line.contains('"') {
            if let Some(tok) = line.split('"').nth(1)
                && tok.len() >= 12
                && tok.chars().all(|c| c.is_ascii_alphanumeric())
            {
                return Ok(tok.to_string());
            }
        }
    }

    if let Ok(out) = Command::new("node")
        .args([
            "-e",
            "const fs=require('fs');const s=fs.readFileSync(0,'utf8');const m=s.match(/wt[\"']?\\s*[:=]\\s*[\"']([A-Za-z0-9]+)[\"']/);if(m)process.stdout.write(m[1]);",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut c| {
            if let Some(mut stdin) = c.stdin.take() {
                let _ = stdin.write_all(js.as_bytes());
            }
            c.wait_with_output()
        })
    {
        let tok = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !tok.is_empty() {
            return Ok(tok);
        }
    }

    Ok("4fd6sg89d7s6".to_string())
}

pub fn resolve_download(url: &str) -> Result<(String, String, String)> {
    let code = url
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("invalid Gofile URL"))?;
    let token = create_guest_token()?;
    let wt = fetch_website_token()?;

    let mut stack = vec![code.to_string()];
    let mut best: Option<(u64, String, String)> = None;

    while let Some(cid) = stack.pop() {
        let resp: ApiResp = agent()
            .get(&format!("https://api.gofile.io/contents/{}?wt={}", cid, wt))
            .set("User-Agent", UA)
            .set("Authorization", &format!("Bearer {}", token))
            .set("X-Website-Token", &wt)
            .call()
            .context("Gofile contents query failed")?
            .into_json()?;
        if resp.status != "ok" {
            bail!("Gofile contents error: {}", resp.status);
        }
        if let Some(children) = resp.data["children"].as_object() {
            for (_, child) in children {
                let kind = child["type"].as_str().unwrap_or("");
                if kind == "folder" {
                    if let Some(id) = child["id"].as_str() {
                        stack.push(id.to_string());
                    }
                } else if kind == "file" {
                    let size = child["size"].as_u64().unwrap_or(0);
                    let link = child["link"].as_str().unwrap_or("").to_string();
                    let name = child["name"].as_str().unwrap_or("file.bin").to_string();
                    if !link.is_empty() && best.as_ref().is_none_or(|b| size > b.0) {
                        best = Some((size, link, name));
                    }
                }
            }
        }
    }

    let (_, link, name) = best.ok_or_else(|| anyhow!("no file found in Gofile link {}", url))?;
    Ok((link, name, token))
}

pub fn rank_servers(zone: &str, top_n: usize) -> Result<Vec<(String, u128)>> {
    let url = if zone.eq_ignore_ascii_case("auto") || zone.is_empty() {
        "https://api.gofile.io/servers".to_string()
    } else {
        format!("https://api.gofile.io/servers?zone={}", zone)
    };
    let resp: ApiResp = agent()
        .get(&url)
        .set("User-Agent", UA)
        .call()
        .context("Gofile server list request failed")?
        .into_json()?;
    if resp.status != "ok" {
        bail!("Gofile /servers returned {}", resp.status);
    }

    let mut names: Vec<String> = resp.data["servers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v["name"].as_str().map(String::from))
        .collect();
    if names.is_empty() {
        names = resp.data["serversAllZone"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v["name"].as_str().map(String::from))
            .collect();
    }
    if names.is_empty() {
        bail!("Gofile returned no upload servers");
    }

    let mut ranked: Vec<(String, u128)> = names
        .par_iter()
        .filter_map(|srv| {
            let probe = ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(3))
                .timeout_read(Duration::from_secs(3))
                .build();
            let t0 = Instant::now();
            let res = probe
                .get(&format!("https://{}.gofile.io/", srv))
                .set("User-Agent", UA)
                .call();
            match res {
                Ok(_) | Err(ureq::Error::Status(_, _)) => Some((srv.clone(), t0.elapsed().as_millis())),
                Err(_) => None,
            }
        })
        .collect();

    ranked.sort_by_key(|(_, ms)| *ms);
    if ranked.is_empty() {
        ranked.push((names[0].clone(), 9999));
    }
    ranked.truncate(top_n.max(1));
    Ok(ranked)
}

struct MultipartStream {
    prefix: io::Cursor<Vec<u8>>,
    file: File,
    suffix: io::Cursor<Vec<u8>>,
    stage: u8,
}

impl Read for MultipartStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let n = match self.stage {
                0 => self.prefix.read(buf)?,
                1 => self.file.read(buf)?,
                2 => self.suffix.read(buf)?,
                _ => return Ok(0),
            };
            if n > 0 {
                return Ok(n);
            }
            self.stage += 1;
        }
    }
}

pub fn upload_file(
    file_path: &Path,
    token: Option<&str>,
    folder_id: Option<&str>,
    zone: &str,
) -> Result<UploadResult> {
    let filename = file_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| anyhow!("invalid filename"))?;
    let file_size = file_path.metadata()?.len();
    let servers = rank_servers(zone, 4)?;
    let boundary = "----NFBoundary9f8e7d6c5b4a";

    let mut last_err = anyhow!("no Gofile server attempted");
    for (server, ms) in servers {
        println!("[upload] Trying {}.gofile.io ({} ms)...", server, ms);
        let mut prefix = Vec::new();
        if let Some(fid) = folder_id.filter(|s| !s.is_empty()) {
            write!(
                prefix,
                "--{b}\r\nContent-Disposition: form-data; name=\"folderId\"\r\n\r\n{fid}\r\n",
                b = boundary,
                fid = fid
            )?;
        }
        write!(
            prefix,
            "--{b}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{f}\"\r\nContent-Type: application/octet-stream\r\n\r\n",
            b = boundary,
            f = filename
        )?;
        let suffix = format!("\r\n--{}--\r\n", boundary).into_bytes();
        let total_len = prefix.len() as u64 + file_size + suffix.len() as u64;

        let stream = MultipartStream {
            prefix: io::Cursor::new(prefix),
            file: File::open(file_path)?,
            suffix: io::Cursor::new(suffix),
            stage: 0,
        };

        let upload_agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(15))
            .timeout_write(Duration::from_secs(3600))
            .timeout_read(Duration::from_secs(300))
            .build();
        let mut req = upload_agent
            .post(&format!("https://{}.gofile.io/contents/uploadfile", server))
            .set("User-Agent", UA)
            .set("Content-Type", &format!("multipart/form-data; boundary={}", boundary))
            .set("Content-Length", &total_len.to_string());
        if let Some(tok) = token.filter(|s| !s.is_empty()) {
            req = req.set("Authorization", &format!("Bearer {}", tok));
        }

        match req.send(stream) {
            Ok(resp) => {
                let parsed: ApiResp = resp.into_json().context("invalid Gofile upload JSON")?;
                if parsed.status == "ok" {
                    let page = parsed.data["downloadPage"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    if !page.is_empty() {
                        if let Ok(gh_out) = std::env::var("GITHUB_OUTPUT")
                            && let Ok(mut f) = OpenOptions::new().append(true).open(gh_out)
                        {
                            let _ = writeln!(f, "download_url={}", page);
                        }
                        return Ok(UploadResult {
                            download_page: page,
                            server,
                        });
                    }
                }
                last_err = anyhow!("server {} returned status {}", server, parsed.status);
            }
            Err(e) => {
                last_err = anyhow!("server {} upload error: {}", server, e);
            }
        }
    }

    Err(last_err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    #[test]
    fn multipart_stream_concatenates_all_parts() {
        let mut tmp = NamedTempFile::new().unwrap();
        tmp.write_all(b"PAYLOAD").unwrap();
        let mut s = MultipartStream {
            prefix: io::Cursor::new(b"PRE:".to_vec()),
            file: File::open(tmp.path()).unwrap(),
            suffix: io::Cursor::new(b":SUF".to_vec()),
            stage: 0,
        };
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        assert_eq!(out, "PRE:PAYLOAD:SUF");
    }
}
