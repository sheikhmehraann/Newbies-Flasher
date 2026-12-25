use crate::recovery::RecoveryUi;
use anyhow::{Context, Result, bail};
use byteorder::{LittleEndian, ReadBytesExt};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};
use zip::ZipArchive;

const LPTOOLS_FALLBACK_BIN: &str = "/tmp/lptools";
const SYSTEM_LPTOOLS_PATHS: &[&str] = &[
    "/system/bin/lptools",
    "/sbin/lptools",
    "/vendor/bin/lptools",
];
const SUPER_BLOCK_PATH: &str = "/dev/block/by-name/super";
const LP_GEOMETRY_MAGIC: u32 = 0x616c_4467;
const LP_HEADER_MAGIC: u32 = 0x414c_5030;
const LP_HEADER_SIZE: usize = 256;
const LP_GEOMETRY_SIZE: u64 = 4096;
const LP_RESERVED_BYTES: u64 = 4096;
const LP_TARGET_TYPE_LINEAR: u32 = 0;

const FALLBACK_LOGICAL_BASES: &[&str] = &[
    "system",
    "system_ext",
    "system_dlkm",
    "vendor",
    "vendor_dlkm",
    "product",
    "odm",
    "odm_dlkm",
    "tr_mi",
    "tr_theme",
    "tr_carrier",
    "tr_company",
    "tr_manifest",
    "tr_misc",
    "tr_overlayfs",
    "tr_preload",
    "tr_product",
    "tr_region",
    "mcf_ota",
];

static LPTOOLS_BIN_PATH: OnceLock<String> = OnceLock::new();

fn is_usable_lptools_output(ok: bool, combined: &str) -> bool {
    if combined.contains("CANNOT LINK EXECUTABLE")
        || combined.contains("cannot locate symbol")
    {
        return false;
    }
    ok || (combined.contains("Usage:") && combined.contains("create") && combined.contains("map"))
}

fn probe_lptools(path: &str) -> bool {
    if !Path::new(path).exists() {
        return false;
    }
    let Ok(out) = Command::new(path).output() else {
        return false;
    };
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    is_usable_lptools_output(out.status.success(), &combined)
}

fn ensure_lptools(archive: &mut ZipArchive<File>) -> Result<&'static str> {
    if let Some(resolved) = LPTOOLS_BIN_PATH.get() {
        return Ok(resolved.as_str());
    }

    for &cand in SYSTEM_LPTOOLS_PATHS {
        if probe_lptools(cand) {
            let _ = LPTOOLS_BIN_PATH.set(cand.to_string());
            return Ok(LPTOOLS_BIN_PATH.get().map(String::as_str).unwrap_or(cand));
        }
    }

    let dest = Path::new(LPTOOLS_FALLBACK_BIN);
    let mut entry = archive
        .by_name("META-INF/bin/lptools/lptools")
        .context("missing META-INF/bin/lptools/lptools")?;
    let mut out = File::create(dest)?;
    io::copy(&mut entry, &mut out)?;
    out.flush()?;
    fs::set_permissions(dest, fs::Permissions::from_mode(0o755))?;
    let _ = LPTOOLS_BIN_PATH.set(LPTOOLS_FALLBACK_BIN.to_string());
    Ok(LPTOOLS_BIN_PATH
        .get()
        .map(String::as_str)
        .unwrap_or(LPTOOLS_FALLBACK_BIN))
}

fn unmount_known_partitions() {
    let prefixes = [
        "/system",
        "/system_root",
        "/system_ext",
        "/vendor",
        "/product",
        "/odm",
        "/my_",
        "/mi_ext",
        "/tr_",
        "/mcf_ota",
    ];
    let Ok(mounts) = fs::read_to_string("/proc/mounts") else {
        return;
    };
    let mut targets: Vec<String> = mounts
        .lines()
        .filter_map(|l| l.split_whitespace().nth(1))
        .filter(|mp| {
            prefixes
                .iter()
                .any(|p| *mp == *p || mp.starts_with(&format!("{}/", p)) || mp.starts_with(p))
        })
        .map(String::from)
        .collect();
    targets.sort_by_key(|b| std::cmp::Reverse(b.len()));
    targets.dedup();

    for mp in targets {
        if let Ok(cstr) = CString::new(mp.as_str()) {
            unsafe {
                if libc::umount2(cstr.as_ptr(), libc::MNT_DETACH) != 0 {
                    let _ = libc::umount2(cstr.as_ptr(), libc::MNT_FORCE);
                }
            }
        }
    }
}

fn wait_for_path(path: &Path, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if path.exists() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    path.exists()
}

