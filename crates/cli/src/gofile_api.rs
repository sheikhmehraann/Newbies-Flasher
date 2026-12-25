use crate::http::DEFAULT_UA;
use anyhow::{Context, Result, anyhow, bail};
use rayon::prelude::*;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use url::Url;

const PUMP_BUF: usize = 4 * 1024 * 1024;
const SOCKET_BUF: i32 = 16 * 1024 * 1024;

#[derive(Deserialize)]
struct ApiResp {
    status: String,
    data: Value,
}

#[derive(Debug, Clone)]
pub struct UploadResult {
    pub download_page: String,
    pub server: String,
    pub bytes: u64,
    pub sha256: String,
    pub elapsed_secs: f64,
}

#[allow(deprecated)]
fn tls_config() -> Arc<ClientConfig> {
    static CFG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    Arc::clone(CFG.get_or_init(|| {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        Arc::new(
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .expect("valid TLS protocol versions")
                .with_root_certificates(roots)
                .with_no_client_auth(),
        )
    }))
}

fn api_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(120))
        .build()
}

pub fn create_guest_token() -> Result<String> {
    let resp: ApiResp = api_agent()
        .post("https://api.gofile.io/accounts")
        .set("User-Agent", DEFAULT_UA)
        .call()
        .context("GoFile guest token request failed")?
        .into_json()?;
    if resp.status != "ok" {
        bail!("GoFile account creation failed: {}", resp.status);
    }
    resp.data["token"]
        .as_str()
        .map(String::from)
        .ok_or_else(|| anyhow!("missing token in GoFile response"))
}

pub fn compute_website_token_at(token: &str, user_agent: &str, bucket: u64) -> String {
    let raw = format!("{}::::{}::{}::12af056dacea0b", user_agent, token, bucket);
    let digest = Sha256::digest(raw.as_bytes());
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{:02x}", b);
    }
    out
}

pub fn compute_website_token(token: &str, user_agent: &str) -> String {
    let bucket = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() / 14400)
        .unwrap_or(0);
    compute_website_token_at(token, user_agent, bucket)
}

pub fn rank_servers(zone: &str, top_n: usize) -> Result<Vec<(String, u128)>> {
    let url = if zone.eq_ignore_ascii_case("auto") || zone.is_empty() {
        "https://api.gofile.io/servers".to_string()
    } else {
        format!("https://api.gofile.io/servers?zone={}", zone)
    };
    let resp: ApiResp = api_agent()
        .get(&url)
        .set("User-Agent", DEFAULT_UA)
        .call()
        .context("GoFile /servers request failed")?
        .into_json()?;
    if resp.status != "ok" {
        bail!("GoFile /servers returned {}", resp.status);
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
        bail!("GoFile returned no upload servers");
    }

    let mut ranked: Vec<(String, u128)> = names
        .par_iter()
        .filter_map(|srv| {
            let probe = ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(3))
                .timeout_read(Duration::from_secs(3))
                .build();
            let base = format!("https://{}.gofile.io/", srv);
            match probe.get(&base).set("User-Agent", DEFAULT_UA).call() {
                Ok(_) | Err(ureq::Error::Status(_, _)) => {
                    let t0 = Instant::now();
                    let _ = probe.head(&base).set("User-Agent", DEFAULT_UA).call();
                    Some((srv.clone(), t0.elapsed().as_millis()))
                }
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

#[cfg(unix)]
fn tune_upload_socket(stream: &TcpStream) {
    use std::os::unix::io::AsRawFd;
    let fd = stream.as_raw_fd();
    let buf_sz: libc::c_int = SOCKET_BUF;
    unsafe {
        let _ = libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&raw const buf_sz).cast(),
            std::mem::size_of_val(&buf_sz) as libc::socklen_t,
        );
    }
}

#[cfg(not(unix))]
fn tune_upload_socket(_stream: &TcpStream) {}

fn connect_tuned(host: &str, port: u16) -> Result<TcpStream> {
    let mut last_err = io::Error::new(io::ErrorKind::AddrNotAvailable, "DNS returned no addresses");
    for addr in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, Duration::from_secs(15)) {
            Ok(s) => {
                let _ = s.set_nodelay(true);
                let _ = s.set_write_timeout(Some(Duration::from_secs(3600)));
                let _ = s.set_read_timeout(Some(Duration::from_secs(300)));
                tune_upload_socket(&s);
                return Ok(s);
            }
            Err(e) => last_err = e,
        }
    }
    Err(last_err.into())
}

