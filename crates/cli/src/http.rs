use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub const DEFAULT_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const MIN_PARALLEL_SIZE: u64 = 4 * 1024 * 1024;
const CHUNK_SIZE: u64 = 4 * 1024 * 1024;
const STREAM_BUF: usize = 4 * 1024 * 1024;
const MAX_CHUNK_RETRIES: usize = 5;
const MAX_HEDGES: u8 = 2;

#[derive(Debug, Clone)]
pub struct DownloadTarget {
    pub url: String,
    pub filename: Option<String>,
    pub headers: Vec<(String, String)>,
    pub user_agent: Option<String>,
}

impl DownloadTarget {
    pub fn direct(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            filename: None,
            headers: Vec::new(),
            user_agent: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DownloadReport {
    pub path: PathBuf,
    pub filename: String,
    pub bytes: u64,
    pub sha256: Option<String>,
    pub elapsed_secs: f64,
}

#[derive(Debug, Default)]
struct ProbeInfo {
    final_url: String,
    total_size: Option<u64>,
    accept_ranges: bool,
    cd_filename: Option<String>,
    content_type: Option<String>,
}

pub fn build_agent(connect_secs: u64, read_secs: u64) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(connect_secs))
        .timeout_read(Duration::from_secs(read_secs))
        .build()
}

pub fn apply_headers(mut req: ureq::Request, target: &DownloadTarget) -> ureq::Request {
    let ua = target.user_agent.as_deref().unwrap_or(DEFAULT_UA);
    req = req.set("User-Agent", ua);
    for (k, v) in &target.headers {
        req = req.set(k, v);
    }
    req
}

pub fn sanitize_filename(raw: &str) -> String {
    let base = raw
        .trim()
        .trim_matches('"')
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("");

    let mut clean = String::with_capacity(base.len());
    for ch in base.chars() {
        if ch.is_ascii_control()
            || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        {
            clean.push('_');
        } else {
            clean.push(ch);
        }
    }
    let trimmed = clean.trim().trim_matches('.');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "firmware.zip".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn parse_content_disposition(header: &str) -> Option<String> {
    if let Ok(re_ext) = Regex::new(r"(?i)filename\*\s*=\s*(?:UTF-8'')?([^;\r\n]+)")
        && let Some(cap) = re_ext.captures(header)
    {
        let decoded = percent_decode(cap[1].trim().trim_matches('"'));
        if !decoded.is_empty() {
            return Some(sanitize_filename(&decoded));
        }
    }
    if let Ok(re) = Regex::new(r#"(?i)filename\s*=\s*"([^"]+)"|filename\s*=\s*([^;\r\n]+)"#)
        && let Some(cap) = re.captures(header)
    {
        let val = cap.get(1).or_else(|| cap.get(2))?.as_str();
        if !val.trim().is_empty() {
            return Some(sanitize_filename(val));
        }
    }
    None
}

pub fn percent_decode(input: &str) -> String {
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

pub fn filename_from_url(raw_url: &str) -> Option<String> {
    let parsed = url::Url::parse(raw_url).ok()?;
    let seg = parsed.path_segments()?.rfind(|s| !s.is_empty())?;
    let decoded = percent_decode(seg);
    let clean = sanitize_filename(&decoded);
    if clean == "firmware.zip" || clean == "download" {
        None
    } else {
        Some(clean)
    }
}

fn parse_content_range_total(header: &str) -> Option<u64> {
    let slash = header.rfind('/')?;
    let tail = header[slash + 1..].trim();
    if tail == "*" {
        None
    } else {
        tail.parse::<u64>().ok()
    }
}

fn probe_target(agent: &ureq::Agent, target: &DownloadTarget) -> ProbeInfo {
    let mut info = ProbeInfo {
        final_url: target.url.clone(),
        ..Default::default()
    };

    if let Ok(resp) = apply_headers(agent.head(&target.url), target).call() {
        info.final_url = resp.get_url().to_string();
        info.content_type = resp.header("Content-Type").map(String::from);
        info.cd_filename = resp
            .header("Content-Disposition")
            .and_then(parse_content_disposition);
        info.total_size = resp
            .header("Content-Length")
            .and_then(|v| v.trim().parse::<u64>().ok());
        info.accept_ranges = resp
            .header("Accept-Ranges")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("bytes"));
        if info.total_size.is_some() && info.accept_ranges {
            return info;
        }
    }

    if let Ok(resp) = apply_headers(agent.get(&target.url), target)
        .set("Range", "bytes=0-0")
        .call()
    {
        info.final_url = resp.get_url().to_string();
        if info.content_type.is_none() {
            info.content_type = resp.header("Content-Type").map(String::from);
        }
        if info.cd_filename.is_none() {
            info.cd_filename = resp
                .header("Content-Disposition")
                .and_then(parse_content_disposition);
        }
        if resp.status() == 206 {
            info.accept_ranges = true;
            if let Some(cr) = resp.header("Content-Range")
                && let Some(total) = parse_content_range_total(cr)
            {
                info.total_size = Some(total);
            }
        } else if info.total_size.is_none() {
            info.total_size = resp
                .header("Content-Length")
                .and_then(|v| v.trim().parse::<u64>().ok());
        }
    }

    info
}

#[cfg(unix)]
fn write_all_at(file: &File, mut offset: u64, mut data: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !data.is_empty() {
        let n = file.write_at(data, offset)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "write_at returned 0"));
        }
        offset += n as u64;
        data = &data[n..];
    }
    Ok(())
}