fn run_lptools(args: &[&str]) -> Result<String> {
    let bin = LPTOOLS_BIN_PATH
        .get()
        .map(String::as_str)
        .unwrap_or(LPTOOLS_FALLBACK_BIN);
    let out = Command::new(bin)
        .args(args)
        .output()
        .with_context(|| format!("failed to exec {} {:?}", bin, args))?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if !out.status.success() {
        bail!("lptools {:?} failed: {}", args, combined.trim());
    }
    Ok(combined)
}

fn read_exact_at(file: &mut File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(buf)
}

fn read_lp_geometry(file: &mut File, offset: u64) -> Option<(u64, u32)> {
    let mut head = [0u8; 52];
    read_exact_at(file, offset, &mut head).ok()?;
    if u32::from_le_bytes(head[0..4].try_into().ok()?) != LP_GEOMETRY_MAGIC {
        return None;
    }
    let struct_size = u32::from_le_bytes(head[4..8].try_into().ok()?) as usize;
    if !(52..=4096).contains(&struct_size) {
        return None;
    }
    let mut full = vec![0u8; struct_size];
    read_exact_at(file, offset, &mut full).ok()?;
    let expected = full[8..40].to_vec();
    full[8..40].fill(0);
    if Sha256::digest(&full).as_slice() != expected.as_slice() {
        return None;
    }
    let max_size = u32::from_le_bytes(full[40..44].try_into().ok()?) as u64;
    let slot_count = u32::from_le_bytes(full[44..48].try_into().ok()?);
    if !(256..=4 * 1024 * 1024).contains(&max_size) || slot_count == 0 {
        return None;
    }
    Some((max_size, slot_count))
}

fn read_slot_partitions(file: &mut File, slot_offset: u64, max_size: u64, out: &mut HashSet<String>) {
    let mut probe = [0u8; 104];
    if read_exact_at(file, slot_offset, &mut probe).is_err() {
        return;
    }
    if probe[0..4] != LP_HEADER_MAGIC.to_le_bytes() {
        return;
    }
    let header_size = u32::from_le_bytes(probe[8..12].try_into().unwrap_or([0; 4])) as usize;
    let tables_size = u32::from_le_bytes(probe[44..48].try_into().unwrap_or([0; 4])) as usize;
    if !(104..=4096).contains(&header_size) || (header_size as u64 + tables_size as u64) > max_size {
        return;
    }

    let mut hdr = vec![0u8; header_size];
    if read_exact_at(file, slot_offset, &mut hdr).is_err() {
        return;
    }
    let expected_hdr = hdr[12..44].to_vec();
    let expected_tbl = hdr[48..80].to_vec();
    hdr[12..44].fill(0);
    if Sha256::digest(&hdr).as_slice() != expected_hdr.as_slice() {
        return;
    }

    let mut tables = vec![0u8; tables_size];
    if read_exact_at(file, slot_offset + header_size as u64, &mut tables).is_err() {
        return;
    }
    if Sha256::digest(&tables).as_slice() != expected_tbl.as_slice() {
        return;
    }

    let mut cur = Cursor::new(&hdr[80..92]);
    let Ok(offset) = cur.read_u32::<LittleEndian>().map(|v| v as usize) else {
        return;
    };
    let Ok(num_entries) = cur.read_u32::<LittleEndian>().map(|v| v as usize) else {
        return;
    };
    let Ok(entry_size) = cur.read_u32::<LittleEndian>().map(|v| v as usize) else {
        return;
    };
    if entry_size < 52 || num_entries > 1024 {
        return;
    }

    for i in 0..num_entries {
        let base = offset.saturating_add(i.saturating_mul(entry_size));
        if base.saturating_add(52) > tables.len() {
            break;
        }
        let raw_name = &tables[base..base + 36];
        let nul = raw_name.iter().position(|&b| b == 0).unwrap_or(36);
        let name = String::from_utf8_lossy(&raw_name[..nul]).trim().to_string();
        if !name.is_empty() {
            out.insert(name);
        }
    }
}

fn read_super_partition_names(super_path: &Path) -> Vec<String> {
    let Ok(mut file) = File::open(super_path) else {
        return Vec::new();
    };
    let candidates = [
        (LP_RESERVED_BYTES, LP_RESERVED_BYTES + LP_GEOMETRY_SIZE * 2),
        (LP_RESERVED_BYTES + LP_GEOMETRY_SIZE, LP_RESERVED_BYTES + LP_GEOMETRY_SIZE * 2),
        (0, LP_GEOMETRY_SIZE * 2),
        (LP_GEOMETRY_SIZE, LP_GEOMETRY_SIZE * 2),
    ];

    for (geom_off, meta_base) in candidates {
        if let Some((max_size, slot_count)) = read_lp_geometry(&mut file, geom_off) {
            let mut found = HashSet::new();
            for slot_idx in 0..slot_count.min(4) {
                let slot_off = meta_base + u64::from(slot_idx) * max_size;
                read_slot_partitions(&mut file, slot_off, max_size, &mut found);
            }
            if !found.is_empty() {
                let mut names: Vec<String> = found.into_iter().collect();
                names.sort();
                return names;
            }
        }
    }
    Vec::new()
}

