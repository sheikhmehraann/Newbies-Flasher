use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, ErrorKind, Read, Seek, SeekFrom, Write};
use anyhow::{bail, Context, Result};
use byteorder::{LittleEndian, ReadBytesExt};
use zip::ZipArchive;

use crate::func::resolve_block_path;

const SPARSE_HEADER_MAGIC: u32 = 0xed26ff3a;
const CHUNK_TYPE_RAW: u16 = 0xCAC1;
const CHUNK_TYPE_FILL: u16 = 0xCAC2;
const CHUNK_TYPE_DONT_CARE: u16 = 0xCAC3;
const CHUNK_TYPE_CRC32: u16 = 0xCAC4;

pub fn flash_sparse(
    ui: &mut crate::recovery::RecoveryUI,
    archive: &mut ZipArchive<File>,
    args: &[String],
) -> Result<()> {
    let raw_name = &args[1];

    let (zip_base, start, end, partition_path, is_range) = if raw_name.ends_with(".*") {
        let base = &raw_name[..raw_name.len() - 2];
        let partition = args.get(2).context("Missing partition arg")?;

        ui.ui_print(&format!("Auto-detecting '{}' chunks...", base))?;

        let mut min_idx = usize::MAX;
        let mut max_idx = 0;
        let mut found_any = false;

        let num_files = archive.len();
        for i in 0..num_files {
            let file = archive.by_index(i)?;
            let name = file.name();
            if let Some(suffix) = name.strip_prefix(base) {
                if let Some(num_str) = suffix.strip_prefix('.') {
                    if let Ok(idx) = num_str.parse::<usize>() {
                        if idx < min_idx {
                            min_idx = idx;
                        }
                        if idx > max_idx {
                            max_idx = idx;
                        }
                        found_any = true;
                    }
                }
            }
        }

        if !found_any {
            bail!("No chunks found for {}.*", base);
        }
        ui.ui_print(&format!("  Found chunks {} to {}", min_idx, max_idx))?;
        (base.to_string(), min_idx, max_idx, partition.to_string(), true)
    } else {
        let arg2 = args.get(2).context("Missing arg2")?;
        if arg2.chars().all(|c| c.is_numeric()) {
            let start = arg2.parse()?;
            let end = args.get(3).context("Missing end")?.parse()?;
            let partition = args.get(4).context("Missing partition")?;
            (raw_name.to_string(), start, end, partition.to_string(), true)
        } else {
            (raw_name.to_string(), 0, 0, arg2.to_string(), false)
        }
    };

    let resolved_path = resolve_block_path(&partition_path);
    let device_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&resolved_path)
        .context(format!("Failed to open partition {}", resolved_path))?;

    let mut writer = BufWriter::with_capacity(16 * 1024 * 1024, device_file);

    if is_range {
        for i in start..=end {
            let entry_name = format!("{}.{}", zip_base, i);
            ui.ui_print(&format!("  - Processing {}...", entry_name))?;

            writer.flush()?;
            writer.seek(SeekFrom::Start(0))?;

            let mut entry = archive.by_name(&entry_name).context("Chunk not found")?;
            write_sparse(&mut entry, &mut writer)?;
        }
    } else {
        let mut entry = archive.by_name(&zip_base)?;
        write_sparse(&mut entry, &mut writer)?;
    }

    writer.flush()?;
    let _ = writer.get_ref().sync_all();

    Ok(())
}

fn write_zeroes<W: Write>(writer: &mut W, mut bytes: u64, zero_buf: &[u8]) -> Result<()> {
    while bytes > 0 {
        let to_write = std::cmp::min(bytes, zero_buf.len() as u64) as usize;
        writer.write_all(&zero_buf[..to_write])?;
        bytes -= to_write as u64;
    }
    Ok(())
}

