use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Cursor, Read, Write};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

const WT_URL: &str = "https://gofile.io/js/wt.obf.js";
const API_BASE: &str = "https://api.gofile.io";
pub const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct GofileResolved {
    pub token: String,
    pub link: String,
    pub name: String,
    pub size: u64,
    pub ua: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct GofileUploadResult {
    pub download_url: String,
    pub file_name: String,
    pub file_size: u64,
    pub file_md5: String,
}

#[derive(Deserialize)]
struct ApiResponse<T> {
    status: String,
    data: Option<T>,
}

#[derive(Deserialize)]
struct AccountData {
    token: String,
}

#[derive(Deserialize)]
struct ServersData {
    #[serde(default)]
    servers: Vec<ServerEntry>,
}

#[derive(Deserialize)]
struct ServerEntry {
    name: String,
    #[serde(default)]
    zone: String,
}

#[derive(Deserialize)]
struct UploadData {
    #[serde(rename = "downloadPage")]
    download_page: Option<String>,
    name: Option<String>,
    md5: Option<String>,
}

fn http_agent(timeout_secs: u64) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(timeout_secs))
        .timeout_write(Duration::from_secs(timeout_secs))
        .build()
}

pub fn extract_content_id(link: &str) -> Result<String> {
    let re = Regex::new(r"gofile\.io/(?:d/|\?c=)([a-zA-Z0-9_-]+)")?;
    re.captures(link)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .ok_or_else(|| anyhow::anyhow!("Invalid Gofile link: {}", link))
}