#[derive(Clone)]
struct SuperBlockDevice {
    first_logical_sector: u64,
    alignment: u32,
    alignment_offset: u32,
    size: u64,
    partition_name: [u8; 36],
    flags: u32,
}

#[derive(Clone)]
struct SuperTemplate {
    max_size: u64,
    slot_count: u32,
    logical_block_size: u32,
    header_flags: u32,
    block_devices: Vec<SuperBlockDevice>,
}

fn read_super_template(super_path: &Path) -> Option<SuperTemplate> {
    let mut file = File::open(super_path).ok()?;
    let candidates = [
        (LP_RESERVED_BYTES, LP_RESERVED_BYTES + LP_GEOMETRY_SIZE * 2),
        (LP_RESERVED_BYTES + LP_GEOMETRY_SIZE, LP_RESERVED_BYTES + LP_GEOMETRY_SIZE * 2),
    ];

    for (geom_off, meta_base) in candidates {
        let Some((max_size, slot_count)) = read_lp_geometry(&mut file, geom_off) else {
            continue;
        };
        let mut geom_head = [0u8; 52];
        if read_exact_at(&mut file, geom_off, &mut geom_head).is_err() {
            continue;
        }
        let logical_block_size = u32::from_le_bytes(geom_head[48..52].try_into().ok()?);

        for slot_idx in 0..slot_count.min(4) {
            let slot_off = meta_base + u64::from(slot_idx) * max_size;
            let mut probe = [0u8; 132];
            if read_exact_at(&mut file, slot_off, &mut probe).is_err() {
                continue;
            }
            if probe[0..4] != LP_HEADER_MAGIC.to_le_bytes() {
                continue;
            }
            let header_size = u32::from_le_bytes(probe[8..12].try_into().ok()?) as usize;
            let tables_size = u32::from_le_bytes(probe[44..48].try_into().ok()?) as usize;
            if !(132..=4096).contains(&header_size)
                || (header_size as u64 + tables_size as u64) > max_size
            {
                continue;
            }
            let mut hdr = vec![0u8; header_size];
            if read_exact_at(&mut file, slot_off, &mut hdr).is_err() {
                continue;
            }
            let expected_hdr = hdr[12..44].to_vec();
            let expected_tbl = hdr[48..80].to_vec();
            hdr[12..44].fill(0);
            if Sha256::digest(&hdr).as_slice() != expected_hdr.as_slice() {
                continue;
            }
            let mut tables = vec![0u8; tables_size];
            if read_exact_at(&mut file, slot_off + header_size as u64, &mut tables).is_err() {
                continue;
            }
            if Sha256::digest(&tables).as_slice() != expected_tbl.as_slice() {
                continue;
            }

            let bdev_off = u32::from_le_bytes(hdr[116..120].try_into().ok()?) as usize;
            let bdev_num = u32::from_le_bytes(hdr[120..124].try_into().ok()?) as usize;
            let bdev_es = u32::from_le_bytes(hdr[124..128].try_into().ok()?) as usize;
            if bdev_num == 0 || bdev_es < 64 {
                continue;
            }
            let header_flags = u32::from_le_bytes(hdr[128..132].try_into().ok()?);

            let mut block_devices = Vec::with_capacity(bdev_num);
            for i in 0..bdev_num {
                let off = bdev_off.saturating_add(i.saturating_mul(bdev_es));
                if off + 64 > tables.len() {
                    break;
                }
                let mut pname = [0u8; 36];
                pname.copy_from_slice(&tables[off + 24..off + 60]);
                block_devices.push(SuperBlockDevice {
                    first_logical_sector: u64::from_le_bytes(tables[off..off + 8].try_into().ok()?),
                    alignment: u32::from_le_bytes(tables[off + 8..off + 12].try_into().ok()?),
                    alignment_offset: u32::from_le_bytes(
                        tables[off + 12..off + 16].try_into().ok()?,
                    ),
                    size: u64::from_le_bytes(tables[off + 16..off + 24].try_into().ok()?),
                    partition_name: pname,
                    flags: u32::from_le_bytes(tables[off + 60..off + 64].try_into().ok()?),
                });
            }
            if !block_devices.is_empty() && block_devices[0].size > 0 {
                return Some(SuperTemplate {
                    max_size,
                    slot_count,
                    logical_block_size,
                    header_flags,
                    block_devices,
                });
            }
        }
    }
    None
}

