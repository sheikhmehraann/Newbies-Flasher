use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use std::time::Duration;
use url::Url;

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

#[derive(Debug, Clone)]
pub struct ResolvedFile {
    pub name: String,
    pub size: u64,
    pub download_url: String,
    pub origin: String,
}

#[derive(Deserialize)]
struct ShareTokenResp {
    share_token: String,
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
    file_id: String,
    name: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    download_url: String,
}

#[derive(Deserialize)]
struct DownloadUrlResp {
    #[serde(default)]
    url: String,
}

pub fn is_frbox_url(raw: &str) -> bool {
    raw.contains("frbox.transsion.com") || raw.contains("/disk/s/")
}

pub fn parse_share_url(raw: &str) -> Result<(String, String, String)> {
    let parsed = Url::parse(raw).context("invalid FRBox URL")?;
    let share_id = parsed
        .path_segments()
        .and_then(|mut s| s.next_back())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("missing share id in FRBox URL"))?
        .to_string();
    let pwd = parsed
        .query_pairs()
        .find(|(k, _)| k == "pwd" || k == "password" || k == "share_pwd")
        .map(|(_, v)| v.to_string())
        .unwrap_or_default();
    let origin = format!(
        "{}://{}",
        parsed.scheme(),
        parsed.host_str().unwrap_or("frbox.transsion.com")
    );
    Ok((share_id, pwd, origin))
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            out.push(((hi << 4) | lo) as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn extract_api_endpoint(html: &str) -> Option<String> {
    if let Ok(re) = Regex::new(r#"PDS_CONFIG\s*=\s*JSON\.parse\(decodeURIComponent\("([^"]+)"\)\)"#)
        && let Some(cap) = re.captures(html)
    {
        let decoded = percent_decode(&cap[1]);
        if let Ok(cfg) = serde_json::from_str::<Value>(&decoded) {
            if let Some(ep) = cfg["api_endpoint"].as_str().filter(|s| !s.is_empty()) {
                return Some(ep.trim_end_matches('/').to_string());
            }
            if let Some(dom) = cfg["domain_id"].as_str().filter(|s| !s.is_empty()) {
                return Some(format!("https://{}.api.aliyunpds.com", dom));
            }
        }
    }
    if let Ok(re) = Regex::new(r#""api_endpoint"\s*:\s*"([^"]+)""#)
        && let Some(cap) = re.captures(html)
    {
        return Some(cap[1].trim_end_matches('/').to_string());
    }
    None
}

fn fetch_api_host(agent: &ureq::Agent, share_url: &str) -> String {
    if let Ok(resp) = agent.get(share_url).set("User-Agent", UA).call()
        && let Ok(html) = resp.into_string()
        && let Some(ep) = extract_api_endpoint(&html)
    {
        return ep;
    }
    "https://fra315.api.aliyunpds.com".to_string()
}

fn list_recursive(
    agent: &ureq::Agent,
    api_host: &str,
    origin: &str,
    share_id: &str,
    share_token: &str,
    parent_id: &str,
    out: &mut Vec<PdsItem>,
) -> Result<()> {
    let mut marker = String::new();
    let referer = format!("{}/", origin);
    loop {
        let mut body = serde_json::json!({
            "share_id": share_id,
            "parent_file_id": parent_id,
            "limit": 100,
        });
        if !marker.is_empty() {
            body["marker"] = Value::String(marker.clone());
        }
        let resp: FileListResp = agent
            .post(&format!("{}/v2/file/list", api_host))
            .set("User-Agent", UA)
            .set("Origin", origin)
            .set("Referer", &referer)
            .set("x-share-token", share_token)
            .send_json(body)
            .context("FRBox file list request failed")?
            .into_json()?;

        for item in resp.items {
            if item.kind == "folder" {
                let fid = item.file_id.clone();
                list_recursive(agent, api_host, origin, share_id, share_token, &fid, out)?;
            } else {
                out.push(item);
            }
        }
        if resp.next_marker.is_empty() {
            break;
        }
        marker = resp.next_marker;
    }
    Ok(())
}

fn resolve_redirect(url: &str, origin: &str) -> String {
    let no_redir = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(20))
        .build();
    let res = no_redir
        .get(url)
        .set("User-Agent", UA)
        .set("Referer", &format!("{}/", origin))
        .call();
    if let Ok(resp) = res
        && matches!(resp.status(), 301 | 302 | 303 | 307 | 308)
        && let Some(loc) = resp.header("Location")
        && !loc.is_empty()
    {
        return loc.to_string();
    }
    url.to_string()
}

pub fn resolve_largest_archive(share_url: &str) -> Result<ResolvedFile> {
    let (share_id, pwd, origin) = parse_share_url(share_url)?;
    let referer = format!("{}/", origin);
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(20))
        .timeout_read(Duration::from_secs(30))
        .build();
    let api_host = fetch_api_host(&agent, share_url);

    let token_resp: ShareTokenResp = agent
        .post(&format!("{}/v2/share_link/get_share_token", api_host))
        .set("User-Agent", UA)
        .set("Origin", &origin)
        .set("Referer", &referer)
        .send_json(serde_json::json!({
            "share_id": share_id,
            "share_pwd": pwd,
        }))
        .context("FRBox get_share_token failed")?
        .into_json()?;

    let mut files = Vec::new();
    list_recursive(
        &agent,
        &api_host,
        &origin,
        &share_id,
        &token_resp.share_token,
        "root",
        &mut files,
    )?;

    if files.is_empty() {
        bail!("FRBox share {} contains no files", share_id);
    }

    let archive_exts = [".zip", ".7z", ".rar", ".tar", ".tgz", ".zst", ".xz", ".gz", ".bin"];
    let best = files
        .iter()
        .filter(|f| {
            let lower = f.name.to_ascii_lowercase();
            archive_exts.iter().any(|e| lower.ends_with(e))
        })
        .max_by_key(|f| f.size)
        .or_else(|| files.iter().max_by_key(|f| f.size))
        .ok_or_else(|| anyhow!("no downloadable file in FRBox share"))?;

    let raw_dl = if !best.download_url.is_empty() {
        best.download_url.clone()
    } else {
        let dl: DownloadUrlResp = agent
            .post(&format!("{}/v2/file/get_share_link_download_url", api_host))
            .set("User-Agent", UA)
            .set("Origin", &origin)
            .set("Referer", &referer)
            .set("x-share-token", &token_resp.share_token)
            .send_json(serde_json::json!({
                "share_id": share_id,
                "file_id": best.file_id,
            }))
            .context("FRBox get_share_link_download_url failed")?
            .into_json()?;
        dl.url
    };

    if raw_dl.is_empty() {
        bail!("FRBox returned empty download URL for {}", best.name);
    }

    let final_dl = resolve_redirect(&raw_dl, &origin);
    Ok(ResolvedFile {
        name: best.name.clone(),
        size: best.size,
        download_url: final_dl,
        origin,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_share_id_and_password() {
        let (id, pwd, origin) =
            parse_share_url("https://frbox.transsion.com/disk/s/4za2hncsy83?pwd=urJ66A").unwrap();
        assert_eq!(id, "4za2hncsy83");
        assert_eq!(pwd, "urJ66A");
        assert_eq!(origin, "https://frbox.transsion.com");
    }

    #[test]
    fn decodes_percent_encoded_pds_config() {
        let html = r#"window.PDS_CONFIG=JSON.parse(decodeURIComponent("%7B%22api_endpoint%22%3A%22https%3A%2F%2Ffra315.api.aliyunpds.com%22%7D"));"#;
        assert_eq!(
            extract_api_endpoint(html).as_deref(),
            Some("https://fra315.api.aliyunpds.com")
        );
    }
}
