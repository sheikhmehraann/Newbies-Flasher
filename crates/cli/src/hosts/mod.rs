pub mod frbox;
pub mod gdrive;
pub mod gofile;
pub mod mediafire;
pub mod mirrors;

use crate::http::DownloadTarget;
use anyhow::Result;

pub fn resolve_url(raw_url: &str) -> Result<DownloadTarget> {
    let trimmed = raw_url.trim();
    if frbox::matches(trimmed) {
        return frbox::resolve(trimmed);
    }
    if gofile::matches(trimmed) {
        return gofile::resolve(trimmed);
    }
    if gdrive::matches(trimmed) {
        return gdrive::resolve(trimmed);
    }
    if mediafire::matches(trimmed) {
        return mediafire::resolve(trimmed);
    }
    if let Some(target) = mirrors::try_resolve(trimmed)? {
        return Ok(target);
    }
    Ok(DownloadTarget::direct(trimmed))
}