fn align_up_u64(val: u64, align: u64) -> u64 {
    if align <= 1 {
        return val;
    }
    let rem = val % align;
    if rem == 0 { val } else { val + (align - rem) }
}

fn apply_ops_to_super(
    super_path: &Path,
    tpl: &SuperTemplate,
    ops: &[Vec<String>],
    slot: &str,
) -> Result<Vec<(String, u64, u64)>> {
    let bdev = &tpl.block_devices[0];
    let blk_bytes = u64::from(tpl.logical_block_size.max(4096));
    let align_bytes = u64::from(bdev.alignment).max(blk_bytes);
    let align_sectors = (align_bytes / 512).max(1);
    let blk_sectors = (blk_bytes / 512).max(1);
    let total_sectors = bdev.size / 512;
    if total_sectors <= bdev.first_logical_sector {
        bail!("super block device size {} too small", bdev.size);
    }

    let first_bytes = bdev.first_logical_sector * 512;
    let allocatable_bytes = if bdev.size > first_bytes * 2 {
        ((bdev.size - first_bytes * 2) / align_bytes) * align_bytes
    } else {
        bdev.size - first_bytes
    };

    let mut ordered_parts: Vec<String> = Vec::new();
    let mut part_sizes: HashMap<String, u64> = HashMap::new();
    for tokens in ops {
        if tokens.is_empty() {
            continue;
        }
        match tokens[0].as_str() {
            "remove_all_groups" => {
                ordered_parts.clear();
                part_sizes.clear();
            }
            "remove" if tokens.len() >= 2 => {
                ordered_parts.retain(|p| p != &tokens[1]);
                part_sizes.remove(&tokens[1]);
            }
            "add" if tokens.len() >= 2 => {
                let name = &tokens[1];
                if !ordered_parts.contains(name) {
                    ordered_parts.push(name.clone());
                }
                let sz = tokens
                    .get(2)
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                part_sizes.entry(name.clone()).or_insert(sz);
            }
            "resize" if tokens.len() >= 3 => {
                let name = &tokens[1];
                if !ordered_parts.contains(name) {
                    ordered_parts.push(name.clone());
                }
                let sz: u64 = tokens[2]
                    .parse()
                    .with_context(|| format!("invalid partition size '{}'", tokens[2]))?;
                part_sizes.insert(name.clone(), sz);
            }
            _ => {}
        }
    }

    let group_names = ["default", "main_a", "main_b"];
    let active_group_idx: u32 = if slot == "_b" { 2 } else { 1 };

    let mut cur_sector = bdev.first_logical_sector;
    let mut part_entries: Vec<u8> = Vec::new();
    let mut extent_entries: Vec<u8> = Vec::new();
    let mut mapped_specs: Vec<(String, u64, u64)> = Vec::new();

    for name in &ordered_parts {
        let req_bytes = part_sizes.get(name).copied().unwrap_or(0);
        let raw_sectors = req_bytes.div_ceil(512);
        let num_sectors = align_up_u64(raw_sectors, blk_sectors);

        let first_ext_idx = (extent_entries.len() / 24) as u32;
        let num_exts = if num_sectors > 0 {
            let offset_from_first = align_up_u64(cur_sector - bdev.first_logical_sector, align_sectors);
            cur_sector = bdev.first_logical_sector + offset_from_first;
            if cur_sector + num_sectors > total_sectors {
                bail!(
                    "not enough space in super for {} ({} sectors needed, {} total)",
                    name,
                    cur_sector + num_sectors,
                    total_sectors
                );
            }
            let mut ext = [0u8; 24];
            ext[0..8].copy_from_slice(&num_sectors.to_le_bytes());
            ext[8..12].copy_from_slice(&LP_TARGET_TYPE_LINEAR.to_le_bytes());
            ext[12..20].copy_from_slice(&cur_sector.to_le_bytes());
            ext[20..24].copy_from_slice(&0u32.to_le_bytes());
            extent_entries.extend_from_slice(&ext);

            mapped_specs.push((name.clone(), num_sectors, cur_sector));
            cur_sector += num_sectors;
            1u32
        } else {
            0u32
        };

        let grp_idx = if name.ends_with("_b") {
            2u32
        } else if name.ends_with("_a") {
            1u32
        } else {
            active_group_idx
        };

        let mut pentry = [0u8; 52];
        let nb = name.as_bytes();
        let clen = nb.len().min(36);
        pentry[..clen].copy_from_slice(&nb[..clen]);
        pentry[36..40].copy_from_slice(&0u32.to_le_bytes());
        pentry[40..44].copy_from_slice(&first_ext_idx.to_le_bytes());
        pentry[44..48].copy_from_slice(&num_exts.to_le_bytes());
        pentry[48..52].copy_from_slice(&grp_idx.to_le_bytes());
        part_entries.extend_from_slice(&pentry);
    }

    let mut group_entries: Vec<u8> = Vec::new();
    for (idx, gname) in group_names.iter().enumerate() {
        let mut gentry = [0u8; 48];
        let gb = gname.as_bytes();
        gentry[..gb.len().min(36)].copy_from_slice(&gb[..gb.len().min(36)]);
        let max_sz = if idx == 0 { 0u64 } else { allocatable_bytes };
        gentry[40..48].copy_from_slice(&max_sz.to_le_bytes());
        group_entries.extend_from_slice(&gentry);
    }

    let mut bdev_entries: Vec<u8> = Vec::new();
    for bd in &tpl.block_devices {
        let mut bentry = [0u8; 64];
        bentry[0..8].copy_from_slice(&bd.first_logical_sector.to_le_bytes());
        bentry[8..12].copy_from_slice(&bd.alignment.to_le_bytes());
        bentry[12..16].copy_from_slice(&bd.alignment_offset.to_le_bytes());
        bentry[16..24].copy_from_slice(&bd.size.to_le_bytes());
        bentry[24..60].copy_from_slice(&bd.partition_name);
        bentry[60..64].copy_from_slice(&bd.flags.to_le_bytes());
        bdev_entries.extend_from_slice(&bentry);
    }

    let p_off = 0u32;
    let e_off = part_entries.len() as u32;
    let g_off = e_off + extent_entries.len() as u32;
    let b_off = g_off + group_entries.len() as u32;

    let mut tables = Vec::with_capacity(
        part_entries.len() + extent_entries.len() + group_entries.len() + bdev_entries.len(),
    );
    tables.extend_from_slice(&part_entries);
    tables.extend_from_slice(&extent_entries);
    tables.extend_from_slice(&group_entries);
    tables.extend_from_slice(&bdev_entries);

    if (LP_HEADER_SIZE + tables.len()) as u64 > tpl.max_size {
        bail!("liblp tables exceed metadata_max_size {}", tpl.max_size);
    }

    let tsum = Sha256::digest(&tables);
    let mut hdr = [0u8; LP_HEADER_SIZE];
    hdr[0..4].copy_from_slice(&LP_HEADER_MAGIC.to_le_bytes());
    hdr[4..6].copy_from_slice(&10u16.to_le_bytes());
    hdr[6..8].copy_from_slice(&2u16.to_le_bytes());
    hdr[8..12].copy_from_slice(&(LP_HEADER_SIZE as u32).to_le_bytes());
    hdr[44..48].copy_from_slice(&(tables.len() as u32).to_le_bytes());
    hdr[48..80].copy_from_slice(&tsum);
    hdr[80..84].copy_from_slice(&p_off.to_le_bytes());
    hdr[84..88].copy_from_slice(&((part_entries.len() / 52) as u32).to_le_bytes());
    hdr[88..92].copy_from_slice(&52u32.to_le_bytes());
    hdr[92..96].copy_from_slice(&e_off.to_le_bytes());
    hdr[96..100].copy_from_slice(&((extent_entries.len() / 24) as u32).to_le_bytes());
    hdr[100..104].copy_from_slice(&24u32.to_le_bytes());
    hdr[104..108].copy_from_slice(&g_off.to_le_bytes());
    hdr[108..112].copy_from_slice(&(group_names.len() as u32).to_le_bytes());
    hdr[112..116].copy_from_slice(&48u32.to_le_bytes());
    hdr[116..120].copy_from_slice(&b_off.to_le_bytes());
    hdr[120..124].copy_from_slice(&(tpl.block_devices.len() as u32).to_le_bytes());
    hdr[124..128].copy_from_slice(&64u32.to_le_bytes());
    hdr[128..132].copy_from_slice(&tpl.header_flags.to_le_bytes());
    let hsum = Sha256::digest(hdr);
    hdr[12..44].copy_from_slice(&hsum);

    let mut slot_blob = vec![0u8; tpl.max_size as usize];
    slot_blob[..LP_HEADER_SIZE].copy_from_slice(&hdr);
    slot_blob[LP_HEADER_SIZE..LP_HEADER_SIZE + tables.len()].copy_from_slice(&tables);

    let mut file = OpenOptions::new().read(true).write(true).open(super_path)?;
    let meta_base = LP_RESERVED_BYTES + LP_GEOMETRY_SIZE * 2;
    for slot_idx in 0..tpl.slot_count.min(4) {
        file.seek(SeekFrom::Start(meta_base + u64::from(slot_idx) * tpl.max_size))?;
        file.write_all(&slot_blob)?;
    }
    file.sync_all()?;

    Ok(mapped_specs)
}