#[cfg(windows)]
fn write_all_at(file: &File, mut offset: u64, mut data: &[u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !data.is_empty() {
        let n = file.seek_write(data, offset)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "seek_write returned 0"));
        }
        offset += n as u64;
        data = &data[n..];
    }
    Ok(())
}

fn check_not_html(path: &Path, probe_ct: Option<&str>) -> Result<()> {
    let mut f = File::open(path)?;
    let mut head = [0u8; 512];
    let n = f.read(&mut head)?;
    let sample = String::from_utf8_lossy(&head[..n]).to_ascii_lowercase();
    let trimmed = sample.trim_start();
    if trimmed.starts_with("<!doctype html")
        || trimmed.starts_with("<html")
        || (probe_ct.is_some_and(|ct| ct.to_ascii_lowercase().contains("text/html"))
            && trimmed.starts_with('<'))
    {
        let _ = fs::remove_file(path);
        bail!("server returned an HTML page instead of binary bytes");
    }
    Ok(())
}

fn fetch_chunk_into(
    agent: &ureq::Agent,
    target: &DownloadTarget,
    start: u64,
    end: u64,
    buf: &mut [u8],
    done_flag: &AtomicBool,
) -> Result<bool> {
    let expected = (end - start + 1) as usize;
    let range_hdr = format!("bytes={}-{}", start, end);
    let resp = apply_headers(agent.get(&target.url), target)
        .set("Range", &range_hdr)
        .call()?;
    if resp.status() != 206 {
        bail!("unexpected status {} for range {}", resp.status(), range_hdr);
    }

    let mut reader = resp.into_reader();
    let mut read_total = 0usize;
    while read_total < expected {
        if done_flag.load(Ordering::Relaxed) {
            return Ok(false);
        }
        let n = reader.read(&mut buf[read_total..expected])?;
        if n == 0 {
            bail!(
                "short read at offset {} ({}/{})",
                start + read_total as u64,
                read_total,
                expected
            );
        }
        read_total += n;
    }
    Ok(true)
}

fn claim_hedge_chunk(
    done: &[AtomicBool],
    hedges: &[AtomicU8],
    cursor_hint: usize,
) -> Option<usize> {
    let total = done.len();
    for step in 0..total {
        let idx = (cursor_hint + step) % total;
        if !done[idx].load(Ordering::Acquire) {
            let claimed = hedges[idx]
                .try_update(Ordering::AcqRel, Ordering::Acquire, |c| {
                    if c < MAX_HEDGES { Some(c + 1) } else { None }
                })
                .is_ok();
            if claimed {
                return Some(idx);
            }
        }
    }
    None
}

struct ChunkTracker {
    total_chunks: usize,
    total_size: u64,
    next_chunk: AtomicU64,
    completed: AtomicU64,
    downloaded: AtomicU64,
    aborted: AtomicBool,
    done: Vec<AtomicBool>,
    hedges: Vec<AtomicU8>,
}