fn write_sparse<R: Read, W: Write + Seek>(reader: &mut R, writer: &mut W) -> Result<()> {
    let magic = reader.read_u32::<LittleEndian>()?;
    if magic != SPARSE_HEADER_MAGIC {
        bail!("Invalid sparse magic: {:x}", magic);
    }

    let _major = reader.read_u16::<LittleEndian>()?;
    let _minor = reader.read_u16::<LittleEndian>()?;
    let file_hdr_sz = reader.read_u16::<LittleEndian>()?;
    let chunk_hdr_sz = reader.read_u16::<LittleEndian>()?;
    let blk_sz = reader.read_u32::<LittleEndian>()?;
    let _total_blks = reader.read_u32::<LittleEndian>()?;
    let total_chunks = reader.read_u32::<LittleEndian>()?;
    let _crc = reader.read_u32::<LittleEndian>()?;

    let bytes_read_so_far = 28;
    if file_hdr_sz > bytes_read_so_far {
        io::copy(
            &mut reader.take((file_hdr_sz - bytes_read_so_far) as u64),
            &mut io::sink(),
        )?;
    }

    let zero_buf = vec![0u8; 1024 * 1024];

    for _ in 0..total_chunks {
        let chunk_type = reader.read_u16::<LittleEndian>()?;
        let _reserved = reader.read_u16::<LittleEndian>()?;
        let chunk_sz = reader.read_u32::<LittleEndian>()?;
        let total_sz = reader.read_u32::<LittleEndian>()?;
        if chunk_hdr_sz > 12 {
            io::copy(&mut reader.take((chunk_hdr_sz - 12) as u64), &mut io::sink())?;
        }
        let data_sz = (total_sz as u64)
            .checked_sub(chunk_hdr_sz as u64)
            .ok_or_else(|| anyhow::anyhow!("Invalid sparse chunk total_sz < chunk_hdr_sz"))?;
        let output_sz = (chunk_sz as u64) * (blk_sz as u64);

        match chunk_type {
            CHUNK_TYPE_RAW => {
                io::copy(&mut reader.take(output_sz), writer)?;
            }
            CHUNK_TYPE_FILL => {
                let fill_val = reader.read_u32::<LittleEndian>()?;
                if fill_val == 0 {
                    // FILL(0) must explicitly zero existing block data (never skip via seek)
                    write_zeroes(writer, output_sz, &zero_buf)?;
                } else {
                    let mut fill_block = vec![0u8; blk_sz as usize];
                    let fb = fill_val.to_le_bytes();
                    for i in 0..(blk_sz as usize / 4) {
                        fill_block[i * 4..i * 4 + 4].copy_from_slice(&fb);
                    }
                    for _ in 0..chunk_sz {
                        writer.write_all(&fill_block)?;
                    }
                }
            }
            CHUNK_TYPE_DONT_CARE => {
                seek_or_write(writer, output_sz, &zero_buf)?;
            }
            CHUNK_TYPE_CRC32 => {
                io::copy(&mut reader.take(data_sz), &mut io::sink())?;
            }
            _ => {
                io::copy(&mut reader.take(data_sz), &mut io::sink())?;
            }
        }
    }
    Ok(())
}

fn seek_or_write<W: Write + Seek>(writer: &mut W, mut bytes: u64, buf: &[u8]) -> Result<()> {
    if writer.flush().is_ok() && writer.seek(SeekFrom::Current(bytes as i64)).is_ok() {
        return Ok(());
    }
    while bytes > 0 {
        let to_write = std::cmp::min(bytes, buf.len() as u64) as usize;
        if let Err(e) = writer.write_all(&buf[..to_write]) {
            if e.kind() == ErrorKind::WriteZero || e.raw_os_error() == Some(28) {
                return Ok(());
            }
            return Err(e.into());
        }
        if let Err(e) = writer.flush() {
            if e.kind() == ErrorKind::WriteZero || e.raw_os_error() == Some(28) {
                return Ok(());
            }
            return Err(e.into());
        }
        bytes -= to_write as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn sparse_fill_zero_overwrites_dirty_target_while_dont_care_seeks() {
        let blk = 4096u32;
        let mut sparse = Vec::new();
        sparse.extend_from_slice(&SPARSE_HEADER_MAGIC.to_le_bytes());
        sparse.extend_from_slice(&1u16.to_le_bytes());
        sparse.extend_from_slice(&0u16.to_le_bytes());
        sparse.extend_from_slice(&28u16.to_le_bytes());
        sparse.extend_from_slice(&12u16.to_le_bytes());
        sparse.extend_from_slice(&blk.to_le_bytes());
        sparse.extend_from_slice(&3u32.to_le_bytes());
        sparse.extend_from_slice(&3u32.to_le_bytes());
        sparse.extend_from_slice(&0u32.to_le_bytes());

        // Chunk 1: RAW (0xAA)
        sparse.extend_from_slice(&CHUNK_TYPE_RAW.to_le_bytes());
        sparse.extend_from_slice(&0u16.to_le_bytes());
        sparse.extend_from_slice(&1u32.to_le_bytes());
        sparse.extend_from_slice(&(12 + blk).to_le_bytes());
        sparse.extend_from_slice(&vec![0xAAu8; blk as usize]);

        // Chunk 2: FILL(0)
        sparse.extend_from_slice(&CHUNK_TYPE_FILL.to_le_bytes());
        sparse.extend_from_slice(&0u16.to_le_bytes());
        sparse.extend_from_slice(&1u32.to_le_bytes());
        sparse.extend_from_slice(&16u32.to_le_bytes());
        sparse.extend_from_slice(&0u32.to_le_bytes());

        // Chunk 3: DONT_CARE
        sparse.extend_from_slice(&CHUNK_TYPE_DONT_CARE.to_le_bytes());
        sparse.extend_from_slice(&0u16.to_le_bytes());
        sparse.extend_from_slice(&1u32.to_le_bytes());
        sparse.extend_from_slice(&12u32.to_le_bytes());

        // Dirty pre-existing block device filled with 0xFF
        let mut target = Cursor::new(vec![0xFFu8; (blk * 3) as usize]);
        write_sparse(&mut Cursor::new(sparse), &mut target).unwrap();
        let out = target.into_inner();
        assert!(out[0..4096].iter().all(|&b| b == 0xAA));
        assert!(out[4096..8192].iter().all(|&b| b == 0x00), "FILL(0) must zero dirty blocks!");
        assert!(out[8192..12288].iter().all(|&b| b == 0xFF), "DONT_CARE should seek over unchanged blocks");
    }
}
