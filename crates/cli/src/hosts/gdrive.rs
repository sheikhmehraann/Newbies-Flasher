use crate::http::{self, DownloadTarget};
use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use url::Url;

pub fn matches(raw: &str) -> bool {
    raw.contains("drive.google.com")
        || raw.contains("docs.google.com/uc")
        || raw.contains("drive.usercontent.google.com")
}

pub fn extract_file_id(raw: &str) -> Result<String> {
    let re = Regex::new(r"(?:/file/d/|/d/|id=)([A-Za-z0-9_-]{10,})")?;
    re.captures(raw)
        .map(|c| c[1].to_string())
        .ok_or_else(|| anyhow!("could not extract Google Drive file id from {}", raw))
}

fn collect_cookies(resp: &ureq::Response) -> String {
    resp.all("set-cookie")
        .into_iter()
        .filter_map(|c| c.split(';').next().map(|nv| nv.trim().to_string()))
        .collect::<Vec<_>>()
        .join("; ")
}

pub fn parse_confirm_form(html: &str, base_url: &str) -> Option<String> {
    let form_re = Regex::new(r#"(?is)<form[^>]*id="download-form"[^>]*action="([^"]+)"[^>]*>(.*?)</form>"#).ok()?;
    let cap = form_re.captures(html)?;
    let action = cap[1].replace("&amp;", "&");
    let body = &cap[2];

    let mut parsed = Url::parse(&action)
        .or_else(|_| Url::parse(base_url)?.join(&action))
        .ok()?;
    let input_re = Regex::new(r#"(?is)<input[^>]*name="([^"]+)"[^>]*value="([^"]*)""#).ok()?;
    {
        let mut qp = parsed.query_pairs_mut();
        for icap in input_re.captures_iter(body) {
            qp.append_pair(&icap[1], &icap[2]);
        }
    }
    Some(parsed.to_string())
}

pub fn resolve(raw_url: &str) -> Result<DownloadTarget> {
    let id = extract_file_id(raw_url)?;
    let initial = format!(
        "https://drive.usercontent.google.com/download?id={}&export=download&confirm=t",
        id
    );
    let agent = http::build_agent(20, 60);
    let probe = agent
        .get(&initial)
        .set("User-Agent", http::DEFAULT_UA)
        .set("Range", "bytes=0-0")
        .call()
        .context("Google Drive probe failed")?;

    let ct = probe
        .header("Content-Type")
        .unwrap_or("")
        .to_ascii_lowercase();
    let cookies = collect_cookies(&probe);
    let probe_url = probe.get_url().to_string();

    if !ct.contains("text/html") {
        let fname = probe
            .header("Content-Disposition")
            .and_then(http::parse_content_disposition);
        let mut headers = Vec::new();
        if !cookies.is_empty() {
            headers.push(("Cookie".to_string(), cookies));
        }
        return Ok(DownloadTarget {
            url: probe_url,
            filename: fname,
            headers,
            user_agent: None,
        });
    }

    let html = probe.into_string()?;
    if let Some(confirmed) = parse_confirm_form(&html, &probe_url) {
        let mut headers = Vec::new();
        if !cookies.is_empty() {
            headers.push(("Cookie".to_string(), cookies));
        }
        return Ok(DownloadTarget {
            url: confirmed,
            filename: None,
            headers,
            user_agent: None,
        });
    }

    bail!("Google Drive link requires sign-in or quota is exceeded for id {}", id);
}
