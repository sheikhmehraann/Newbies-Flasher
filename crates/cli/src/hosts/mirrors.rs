use crate::http::{self, DownloadTarget};
use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde::Deserialize;
use url::Url;

#[derive(Deserialize)]
struct PixelDrainList {
    files: Vec<PixelDrainFile>,
}

#[derive(Deserialize)]
struct PixelDrainFile {
    id: String,
    name: String,
    size: u64,
}

#[derive(Deserialize)]
struct ArchiveMeta {
    #[serde(default)]
    files: Vec<ArchiveFile>,
}

#[derive(Deserialize)]
struct ArchiveFile {
    name: String,
    #[serde(default)]
    size: String,
}

pub fn try_resolve(raw_url: &str) -> Result<Option<DownloadTarget>> {
    if raw_url.contains("pixeldrain.com/u/") {
        let id = raw_url
            .split('?')
            .next()
            .unwrap_or("")
            .rsplit('/')
            .next()
            .unwrap_or("");
        let agent = http::build_agent(15, 20);
        let name = agent
            .get(&format!("https://pixeldrain.com/api/file/{}/info", id))
            .set("User-Agent", http::DEFAULT_UA)
            .call()
            .ok()
            .and_then(|r| r.into_json::<serde_json::Value>().ok())
            .and_then(|v| v["name"].as_str().map(String::from));
        return Ok(Some(DownloadTarget {
            url: format!("https://pixeldrain.com/api/file/{}?download", id),
            filename: name,
            headers: Vec::new(),
            user_agent: None,
        }));
    }

    if raw_url.contains("pixeldrain.com/l/") {
        let id = raw_url
            .split('?')
            .next()
            .unwrap_or("")
            .rsplit('/')
            .next()
            .unwrap_or("");
        let list: PixelDrainList = http::build_agent(15, 20)
            .get(&format!("https://pixeldrain.com/api/list/{}", id))
            .set("User-Agent", http::DEFAULT_UA)
            .call()
            .context("PixelDrain list fetch failed")?
            .into_json()?;
        let best = list
            .files
            .into_iter()
            .max_by_key(|f| f.size)
            .ok_or_else(|| anyhow!("empty PixelDrain list"))?;
        return Ok(Some(DownloadTarget {
            url: format!("https://pixeldrain.com/api/file/{}?download", best.id),
            filename: Some(best.name),
            headers: Vec::new(),
            user_agent: None,
        }));
    }

    if raw_url.contains("dropbox.com") {
        let mut parsed = Url::parse(raw_url)?;
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .filter(|(k, _)| k != "dl")
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        {
            let mut qp = parsed.query_pairs_mut();
            qp.clear();
            for (k, v) in pairs {
                qp.append_pair(&k, &v);
            }
            qp.append_pair("dl", "1");
        }
        let name = http::filename_from_url(parsed.as_str());
        return Ok(Some(DownloadTarget {
            url: parsed.to_string(),
            filename: name,
            headers: Vec::new(),
            user_agent: None,
        }));
    }

    if raw_url.contains("1drv.ms/") || raw_url.contains("onedrive.live.com") {
        let mut parsed = Url::parse(raw_url)?;
        if !parsed.query_pairs().any(|(k, _)| k == "download") {
            parsed.query_pairs_mut().append_pair("download", "1");
        }
        return Ok(Some(DownloadTarget {
            url: parsed.to_string(),
            filename: None,
            headers: Vec::new(),
            user_agent: None,
        }));
    }

    if raw_url.contains("sourceforge.net/projects/") {
        let clean = raw_url.trim_end_matches('/');
        let dl = if clean.ends_with("/download") {
            clean.to_string()
        } else {
            format!("{}/download", clean)
        };
        let fname = http::filename_from_url(dl.strip_suffix("/download").unwrap_or(&dl));
        return Ok(Some(DownloadTarget {
            url: dl,
            filename: fname,
            headers: Vec::new(),
            user_agent: Some("Wget/1.21.4".to_string()),
        }));
    }

    if raw_url.contains("archive.org/details/") {
        let id = raw_url
            .split("/details/")
            .nth(1)
            .and_then(|s| s.split(['/', '?']).next())
            .unwrap_or("");
        if !id.is_empty() {
            let meta: ArchiveMeta = http::build_agent(15, 30)
                .get(&format!("https://archive.org/metadata/{}", id))
                .set("User-Agent", http::DEFAULT_UA)
                .call()
                .context("archive.org metadata failed")?
                .into_json()?;
            let exts = [".zip", ".7z", ".rar", ".tar", ".tgz", ".xz", ".zst", ".img", ".bin"];
            let best = meta
                .files
                .into_iter()
                .filter(|f| {
                    let l = f.name.to_ascii_lowercase();
                    exts.iter().any(|e| l.ends_with(e))
                })
                .max_by_key(|f| f.size.parse::<u64>().unwrap_or(0))
                .ok_or_else(|| anyhow!("no archive file found in archive.org item {}", id))?;
            let encoded = best.name.replace(' ', "%20");
            return Ok(Some(DownloadTarget {
                url: format!("https://archive.org/download/{}/{}", id, encoded),
                filename: http::filename_from_url(&best.name).or(Some(best.name)),
                headers: Vec::new(),
                user_agent: None,
            }));
        }
    }

    if raw_url.contains("androidfilehost.com/") {
        let parsed = Url::parse(raw_url)?;
        if let Some((_, fid)) = parsed.query_pairs().find(|(k, _)| k == "fid") {
            let resp = http::build_agent(15, 25)
                .post("https://androidfilehost.com/libs/otf/mirrors.otf.php")
                .set("User-Agent", http::DEFAULT_UA)
                .set("Referer", raw_url)
                .set("X-MOD-SBB-CSRF", "afh")
                .send_form(&[
                    ("submit", "submit"),
                    ("action", "getdownloadmirrors"),
                    ("fid", fid.as_ref()),
                ])
                .context("AndroidFileHost mirrors request failed")?;
            let val: serde_json::Value = resp.into_json()?;
            if let Some(mirror_url) = val["MIRRORS"]
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(|m| m["url"].as_str())
            {
                let name = http::filename_from_url(mirror_url);
                return Ok(Some(DownloadTarget {
                    url: mirror_url.to_string(),
                    filename: name,
                    headers: vec![("Referer".to_string(), raw_url.to_string())],
                    user_agent: None,
                }));
            }
            bail!("AndroidFileHost returned no mirrors for fid {}", fid);
        }
    }

    if raw_url.contains("buzzheavier.com/") {
        let clean = raw_url.split('#').next().unwrap_or(raw_url).trim_end_matches('/');
        let dl_endpoint = format!("{}/download", clean);
        let agent = ureq::AgentBuilder::new()
            .redirects(0)
            .timeout_connect(std::time::Duration::from_secs(15))
            .timeout_read(std::time::Duration::from_secs(20))
            .build();
        let resp = agent
            .get(&dl_endpoint)
            .set("User-Agent", http::DEFAULT_UA)
            .set("Referer", clean)
            .set("HX-Request", "true")
            .set("HX-Current-URL", clean)
            .call();
        if let Ok(r) = resp
            && let Some(redir) = r.header("Hx-Redirect").or_else(|| r.header("Location"))
        {
            let resolved = if redir.starts_with('/') {
                let base = Url::parse(clean)?;
                format!("{}://{}{}", base.scheme(), base.host_str().unwrap_or(""), redir)
            } else {
                redir.to_string()
            };
            return Ok(Some(DownloadTarget {
                url: resolved,
                filename: None,
                headers: vec![("Referer".to_string(), clean.to_string())],
                user_agent: None,
            }));
        }
    }

    if raw_url.contains("huggingface.co/") && raw_url.contains("/blob/") {
        let direct = raw_url.replace("/blob/", "/resolve/");
        return Ok(Some(DownloadTarget::direct(direct)));
    }

    if raw_url.contains("github.com/") && raw_url.contains("/blob/") {
        let re = Regex::new(r"^https://github\.com/([^/]+/[^/]+)/blob/(.+)$")?;
        if let Some(cap) = re.captures(raw_url) {
            return Ok(Some(DownloadTarget::direct(format!(
                "https://raw.githubusercontent.com/{}/{}",
                &cap[1], &cap[2]
            ))));
        }
    }

    Ok(None)
}