fn collect_purge_targets(ops: &[Vec<String>], super_path: &Path) -> Vec<String> {
    let super_names = read_super_partition_names(super_path);
    let has_super = !super_names.is_empty();
    let mut targets: HashSet<String> = super_names.into_iter().collect();

    for tokens in ops {
        if matches!(
            tokens.first().map(|s| s.as_str()),
            Some("add" | "resize" | "remove")
        ) && tokens.len() >= 2
        {
            targets.insert(tokens[1].clone());
            if !has_super {
                let base = tokens[1]
                    .strip_suffix("_a")
                    .or_else(|| tokens[1].strip_suffix("_b"))
                    .unwrap_or(&tokens[1]);
                targets.insert(base.to_string());
                targets.insert(format!("{}_a", base));
                targets.insert(format!("{}_b", base));
            }
        }
    }

    if !has_super {
        for base in FALLBACK_LOGICAL_BASES {
            targets.insert((*base).to_string());
            targets.insert(format!("{}_a", base));
            targets.insert(format!("{}_b", base));
        }
    }

    let mut out: Vec<String> = targets.into_iter().collect();
    out.sort();
    out
}

fn clear_existing_super_partitions(ops: &[Vec<String>], super_path: &Path) {
    let _ = run_lptools(&["clear-cow"]);
    for name in collect_purge_targets(ops, super_path) {
        let _ = run_lptools(&["unmap", &name]);
        let _ = run_lptools(&["remove", &name]);
    }
}

