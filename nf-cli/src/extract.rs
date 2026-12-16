use anyhow::{bail, Context, Result};
use flate2::read::GzDecoder;
use rayon::prelude::*;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Instant;
use tar::Archive;
use zip::ZipArchive;

pub fn extract_archive(archive: &Path, dest: &Path, delete_src: bool) -> Result<()> {
    if !archive.is_file() {
        bail!("Archive not found: {}", archive.display());
    }
    fs::create_dir_all(dest)?;
    let start = Instant::now();

    let magic = read_magic(archive)?;
    let mut should_delete = delete_src;

    if magic.starts_with(&[0x50, 0x4b, 0x03, 0x04]) || magic.starts_with(&[0x50, 0x4b, 0x05, 0x06]) {
        if let Err(err) = extract_zip_parallel(archive, dest) {
            println!(
                "[extract] Native parallel ZIP fallback triggered ({}); trying 7z...",
                err
            );
            run_7z(archive, dest)?;
        }
    } else if magic.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        println!("[extract] Extracting ZSTD archive (native Rust)...");
        extract_zstd(archive, dest)?;
    } else if magic.starts_with(&[0x1f, 0x8b]) {
        println!("[extract] Extracting GZIP/TAR.GZ archive (native Rust)...");
        let f = File::open(archive)?;
        let gz = GzDecoder::new(BufReader::with_capacity(4 * 1024 * 1024, f));
        let mut tar = Archive::new(gz);
        tar.unpack(dest)?;
    } else if magic.starts_with(&[0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00]) {
        println!("[extract] Extracting XZ/TAR.XZ archive...");
        run_7z(archive, dest)?;
    } else if magic.starts_with(&[0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c])
        || magic.starts_with(&[0x52, 0x61, 0x72, 0x21])
    {
        println!("[extract] Extracting 7z/RAR archive with 7z...");
        run_7z(archive, dest)?;
    } else if magic.starts_with(b"CrAU") {
        println!("[extract] Detected raw payload.bin (zero-copy move)...");
        let dst = dest.join("payload.bin");
        if fs::rename(archive, &dst).is_err() {
            fs::copy(archive, &dst)?;
            if delete_src {
                let _ = fs::remove_file(archive);
            }
        }
        should_delete = false;
    } else {
        println!("[extract] Extracting unknown archive format via 7z...");
        run_7z(archive, dest)?;
    }

    if should_delete && archive.is_file() {
        let _ = fs::remove_file(archive);
    }

    println!(
        "[extract] Extraction complete in {}s.",
        start.elapsed().as_secs()
    );
    Ok(())
}

fn read_magic(path: &Path) -> Result<[u8; 6]> {
    let mut f = File::open(path)?;
    let mut buf = [0u8; 6];
    let _ = f.read(&mut buf)?;
    Ok(buf)
}

fn safe_rel_path(name: &str) -> Result<PathBuf> {
    let mut clean = PathBuf::new();
    for comp in Path::new(name).components() {
        match comp {
            Component::Normal(p) => clean.push(p),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("Unsafe archive member path: {}", name);
            }
        }
    }
    if clean.as_os_str().is_empty() {
        bail!("Empty archive member path");
    }
    Ok(clean)
}

fn extract_zip_parallel(archive: &Path, dest: &Path) -> Result<()> {
    let f = File::open(archive)?;
    let mut zf = ZipArchive::new(f)?;
    let mut entries: Vec<(usize, PathBuf, u64)> = Vec::new();
    let mut dirs: HashSet<PathBuf> = HashSet::new();

    for i in 0..zf.len() {
        let entry = zf.by_index(i)?;
        if entry.is_dir() {
            continue;
        }
        let rel = safe_rel_path(entry.name())?;
        if let Some(parent) = rel.parent() {
            if !parent.as_os_str().is_empty() {
                dirs.insert(dest.join(parent));
            }
        }
        entries.push((i, dest.join(rel), entry.size()));
    }
    drop(zf);

    for d in dirs {
        fs::create_dir_all(d)?;
    }

    // Largest entries first for better multi-core load balancing
    entries.sort_by(|a, b| b.2.cmp(&a.2));
    println!(
        "[extract] Extracting {} ZIP entries in parallel (native Rust)...",
        entries.len()
    );

    entries.par_iter().try_for_each(|(idx, out_path, _)| -> Result<()> {
        let f = File::open(archive)?;
        let mut z = ZipArchive::new(f)?;
        let mut entry = z.by_index(*idx)?;
        let out_f = File::create(out_path)
            .with_context(|| format!("create extracted file {}", out_path.display()))?;
        let mut writer = BufWriter::with_capacity(2 * 1024 * 1024, out_f);
        io::copy(&mut entry, &mut writer)?;
        writer.flush()?;
        Ok(())
    })?;

    Ok(())
}

