use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde::Deserialize;
use url::Url;

const UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

#[derive(Debug, Clone)]
pub struct ResolvedFile {
    pub name: String,
    pub size: u64,
    pub download_url: String,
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
    raw.contains("frbox.transsion.com")
}

pub fn parse_share_url(raw: &str) -> Result<(String, String)> {
    let parsed = Url::parse(raw).context("invalid FRBox URL")?;
    let share_id = parsed
        .path_segments()
        .and_then(|mut s| s.next_back())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("missing share id in FRBox URL"))?
        .to_string();
    let pwd = parsed
        .query_pairs()
        .find(|(k, _)| k == "pwd" || k == "share_pwd")
        .map(|(_, v)| v.to_string())
        .unwrap_or_default();
    Ok((share_id, pwd))
}

fn fetch_api_host(agent: &ureq::Agent, share_url: &str) -> Result<String> {
    let html = agent
        .get(share_url)
        .set("User-Agent", UA)
        .call()
        .context("failed to load FRBox share page")?
        .into_string()?;
    let re = Regex::new(r#""api_endpoint"\s*:\s*"([^"]+)""#)?;
    if let Some(cap) = re.captures(&html) {
        return Ok(cap[1].trim_end_matches('/').to_string());
    }
    Ok("https://frbox.transsion.com".to_string())
}

fn list_recursive(
    agent: &ureq::Agent,
    api_host: &str,
    share_id: &str,
    share_token: &str,
    parent_id: &str,
    out: &mut Vec<PdsItem>,
) -> Result<()> {
    let mut marker = String::new();
    loop {
        let body = serde_json::json!({
            "share_id": share_id,
            "parent_file_id": parent_id,
            "limit": 100,
            "marker": marker,
            "order_by": "name",
            "order_direction": "ASC",
        });
        let resp: FileListResp = agent
            .post(&format!("{}/v2/file/list", api_host))
            .set("User-Agent", UA)
            .set("x-share-token", share_token)
            .send_json(body)
            .context("FRBox file list request failed")?
            .into_json()?;

        for item in resp.items {
            if item.kind == "folder" {
                let fid = item.file_id.clone();
                list_recursive(agent, api_host, share_id, share_token, &fid, out)?;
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

pub fn resolve_largest_archive(share_url: &str) -> Result<ResolvedFile> {
    let (share_id, pwd) = parse_share_url(share_url)?;
    let agent = ureq::AgentBuilder::new()
        .timeout_read(std::time::Duration::from_secs(30))
        .build();
    let api_host = fetch_api_host(&agent, share_url)?;

    let token_resp: ShareTokenResp = agent
        .post(&format!("{}/v2/share_link/get_share_token", api_host))
        .set("User-Agent", UA)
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
        .ok_or_else(|| anyhow!("no downloadable file found in FRBox share"))?;

    let dl_url = if !best.download_url.is_empty() {
        best.download_url.clone()
    } else {
        let dl: DownloadUrlResp = agent
            .post(&format!("{}/v2/file/get_share_link_download_url", api_host))
            .set("User-Agent", UA)
            .set("x-share-token", &token_resp.share_token)
            .send_json(serde_json::json!({
                "share_id": share_id,
                "file_id": best.file_id,
            }))
            .context("FRBox get_share_link_download_url failed")?
            .into_json()?;
        dl.url
    };

    if dl_url.is_empty() {
        bail!("FRBox returned empty download URL for {}", best.name);
    }

    Ok(ResolvedFile {
        name: best.name.clone(),
        size: best.size,
        download_url: dl_url,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_share_id_and_password() {
        let (id, pwd) =
            parse_share_url("https://frbox.transsion.com/disk/s/4za2hncsy83?pwd=urJ66A").unwrap();
        assert_eq!(id, "4za2hncsy83");
        assert_eq!(pwd, "urJ66A");
    }
}
