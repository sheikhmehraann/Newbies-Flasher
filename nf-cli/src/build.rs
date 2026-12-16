use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::sparse;

pub const LOGICAL_PARTITIONS: &[&str] = &[
    "system",
    "system_ext",
    "product",
    "vendor",
    "odm",
    "system_dlkm",
    "vendor_dlkm",
    "odm_dlkm",
    "vendor_ext",
    "mi_ext",
    "my_bigball",
    "my_carrier",
    "my_company",
    "my_engineering",
    "my_heytap",
    "my_manifest",
    "my_preload",
    "my_product",
    "my_region",
    "my_stock",
    "my_version",
    "tr_carrier",
    "tr_company",
    "tr_mi",
    "tr_overlayfs",
    "tr_preload",
    "tr_product",
    "tr_region",
    "tr_theme",
    "tr_manifest",
    "tr_misc",
];

// Physical partitions that are typically NOT A/B-slotted (logo is A/B-slotted on MTK/Transsion)
pub const NON_SLOTTED_PARTITIONS: &[&str] = &[
    "super", "cust", "recovery", "cache", "persist", "efs",
];

pub const SKIP_PARTITIONS: &[&str] = &["super_empty", "userdata", "metadata", "cache"];

// Flashed first so any secondary firmware issue cannot leave mismatched boot/vbmeta
pub const CRITICAL_PHYSICAL_ORDER: &[&str] = &[
    "boot",
    "init_boot",
    "dtbo",
    "vendor_boot",
    "vbmeta",
    "vbmeta_system",
    "vbmeta_vendor",
];

#[derive(Debug, Clone)]
pub struct BuildConfig {
    pub work_dir: PathBuf,
    pub output_zip: PathBuf,
    pub device: String,
    pub codename: String,
    pub version: String,
    pub maintainer: String,
    pub zst_level: i32,
    pub zip_level: u8,
    pub vbmeta_mode: String,
    pub both_slots: bool,
    pub delete_src: bool,
    pub template_dir: PathBuf,
}