fn map_partition(name: &str, ui: &mut RecoveryUi) -> Result<()> {
    let dev = Path::new("/dev/block/mapper").join(name);
    if !dev.exists() {
        run_lptools(&["map", name])?;
    }
    if !wait_for_path(&dev, Duration::from_secs(5)) {
        ui.print(&format!("Warning: {} did not appear within 5s", dev.display()));
    }
    Ok(())
}

fn parse_op_list(raw: &str, slot: &str) -> Vec<Vec<String>> {
    raw.lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| {
            l.replace("${SLOT}", slot)
                .replace("$SLOT", slot)
                .split_whitespace()
                .map(String::from)
                .collect()
        })
        .collect()
}

pub fn update_dynamic_partitions(
    archive: &mut ZipArchive<File>,
    op_list_entry: &str,
    slot: &str,
    ui: &mut RecoveryUi,
) -> Result<()> {
    ensure_lptools(archive)?;
    unmount_known_partitions();

    let mut content = String::new();
    archive
        .by_name(op_list_entry)
        .with_context(|| format!("missing {}", op_list_entry))?
        .read_to_string(&mut content)?;

    let ops = parse_op_list(&content, slot);
    let super_path = Path::new(SUPER_BLOCK_PATH);
    if let Some(tpl) = read_super_template(super_path) {
        let _ = run_lptools(&["clear-cow"]);
        for name in collect_purge_targets(&ops, super_path) {
            let _ = run_lptools(&["unmap", &name]);
        }
        let mapped_specs = apply_ops_to_super(super_path, &tpl, &ops, slot)?;
        for (part, _, _) in mapped_specs {
            map_partition(&part, ui)?;
        }
        return Ok(());
    }

    let mut target_sizes: HashMap<String, String> = HashMap::new();
    for tokens in &ops {
        if tokens.first().map(|s| s.as_str()) == Some("resize") && tokens.len() >= 3 {
            target_sizes.insert(tokens[1].clone(), tokens[2].clone());
        }
    }

    let mut cleared_super = false;
    let mut ensured_unlimited = false;
    let mut created_with_size: HashMap<String, String> = HashMap::new();

    for tokens in &ops {
        if tokens.is_empty() {
            continue;
        }
        match tokens[0].as_str() {
            "remove_all_groups" => {
                if !cleared_super {
                    clear_existing_super_partitions(&ops, Path::new(SUPER_BLOCK_PATH));
                    cleared_super = true;
                }
                if !ensured_unlimited {
                    let _ = run_lptools(&["unlimited-group"]);
                    ensured_unlimited = true;
                }
            }
            "remove_group" | "add_group" | "resize_group" => {
                if !ensured_unlimited {
                    let _ = run_lptools(&["unlimited-group"]);
                    ensured_unlimited = true;
                }
            }
            "remove" if tokens.len() >= 2 => {
                let _ = run_lptools(&["unmap", &tokens[1]]);
                let _ = run_lptools(&["remove", &tokens[1]]);
                created_with_size.remove(&tokens[1]);
            }
            "add" if tokens.len() >= 2 => {
                if !ensured_unlimited {
                    let _ = run_lptools(&["unlimited-group"]);
                    ensured_unlimited = true;
                }
                let part = &tokens[1];
                let _ = run_lptools(&["unmap", part]);
                let _ = run_lptools(&["remove", part]);

                let size = target_sizes
                    .get(part)
                    .map(String::as_str)
                    .or_else(|| {
                        tokens
                            .get(2)
                            .filter(|s| s.parse::<u64>().is_ok())
                            .map(String::as_str)
                    })
                    .unwrap_or("0");

                run_lptools(&["create", part, size])?;
                if size != "0" {
                    created_with_size.insert(part.clone(), size.to_string());
                    map_partition(part, ui)?;
                }
            }
            "resize" if tokens.len() >= 3 => {
                let part = &tokens[1];
                let size = &tokens[2];
                let already_sized = created_with_size
                    .get(part)
                    .is_some_and(|prev| prev == size);
                if !already_sized {
                    let _ = run_lptools(&["unmap", part]);
                    run_lptools(&["resize", part, size])?;
                    created_with_size.insert(part.clone(), size.to_string());
                }
                map_partition(part, ui)?;
            }
            _ => {}
        }
    }

    Ok(())
}

