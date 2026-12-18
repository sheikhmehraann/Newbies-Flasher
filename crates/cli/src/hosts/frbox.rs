use crate::http::{self, DownloadTarget};
use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use url::Url;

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

pub fn matches(raw: &str) -> bool {
    raw.contains("frbox.transsion.com") || raw.contains("/disk/s/")
}

fn parse_share_url(raw: &str) -> Result<(String, String, String)> {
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

pub fn extract_api_endpoint(html: &str) -> Option<String> {
    if let Ok(re) = Regex::new(r#"PDS_CONFIG\s*=\s*JSON\.parse\(decodeURIComponent\("([^"]+)"\)\)"#)
        && let Some(cap) = re.captures(html)
    {
        let decoded = http::percent_decode(&cap[1]);
        if let Ok(cfg) = serde_json::from_str::<Value>(&decoded) {
            if let Some(ep) = cfg["api_endpoint"]
                .as_str()
                .or_else(|| cfg["endpoints"]["api_endpoint"].as_str())
                .filter(|s| !s.is_empty())
            {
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
    if let Ok(resp) = agent.get(share_url).set("User-Agent", http::DEFAULT_UA).call()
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
            .set("User-Agent", http::DEFAULT_UA)
            .set("Origin", origin)
            .set("Referer", &referer)
            .set("x-share-token", share_token)
            .send_json(body)
            .context("FRBox file list failed")?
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
        .timeout_connect(std::time::Duration::from_secs(15))
        .timeout_read(std::time::Duration::from_secs(20))
        .build();
    let res = no_redir
        .get(url)
        .set("User-Agent", http::DEFAULT_UA)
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

pub fn resolve(raw_url: &str) -> Result<DownloadTarget> {
    let (share_id, pwd, origin) = parse_share_url(raw_url)?;
    let referer = format!("{}/", origin);
    let agent = http::build_agent(20, 30);
    let api_host = fetch_api_host(&agent, raw_url);

    let token_resp: ShareTokenResp = agent
        .post(&format!("{}/v2/share_link/get_share_token", api_host))
        .set("User-Agent", http::DEFAULT_UA)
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

    let exts = [".zip", ".7z", ".rar", ".tar", ".tgz", ".zst", ".xz", ".gz", ".bin", ".img"];
    let best = files
        .iter()
        .filter(|f| {
            let l = f.name.to_ascii_lowercase();
            exts.iter().any(|e| l.ends_with(e))
        })
        .max_by_key(|f| f.size)
        .or_else(|| files.iter().max_by_key(|f| f.size))
        .ok_or_else(|| anyhow!("no downloadable file in FRBox share"))?;

    let raw_dl = if !best.download_url.is_empty() {
        best.download_url.clone()
    } else {
        let dl: DownloadUrlResp = agent
            .post(&format!("{}/v2/file/get_share_link_download_url", api_host))
            .set("User-Agent", http::DEFAULT_UA)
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
        bail!("FRBox returned empty download URL");
    }

    let final_dl = resolve_redirect(&raw_dl, &origin);
    Ok(DownloadTarget {
        url: final_dl,
        filename: Some(best.name.clone()),
        headers: vec![("Referer".to_string(), referer)],
        user_agent: None,
    })
}