pub fn create_guest_token() -> Result<String> {
    let agent = http_agent(20);
    let mut last_err = None;
    for attempt in 1..=3u64 {
        let res = agent
            .post(&format!("{}/accounts", API_BASE))
            .set("User-Agent", USER_AGENT)
            .set("Content-Type", "application/json")
            .send_string("{}");
        match res {
            Ok(resp) => {
                let parsed: ApiResponse<AccountData> = resp.into_json()?;
                if parsed.status == "ok" {
                    if let Some(d) = parsed.data {
                        return Ok(d.token);
                    }
                }
                last_err = Some(anyhow::anyhow!("unexpected status {}", parsed.status));
            }
            Err(e) => {
                last_err = Some(e.into());
                std::thread::sleep(Duration::from_millis(750 * attempt));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("Failed to create Gofile guest account")))
}

fn fetch_wt_js(force_refresh: bool) -> Result<String> {
    let cache = std::env::temp_dir().join("gofile_wt_obf.js");
    if !force_refresh {
        if let Ok(meta) = fs::metadata(&cache) {
            if let Ok(modified) = meta.modified() {
                if modified.elapsed().unwrap_or(Duration::MAX) < Duration::from_secs(14400) {
                    if let Ok(text) = fs::read_to_string(&cache) {
                        return Ok(text);
                    }
                }
            }
        }
    }
    let agent = http_agent(15);
    let content = agent
        .get(WT_URL)
        .set("User-Agent", USER_AGENT)
        .call()
        .context("fetch gofile wt.obf.js")?
        .into_string()?;
    let _ = fs::write(&cache, &content);
    Ok(content)
}

fn generate_wt(account_token: &str, force_refresh: bool) -> Result<String> {
    let js_source = fetch_wt_js(force_refresh)?;
    let wrapper = format!(
        r#"
var window = (typeof globalThis !== 'undefined') ? globalThis : this;
var globalThis = window;
var navigator = {{
    userAgent: {ua},
    language: 'en-US',
    languages: ['en-US', 'en'],
    platform: 'Win32'
}};
var document = {{ referrer: '', cookie: '', title: 'Gofile' }};
var location = {{ href: 'https://gofile.io', hostname: 'gofile.io', origin: 'https://gofile.io', pathname: '/', search: '', protocol: 'https:' }};

{js}

var generate = globalThis.generateWT || window.generateWT || (typeof generateWT !== 'undefined' ? generateWT : null);
if (typeof generate !== 'function') process.exit(1);
process.stdout.write(String(generate({tok})).trim());
"#,
        ua = serde_json::to_string(USER_AGENT)?,
        js = js_source,
        tok = serde_json::to_string(account_token)?,
    );

    let mut tmp = tempfile::Builder::new().suffix(".js").tempfile()?;
    tmp.write_all(wrapper.as_bytes())?;
    tmp.flush()?;

    let out = Command::new("node")
        .arg(tmp.path())
        .output()
        .context("Node.js is required to compute Gofile X-Website-Token")?;
    let wt = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() && wt.len() == 64 {
        return Ok(wt);
    }
    if !force_refresh {
        return generate_wt(account_token, true);
    }
    bail!("Failed to generate Gofile X-Website-Token")
}

fn collect_files(cid: &str, token: &str) -> Result<Vec<(String, u64, String)>> {
    let agent = http_agent(20);
    let mut files = Vec::new();
    let mut page = 1u32;

    loop {
        let mut data: Option<serde_json::Value> = None;
        for attempt in 1..=3u64 {
            let wt = generate_wt(token, attempt > 1)?;
            let url = format!(
                "{}/contents/{}?page={}&pageSize=100&sortField=createTime&sortDirection=-1",
                API_BASE, cid, page
            );
            let res = agent
                .get(&url)
                .set("User-Agent", USER_AGENT)
                .set("Authorization", &format!("Bearer {}", token))
                .set("X-Website-Token", &wt)
                .set("X-BL", "en-US")
                .set("Origin", "https://gofile.io")
                .set("Referer", &format!("https://gofile.io/d/{}", cid))
                .call();
            match res {
                Ok(resp) => {
                    data = Some(resp.into_json()?);
                    break;
                }
                Err(ureq::Error::Status(code, resp)) => {
                    let body = resp.into_string().unwrap_or_default();
                    if attempt < 3 && (matches!(code, 401 | 429 | 500 | 502 | 503 | 504) || body.contains("error-notPremium")) {
                        std::thread::sleep(Duration::from_millis(750 * attempt));
                        continue;
                    }
                    bail!("Gofile API HTTP {}: {}", code, body);
                }
                Err(e) => {
                    if attempt < 3 {
                        std::thread::sleep(Duration::from_millis(750 * attempt));
                        continue;
                    }
                    return Err(e.into());
                }
            }
        }

        let val = data.ok_or_else(|| anyhow::anyhow!("Empty Gofile API response"))?;
        let payload = val.get("data").cloned().unwrap_or(serde_json::Value::Null);
        if payload.get("type").and_then(|v| v.as_str()) == Some("file") {
            let name = payload.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let size = payload.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
            let link = payload.get("link").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if !link.is_empty() {
                files.push((name, size, link));
            }
            break;
        }

        if let Some(children) = payload.get("children").and_then(|v| v.as_object()) {
            for (child_id, child) in children {
                match child.get("type").and_then(|v| v.as_str()) {
                    Some("file") => {
                        if let Some(link) = child.get("link").and_then(|v| v.as_str()) {
                            let name = child.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                            let size = child.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
                            files.push((name, size, link.to_string()));
                        }
                    }
                    Some("folder") => {
                        let code = child
                            .get("code")
                            .and_then(|v| v.as_str())
                            .unwrap_or(child_id.as_str());
                        files.extend(collect_files(code, token)?);
                    }
                    _ => {}
                }
            }
        }

        let has_next = val
            .get("metadata")
            .and_then(|m| m.get("hasNextPage"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !has_next {
            break;
        }
        page += 1;
    }

    Ok(files)
}

pub fn resolve_link(link: &str, env_token: Option<&str>) -> Result<GofileResolved> {
    let cid = extract_content_id(link)?;
    let token = match env_token.map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => t.to_string(),
        None => create_guest_token()?,
    };
    let files = collect_files(&cid, &token)?;
    let (name, size, dl_link) = files
        .into_iter()
        .max_by_key(|(_, sz, _)| *sz)
        .ok_or_else(|| anyhow::anyhow!("No downloadable files in Gofile folder {}", cid))?;

    Ok(GofileResolved {
        token,
        link: dl_link,
        name,
        size,
        ua: USER_AGENT.to_string(),
    })
}

fn probe_server(name: &str) -> (String, f64) {
    let url = format!("https://{}.gofile.io/", name);
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(3))
        .timeout_read(Duration::from_secs(3))
        .build();
    let t0 = Instant::now();
    match agent.head(&url).set("User-Agent", USER_AGENT).call() {
        Ok(_) | Err(ureq::Error::Status(_, _)) => {
            let first = t0.elapsed().as_secs_f64() * 1000.0;
            let t1 = Instant::now();
            match agent.head(&url).set("User-Agent", USER_AGENT).call() {
                Ok(_) | Err(ureq::Error::Status(_, _)) => {
                    (name.to_string(), t1.elapsed().as_secs_f64() * 1000.0)
                }
                Err(_) => (name.to_string(), first),
            }
        }
        Err(_) => (name.to_string(), 99_999.0),
    }
}

pub fn rank_servers(zone: &str) -> Vec<String> {
    let agent = http_agent(10);
    let resp = match agent
        .get(&format!("{}/servers", API_BASE))
        .set("User-Agent", USER_AGENT)
        .call()
    {
        Ok(r) => r,
        Err(_) => return vec!["upload".to_string()],
    };
    let parsed: ApiResponse<ServersData> = match resp.into_json() {
        Ok(p) => p,
        Err(_) => return vec!["upload".to_string()],
    };
    let mut servers = parsed.data.map(|d| d.servers).unwrap_or_default();
    if zone != "auto" {
        let filtered: Vec<ServerEntry> = servers
            .iter()
            .filter(|s| s.zone.eq_ignore_ascii_case(zone))
            .map(|s| ServerEntry {
                name: s.name.clone(),
                zone: s.zone.clone(),
            })
            .collect();
        if !filtered.is_empty() {
            servers = filtered;
        }
    }
    let names: Vec<String> = servers
        .into_iter()
        .map(|s| s.name)
        .filter(|n| !n.is_empty())
        .collect();
    if names.is_empty() {
        return vec!["upload".to_string()];
    }

    let mut probed: Vec<(String, f64)> = names.par_iter().map(|n| probe_server(n)).collect();
    probed.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    let good: Vec<String> = probed
        .into_iter()
        .filter(|(_, ms)| *ms < 99_999.0)
        .map(|(n, _)| n)
        .collect();
    if good.is_empty() {
        names.into_iter().take(3).collect()
    } else {
        good
    }
}

struct MultipartFileBody {
    prefix: Cursor<Vec<u8>>,
    file: File,
    suffix: Cursor<Vec<u8>>,
    stage: u8,
}

impl Read for MultipartFileBody {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.stage {
                0 => {
                    let n = self.prefix.read(buf)?;
                    if n > 0 {
                        return Ok(n);
                    }
                    self.stage = 1;
                }
                1 => {
                    let n = self.file.read(buf)?;
                    if n > 0 {
                        return Ok(n);
                    }
                    self.stage = 2;
                }
                _ => return self.suffix.read(buf),
            }
        }
    }
}