fn run_range_worker(
    worker_id: usize,
    target: &DownloadTarget,
    file: &File,
    tracker: &ChunkTracker,
) -> Result<()> {
    let mut agent = build_agent(15, 12);
    let mut buf = vec![0u8; CHUNK_SIZE as usize];

    while !tracker.aborted.load(Ordering::Relaxed) {
        let raw_idx = tracker.next_chunk.fetch_add(1, Ordering::Relaxed) as usize;
        let (idx, is_hedge) = if raw_idx < tracker.total_chunks {
            (raw_idx, false)
        } else {
            if tracker.completed.load(Ordering::Acquire) >= tracker.total_chunks as u64 {
                break;
            }
            if let Some(h) = claim_hedge_chunk(&tracker.done, &tracker.hedges, worker_id) {
                (h, true)
            } else {
                thread::sleep(Duration::from_millis(25));
                continue;
            }
        };

        let start = idx as u64 * CHUNK_SIZE;
        let end = (start + CHUNK_SIZE - 1).min(tracker.total_size - 1);
        let expected = (end - start + 1) as usize;

        let mut chunk_ok = false;
        let mut last_err = anyhow!("chunk {} failed", idx);
        let max_attempts = if is_hedge { 1 } else { MAX_CHUNK_RETRIES };

        for attempt in 0..max_attempts {
            if tracker.aborted.load(Ordering::Relaxed) || tracker.done[idx].load(Ordering::Acquire) {
                chunk_ok = true;
                break;
            }

            match fetch_chunk_into(
                &agent,
                target,
                start,
                end,
                &mut buf,
                &tracker.done[idx],
            ) {
                Ok(true) => {
                    if !tracker.done[idx].swap(true, Ordering::AcqRel) {
                        write_all_at(file, start, &buf[..expected])?;
                        tracker
                            .downloaded
                            .fetch_add(expected as u64, Ordering::Relaxed);
                        tracker.completed.fetch_add(1, Ordering::Release);
                    }
                    chunk_ok = true;
                    break;
                }
                Ok(false) => {
                    chunk_ok = true;
                    break;
                }
                Err(e) => {
                    last_err = e;
                    agent = build_agent(15, 12);
                    if !is_hedge {
                        thread::sleep(Duration::from_millis(150 * (attempt as u64 + 1)));
                    }
                }
            }
        }

        if is_hedge {
            tracker.hedges[idx].fetch_sub(1, Ordering::AcqRel);
        }

        if !chunk_ok && !tracker.done[idx].load(Ordering::Acquire) {
            if is_hedge {
                continue;
            }
            tracker.aborted.store(true, Ordering::Relaxed);
            return Err(last_err);
        }
    }
    Ok(())
}

fn download_parallel(
    target: &DownloadTarget,
    out_path: &Path,
    total_size: u64,
    connections: usize,
) -> Result<()> {
    let file = Arc::new(
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(out_path)
            .with_context(|| format!("failed to create {}", out_path.display()))?,
    );
    file.set_len(total_size)?;

    let total_chunks = total_size.div_ceil(CHUNK_SIZE) as usize;
    let workers = connections.max(1).min(total_chunks);
    let tracker = Arc::new(ChunkTracker {
        total_chunks,
        total_size,
        next_chunk: AtomicU64::new(0),
        completed: AtomicU64::new(0),
        downloaded: AtomicU64::new(0),
        aborted: AtomicBool::new(false),
        done: (0..total_chunks).map(|_| AtomicBool::new(false)).collect(),
        hedges: (0..total_chunks).map(|_| AtomicU8::new(0)).collect(),
    });
    let t_start = Instant::now();

    let mut handles = Vec::with_capacity(workers);
    for wid in 0..workers {
        let target = target.clone();
        let file = Arc::clone(&file);
        let tracker = Arc::clone(&tracker);
        handles.push(thread::spawn(move || {
            run_range_worker(wid, &target, &file, &tracker)
        }));
    }

    let progress_tracker = Arc::clone(&tracker);
    let progress_thread = thread::spawn(move || {
        let mut last_print = Instant::now();
        while !progress_tracker.aborted.load(Ordering::Relaxed)
            && progress_tracker.completed.load(Ordering::Acquire) < total_chunks as u64
        {
            thread::sleep(Duration::from_millis(250));
            if progress_tracker.aborted.load(Ordering::Relaxed)
                || progress_tracker.completed.load(Ordering::Acquire) >= total_chunks as u64
            {
                break;
            }
            if last_print.elapsed() >= Duration::from_secs(5) {
                let done = progress_tracker.downloaded.load(Ordering::Relaxed);
                let pct = (done as f64 / total_size as f64) * 100.0;
                let mbps = (done as f64 / (1024.0 * 1024.0))
                    / t_start.elapsed().as_secs_f64().max(0.001);
                println!(
                    "[download] {:.1}% ({:.1}/{:.1} MiB) at {:.1} MiB/s",
                    pct,
                    done as f64 / (1024.0 * 1024.0),
                    total_size as f64 / (1024.0 * 1024.0),
                    mbps
                );
                last_print = Instant::now();
            }
        }
    });

    let mut first_err: Option<anyhow::Error> = None;
    for h in handles {
        match h.join() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
            Err(_) => {
                if first_err.is_none() {
                    first_err = Some(anyhow!("download worker panicked"));
                }
            }
        }
    }
    tracker.aborted.store(true, Ordering::Relaxed);
    let _ = progress_thread.join();

    if let Some(err) = first_err {
        return Err(err);
    }

    file.sync_all()?;
    Ok(())
}