fn pump_multipart_and_hash<W: Write>(
    writer: &mut W,
    headers_and_prefix: &[u8],
    file: File,
    file_size: u64,
    suffix: &[u8],
    progress: bool,
) -> Result<String> {
    writer.write_all(headers_and_prefix)?;

    let (tx, rx) = std::sync::mpsc::sync_channel::<io::Result<Vec<u8>>>(2);
    let hasher_handle = thread::spawn(move || -> Sha256 {
        let mut reader = BufReader::with_capacity(PUMP_BUF, file);
        let mut hasher = Sha256::new();
        loop {
            let mut buf = vec![0u8; PUMP_BUF];
            let mut filled = 0usize;
            while filled < buf.len() {
                match reader.read(&mut buf[filled..]) {
                    Ok(0) => break,
                    Ok(n) => filled += n,
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        return hasher;
                    }
                }
            }
            if filled == 0 {
                break;
            }
            buf.truncate(filled);
            hasher.update(&buf);
            if tx.send(Ok(buf)).is_err() {
                break;
            }
        }
        hasher
    });

    let mut sent = 0u64;
    let t0 = Instant::now();
    let mut last_log = Instant::now();

    for item in rx {
        let chunk = item?;
        writer.write_all(&chunk)?;
        sent += chunk.len() as u64;

        if progress && file_size >= 16 * 1024 * 1024 && last_log.elapsed() >= Duration::from_secs(5) {
            let pct = (sent as f64 / file_size as f64) * 100.0;
            let mbps = (sent as f64 / (1024.0 * 1024.0)) / t0.elapsed().as_secs_f64().max(0.001);
            println!(
                "[upload] {:.1}% ({:.1}/{:.1} MiB) at {:.1} MiB/s",
                pct,
                sent as f64 / (1024.0 * 1024.0),
                file_size as f64 / (1024.0 * 1024.0),
                mbps
            );
            last_log = Instant::now();
        }
    }

    let hasher = hasher_handle
        .join()
        .map_err(|_| anyhow!("upload reader thread panicked"))?;

    writer.write_all(suffix)?;
    writer.flush()?;

    let d = hasher.finalize();
    let mut sha = String::with_capacity(64);
    for b in d {
        use std::fmt::Write as _;
        let _ = write!(&mut sha, "{:02x}", b);
    }
    Ok(sha)
}

fn decode_chunked(raw: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < raw.len() {
        let Some(rel_end) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_line = std::str::from_utf8(&raw[pos..pos + rel_end])?.trim();
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(hex_part, 16)
            .with_context(|| format!("invalid chunked hex length '{}'", hex_part))?;
        pos += rel_end + 2;
        if size == 0 {
            break;
        }
        let end = (pos + size).min(raw.len());
        out.extend_from_slice(&raw[pos..end]);
        pos = end.saturating_add(2);
    }
    Ok(out)
}

fn read_http_json_response<R: Read>(reader: &mut R) -> Result<ApiResp> {
    let mut raw = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let hdr_end = loop {
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = reader.read(&mut tmp)?;
        if n == 0 {
            bail!("unexpected EOF reading upload HTTP response headers");
        }
        raw.extend_from_slice(&tmp[..n]);
        if raw.len() > 64 * 1024 {
            bail!("HTTP response headers too large");
        }
    };

    let hdr_str = String::from_utf8_lossy(&raw[..hdr_end]);
    let status_line = hdr_str.lines().next().unwrap_or("");
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if !(200..300).contains(&status_code) {
        bail!("upload endpoint returned HTTP {}", status_line.trim());
    }

    let mut content_len: Option<usize> = None;
    let mut is_chunked = false;
    for line in hdr_str.lines().skip(1) {
        let lower = line.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("content-length:") {
            content_len = v.trim().parse().ok();
        } else if lower.contains("transfer-encoding:") && lower.contains("chunked") {
            is_chunked = true;
        }
    }

    let mut body = raw[hdr_end..].to_vec();
    if let Some(len) = content_len {
        while body.len() < len {
            let n = reader.read(&mut tmp)?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&tmp[..n]);
        }
        body.truncate(len);
    } else {
        loop {
            match reader.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    body.extend_from_slice(&tmp[..n]);
                    if is_chunked && body.windows(5).any(|w| w == b"0\r\n\r\n") {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(e.into()),
            }
        }
    }

    let final_body = if is_chunked {
        decode_chunked(&body)?
    } else {
        body
    };
    serde_json::from_slice::<ApiResp>(&final_body).context("invalid GoFile upload JSON")
}