pub fn build_flashable(cfg: &BuildConfig) -> Result<()> {
    if !cfg.work_dir.is_dir() {
        bail!("--work-dir must point to an existing directory: {}", cfg.work_dir.display());
    }
    if !(0..=22).contains(&cfg.zst_level) {
        bail!("--zst-level must be between 0 and 22 (got {})", cfg.zst_level);
    }
    if cfg.zip_level > 9 {
        bail!("--zip-level must be between 0 and 9 (got {})", cfg.zip_level);
    }
    if !matches!(cfg.vbmeta_mode.as_str(), "skip" | "enable" | "disable") {
        bail!("--vbmeta must be skip, enable, or disable (got {})", cfg.vbmeta_mode);
    }

    let build_start = Instant::now();
    let work_dir = fs::canonicalize(&cfg.work_dir)?;

    if let Some(parent) = cfg.output_zip.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    // Extract payload.bin if no .img exists yet
    let mut img_map = scan_images(&work_dir)?;
    if img_map.is_empty() {
        if let Some(payload) = find_file_named(&work_dir, "payload.bin", 3) {
            println!("[build] Extracting payload.bin using otaripper...");
            let status = Command::new("otaripper")
                .args(["-o", &work_dir.to_string_lossy(), &payload.to_string_lossy()])
                .status()
                .context("payload.bin found but otaripper is not available on PATH")?;
            if !status.success() {
                bail!("otaripper exited with status {}", status);
            }
            if cfg.delete_src {
                let _ = fs::remove_file(&payload);
            }
            img_map = scan_images(&work_dir)?;
        }
    }

    if img_map.is_empty() {
        bail!("No .img files found in {}", work_dir.display());
    }

    let names_list: Vec<&str> = img_map.keys().map(String::as_str).collect();
    println!(
        "[build] Found {} partition image(s): {}",
        img_map.len(),
        names_list.join(" ")
    );

    let use_super_img = img_map.contains_key("super");
    let mut found_logical: Vec<String> = Vec::new();
    let mut found_physical: Vec<String> = Vec::new();

    if use_super_img {
        println!("[build] Mode: Full super.img flashing");
    }

    for part in img_map.keys() {
        if part == "super" {
            continue;
        }
        if LOGICAL_PARTITIONS.contains(&part.as_str()) {
            if !use_super_img {
                found_logical.push(part.clone());
            }
        } else {
            found_physical.push(part.clone());
        }
    }
    found_logical.sort();
    found_physical = order_physical_partitions(&found_physical);

    // Prepare temp staging directory for compressed .zst files (inside work_dir for same-FS speed)
    let stage = tempfile::Builder::new()
        .prefix(".rf_stage.")
        .tempdir_in(&work_dir)?;

    let mut super_is_sparse = false;
    let mut logical_sizes: BTreeMap<String, u64> = BTreeMap::new();
    let mut logical_zip_sources: Vec<(String, PathBuf, bool)> = Vec::new(); // (zip_entry, path, is_zst)

    if use_super_img {
        let super_src = img_map["super"].clone();
        if cfg.zst_level == 0 {
            super_is_sparse = sparse::is_sparse_file(&super_src)?;
            logical_zip_sources.push(("super.img".to_string(), super_src, false));
            println!("[build] Staged super.img (raw/sparse, zstd skipped)");
        } else {
            if sparse::unsparse_in_place(&super_src)? {
                println!("[build] Converted sparse super.img to raw (native Rust)");
            }
            let zst_dst = stage.path().join("super.img.zst");
            let threads = available_threads();
            println!(
                "[build] Compressing super.img with zstd -T{} -{}...",
                threads, cfg.zst_level
            );
            compress_zstd_file(&super_src, &zst_dst, cfg.zst_level, threads)?;
            if cfg.delete_src {
                let _ = fs::remove_file(&super_src);
            }
            logical_zip_sources.push(("super.img.zst".to_string(), zst_dst, true));
        }
    } else if !found_logical.is_empty() {
        // Unsparse any sparse logical images in parallel (native Rust, no simg2img needed)
        let logical_paths: Vec<(String, PathBuf)> = found_logical
            .iter()
            .map(|p| (p.clone(), img_map[p].clone()))
            .collect();

        logical_paths.par_iter().try_for_each(|(part, path)| -> Result<()> {
            if sparse::unsparse_in_place(path)? {
                println!("[build] Converted sparse {}.img to raw (native Rust)", part);
            }
            Ok(())
        })?;

        for (part, path) in &logical_paths {
            let sz = fs::metadata(path)?.len();
            logical_sizes.insert(part.clone(), sz);
        }

        if cfg.zst_level == 0 {
            for (part, path) in &logical_paths {
                println!(
                    "[build] Staged {}.img ({} bytes, zstd skipped)",
                    part, logical_sizes[part]
                );
                logical_zip_sources.push((format!("{}.img", part), path.clone(), false));
            }
        } else {
            // Sort largest-first for optimal multi-core utilization
            let mut order: Vec<(String, PathBuf, u64)> = logical_paths
                .iter()
                .map(|(p, path)| (p.clone(), path.clone(), logical_sizes[p]))
                .collect();
            order.sort_by(|a, b| b.2.cmp(&a.2));

            let nproc = available_threads();
            if cfg.zst_level >= 12 && nproc >= 4 && order.len() >= 2 {
                let per_job = (nproc + 1) / 2;
                println!(
                    "[build] Compressing {} logical partition(s) (2 concurrent zstd -T{} -{} jobs)...",
                    order.len(),
                    per_job,
                    cfg.zst_level
                );
                let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build()?;
                pool.install(|| {
                    order.par_iter().try_for_each(|(part, src, sz)| -> Result<()> {
                        let dst = stage.path().join(format!("{}.img.zst", part));
                        println!(
                            "[build] Compressing {}.img ({} bytes) with zstd -T{} -{}...",
                            part, sz, per_job, cfg.zst_level
                        );
                        compress_zstd_file(src, &dst, cfg.zst_level, per_job)?;
                        if cfg.delete_src {
                            let _ = fs::remove_file(src);
                        }
                        Ok(())
                    })
                })?;
            } else {
                for (part, src, sz) in &order {
                    let dst = stage.path().join(format!("{}.img.zst", part));
                    println!(
                        "[build] Compressing {}.img ({} bytes) with zstd -T{} -{}...",
                        part, sz, nproc, cfg.zst_level
                    );
                    compress_zstd_file(src, &dst, cfg.zst_level, nproc)?;
                    if cfg.delete_src {
                        let _ = fs::remove_file(src);
                    }
                }
            }

            for part in &found_logical {
                logical_zip_sources.push((
                    format!("{}.img.zst", part),
                    stage.path().join(format!("{}.img.zst", part)),
                    true,
                ));
            }
        }
    }

    let op_list = if !use_super_img && !found_logical.is_empty() {
        Some(generate_op_list(&found_logical, &logical_sizes))
    } else {
        None
    };

    let updater_script = generate_updater_script(
        cfg,
        use_super_img,
        super_is_sparse,
        &found_logical,
        &found_physical,
    );

    // Pack final flashable ZIP directly in pure Rust (Zip64, META-INF first, Stored for .zst)
    let pack_start = Instant::now();
    println!(
        "[build] Packaging {} (zip level: -{})...",
        cfg.output_zip.display(),
        cfg.zip_level
    );
    let _ = fs::remove_file(&cfg.output_zip);
    let out_file = File::create(&cfg.output_zip)
        .with_context(|| format!("create {}", cfg.output_zip.display()))?;
    let mut zw = ZipWriter::new(BufWriter::with_capacity(8 * 1024 * 1024, out_file));

    let meta_opts = make_zip_opts(cfg.zip_level, false, 0o755);
    let text_opts = make_zip_opts(cfg.zip_level, false, 0o644);

    // 1. META-INF/com/google/android/update-binary & updater-script
    let ub_src = cfg
        .template_dir
        .join("META-INF/com/google/android/update-binary");
    if !ub_src.is_file() {
        bail!("Template update-binary missing: {}", ub_src.display());
    }
    write_zip_file(&mut zw, "META-INF/com/google/android/update-binary", &ub_src, meta_opts)?;
    zw.start_file("META-INF/com/google/android/updater-script", text_opts)?;
    zw.write_all(updater_script.as_bytes())?;

    // 2. Optional avbctl
    if cfg.vbmeta_mode != "skip" {
        let avb_src = cfg.template_dir.join("META-INF/bin/avbctl");
        if avb_src.is_file() {
            write_zip_file(&mut zw, "META-INF/bin/avbctl", &avb_src, meta_opts)?;
            println!("[build] Bundled avbctl for vbmeta mode: {}", cfg.vbmeta_mode);
        }
    }

    // 3. lptools & dynamic_partitions_op_list (when flashing individual logical partitions)
    if let Some(ref op_text) = op_list {
        for tool in ["lpdump", "lpmake", "lptools"] {
            let src = cfg.template_dir.join(format!("META-INF/bin/lptools/{}", tool));
            if !src.is_file() {
                bail!("Template lptools binary missing: {}", src.display());
            }
            write_zip_file(&mut zw, &format!("META-INF/bin/lptools/{}", tool), &src, meta_opts)?;
        }
        zw.start_file("dynamic_partitions_op_list", text_opts)?;
        zw.write_all(op_text.as_bytes())?;
    }

    // 4. Physical/boot/firmware images under images/
    if !found_physical.is_empty() {
        for part in &found_physical {
            let src = &img_map[part];
            let sz = fs::metadata(src)?.len();
            let opts = make_zip_opts(cfg.zip_level, sz > 3_800_000_000, 0o644);
            write_zip_file(&mut zw, &format!("images/{}.img", part), src, opts)?;
            if cfg.delete_src {
                let _ = fs::remove_file(src);
            }
        }
        println!(
            "[build] Packed {} physical/boot/firmware image(s)",
            found_physical.len()
        );
    }

    // 5. Logical / super images (always Stored for .zst, large_file enabled when >3.8 GB)
    for (zip_entry, src, is_zst) in &logical_zip_sources {
        let sz = fs::metadata(src)?.len();
        let level = if *is_zst { 0 } else { cfg.zip_level };
        let opts = make_zip_opts(level, sz > 3_800_000_000, 0o644);
        write_zip_file(&mut zw, zip_entry, src, opts)?;
    }

    zw.finish()?;

    let final_size = fs::metadata(&cfg.output_zip)?.len();
    println!(
        "[build] Built flashable ZIP: {} ({:.2} MiB) [pack: {}s, total: {}s]",
        cfg.output_zip.display(),
        final_size as f64 / (1024.0 * 1024.0),
        pack_start.elapsed().as_secs(),
        build_start.elapsed().as_secs()
    );
    Ok(())
}

