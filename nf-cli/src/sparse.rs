use anyhow::{bail, Context, Result};
use byteorder::{LittleEndian, ReadBytesExt};
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

pub const SPARSE_HEADER_MAGIC: u32 = 0xed26ff3a;
const CHUNK_TYPE_RAW: u16 = 0xcac1;
const CHUNK_TYPE_FILL: u16 = 0xcac2;
const CHUNK_TYPE_DONT_CARE: u16 = 0xcac3;
const CHUNK_TYPE_CRC32: u16 = 0xcac4;

pub fn is_sparse_file(path: &Path) -> Result<bool> {
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut magic = [0u8; 4];
    match f.read_exact(&mut magic) {
        Ok(()) => Ok(u32::from_le_bytes(magic) == SPARSE_HEADER_MAGIC),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e.into()),
    }
}

pub fn unsparse_in_place(path: &Path) -> Result<bool> {
    if !is_sparse_file(path)? {
        return Ok(false);
    }
    let tmp_path = path.with_extension("img.raw.tmp");
    let res = unsparse_to_file(path, &tmp_path);
    if let Err(e) = res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    fs::rename(&tmp_path, path)
        .with_context(|| format!("replace sparse image {} with raw", path.display()))?;
    Ok(true)
}

pub fn unsparse_to_file(src: &Path, dst: &Path) -> Result<u64> {
    let in_file = File::open(src).with_context(|| format!("open sparse {}", src.display()))?;
    let mut reader = BufReader::with_capacity(4 * 1024 * 1024, in_file);

    let magic = reader.read_u32::<LittleEndian>()?;
    if magic != SPARSE_HEADER_MAGIC {
        bail!("Invalid sparse magic 0x{:08x} in {}", magic, src.display());
    }

    let _major = reader.read_u16::<LittleEndian>()?;
    let _minor = reader.read_u16::<LittleEndian>()?;
    let file_hdr_sz = reader.read_u16::<LittleEndian>()?;
    let chunk_hdr_sz = reader.read_u16::<LittleEndian>()?;
    let blk_sz = reader.read_u32::<LittleEndian>()? as u64;
    let total_blks = reader.read_u32::<LittleEndian>()? as u64;
    let total_chunks = reader.read_u32::<LittleEndian>()?;
    let _crc = reader.read_u32::<LittleEndian>()?;

    if blk_sz == 0 || blk_sz % 4 != 0 {
        bail!("Invalid sparse block size {} in {}", blk_sz, src.display());
    }
    if file_hdr_sz < 28 || chunk_hdr_sz < 12 {
        bail!("Invalid sparse header sizes ({}/{})", file_hdr_sz, chunk_hdr_sz);
    }
    if file_hdr_sz > 28 {
        io::copy(&mut (&mut reader).take((file_hdr_sz - 28) as u64), &mut io::sink())?;
    }

    let expected_size = blk_sz
        .checked_mul(total_blks)
        .ok_or_else(|| anyhow::anyhow!("Sparse output size overflow"))?;

    let out_file = File::create(dst).with_context(|| format!("create {}", dst.display()))?;
    out_file.set_len(expected_size)?;
    let mut writer = BufWriter::with_capacity(4 * 1024 * 1024, out_file);

    let zero_buf = vec![0u8; 1024 * 1024];
    let mut written: u64 = 0;

    for chunk_idx in 0..total_chunks {
        let chunk_type = reader.read_u16::<LittleEndian>()?;
        let _reserved = reader.read_u16::<LittleEndian>()?;
        let chunk_blks = reader.read_u32::<LittleEndian>()? as u64;
        let total_sz = reader.read_u32::<LittleEndian>()? as u64;

        if chunk_hdr_sz > 12 {
            io::copy(&mut (&mut reader).take((chunk_hdr_sz - 12) as u64), &mut io::sink())?;
        }
        let data_sz = total_sz
            .checked_sub(chunk_hdr_sz as u64)
            .ok_or_else(|| anyhow::anyhow!("Chunk {} total_sz < chunk_hdr_sz", chunk_idx))?;
        let out_bytes = chunk_blks
            .checked_mul(blk_sz)
            .ok_or_else(|| anyhow::anyhow!("Chunk {} output size overflow", chunk_idx))?;

        match chunk_type {
            CHUNK_TYPE_RAW => {
                if data_sz != out_bytes {
                    bail!(
                        "Chunk {} RAW size mismatch: data_sz={} != out_bytes={}",
                        chunk_idx,
                        data_sz,
                        out_bytes
                    );
                }
                io::copy(&mut (&mut reader).take(out_bytes), &mut writer)?;
                written += out_bytes;
            }
            CHUNK_TYPE_FILL => {
                let fill_val = reader.read_u32::<LittleEndian>()?;
                if data_sz > 4 {
                    io::copy(&mut (&mut reader).take(data_sz - 4), &mut io::sink())?;
                }
                if fill_val == 0 {
                    write_zeroes(&mut writer, out_bytes, &zero_buf)?;
                } else {
                    let mut fill_blk = vec![0u8; blk_sz as usize];
                    let fb = fill_val.to_le_bytes();
                    for chunk in fill_blk.chunks_exact_mut(4) {
                        chunk.copy_from_slice(&fb);
                    }
                    for _ in 0..chunk_blks {
                        writer.write_all(&fill_blk)?;
                    }
                }
                written += out_bytes;
            }
            CHUNK_TYPE_DONT_CARE => {
                if data_sz > 0 {
                    io::copy(&mut (&mut reader).take(data_sz), &mut io::sink())?;
                }
                writer.flush()?;
                writer.seek(SeekFrom::Current(out_bytes as i64))?;
                written += out_bytes;
            }
            CHUNK_TYPE_CRC32 => {
                io::copy(&mut (&mut reader).take(data_sz), &mut io::sink())?;
            }
            other => {
                bail!("Unsupported sparse chunk type 0x{:04x} at chunk {}", other, chunk_idx);
            }
        }
    }

    writer.flush()?;
    Ok(written)
}