fn download_single_stream(
    agent: &ureq::Agent,
    target: &DownloadTarget,
    out_path: &Path,
) -> Result<(u64, Option<String>)> {
    let resp = apply_headers(agent.get(&target.url), target)
        .call()
        .with_context(|| format!("GET {} failed", target.url))?;
    let ct = resp.header("Content-Type").map(String::from);
    let mut reader = resp.into_reader();
    let mut out = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(out_path)?;
    let mut buf = vec![0u8; STREAM_BUF];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])?;
        total += n as u64;
    }
    out.flush()?;
    out.sync_all()?;
    Ok((total, ct))
}

pub fn compute_sha256(path: &Path) -> Result<String> {
    let mut reader = BufReader::with_capacity(STREAM_BUF, File::open(path)?);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; STREAM_BUF];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let d = hasher.finalize();
    let mut s = String::with_capacity(64);
    for b in d {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{:02x}", b);
    }
    Ok(s)
}

pub fn download_to_path(
    target: &DownloadTarget,
    out_path: &Path,
    connections: usize,
    with_sha256: bool,
) -> Result<DownloadReport> {
    let parent = out_path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let name = out_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| anyhow!("invalid output path {}", out_path.display()))?;
    download_to_dir(target, parent, Some(name), connections, with_sha256)
}

