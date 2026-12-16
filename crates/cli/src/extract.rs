use anyhow::{Context, Result, bail};
use flate2::read::GzDecoder;
use rayon::prelude::*;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use zip::ZipArchive;

enum ArchiveKind {
    Zip,
    Zstd,
    Gzip,
    SevenZ,
    Rar,
    Xz,
    Tar,
    PayloadBin,
    Unknown,
}

fn detect_kind(path: &Path) -> Result<ArchiveKind> {
    let mut f = File::open(path)?;
    let mut head = [0u8; 512];
    let n = f.read(&mut head)?;
    let b = &head[..n];

    if b.len() >= 4 && &b[0..4] == b"PK\x03\x04" {
        return Ok(ArchiveKind::Zip);
    }
    if b.len() >= 4 && &b[0..4] == b"\x28\xb5\x2f\xfd" {
        return Ok(ArchiveKind::Zstd);
    }
    if b.len() >= 2 && &b[0..2] == b"\x1f\x8b" {
        return Ok(ArchiveKind::Gzip);
    }
    if b.len() >= 6 && &b[0..6] == b"7z\xbc\xaf\x27\x1c" {
        return Ok(ArchiveKind::SevenZ);
    }
    if b.len() >= 4 && &b[0..4] == b"Rar!" {
        return Ok(ArchiveKind::Rar);
    }
    if b.len() >= 6 && &b[0..6] == b"\xfd7zXZ\x00" {
        return Ok(ArchiveKind::Xz);
    }
    if b.len() >= 4 && &b[0..4] == b"CrAU" {
        return Ok(ArchiveKind::PayloadBin);
    }
    if b.len() >= 262 && &b[257..262] == b"ustar" {
        return Ok(ArchiveKind::Tar);
    }
    Ok(ArchiveKind::Unknown)
}

fn safe_join(base: &Path, rel: &str) -> Option<PathBuf> {
    let mut out = base.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(out)
}

fn extract_zip_parallel(archive_path: &Path, out_dir: &Path) -> Result<()> {
    let file = File::open(archive_path)?;
    let archive = ZipArchive::new(file)?;
    let count = archive.len();
    drop(archive);

    (0..count).into_par_iter().try_for_each(|i| -> Result<()> {
        let f = File::open(archive_path)?;
        let mut z = ZipArchive::new(f)?;
        let mut entry = z.by_index(i)?;
        let name = entry.name().to_string();
        let Some(dest) = safe_join(out_dir, &name) else {
            return Ok(());
        };
        if entry.is_dir() {
            fs::create_dir_all(&dest)?;
            return Ok(());
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut out = File::create(&dest)?;
        io::copy(&mut entry, &mut out)?;
        Ok(())
    })?;
    Ok(())
}

fn extract_with_7z(archive_path: &Path, out_dir: &Path) -> Result<()> {
    let bin = if Command::new("which")
        .arg("7zz")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
    {
        "7zz"
    } else {
        "7z"
    };
    let status = Command::new(bin)
        .args(["x", "-y", "-mmt=on", &format!("-o{}", out_dir.display())])
        .arg(archive_path)
        .status()
        .with_context(|| format!("failed to invoke {}", bin))?;
    if !status.success() {
        bail!("{} failed with {}", bin, status);
    }
    Ok(())
}

pub fn extract_archive(archive_path: &Path, out_dir: &Path) -> Result<()> {
    fs::create_dir_all(out_dir)?;
    let name_lower = archive_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    match detect_kind(archive_path)? {
        ArchiveKind::Zip => extract_zip_parallel(archive_path, out_dir)?,
        ArchiveKind::Zstd => {
            let dec = zstd::stream::read::Decoder::new(File::open(archive_path)?)?;
            if name_lower.ends_with(".tar.zst") || name_lower.ends_with(".tzst") {
                tar::Archive::new(dec).unpack(out_dir)?;
            } else {
                let stem = archive_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("output.img");
                let mut dec = dec;
                let mut out = File::create(out_dir.join(stem))?;
                io::copy(&mut dec, &mut out)?;
            }
        }
        ArchiveKind::Gzip => {
            let dec = GzDecoder::new(File::open(archive_path)?);
            if name_lower.ends_with(".tar.gz") || name_lower.ends_with(".tgz") {
                tar::Archive::new(dec).unpack(out_dir)?;
            } else {
                let stem = archive_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("output.img");
                let mut dec = dec;
                let mut out = File::create(out_dir.join(stem))?;
                io::copy(&mut dec, &mut out)?;
            }
        }
        ArchiveKind::Tar => {
            tar::Archive::new(File::open(archive_path)?).unpack(out_dir)?;
        }
        ArchiveKind::PayloadBin => {
            fs::copy(archive_path, out_dir.join("payload.bin"))?;
        }
        ArchiveKind::SevenZ | ArchiveKind::Rar | ArchiveKind::Xz => {
            extract_with_7z(archive_path, out_dir)?;
        }
        ArchiveKind::Unknown => {
            if extract_with_7z(archive_path, out_dir).is_err() {
                bail!("unsupported archive format: {}", archive_path.display());
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;
    use zip::write::SimpleFileOptions;

    #[test]
    fn extracts_zip_in_parallel_and_blocks_traversal() {
        let dir = TempDir::new().unwrap();
        let zip_path = dir.path().join("in.zip");
        {
            let f = File::create(&zip_path).unwrap();
            let mut z = zip::ZipWriter::new(f);
            z.start_file("boot.img", SimpleFileOptions::default()).unwrap();
            z.write_all(b"BOOTDATA").unwrap();
            z.start_file("../escape.txt", SimpleFileOptions::default())
                .unwrap();
            z.write_all(b"BAD").unwrap();
            z.finish().unwrap();
        }
        let out = dir.path().join("out");
        extract_archive(&zip_path, &out).unwrap();
        assert_eq!(fs::read(out.join("boot.img")).unwrap(), b"BOOTDATA");
        assert!(!dir.path().join("escape.txt").exists());
    }
}