fn write_zeroes<W: Write>(writer: &mut W, mut remaining: u64, buf: &[u8]) -> Result<()> {
    while remaining > 0 {
        let n = std::cmp::min(remaining, buf.len() as u64) as usize;
        writer.write_all(&buf[..n])?;
        remaining -= n as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn roundtrip_sparse_raw_fill_dont_care_crc() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("test.img");
        let blk = 4096u32;
        let mut data = Vec::new();
        // Header: 4 blocks, 4 chunks
        data.extend_from_slice(&SPARSE_HEADER_MAGIC.to_le_bytes());
        data.extend_from_slice(&1u16.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&28u16.to_le_bytes());
        data.extend_from_slice(&12u16.to_le_bytes());
        data.extend_from_slice(&blk.to_le_bytes());
        data.extend_from_slice(&4u32.to_le_bytes());
        data.extend_from_slice(&4u32.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());

        // Chunk 1: RAW (0x5A)
        data.extend_from_slice(&CHUNK_TYPE_RAW.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&1u32.to_le_bytes());
        data.extend_from_slice(&(12 + blk).to_le_bytes());
        data.extend_from_slice(&vec![0x5Au8; blk as usize]);

        // Chunk 2: FILL (0x12345678)
        data.extend_from_slice(&CHUNK_TYPE_FILL.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&1u32.to_le_bytes());
        data.extend_from_slice(&16u32.to_le_bytes());
        data.extend_from_slice(&0x12345678u32.to_le_bytes());

        // Chunk 3: DONT_CARE (1 block of zeroes in newly created raw file)
        data.extend_from_slice(&CHUNK_TYPE_DONT_CARE.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&1u32.to_le_bytes());
        data.extend_from_slice(&12u32.to_le_bytes());

        // Chunk 4: FILL(0)
        data.extend_from_slice(&CHUNK_TYPE_FILL.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&1u32.to_le_bytes());
        data.extend_from_slice(&16u32.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());

        fs::write(&src, &data).unwrap();
        assert!(is_sparse_file(&src).unwrap());
        assert!(unsparse_in_place(&src).unwrap());
        assert!(!is_sparse_file(&src).unwrap());

        let raw = fs::read(&src).unwrap();
        assert_eq!(raw.len(), (blk * 4) as usize);
        assert!(raw[0..4096].iter().all(|&b| b == 0x5A));
        assert_eq!(&raw[4096..4100], &0x12345678u32.to_le_bytes());
        assert!(raw[8192..16384].iter().all(|&b| b == 0));
    }
}
