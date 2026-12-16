use anyhow::{bail, Context, Result};
use regex::Regex;
use serde::Deserialize;
use std::collections::{HashSet, VecDeque};
use std::time::Duration;
use url::Url;

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

#[derive(Debug, Clone)]
pub struct FrboxFile {
    pub name: String,
    pub size: u64,
    pub download_url: String,
    pub origin: String,
}

#[derive(Deserialize)]
struct ShareTokenResp {
    share_token: Option<String>,
}

#[derive(Deserialize)]
struct FileListResp {
    #[serde(default)]
    items: Vec<PdsItem>,
    #[serde(default)]
    next_marker: String,
}

#[derive(Deserialize)]
struct PdsItem {
    #[serde(default)]
    file_id: String,
    #[serde(default)]
    name: String,
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    download_url: Option<String>,
}

pub fn is_frbox_url(raw_url: &str) -> bool {
    if let Ok(u) = Url::parse(raw_url) {
        let host = u.host_str().unwrap_or("").to_ascii_lowercase();
        return host.contains("frbox.transsion.com") || u.path().contains("/disk/s/");
    }
    false
}

pub fn resolve_frbox(raw_url: &str) -> Result<FrboxFile> {
    let parsed = Url::parse(raw_url).context("parse FRBox URL")?;
    let re_share = Regex::new(r"/disk/s/([a-zA-Z0-9_-]+)")?;
    let share_id = re_share
        .captures(parsed.path())
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .ok_or_else(|| anyhow::anyhow!("Could not extract share_id from URL: {}", raw_url))?;

    let mut share_pwd = String::new();
    for (k, v) in parsed.query_pairs() {
        if k == "pwd" || k == "password" {
            share_pwd = v.into_owned();
            break;
        }
    }

    let origin = format!(
        "{}://{}",
        parsed.scheme(),
        parsed.host_str().unwrap_or("frbox.transsion.com")
    );

    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(20))
        .timeout_read(Duration::from_secs(25))
        .build();

    let mut api_ep: Option<String> = None;
    if let Ok(resp) = agent.get(raw_url).set("User-Agent", UA).call() {
        if let Ok(html) = resp.into_string() {
            api_ep = parse_pds_endpoint_from_html(&html);
        }
    }

    let api_ep = api_ep
        .or_else(|| {
            if parsed
                .host_str()
                .unwrap_or("")
                .to_ascii_lowercase()
                .contains("frbox.transsion.com")
            {
                Some("https://fra315.api.aliyunpds.com".to_string())
            } else {
                None
            }
        })
        .ok_or_else(|| anyhow::anyhow!("Failed to resolve Alibaba PDS API endpoint"))?;

    let pds_post = |path: &str, body: serde_json::Value, token: Option<&str>| -> Result<serde_json::Value> {
        let mut req = agent
            .post(&format!("{}{}", api_ep.trim_end_matches('/'), path))
            .set("User-Agent", UA)
            .set("Content-Type", "application/json")
            .set("Origin", &origin)
            .set("Referer", &format!("{}/", origin));
        if let Some(t) = token {
            req = req.set("x-share-token", t);
        }
        let resp = req
            .send_json(body)
            .with_context(|| format!("PDS API POST {}", path))?;
        Ok(resp.into_json()?)
    };

    let tok_val = pds_post(
        "/v2/share_link/get_share_token",
        serde_json::json!({ "share_id": share_id, "share_pwd": share_pwd }),
        None,
    )?;
    let tok_resp: ShareTokenResp = serde_json::from_value(tok_val)?;
    let share_token = tok_resp
        .share_token
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("FRBox get_share_token failed (wrong password or expired)"))?;

    let mut queue = VecDeque::from(["root".to_string()]);
    let mut visited = HashSet::new();
    let mut files: Vec<PdsItem> = Vec::new();

    while let Some(parent_id) = queue.pop_front() {
        if visited.len() >= 50 || !visited.insert(parent_id.clone()) {
            continue;
        }
        let mut marker = String::new();
        loop {
            let mut body = serde_json::json!({
                "share_id": share_id,
                "parent_file_id": parent_id,
                "limit": 100
            });
            if !marker.is_empty() {
                body["marker"] = serde_json::Value::String(marker.clone());
            }
            let list_val = pds_post("/v2/file/list", body, Some(&share_token))?;
            let list_resp: FileListResp = serde_json::from_value(list_val)?;
            for item in list_resp.items {
                if item.kind == "folder" && !item.file_id.is_empty() {
                    queue.push_back(item.file_id);
                } else if item.kind == "file" && item.download_url.is_some() {
                    files.push(item);
                }
            }
            if list_resp.next_marker.is_empty() {
                break;
            }
            marker = list_resp.next_marker;
        }
    }

    if files.is_empty() {
        bail!("No downloadable files found in FRBox share {}", share_id);
    }

    let archive_exts = [".zip", ".7z", ".rar", ".tar", ".gz", ".tgz", ".xz", ".zst"];
    let archives: Vec<&PdsItem> = files
        .iter()
        .filter(|f| {
            let lo = f.name.to_ascii_lowercase();
            archive_exts.iter().any(|ext| lo.ends_with(ext))
        })
        .collect();

    let candidates: Vec<&PdsItem> = if archives.is_empty() {
        files.iter().collect()
    } else {
        archives
    };

    let best = candidates
        .into_iter()
        .max_by_key(|f| f.size.unwrap_or(0))
        .unwrap();

    let mut dl_url = best.download_url.clone().unwrap();

    // Resolve single-hop 302 redirect so aria2c connects directly to CDN
    let no_redir = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(Duration::from_secs(20))
        .build();
    if let Ok(resp) = no_redir
        .get(&dl_url)
        .set("User-Agent", UA)
        .set("Referer", &format!("{}/", origin))
        .call()
    {
        if (300..400).contains(&resp.status()) {
            if let Some(loc) = resp.header("location") {
                dl_url = loc.to_string();
            }
        }
    }

    Ok(FrboxFile {
        name: best.name.clone(),
        size: best.size.unwrap_or(0),
        download_url: dl_url,
        origin,
    })
}

fn parse_pds_endpoint_from_html(html: &str) -> Option<String> {
    let re = Regex::new(r#"PDS_CONFIG=JSON\.parse\(decodeURIComponent\("([^"]+)"\)\)"#).ok()?;
    let encoded = re.captures(html)?.get(1)?.as_str();
    let decoded = percent_decode(encoded);
    let val: serde_json::Value = serde_json::from_str(&decoded).ok()?;
    if let Some(ep) = val.get("api_endpoint").and_then(|v| v.as_str()) {
        if !ep.is_empty() {
            return Some(ep.to_string());
        }
    }
    let dom = val.get("domain_id").and_then(|v| v.as_str())?;
    if !dom.is_empty() {
        return Some(format!("https://{}.api.aliyunpds.com", dom));
    }
    None
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_frbox_urls() {
        assert!(is_frbox_url("https://frbox.transsion.com/disk/s/4za2hncsy83?pwd=urJ66A"));
        assert!(!is_frbox_url("https://gofile.io/d/abc123"));
    }

    #[test]
    fn parses_pds_config_domain_id() {
        let html = r#"<script>var PDS_CONFIG=JSON.parse(decodeURIComponent("%7B%22domain_id%22%3A%22fra315%22%7D"));</script>"#;
        assert_eq!(
            parse_pds_endpoint_from_html(html).as_deref(),
            Some("https://fra315.api.aliyunpds.com")
        );
    }
}