fn make_zip_opts(level: u8, large: bool, mode: u32) -> SimpleFileOptions {
    let opts = if level == 0 {
        SimpleFileOptions::default().compression_method(CompressionMethod::Stored)
    } else {
        SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(level as i64))
    };
    opts.unix_permissions(mode).large_file(large)
}

fn write_zip_file<W: Write + io::Seek>(
    zw: &mut ZipWriter<W>,
    entry_name: &str,
    src_path: &Path,
    opts: SimpleFileOptions,
) -> Result<()> {
    zw.start_file(entry_name, opts)?;
    let f = File::open(src_path).with_context(|| format!("open {}", src_path.display()))?;
    let mut reader = BufReader::with_capacity(4 * 1024 * 1024, f);
    io::copy(&mut reader, zw)?;
    Ok(())
}

fn available_threads() -> u32 {
    std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(4)
        .max(1)
}

fn compress_zstd_file(src: &Path, dst: &Path, level: i32, threads: u32) -> Result<()> {
    let in_f = File::open(src).with_context(|| format!("open {}", src.display()))?;
    let mut reader = BufReader::with_capacity(4 * 1024 * 1024, in_f);
    let out_f = File::create(dst).with_context(|| format!("create {}", dst.display()))?;
    let writer = BufWriter::with_capacity(4 * 1024 * 1024, out_f);

    let mut enc = zstd::stream::write::Encoder::new(writer, level)?;
    if threads > 1 {
        let _ = enc.multithread(threads);
    }
    io::copy(&mut reader, &mut enc)?;
    let mut inner = enc.finish()?;
    inner.flush()?;
    Ok(())
}