pub fn remap_dynamic_partitions(
    archive: &mut ZipArchive<File>,
    op_list_entry: &str,
    slot: &str,
) -> Result<()> {
    ensure_lptools(archive)?;
    let mut content = String::new();
    archive.by_name(op_list_entry)?.read_to_string(&mut content)?;

    let mut seen = HashSet::new();
    for tokens in parse_op_list(&content, slot) {
        if matches!(tokens.first().map(|s| s.as_str()), Some("add" | "resize"))
            && tokens.len() >= 2
            && seen.insert(tokens[1].clone())
        {
            let dev = Path::new("/dev/block/mapper").join(&tokens[1]);
            let _ = run_lptools(&["unmap", &tokens[1]]);
            let _ = run_lptools(&["map", &tokens[1]]);
            let _ = wait_for_path(&dev, Duration::from_secs(3));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    fn build_synthetic_super(names: &[&str]) -> Vec<u8> {
        let mut raw = vec![0u8; 256 * 1024];

        let mut geom = [0u8; 52];
        geom[0..4].copy_from_slice(&LP_GEOMETRY_MAGIC.to_le_bytes());
        geom[4..8].copy_from_slice(&52u32.to_le_bytes());
        geom[40..44].copy_from_slice(&65536u32.to_le_bytes());
        geom[44..48].copy_from_slice(&2u32.to_le_bytes());
        geom[48..52].copy_from_slice(&4096u32.to_le_bytes());
        let gsum = Sha256::digest(geom);
        geom[8..40].copy_from_slice(&gsum);
        raw[4096..4148].copy_from_slice(&geom);

        let mut tables = Vec::new();
        for &name in names {
            let mut entry = [0u8; 52];
            let nb = name.as_bytes();
            let copy_len = nb.len().min(36);
            entry[..copy_len].copy_from_slice(&nb[..copy_len]);
            tables.extend_from_slice(&entry);
        }
        let tsum = Sha256::digest(&tables);

        let mut hdr = [0u8; 256];
        hdr[0..4].copy_from_slice(&LP_HEADER_MAGIC.to_le_bytes());
        hdr[4..6].copy_from_slice(&10u16.to_le_bytes());
        hdr[6..8].copy_from_slice(&2u16.to_le_bytes());
        hdr[8..12].copy_from_slice(&256u32.to_le_bytes());
        hdr[44..48].copy_from_slice(&(tables.len() as u32).to_le_bytes());
        hdr[48..80].copy_from_slice(&tsum);
        hdr[80..84].copy_from_slice(&0u32.to_le_bytes());
        hdr[84..88].copy_from_slice(&(names.len() as u32).to_le_bytes());
        hdr[88..92].copy_from_slice(&52u32.to_le_bytes());
        let hsum = Sha256::digest(hdr);
        hdr[12..44].copy_from_slice(&hsum);

        raw[12288..12544].copy_from_slice(&hdr);
        raw[12544..12544 + tables.len()].copy_from_slice(&tables);
        raw
    }

    #[test]
    fn expands_slot_in_op_list() {
        let raw = "# comment\nadd system${SLOT} main\nresize system$SLOT 4096\n";
        let ops = parse_op_list(raw, "_a");
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0], vec!["add", "system_a", "main"]);
        assert_eq!(ops[1], vec!["resize", "system_a", "4096"]);
    }

    #[test]
    fn reads_partition_names_from_liblp_super() {
        let mut tmp = NamedTempFile::new().unwrap();
        let bytes = build_synthetic_super(&["system_a", "system_b", "tr_mi_a", "mcf_ota_a"]);
        tmp.write_all(&bytes).unwrap();

        let names = read_super_partition_names(tmp.path());
        assert_eq!(names, vec!["mcf_ota_a", "system_a", "system_b", "tr_mi_a"]);

        let ops = parse_op_list("add product${SLOT} main\nresize product$SLOT 4096\n", "_a");
        let purge = collect_purge_targets(&ops, tmp.path());
        assert!(purge.contains(&"tr_mi_a".to_string()));
        assert!(purge.contains(&"mcf_ota_a".to_string()));
        assert!(purge.contains(&"product_a".to_string()));
        assert!(!purge.contains(&"userdata".to_string()));
        assert!(!purge.contains(&"preloader_raw_a".to_string()));
    }

    #[test]
    fn rejects_broken_linker_lptools_and_accepts_usage() {
        assert!(!is_usable_lptools_output(
            false,
            "linker: CANNOT LINK EXECUTABLE \"/tmp/lptools\": cannot locate symbol \"foo\""
        ));
        assert!(is_usable_lptools_output(
            false,
            "Usage: /system/bin/lptools <create|remove|resize|replace|map|unmap|free>"
        ));
        assert!(is_usable_lptools_output(true, ""));
    }

    #[test]
    fn rewrites_real_super_template_and_verifies_checksums() {
        let mut tmp = NamedTempFile::new().unwrap();
        let mut raw = vec![0u8; 256 * 1024];

        let mut geom = [0u8; 52];
        geom[0..4].copy_from_slice(&LP_GEOMETRY_MAGIC.to_le_bytes());
        geom[4..8].copy_from_slice(&52u32.to_le_bytes());
        geom[40..44].copy_from_slice(&65536u32.to_le_bytes());
        geom[44..48].copy_from_slice(&2u32.to_le_bytes());
        geom[48..52].copy_from_slice(&4096u32.to_le_bytes());
        let gsum = Sha256::digest(geom);
        geom[8..40].copy_from_slice(&gsum);
        raw[4096..4148].copy_from_slice(&geom);
        raw[8192..8244].copy_from_slice(&geom);

        let mut bdev = [0u8; 64];
        bdev[0..8].copy_from_slice(&2048u64.to_le_bytes());
        bdev[8..12].copy_from_slice(&524288u32.to_le_bytes());
        bdev[16..24].copy_from_slice(&(12u64 * 1024 * 1024 * 1024).to_le_bytes());
        bdev[24..29].copy_from_slice(b"super");
        let bsum = Sha256::digest(bdev);
        let mut hdr = [0u8; 256];
        hdr[0..4].copy_from_slice(&LP_HEADER_MAGIC.to_le_bytes());
        hdr[4..6].copy_from_slice(&10u16.to_le_bytes());
        hdr[6..8].copy_from_slice(&2u16.to_le_bytes());
        hdr[8..12].copy_from_slice(&256u32.to_le_bytes());
        hdr[44..48].copy_from_slice(&64u32.to_le_bytes());
        hdr[48..80].copy_from_slice(&bsum);
        hdr[116..120].copy_from_slice(&0u32.to_le_bytes());
        hdr[120..124].copy_from_slice(&1u32.to_le_bytes());
        hdr[124..128].copy_from_slice(&64u32.to_le_bytes());
        hdr[128..132].copy_from_slice(&1u32.to_le_bytes());
        let hsum = Sha256::digest(hdr);
        hdr[12..44].copy_from_slice(&hsum);
        raw[12288..12544].copy_from_slice(&hdr);
        raw[12544..12608].copy_from_slice(&bdev);
        tmp.write_all(&raw).unwrap();

        let tpl = read_super_template(tmp.path()).unwrap();
        let ops = parse_op_list(
            "remove_all_groups\nadd_group main 12288\nadd odm${SLOT} main\nresize odm${SLOT} 4096\nadd system${SLOT} main\nresize system${SLOT} 8192\n",
            "_a",
        );
        let mapped = apply_ops_to_super(tmp.path(), &tpl, &ops, "_a").unwrap();
        assert_eq!(mapped, vec![("odm_a".into(), 8, 2048), ("system_a".into(), 16, 3072)]);
        assert_eq!(read_super_partition_names(tmp.path()), vec!["odm_a", "system_a"]);
    }
}
