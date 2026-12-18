use crate::http::{self, DownloadTarget};
use anyhow::{Context, Result, bail};
use base64::Engine as _;
use regex::Regex;

pub fn matches(raw: &str) -> bool {
    raw.contains("mediafire.com/file/")
        || raw.contains("mediafire.com/download/")
        || raw.contains("mediafire.com/?")
}

pub fn extract_direct_from_html(html: &str) -> Option<String> {
    if let Ok(re_scr) = Regex::new(r#"data-scrambled-url="([^"]+)""#)
        && let Some(cap) = re_scr.captures(html)
        && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&cap[1])
    {
        let url = String::from_utf8_lossy(&bytes).into_owned();
        if url.starts_with("http") {
            return Some(url);
        }
    }
    if let Ok(re) = Regex::new(r#"href="(https://download[0-9]*\.mediafire\.com/[^"]+)""#)
        && let Some(cap) = re.captures(html)
    {
        return Some(cap[1].to_string());
    }
    None
}

pub fn resolve(raw_url: &str) -> Result<DownloadTarget> {
    let agent = http::build_agent(15, 30);
    let html = agent
        .get(raw_url)
        .set("User-Agent", http::DEFAULT_UA)
        .call()
        .context("MediaFire page fetch failed")?
        .into_string()?;

    if let Some(direct) = extract_direct_from_html(&html) {
        let name = http::filename_from_url(&direct);
        return Ok(DownloadTarget {
            url: direct,
            filename: name,
            headers: vec![("Referer".to_string(), raw_url.to_string())],
            user_agent: None,
        });
    }

    bail!("failed to extract direct download URL from MediaFire page");
}