fn scan_images(root: &Path) -> Result<BTreeMap<String, PathBuf>> {
    let mut all_files = Vec::new();
    collect_files_bounded(root, 0, 4, &mut all_files)?;
    all_files.sort();

    let mut map: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut logo_bin: Option<PathBuf> = None;

    for path in all_files {
        let fname = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n,
            None => continue,
        };
        if fname.eq_ignore_ascii_case("logo.bin") {
            if logo_bin.is_none() {
                logo_bin = Some(path);
            }
            continue;
        }
        let stem = match fname.strip_suffix(".img") {
            Some(s) if !s.is_empty() => s,
            _ => continue,
        };
        if SKIP_PARTITIONS.contains(&stem) {
            println!("[build] Skipping excluded image: {}.img", stem);
            continue;
        }
        map.entry(stem.to_string()).or_insert(path);
    }

    if !map.contains_key("logo") {
        if let Some(lb) = logo_bin {
            map.insert("logo".to_string(), lb);
        }
    }
    Ok(map)
}

fn collect_files_bounded(dir: &Path, depth: usize, max_depth: usize, out: &mut Vec<PathBuf>) -> Result<()> {
    if depth > max_depth {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(s) = name.to_str() {
            if s.starts_with(".rf_stage.") {
                continue;
            }
        }
        let p = entry.path();
        let ft = entry.file_type()?;
        if ft.is_dir() {
            collect_files_bounded(&p, depth + 1, max_depth, out)?;
        } else if ft.is_file() {
            out.push(p);
        }
    }
    Ok(())
}

fn find_file_named(dir: &Path, target: &str, max_depth: usize) -> Option<PathBuf> {
    let mut files = Vec::new();
    let _ = collect_files_bounded(dir, 0, max_depth, &mut files);
    files.sort();
    files
        .into_iter()
        .find(|p| p.file_name().and_then(|n| n.to_str()) == Some(target))
}

pub fn order_physical_partitions(parts: &[String]) -> Vec<String> {
    let mut sorted = parts.to_vec();
    sorted.sort();
    let mut ordered = Vec::with_capacity(sorted.len());
    for crit in CRITICAL_PHYSICAL_ORDER {
        if sorted.iter().any(|p| p == crit) {
            ordered.push((*crit).to_string());
        }
    }
    for p in sorted {
        if !CRITICAL_PHYSICAL_ORDER.contains(&p.as_str()) {
            ordered.push(p);
        }
    }
    ordered
}

pub fn generate_op_list(logical: &[String], sizes: &BTreeMap<String, u64>) -> String {
    let mut out = String::from("auto_detect_active_slot\n");
    for part in logical {
        let sz = sizes.get(part).copied().unwrap_or(0);
        out.push_str(&format!("resize {} {}\n", part, sz));
    }
    out
}