fn build_multipart_body(
    file_path: &Path,
    file_name: &str,
    folder_id: Option<&str>,
) -> Result<(String, u64, MultipartFileBody)> {
    let boundary = "----NewbiesFlasherBoundary9f8a7b6c5d";
    let mut prefix = Vec::new();
    if let Some(fid) = folder_id.map(str::trim).filter(|s| !s.is_empty()) {
        write!(
            &mut prefix,
            "--{b}\r\nContent-Disposition: form-data; name=\"folderId\"\r\n\r\n{fid}\r\n",
            b = boundary,
            fid = fid
        )?;
    }
    let safe_name = file_name.replace('"', "_");
    write!(
        &mut prefix,
        "--{b}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: application/octet-stream\r\n\r\n",
        b = boundary,
        name = safe_name
    )?;
    let suffix = format!("\r\n--{}--\r\n", boundary).into_bytes();

    let file = File::open(file_path).with_context(|| format!("open {}", file_path.display()))?;
    let file_len = file.metadata()?.len();
    let total_len = prefix.len() as u64 + file_len + suffix.len() as u64;
    let content_type = format!("multipart/form-data; boundary={}", boundary);

    Ok((
        content_type,
        total_len,
        MultipartFileBody {
            prefix: Cursor::new(prefix),
            file,
            suffix: Cursor::new(suffix),
            stage: 0,
        },
    ))
}