pub fn upload_to_endpoint(
    endpoint_url: &str,
    server_label: &str,
    file_path: &Path,
    token: Option<&str>,
    folder_id: Option<&str>,
) -> Result<UploadResult> {
    let parsed = Url::parse(endpoint_url).context("invalid upload endpoint URL")?;
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow!("missing host in upload endpoint"))?
        .to_string();
    let is_tls = parsed.scheme().eq_ignore_ascii_case("https");
    let port = parsed
        .port_or_known_default()
        .unwrap_or(if is_tls { 443 } else { 80 });
    let req_path = match parsed.query() {
        Some(q) => format!("{}?{}", parsed.path(), q),
        None => parsed.path().to_string(),
    };

    let filename = file_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| anyhow!("invalid filename for {}", file_path.display()))?;
    let file_size = file_path.metadata()?.len();
    let boundary = "----OTA2FlashBoundary8b9a7c6d";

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
    let content_len = prefix.len() as u64 + file_size + suffix.len() as u64;

    let mut req_head = Vec::with_capacity(512 + prefix.len());
    write!(req_head, "POST {} HTTP/1.1\r\n", req_path)?;
    write!(req_head, "Host: {}\r\n", host)?;
    write!(req_head, "User-Agent: {}\r\n", DEFAULT_UA)?;
    write!(
        req_head,
        "Content-Type: multipart/form-data; boundary={}\r\n",
        boundary
    )?;
    write!(req_head, "Content-Length: {}\r\n", content_len)?;
    if let Some(tok) = token.filter(|s| !s.is_empty()) {
        write!(req_head, "Authorization: Bearer {}\r\n", tok)?;
    }
    write!(req_head, "Connection: close\r\n\r\n")?;
    req_head.extend_from_slice(&prefix);

    let file = File::open(file_path)?;
    let tcp = connect_tuned(&host, port)?;
    let t0 = Instant::now();

    let (sha256, parsed_resp) = if is_tls {
        let server_name = ServerName::try_from(host.clone())
            .map_err(|_| anyhow!("invalid TLS host name {}", host))?;
        let mut conn = ClientConnection::new(tls_config(), server_name)?;
        conn.set_buffer_limit(Some(8 * 1024 * 1024));
        let mut tls = StreamOwned::new(conn, tcp);
        let sha = pump_multipart_and_hash(&mut tls, &req_head, file, file_size, &suffix, true)?;
        let resp = read_http_json_response(&mut tls)?;
        (sha, resp)
    } else {
        let mut stream = tcp;
        let sha =
            pump_multipart_and_hash(&mut stream, &req_head, file, file_size, &suffix, false)?;
        let resp = read_http_json_response(&mut stream)?;
        (sha, resp)
    };

    if parsed_resp.status != "ok" {
        bail!("upload failed with status {}", parsed_resp.status);
    }
    let download_page = parsed_resp.data["downloadPage"]
        .as_str()
        .unwrap_or("")
        .to_string();
    if download_page.is_empty() {
        bail!("upload succeeded but returned empty downloadPage");
    }

    Ok(UploadResult {
        download_page,
        server: server_label.to_string(),
        bytes: file_size,
        sha256,
        elapsed_secs: t0.elapsed().as_secs_f64(),
    })
}

pub fn upload_file(
    file_path: &Path,
    token: Option<&str>,
    folder_id: Option<&str>,
    zone: &str,
) -> Result<UploadResult> {
    let servers = rank_servers(zone, 6)?;
    let mut last_err = anyhow!("no GoFile server attempted");

    for (server, ms) in servers {
        println!("[upload] Trying {}.gofile.io (warm {} ms)...", server, ms);
        let endpoint = format!("https://{}.gofile.io/contents/uploadfile", server);
        match upload_to_endpoint(&endpoint, &server, file_path, token, folder_id) {
            Ok(res) => {
                let mbps = (res.bytes as f64 / (1024.0 * 1024.0)) / res.elapsed_secs.max(0.001);
                println!(
                    "[upload] Published {} ({:.2} MiB in {:.1}s, {:.1} MiB/s) -> {}",
                    file_path.display(),
                    res.bytes as f64 / (1024.0 * 1024.0),
                    res.elapsed_secs,
                    mbps,
                    res.download_page
                );
                if let Ok(gh_out) = std::env::var("GITHUB_OUTPUT")
                    && let Ok(mut f) = OpenOptions::new().append(true).open(gh_out)
                {
                    let fname = file_path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("flashable.zip");
                    let _ = writeln!(f, "download_url={}", res.download_page);
                    let _ = writeln!(f, "file_name={}", fname);
                    let _ = writeln!(f, "file_bytes={}", res.bytes);
                    let _ = writeln!(f, "sha256={}", res.sha256);
                }
                return Ok(res);
            }
            Err(e) => {
                println!("[upload] Server {} failed: {}", server, e);
                last_err = e;
            }
        }
    }

    Err(last_err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::net::TcpListener;
    use std::thread;
    use tempfile::NamedTempFile;

    #[test]
    fn streams_multipart_and_computes_sha256() {
        let mut tmp = NamedTempFile::new().unwrap();
        let data = b"FAST_STREAM_PAYLOAD_12345";
        tmp.write_all(data).unwrap();
        tmp.flush().unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = io::BufReader::new(stream.try_clone().unwrap());
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; content_len];
            reader.read_exact(&mut body).unwrap();
            assert!(body.windows(data.len()).any(|w| w == data));
            let resp = r#"{"status":"ok","data":{"downloadPage":"https://gofile.io/d/TEST123"}}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp.len(),
                resp
            )
            .unwrap();
        });

        let url = format!("http://{}/contents/uploadfile", addr);
        let res = upload_to_endpoint(&url, "local", tmp.path(), None, None).unwrap();
        srv.join().unwrap();

        assert_eq!(res.download_page, "https://gofile.io/d/TEST123");
        assert_eq!(res.bytes, data.len() as u64);
        assert_eq!(res.sha256.len(), 64);
    }
}
