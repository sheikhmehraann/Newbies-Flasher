use anyhow::{Context, Result, anyhow, bail};
use byteorder::{LittleEndian, ReadBytesExt};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

pub const SPARSE_MAGIC: u32 = 0xed26_ff3a;
const CHUNK_RAW: u16 = 0xcac1;
const CHUNK_FILL: u16 = 0xcac2;
const CHUNK_DONT_CARE: u16 = 0xcac3;
const CHUNK_CRC32: u16 = 0xcac4;
const IO_BUF: usize = 1024 * 1024;

pub fn is_sparse_file(path: &Path) -> Result<bool> {
    let mut f = File::open(path)?;
    let mut magic = [0u8; 4];
    if f.read_exact(&mut magic).is_err() {
        return Ok(false);
    }
    Ok(u32::from_le_bytes(magic) == SPARSE_MAGIC)
}

pub fn unsparse_file(src: &Path, dst: &Path) -> Result<u64> {
    let mut reader = BufReader::with_capacity(IO_BUF, File::open(src)?);
    let magic = reader.read_u32::<LittleEndian>()?;
    if magic != SPARSE_MAGIC {
        bail!("{} is not an Android sparse image", src.display());
    }
    let major = reader.read_u16::<LittleEndian>()?;
    let _minor = reader.read_u16::<LittleEndian>()?;
    let file_hdr_sz = reader.read_u16::<LittleEndian>()? as usize;
    let chunk_hdr_sz = reader.read_u16::<LittleEndian>()? as usize;
    let blk_sz = reader.read_u32::<LittleEndian>()? as u64;
    let total_blks = reader.read_u32::<LittleEndian>()? as u64;
    let total_chunks = reader.read_u32::<LittleEndian>()?;
    let _checksum = reader.read_u32::<LittleEndian>()?;

    if major != 1 || blk_sz == 0 || file_hdr_sz < 28 || chunk_hdr_sz < 12 {
        bail!("unsupported sparse header in {}", src.display());
    }
    if file_hdr_sz > 28 {
        let mut extra = vec![0u8; file_hdr_sz - 28];
        reader.read_exact(&mut extra)?;
    }

    let expected_size = total_blks
        .checked_mul(blk_sz)
        .ok_or_else(|| anyhow!("sparse virtual size overflow"))?;

    let mut writer = BufWriter::with_capacity(
        IO_BUF,
        File::create(dst).with_context(|| format!("failed to create {}", dst.display()))?,
    );
    let mut buf = vec![0u8; IO_BUF];

    for _ in 0..total_chunks {
        let chunk_type = reader.read_u16::<LittleEndian>()?;
        let _reserved = reader.read_u16::<LittleEndian>()?;
        let chunk_blks = reader.read_u32::<LittleEndian>()? as u64;
        let total_sz = reader.read_u32::<LittleEndian>()? as usize;

        if chunk_hdr_sz > 12 {
            let mut extra = vec![0u8; chunk_hdr_sz - 12];
            reader.read_exact(&mut extra)?;
        }

        let payload_sz = total_sz
            .checked_sub(chunk_hdr_sz)
            .ok_or_else(|| anyhow!("corrupt sparse chunk header"))?;
        let out_bytes = chunk_blks
            .checked_mul(blk_sz)
            .ok_or_else(|| anyhow!("sparse chunk overflow"))?;

        match chunk_type {
            CHUNK_RAW => {
                if payload_sz as u64 != out_bytes {
                    bail!("sparse raw chunk size mismatch");
                }
                let mut left = out_bytes;
                while left > 0 {
                    let n = (left as usize).min(buf.len());
                    reader.read_exact(&mut buf[..n])?;
                    writer.write_all(&buf[..n])?;
                    left -= n as u64;
                }
            }
            CHUNK_FILL => {
                if payload_sz != 4 {
                    bail!("sparse fill payload must be 4 bytes");
                }
                let mut pat = [0u8; 4];
                reader.read_exact(&mut pat)?;
                for chunk in buf.chunks_exact_mut(4) {
                    chunk.copy_from_slice(&pat);
                }
                let mut left = out_bytes;
                while left > 0 {
                    let n = (left as usize).min(buf.len());
                    writer.write_all(&buf[..n])?;
                    left -= n as u64;
                }
            }
            CHUNK_DONT_CARE => {
                if payload_sz != 0 {
                    let mut skip = vec![0u8; payload_sz];
                    reader.read_exact(&mut skip)?;
                }
                writer.flush()?;
                writer.get_mut().seek(SeekFrom::Current(out_bytes as i64))?;
            }
            CHUNK_CRC32 => {
                let mut crc = vec![0u8; payload_sz];
                reader.read_exact(&mut crc)?;
            }
            other => bail!("unknown sparse chunk type 0x{:04x}", other),
        }
    }

    writer.flush()?;
    writer.into_inner()?.set_len(expected_size)?;
    Ok(expected_size)
}

pub fn unsparse_in_place(path: &Path) -> Result<bool> {
    if !is_sparse_file(path)? {
        return Ok(false);
    }
    let tmp = path.with_extension("raw.tmp");
    unsparse_file(path, &tmp)?;
    fs::rename(&tmp, path)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use byteorder::WriteBytesExt;
    use tempfile::TempDir;

    #[test]
    fn unsparse_roundtrip() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("part.img");
        let blk = 4096u32;
        let mut raw = Vec::new();
        raw.write_u32::<LittleEndian>(SPARSE_MAGIC).unwrap();
        raw.write_u16::<LittleEndian>(1).unwrap();
        raw.write_u16::<LittleEndian>(0).unwrap();
        raw.write_u16::<LittleEndian>(28).unwrap();
        raw.write_u16::<LittleEndian>(12).unwrap();
        raw.write_u32::<LittleEndian>(blk).unwrap();
        raw.write_u32::<LittleEndian>(3).unwrap();
        raw.write_u32::<LittleEndian>(3).unwrap();
        raw.write_u32::<LittleEndian>(0).unwrap();

        raw.write_u16::<LittleEndian>(CHUNK_RAW).unwrap();
        raw.write_u16::<LittleEndian>(0).unwrap();
        raw.write_u32::<LittleEndian>(1).unwrap();
        raw.write_u32::<LittleEndian>(12 + blk).unwrap();
        raw.extend_from_slice(&vec![0x12; blk as usize]);

        raw.write_u16::<LittleEndian>(CHUNK_FILL).unwrap();
        raw.write_u16::<LittleEndian>(0).unwrap();
        raw.write_u32::<LittleEndian>(1).unwrap();
        raw.write_u32::<LittleEndian>(16).unwrap();
        raw.write_u32::<LittleEndian>(0x4433_2211).unwrap();

        raw.write_u16::<LittleEndian>(CHUNK_DONT_CARE).unwrap();
        raw.write_u16::<LittleEndian>(0).unwrap();
        raw.write_u32::<LittleEndian>(1).unwrap();
        raw.write_u32::<LittleEndian>(12).unwrap();

        fs::write(&src, raw).unwrap();
        assert!(unsparse_in_place(&src).unwrap());
        let out = fs::read(&src).unwrap();
        assert_eq!(out.len(), 12288);
        assert_eq!(&out[..4096], &[0x12; 4096]);
        assert_eq!(&out[4096..4100], &[0x11, 0x22, 0x33, 0x44]);
        assert_eq!(&out[8192..], &[0x00; 4096]);
    }
}