pub fn download_to_dir(
    target: &DownloadTarget,
    out_dir: &Path,
    override_name: Option<&str>,
    connections: usize,
    with_sha256: bool,
) -> Result<DownloadReport> {
    fs::create_dir_all(out_dir)?;
    let t0 = Instant::now();
    let agent = build_agent(20, 300);
    let mut probe = probe_target(&agent, target);

    let mut effective_target = target.clone();
    if !probe.final_url.is_empty() && probe.final_url != effective_target.url {
        effective_target.url = probe.final_url.clone();
    }

    let filename = override_name
        .filter(|s| !s.trim().is_empty())
        .map(sanitize_filename)
        .or_else(|| probe.cd_filename.take())
        .or_else(|| target.filename.clone().map(|f| sanitize_filename(&f)))
        .or_else(|| filename_from_url(&effective_target.url))
        .unwrap_or_else(|| "archive.zip".to_string());

    let out_path = out_dir.join(&filename);
    let tmp_path = out_dir.join(format!(".{}.part", filename));
    if tmp_path.exists() {
        let _ = fs::remove_file(&tmp_path);
    }

    let mut probe_ct = probe.content_type.clone();
    let bytes = match probe.total_size {
        Some(total) if probe.accept_ranges && total >= MIN_PARALLEL_SIZE && connections > 1 => {
            println!(
                "[download] {} ({:.2} MiB, {} connections, 2 MiB hedged chunks)...",
                filename,
                total as f64 / (1024.0 * 1024.0),
                connections
            );
            download_parallel(&effective_target, &tmp_path, total, connections)?;
            total
        }
        _ => {
            println!("[download] {} (streaming)...", filename);
            let (written, ct) = download_single_stream(&agent, &effective_target, &tmp_path)?;
            if probe_ct.is_none() {
                probe_ct = ct;
            }
            if let Some(expected) = probe.total_size
                && written != expected
            {
                let _ = fs::remove_file(&tmp_path);
                bail!(
                    "incomplete download for {}: {} of {} bytes",
                    filename,
                    written,
                    expected
                );
            }
            written
        }
    };

    if bytes == 0 {
        let _ = fs::remove_file(&tmp_path);
        bail!("downloaded 0 bytes for {}", filename);
    }

    check_not_html(&tmp_path, probe_ct.as_deref())?;
    fs::rename(&tmp_path, &out_path)?;

    let sha256 = if with_sha256 {
        Some(compute_sha256(&out_path)?)
    } else {
        None
    };

    let elapsed = t0.elapsed().as_secs_f64();
    let mbps = (bytes as f64 / (1024.0 * 1024.0)) / elapsed.max(0.001);
    println!(
        "[download] Completed {} ({:.2} MiB in {:.1}s, {:.1} MiB/s)",
        out_path.display(),
        bytes as f64 / (1024.0 * 1024.0),
        elapsed,
        mbps
    );

    Ok(DownloadReport {
        path: out_path,
        filename,
        bytes,
        sha256,
        elapsed_secs: elapsed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader as StdBufReader};
    use std::net::TcpListener;

    #[test]
    fn parses_content_disposition_variants() {
        assert_eq!(
            parse_content_disposition(r#"attachment; filename="X6871-OTA.zip""#).as_deref(),
            Some("X6871-OTA.zip")
        );
        assert_eq!(
            parse_content_disposition("attachment; filename*=UTF-8''X6871%20OTA.zip").as_deref(),
            Some("X6871 OTA.zip")
        );
    }

    #[test]
    fn downloads_via_parallel_ranges() {
        let payload: Vec<u8> = (0..(5 * 1024 * 1024 + 123))
            .map(|i| (i % 251) as u8)
            .collect();
        let data = Arc::new(payload.clone());

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let data_srv = Arc::clone(&data);

        let srv = thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !stop_srv.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let d = Arc::clone(&data_srv);
                        thread::spawn(move || {
                            let mut reader = StdBufReader::new(stream.try_clone().unwrap());
                            let mut first = String::new();
                            if reader.read_line(&mut first).is_err() {
                                return;
                            }
                            let is_head = first.starts_with("HEAD ");
                            let mut range_hdr = None;
                            loop {
                                let mut line = String::new();
                                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                                    break;
                                }
                                if let Some(v) = line.strip_prefix("Range:") {
                                    range_hdr = Some(v.trim().to_string());
                                }
                            }
                            let total = d.len();
                            if is_head {
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                                    total
                                );
                                let _ = stream.write_all(hdr.as_bytes());
                            } else if let Some(rh) = range_hdr.and_then(|s| s.strip_prefix("bytes=").map(String::from)) {
                                let mut parts = rh.split('-');
                                let s: usize = parts.next().unwrap_or("0").parse().unwrap_or(0);
                                let e: usize = parts.next().unwrap_or("").parse().unwrap_or(total - 1).min(total - 1);
                                let slice = &d[s..=e];
                                let hdr = format!(
                                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                                    slice.len(), s, e, total
                                );
                                let _ = stream.write_all(hdr.as_bytes());
                                let _ = stream.write_all(slice);
                            } else {
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    total
                                );
                                let _ = stream.write_all(hdr.as_bytes());
                                let _ = stream.write_all(&d);
                            }
                        });
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let dir = tempfile::TempDir::new().unwrap();
        let target = DownloadTarget::direct(format!("http://{}/rom.bin", addr));
        let report = download_to_dir(&target, dir.path(), None, 8, true).unwrap();
        stop.store(true, Ordering::Relaxed);
        let _ = srv.join();

        assert_eq!(fs::read(&report.path).unwrap(), payload);
        assert!(report.sha256.is_some());
    }
}
