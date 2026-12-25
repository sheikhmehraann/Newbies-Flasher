use crate::gofile_api;
use crate::http::{self, DownloadTarget};
use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
struct ApiResp {
    status: String,
    data: Value,
}

pub fn matches(raw: &str) -> bool {
    raw.contains("gofile.io/d/")
}

pub fn resolve(raw_url: &str) -> Result<DownloadTarget> {
    let code = raw_url
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("invalid GoFile URL"))?;

    let token = gofile_api::create_guest_token()?;
    let wt = gofile_api::compute_website_token(&token, http::DEFAULT_UA);
    let agent = http::build_agent(15, 30);

    let mut stack = vec![code.to_string()];
    let mut best: Option<(u64, String, String)> = None;

    while let Some(cid) = stack.pop() {
        let resp: ApiResp = agent
            .get(&format!("https://api.gofile.io/contents/{}", cid))
            .set("User-Agent", http::DEFAULT_UA)
            .set("Authorization", &format!("Bearer {}", token))
            .set("X-Website-Token", &wt)
            .call()
            .context("GoFile contents request failed")?
            .into_json()?;
        if resp.status != "ok" {
            bail!("GoFile contents error: {}", resp.status);
        }
        if resp.data["type"].as_str() == Some("file") {
            consider_file(&resp.data, &mut best, "ota.zip");
        }
        if let Some(children) = resp.data["children"].as_object() {
            for (_, child) in children {
                let kind = child["type"].as_str().unwrap_or("");
                if kind == "folder" {
                    if let Some(id) = child["id"].as_str() {
                        stack.push(id.to_string());
                    }
                } else if kind == "file" {
                    consider_file(child, &mut best, "ota.zip");
                }
            }
        }
    }

    let (_, link, name) = best.ok_or_else(|| anyhow!("no file found in GoFile share"))?;
    Ok(DownloadTarget {
        url: link,
        filename: Some(name),
        headers: vec![("Cookie".to_string(), format!("accountToken={}", token))],
        user_agent: None,
    })
}

fn consider_file(item: &Value, best: &mut Option<(u64, String, String)>, default_name: &str) {
    let size = item["size"].as_u64().unwrap_or(0);
    let link = item["link"].as_str().unwrap_or("").to_string();
    let name = item["name"].as_str().unwrap_or(default_name).to_string();
    if !link.is_empty() && best.as_ref().is_none_or(|b| size > b.0) {
        *best = Some((size, link, name));
    }
}