fn extract_zstd(archive: &Path, dest: &Path) -> Result<()> {
    // Check if the decompressed stream is a ustar tar archive (bytes 257..262 == "ustar")
    let is_tar = {
        let f = File::open(archive)?;
        let mut dec = zstd::stream::read::Decoder::new(BufReader::new(f))?;
        let mut probe = [0u8; 265];
        let mut read_total = 0;
        while read_total < probe.len() {
            let n = dec.read(&mut probe[read_total..])?;
            if n == 0 {
                break;
            }
            read_total += n;
        }
        read_total >= 262 && &probe[257..262] == b"ustar"
    };

    let f = File::open(archive)?;
    let mut dec = zstd::stream::read::Decoder::new(BufReader::with_capacity(4 * 1024 * 1024, f))?;
    if is_tar {
        let mut tar = Archive::new(dec);
        tar.unpack(dest)?;
    } else {
        let out = dest.join("super.img");
        let mut writer = BufWriter::with_capacity(4 * 1024 * 1024, File::create(out)?);
        io::copy(&mut dec, &mut writer)?;
        writer.flush()?;
    }
    Ok(())
}

fn run_7z(archive: &Path, dest: &Path) -> Result<()> {
    let status = Command::new("7z")
        .args([
            "x",
            "-mmt=on",
            "-y",
            "-bd",
            &format!("-o{}", dest.display()),
            &archive.to_string_lossy(),
        ])
        .status()
        .context("7z is required for non-ZIP/non-ZST archives")?;
    if !status.success() {
        bail!("7z exited with status {}", status);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use zip::write::SimpleFileOptions;
    use zip::ZipWriter;

    #[test]
    fn extracts_zip_in_parallel_and_deletes_src() {
        let dir = tempdir().unwrap();
        let zip_path = dir.path().join("imgs.zip");
        {
            let f = File::create(&zip_path).unwrap();
            let mut zw = ZipWriter::new(f);
            let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
            zw.start_file("sub/boot.img", opts).unwrap();
            zw.write_all(b"ANDROID!BOOTDATA").unwrap();
            zw.start_file("system.img", opts).unwrap();
            zw.write_all(&vec![0x42u8; 65_536]).unwrap();
            zw.finish().unwrap();
        }
        let out_dir = dir.path().join("out");
        extract_archive(&zip_path, &out_dir, true).unwrap();
        assert!(!zip_path.exists());
        assert_eq!(fs::read(out_dir.join("sub/boot.img")).unwrap(), b"ANDROID!BOOTDATA");
        assert_eq!(fs::read(out_dir.join("system.img")).unwrap().len(), 65_536);
    }

    #[test]
    fn extracts_raw_zstd_image_as_super_img() {
        let dir = tempdir().unwrap();
        let zst_path = dir.path().join("super.img.zst");
        let payload = vec![0x77u8; 32_768];
        {
            let f = File::create(&zst_path).unwrap();
            let mut enc = zstd::stream::write::Encoder::new(f, 1).unwrap();
            enc.write_all(&payload).unwrap();
            enc.finish().unwrap();
        }
        let out_dir = dir.path().join("out");
        extract_archive(&zst_path, &out_dir, false).unwrap();
        assert_eq!(fs::read(out_dir.join("super.img")).unwrap(), payload);
    }

    #[test]
    fn rejects_zip_slip_paths() {
        assert!(safe_rel_path("../evil.img").is_err());
        assert!(safe_rel_path("/etc/passwd").is_err());
        assert!(safe_rel_path("nested/boot.img").is_ok());
    }
}
