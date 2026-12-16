use anyhow::{Result, anyhow, bail};
use byteorder::{LittleEndian, ReadBytesExt};
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

const SPARSE_MAGIC: u32 = 0xed26_ff3a;
const CHUNK_RAW: u16 = 0xcac1;
const CHUNK_FILL: u16 = 0xcac2;
const CHUNK_DONT_CARE: u16 = 0xcac3;
const CHUNK_CRC32: u16 = 0xcac4;
const IO_BUF: usize = 1024 * 1024;

pub fn flash_sparse<R: Read>(reader: &mut R, target: &Path) -> Result<()> {
    let magic = reader.read_u32::<LittleEndian>()?;
    if magic != SPARSE_MAGIC {
        bail!("invalid sparse magic 0x{:08x}", magic);
    }
    let major = reader.read_u16::<LittleEndian>()?;
    let _minor = reader.read_u16::<LittleEndian>()?;
    let file_hdr_sz = reader.read_u16::<LittleEndian>()? as usize;
    let chunk_hdr_sz = reader.read_u16::<LittleEndian>()? as usize;
    let blk_sz = reader.read_u32::<LittleEndian>()? as u64;
    let _total_blks = reader.read_u32::<LittleEndian>()?;
    let total_chunks = reader.read_u32::<LittleEndian>()?;
    let _checksum = reader.read_u32::<LittleEndian>()?;

    if major != 1 || blk_sz == 0 || file_hdr_sz < 28 || chunk_hdr_sz < 12 {
        bail!("unsupported sparse header");
    }
    if file_hdr_sz > 28 {
        let mut extra = vec![0u8; file_hdr_sz - 28];
        reader.read_exact(&mut extra)?;
    }

    let mut out = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(target)?;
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
            .ok_or_else(|| anyhow!("corrupt sparse chunk size"))?;
        let out_bytes = chunk_blks
            .checked_mul(blk_sz)
            .ok_or_else(|| anyhow!("sparse block size overflow"))?;

        match chunk_type {
            CHUNK_RAW => {
                if payload_sz as u64 != out_bytes {
                    bail!("sparse raw chunk length mismatch");
                }
                let mut left = out_bytes;
                while left > 0 {
                    let n = (left as usize).min(buf.len());
                    reader.read_exact(&mut buf[..n])?;
                    out.write_all(&buf[..n])?;
                    left -= n as u64;
                }
            }
            CHUNK_FILL => {
                if payload_sz != 4 {
                    bail!("sparse fill chunk payload must be 4 bytes");
                }
                let mut pat = [0u8; 4];
                reader.read_exact(&mut pat)?;
                // Always write fill bytes explicitly, including 0, so dirty blocks are zeroed.
                for chunk in buf.as_chunks_mut::<4>().0 {
                    *chunk = pat;
                }
                let mut left = out_bytes;
                while left > 0 {
                    let n = (left as usize).min(buf.len());
                    out.write_all(&buf[..n])?;
                    left -= n as u64;
                }
            }
            CHUNK_DONT_CARE => {
                if payload_sz != 0 {
                    let mut skip = vec![0u8; payload_sz];
                    reader.read_exact(&mut skip)?;
                }
                out.seek(SeekFrom::Current(out_bytes as i64))?;
            }
            CHUNK_CRC32 => {
                let mut crc = vec![0u8; payload_sz];
                reader.read_exact(&mut crc)?;
            }
            other => bail!("unknown sparse chunk type 0x{:04x}", other),
        }
    }

    out.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use byteorder::WriteBytesExt;
    use std::io::Cursor;
    use tempfile::NamedTempFile;

    #[test]
    fn fill_zero_overwrites_dirty_target_and_dont_care_seeks() {
        let blk = 4096u32;
        let mut img = Vec::new();
        img.write_u32::<LittleEndian>(SPARSE_MAGIC).unwrap();
        img.write_u16::<LittleEndian>(1).unwrap();
        img.write_u16::<LittleEndian>(0).unwrap();
        img.write_u16::<LittleEndian>(28).unwrap();
        img.write_u16::<LittleEndian>(12).unwrap();
        img.write_u32::<LittleEndian>(blk).unwrap();
        img.write_u32::<LittleEndian>(3).unwrap();
        img.write_u32::<LittleEndian>(3).unwrap();
        img.write_u32::<LittleEndian>(0).unwrap();

        img.write_u16::<LittleEndian>(CHUNK_RAW).unwrap();
        img.write_u16::<LittleEndian>(0).unwrap();
        img.write_u32::<LittleEndian>(1).unwrap();
        img.write_u32::<LittleEndian>(12 + blk).unwrap();
        img.extend_from_slice(&vec![0xAB; blk as usize]);

        img.write_u16::<LittleEndian>(CHUNK_FILL).unwrap();
        img.write_u16::<LittleEndian>(0).unwrap();
        img.write_u32::<LittleEndian>(1).unwrap();
        img.write_u32::<LittleEndian>(16).unwrap();
        img.write_u32::<LittleEndian>(0).unwrap();

        img.write_u16::<LittleEndian>(CHUNK_DONT_CARE).unwrap();
        img.write_u16::<LittleEndian>(0).unwrap();
        img.write_u32::<LittleEndian>(1).unwrap();
        img.write_u32::<LittleEndian>(12).unwrap();

        let tmp = NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), vec![0xFF; blk as usize * 3]).unwrap();

        flash_sparse(&mut Cursor::new(img), tmp.path()).unwrap();
        let data = std::fs::read(tmp.path()).unwrap();
        assert_eq!(&data[..4096], &[0xAB; 4096]);
        assert_eq!(&data[4096..8192], &[0x00; 4096]);
        assert_eq!(&data[8192..], &[0xFF; 4096]);
    }
}