pub fn upload_file(
    file_path: &Path,
    token: Option<&str>,
    folder_id: Option<&str>,
    zone: &str,
) -> Result<GofileUploadResult> {
    if !file_path.is_file() {
        bail!("File not found: {}", file_path.display());
    }
    let file_size = fs::metadata(file_path)?.len();
    let file_name = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("flashable.zip")
        .to_string();

    let mut endpoints: Vec<String> = Vec::new();
    for srv in rank_servers(zone).into_iter().take(3) {
        let ep = if srv == "upload" {
            "https://upload.gofile.io/uploadfile".to_string()
        } else {
            format!("https://{}.gofile.io/contents/uploadfile", srv)
        };
        if !endpoints.contains(&ep) {
            endpoints.push(ep);
        }
    }
    let fallback = "https://upload.gofile.io/uploadfile".to_string();
    if !endpoints.contains(&fallback) {
        endpoints.push(fallback);
    }

    let agent = http_agent(1800);
    let mut last_err = String::new();

    for ep in &endpoints {
        let t0 = Instant::now();
        println!(
            "[gofile] Uploading {} ({:.2} MiB) to {}...",
            file_name,
            file_size as f64 / (1024.0 * 1024.0),
            ep
        );
        let (content_type, total_len, body) = build_multipart_body(file_path, &file_name, folder_id)?;
        let mut req = agent
            .post(ep)
            .set("User-Agent", USER_AGENT)
            .set("Content-Type", &content_type)
            .set("Content-Length", &total_len.to_string());
        if let Some(tok) = token.map(str::trim).filter(|s| !s.is_empty()) {
            req = req.set("Authorization", &format!("Bearer {}", tok));
        }

        match req.send(body) {
            Ok(resp) => {
                let text = resp.into_string().unwrap_or_default();
                if let Ok(parsed) = serde_json::from_str::<ApiResponse<UploadData>>(&text) {
                    if parsed.status == "ok" {
                        if let Some(d) = parsed.data {
                            if let Some(dl_page) = d.download_page.filter(|s| !s.is_empty()) {
                                let elapsed = t0.elapsed().as_secs().max(1);
                                let speed = (file_size / (1024 * 1024)) / elapsed;
                                let out = GofileUploadResult {
                                    download_url: dl_page.clone(),
                                    file_name: d.name.unwrap_or_else(|| file_name.clone()),
                                    file_size,
                                    file_md5: d.md5.unwrap_or_default(),
                                };
                                println!(
                                    "[gofile] Upload successful in {}s (~{} MiB/s)!",
                                    elapsed, speed
                                );
                                println!("[gofile] Download Link: {}", out.download_url);
                                write_github_output(&out)?;
                                return Ok(out);
                            }
                        }
                    }
                }
                last_err = text;
                println!("[gofile] Upload rejected on {}, trying next server...", ep);
            }
            Err(e) => {
                last_err = e.to_string();
                println!("[gofile] Upload error on {}: {}, trying next server...", ep, last_err);
            }
        }
    }

    bail!("Gofile upload failed across all endpoints. Last error: {}", last_err)
}

fn write_github_output(res: &GofileUploadResult) -> Result<()> {
    if let Ok(out_path) = std::env::var("GITHUB_OUTPUT") {
        if !out_path.trim().is_empty() {
            let mut f = OpenOptions::new().create(true).append(true).open(out_path)?;
            writeln!(f, "download_url={}", res.download_url)?;
            writeln!(f, "file_name={}", res.file_name)?;
            writeln!(f, "file_size={}", res.file_size)?;
            writeln!(f, "file_md5={}", res.file_md5)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn extracts_gofile_content_ids() {
        assert_eq!(extract_content_id("https://gofile.io/d/aRqsaHNr").unwrap(), "aRqsaHNr");
        assert_eq!(extract_content_id("https://gofile.io/?c=Test123").unwrap(), "Test123");
        assert!(extract_content_id("https://example.com/file.zip").is_err());
    }

    #[test]
    fn multipart_stream_matches_declared_length() {
        let dir = tempdir().unwrap();
        let p = dir.path().join("sample.zip");
        fs::write(&p, b"HELLO_GOFILE_STREAM").unwrap();
        let (ct, len, mut body) = build_multipart_body(&p, "sample.zip", Some("folder42")).unwrap();
        assert!(ct.starts_with("multipart/form-data; boundary="));
        let mut all = Vec::new();
        body.read_to_end(&mut all).unwrap();
        assert_eq!(all.len() as u64, len);
        let s = String::from_utf8_lossy(&all);
        assert!(s.contains("folder42"));
        assert!(s.contains("HELLO_GOFILE_STREAM"));
    }
}