fn esc(s: &str) -> String {
    s.replace('"', "\\\"")
}

pub fn generate_updater_script(
    cfg: &BuildConfig,
    use_super_img: bool,
    super_is_sparse: bool,
    found_logical: &[String],
    found_physical: &[String],
) -> String {
    let mut s = String::new();
    s.push_str("ui_print \"============================================\"\n");
    s.push_str("ui_print \"Flashing Script By Mehraan\"\n");
    s.push_str(&format!("ui_print \"Device     : {}\"\n", esc(&cfg.device)));
    s.push_str(&format!("ui_print \"Codename   : {}\"\n", esc(&cfg.codename)));
    s.push_str(&format!("ui_print \"Version    : {}\"\n", esc(&cfg.version)));
    if !cfg.maintainer.is_empty() {
        s.push_str(&format!("ui_print \"Maintainer : {}\"\n", esc(&cfg.maintainer)));
    }
    if cfg.vbmeta_mode != "skip" {
        s.push_str(&format!("ui_print \"Vbmeta     : {}\"\n", cfg.vbmeta_mode));
    }
    s.push_str("ui_print \"============================================\"\n");
    s.push_str("ui_print \" \"\n\n");
    s.push_str(&format!("verify_device \"{}\"\n\n", esc(&cfg.codename)));

    if use_super_img {
        s.push_str("show_progress \"0.1\" \"2\"\n");
        s.push_str("ui_print \"- Flashing super...\"\n");
        s.push_str("show_progress \"0.7\" \"40\"\n");
        if cfg.zst_level == 0 {
            if super_is_sparse {
                s.push_str("package_flash_partition \"2\" \"super.img\" \"/dev/block/by-name/super\"\n");
            } else {
                s.push_str("package_extract_file \"super.img\" \"/dev/block/by-name/super\"\n");
            }
        } else {
            s.push_str("package_flash_partition \"0\" \"super.img.zst\" \"/dev/block/by-name/super\"\n");
        }
        s.push('\n');
    } else if !found_logical.is_empty() {
        s.push_str("show_progress \"0.1\" \"5\"\n");
        s.push_str("ui_print \"- Preparing dynamic partitions...\"\n");
        s.push_str("update_dynamic_partitions \"dynamic_partitions_op_list\"\n\n");

        s.push_str("show_progress \"0.7\" \"40\"\n");
        for part in found_logical {
            s.push_str(&format!("ui_print \"- Flashing {}...\"\n", part));
            if cfg.zst_level == 0 {
                s.push_str(&format!(
                    "package_extract_file \"{p}.img\" \"/dev/block/mapper/{p}${{SLOT}}\"\n",
                    p = part
                ));
            } else {
                s.push_str(&format!(
                    "package_flash_partition \"0\" \"{p}.img.zst\" \"/dev/block/mapper/{p}${{SLOT}}\"\n",
                    p = part
                ));
            }
        }
        s.push_str("\nui_print \"- Remapping dynamic partitions...\"\n");
        s.push_str("remap_dynamic_partitions \"dynamic_partitions_op_list\"\n\n");
    }

    if !found_physical.is_empty() {
        s.push_str("show_progress \"0.9\" \"10\"\n");
        s.push_str("ui_print \"- Flashing boot & firmware images...\"\n");
        for part in found_physical {
            s.push_str(&format!("ui_print \"- Flashing {}...\"\n", part));
            if NON_SLOTTED_PARTITIONS.contains(&part.as_str()) {
                s.push_str(&format!(
                    "package_extract_file \"images/{p}.img\" \"/dev/block/by-name/{p}\"\n",
                    p = part
                ));
            } else {
                s.push_str(&format!(
                    "package_extract_file \"images/{p}.img\" \"/dev/block/by-name/{p}${{SLOT}}\"\n",
                    p = part
                ));
                if cfg.both_slots {
                    s.push_str(&format!(
                        "package_extract_file \"images/{p}.img\" \"/dev/block/by-name/{p}${{OTHER_SLOT}}\"\n",
                        p = part
                    ));
                }
            }
        }
        s.push('\n');
    }

    match cfg.vbmeta_mode.as_str() {
        "disable" => {
            s.push_str("show_progress \"0.95\" \"2\"\n");
            s.push_str("ui_print \"- Disabling AVB vbmeta...\"\n");
            s.push_str("disable_vbmeta\n\n");
        }
        "enable" => {
            s.push_str("show_progress \"0.95\" \"2\"\n");
            s.push_str("ui_print \"- Enabling AVB vbmeta...\"\n");
            s.push_str("enable_vbmeta\n\n");
        }
        _ => {}
    }

    s.push_str("sync\n");
    s.push_str("show_progress \"1.0\" \"1\"\n");
    s.push_str("ui_print \" \"\n");
    s.push_str("ui_print \"============================================\"\n");
    s.push_str("ui_print \"Flashing completed successfully!\"\n");
    s.push_str("ui_print \"============================================\"\n");
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use tempfile::tempdir;
    use zip::ZipArchive;

    #[test]
    fn builds_complete_zstd_flashable_zip_with_logo_bin_and_both_slots() {
        let dir = tempdir().unwrap();
        let tpl = dir.path().join("template");
        fs::create_dir_all(tpl.join("META-INF/com/google/android")).unwrap();
        fs::create_dir_all(tpl.join("META-INF/bin/lptools")).unwrap();
        fs::write(tpl.join("META-INF/com/google/android/update-binary"), b"ELF").unwrap();
        for t in ["lpdump", "lpmake", "lptools"] {
            fs::write(tpl.join(format!("META-INF/bin/lptools/{}", t)), b"BIN").unwrap();
        }

        let work = dir.path().join("imgs");
        fs::create_dir_all(&work).unwrap();
        for name in [
            "boot.img",
            "dtbo.img",
            "vbmeta.img",
            "apusys.img",
            "cust.img",
            "system.img",
            "tr_product.img",
            "userdata.img",
        ] {
            fs::write(work.join(name), vec![0x33u8; 8192]).unwrap();
        }
        fs::write(work.join("logo.bin"), vec![0x44u8; 4096]).unwrap();

        let out_zip = dir.path().join("out.zip");
        let cfg = BuildConfig {
            work_dir: work,
            output_zip: out_zip.clone(),
            device: "Infinix GT 20 Pro".into(),
            codename: "X6871".into(),
            version: "16.3.0.155SP22(IN009PF001AZ)".into(),
            maintainer: "Mehraan".into(),
            zst_level: 1,
            zip_level: 0,
            vbmeta_mode: "skip".into(),
            both_slots: true,
            delete_src: false,
            template_dir: tpl,
        };
        build_flashable(&cfg).unwrap();

        let mut za = ZipArchive::new(File::open(&out_zip).unwrap()).unwrap();
        let names: Vec<String> = (0..za.len()).map(|i| za.by_index(i).unwrap().name().to_string()).collect();
        assert_eq!(names[0], "META-INF/com/google/android/update-binary");
        assert!(names.contains(&"system.img.zst".to_string()));
        assert!(names.contains(&"tr_product.img.zst".to_string()));
        assert!(names.contains(&"images/logo.img".to_string()));
        assert!(!names.contains(&"images/userdata.img".to_string()));

        // Verify .zst entry is Stored (never double-compressed) and decompresses cleanly
        {
            let mut zentry = za.by_name("system.img.zst").unwrap();
            assert_eq!(zentry.compression(), CompressionMethod::Stored);
            let mut dec = Vec::new();
            zstd::stream::read::Decoder::new(&mut zentry)
                .unwrap()
                .read_to_end(&mut dec)
                .unwrap();
            assert_eq!(dec, vec![0x33u8; 8192]);
        }

        let mut script = String::new();
        za.by_name("META-INF/com/google/android/updater-script")
            .unwrap()
            .read_to_string(&mut script)
            .unwrap();
        assert!(script.contains("remap_dynamic_partitions \"dynamic_partitions_op_list\""));
        assert!(script.contains("\"/dev/block/by-name/logo${SLOT}\""));
        assert!(script.contains("\"/dev/block/by-name/logo${OTHER_SLOT}\""));
        assert!(script.contains("\"/dev/block/by-name/cust\""));
        assert!(!script.contains("cust${OTHER_SLOT}"));
        assert!(script.find("images/boot.img").unwrap() < script.find("images/apusys.img").unwrap());
    }
}
