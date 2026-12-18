use anyhow::{Context, Result, bail};
use byteorder::{BigEndian, ReadBytesExt};
use bzip2::read::BzDecoder;
use rayon::prelude::*;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use zip::{CompressionMethod, ZipArchive};

const CRAU_MAGIC: &[u8; 4] = b"CrAU";
const OP_REPLACE: u64 = 0;
const OP_REPLACE_BZ: u64 = 1;
const OP_ZERO: u64 = 6;
const OP_REPLACE_XZ: u64 = 8;
const OP_REPLACE_ZSTD: u64 = 14;

#[derive(Default)]
struct Extent {
    start_block: u64,
    num_blocks: u64,
}

#[derive(Default)]
struct InstallOp {
    op_type: u64,
    data_offset: u64,
    data_length: u64,
    dst_extents: Vec<Extent>,
}

#[derive(Default)]
struct PartitionUpdate {
    name: String,
    operations: Vec<InstallOp>,
}

struct Manifest {
    block_size: u64,
    partitions: Vec<PartitionUpdate>,
}

#[cfg(unix)]
fn pread_exact(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !buf.is_empty() {
        let n = file.read_at(buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short pread"));
        }
        offset += n as u64;
        buf = &mut buf[n..];
    }
    Ok(())
}

#[cfg(windows)]
fn pread_exact(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_read(buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short seek_read"));
        }
        offset += n as u64;
        buf = &mut buf[n..];
    }
    Ok(())
}

#[cfg(unix)]
fn pwrite_all(file: &File, mut offset: u64, mut data: &[u8]) -> io::Result<()> {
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
fn pwrite_all(file: &File, mut offset: u64, mut data: &[u8]) -> io::Result<()> {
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

fn read_varint(buf: &[u8], pos: &mut usize) -> Result<u64> {
    let mut val = 0u64;
    let mut shift = 0u32;
    loop {
        if *pos >= buf.len() {
            bail!("truncated protobuf varint");
        }
        let b = buf[*pos];
        *pos += 1;
        val |= ((b & 0x7f) as u64) << shift;
        if (b & 0x80) == 0 {
            return Ok(val);
        }
        shift += 7;
        if shift >= 64 {
            bail!("protobuf varint overflow");
        }
    }
}

fn skip_field(buf: &[u8], pos: &mut usize, wire_type: u64) -> Result<()> {
    match wire_type {
        0 => {
            read_varint(buf, pos)?;
        }
        1 => {
            *pos = pos
                .checked_add(8)
                .filter(|&p| p <= buf.len())
                .context("truncated 64-bit field")?
        }
        2 => {
            let len = read_varint(buf, pos)? as usize;
            *pos = pos
                .checked_add(len)
                .filter(|&p| p <= buf.len())
                .context("truncated bytes field")?;
        }
        5 => {
            *pos = pos
                .checked_add(4)
                .filter(|&p| p <= buf.len())
                .context("truncated 32-bit field")?
        }
        other => bail!("unsupported protobuf wire type {}", other),
    }
    Ok(())
}

fn read_bytes<'a>(buf: &'a [u8], pos: &mut usize) -> Result<&'a [u8]> {
    let len = read_varint(buf, pos)? as usize;
    let end = pos
        .checked_add(len)
        .filter(|&p| p <= buf.len())
        .context("truncated length-delimited field")?;
    let slice = &buf[*pos..end];
    *pos = end;
    Ok(slice)
}

fn parse_extent(buf: &[u8]) -> Result<Extent> {
    let mut ext = Extent::default();
    let mut pos = 0;
    while pos < buf.len() {
        let tag = read_varint(buf, &mut pos)?;
        let field = tag >> 3;
        let wt = tag & 7;
        match (field, wt) {
            (1, 0) => ext.start_block = read_varint(buf, &mut pos)?,
            (2, 0) => ext.num_blocks = read_varint(buf, &mut pos)?,
            _ => skip_field(buf, &mut pos, wt)?,
        }
    }
    Ok(ext)
}

fn parse_op(buf: &[u8]) -> Result<InstallOp> {
    let mut op = InstallOp::default();
    let mut pos = 0;
    while pos < buf.len() {
        let tag = read_varint(buf, &mut pos)?;
        let field = tag >> 3;
        let wt = tag & 7;
        match (field, wt) {
            (1, 0) => op.op_type = read_varint(buf, &mut pos)?,
            (2, 0) => op.data_offset = read_varint(buf, &mut pos)?,
            (3, 0) => op.data_length = read_varint(buf, &mut pos)?,
            (6, 2) => op.dst_extents.push(parse_extent(read_bytes(buf, &mut pos)?)?),
            _ => skip_field(buf, &mut pos, wt)?,
        }
    }
    Ok(op)
}

fn parse_partition(buf: &[u8]) -> Result<PartitionUpdate> {
    let mut part = PartitionUpdate::default();
    let mut pos = 0;
    while pos < buf.len() {
        let tag = read_varint(buf, &mut pos)?;
        let field = tag >> 3;
        let wt = tag & 7;
        match (field, wt) {
            (1, 2) => {
                part.name = String::from_utf8_lossy(read_bytes(buf, &mut pos)?).to_string();
            }
            (8, 2) => part.operations.push(parse_op(read_bytes(buf, &mut pos)?)?),
            _ => skip_field(buf, &mut pos, wt)?,
        }
    }
    Ok(part)
}

fn parse_manifest(buf: &[u8]) -> Result<Manifest> {
    let mut block_size = 4096u64;
    let mut partitions = Vec::new();
    let mut pos = 0;
    while pos < buf.len() {
        let tag = read_varint(buf, &mut pos)?;
        let field = tag >> 3;
        let wt = tag & 7;
        match (field, wt) {
            (3, 0) => block_size = read_varint(buf, &mut pos)?,
            (13, 2) => partitions.push(parse_partition(read_bytes(buf, &mut pos)?)?),
            _ => skip_field(buf, &mut pos, wt)?,
        }
    }
    Ok(Manifest {
        block_size,
        partitions,
    })
}

fn apply_op(
    src: &File,
    dst: &File,
    part_name: &str,
    data_base: u64,
    block_size: u64,
    op: &InstallOp,
) -> Result<()> {
    if op.dst_extents.is_empty() || op.op_type == OP_ZERO {
        return Ok(());
    }

    let mut raw = vec![0u8; op.data_length as usize];
    pread_exact(src, data_base + op.data_offset, &mut raw)?;

    let decoded = match op.op_type {
        OP_REPLACE => raw,
        OP_REPLACE_BZ => {
            let mut out = Vec::new();
            BzDecoder::new(Cursor::new(raw)).read_to_end(&mut out)?;
            out
        }
        OP_REPLACE_XZ => {
            let mut out = Vec::new();
            lzma_rs::xz_decompress(&mut Cursor::new(raw), &mut out)
                .context("xz payload op decode failed")?;
            out
        }
        OP_REPLACE_ZSTD => {
            let mut out = Vec::new();
            zstd::stream::read::Decoder::new(Cursor::new(raw))?.read_to_end(&mut out)?;
            out
        }
        other => bail!("unsupported payload op {} in {}", other, part_name),
    };

    let mut cursor = 0usize;
    for ext in &op.dst_extents {
        let byte_off = ext.start_block * block_size;
        let byte_len = ext.num_blocks * block_size;
        let end = (cursor + byte_len as usize).min(decoded.len());
        if cursor < end {
            pwrite_all(dst, byte_off, &decoded[cursor..end])?;
        }
        cursor += byte_len as usize;
    }
    Ok(())
}

pub fn extract_payload_at(src_path: &Path, base_offset: u64, out_dir: &Path) -> Result<usize> {
    fs::create_dir_all(out_dir)?;
    let mut f = File::open(src_path)?;
    f.seek(SeekFrom::Start(base_offset))?;

    let mut magic = [0u8; 4];
    f.read_exact(&mut magic)?;
    if &magic != CRAU_MAGIC {
        bail!("{} is not a CrAU payload.bin", src_path.display());
    }
    let version = f.read_u64::<BigEndian>()?;
    if version != 2 {
        bail!("unsupported payload.bin version {}", version);
    }
    let manifest_len = f.read_u64::<BigEndian>()?;
    let meta_sig_len = f.read_u32::<BigEndian>()? as u64;

    let mut manifest_bytes = vec![0u8; manifest_len as usize];
    f.read_exact(&mut manifest_bytes)?;
    let data_base = base_offset + 24 + manifest_len + meta_sig_len;
    let manifest = parse_manifest(&manifest_bytes)?;
    let src = Arc::new(f);

    let mut tasks: Vec<(&str, Arc<File>, &InstallOp)> = Vec::new();
    let mut out_files: Vec<Arc<File>> = Vec::new();
    let mut part_count = 0usize;

    for part in &manifest.partitions {
        if part.name.is_empty() || part.operations.is_empty() {
            continue;
        }
        let max_end = part
            .operations
            .iter()
            .flat_map(|op| &op.dst_extents)
            .map(|e| (e.start_block + e.num_blocks) * manifest.block_size)
            .max()
            .unwrap_or(0);
        let out_path = out_dir.join(format!("{}.img", part.name));
        let dst = Arc::new(
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&out_path)?,
        );
        dst.set_len(max_end)?;
        for op in &part.operations {
            tasks.push((part.name.as_str(), Arc::clone(&dst), op));
        }
        out_files.push(dst);
        part_count += 1;
    }

    tasks.par_iter().try_for_each(|(name, dst, op)| {
        apply_op(&src, dst, name, data_base, manifest.block_size, op)
    })?;

    for f in out_files {
        f.sync_all()?;
    }

    Ok(part_count)
}

pub fn extract_payload_bin(payload_path: &Path, out_dir: &Path) -> Result<usize> {
    extract_payload_at(payload_path, 0, out_dir)
}

pub fn try_extract_stored_zip_payload(zip_path: &Path, out_dir: &Path) -> Result<Option<usize>> {
    let file = File::open(zip_path)?;
    let mut archive = ZipArchive::new(file)?;
    let mut found: Option<u64> = None;
    for i in 0..archive.len() {
        let entry = archive.by_index(i)?;
        if entry.name().eq_ignore_ascii_case("payload.bin")
            && entry.compression() == CompressionMethod::Stored
        {
            found = Some(entry.data_start());
            break;
        }
    }
    drop(archive);

    if let Some(offset) = found {
        return Ok(Some(extract_payload_at(zip_path, offset, out_dir)?));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use byteorder::WriteBytesExt;
    use tempfile::TempDir;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }

    fn encode_bytes_field(field: u64, data: &[u8], out: &mut Vec<u8>) {
        encode_varint((field << 3) | 2, out);
        encode_varint(data.len() as u64, out);
        out.extend_from_slice(data);
    }

    fn encode_varint_field(field: u64, val: u64, out: &mut Vec<u8>) {
        encode_varint(field << 3, out);
        encode_varint(val, out);
    }

    fn make_synthetic_payload(raw_bytes: &[u8]) -> Vec<u8> {
        let boot_zst = zstd::encode_all(Cursor::new(raw_bytes), 1).unwrap();
        let mut ext = Vec::new();
        encode_varint_field(1, 0, &mut ext);
        encode_varint_field(2, 1, &mut ext);

        let mut op = Vec::new();
        encode_varint_field(1, OP_REPLACE_ZSTD, &mut op);
        encode_varint_field(2, 0, &mut op);
        encode_varint_field(3, boot_zst.len() as u64, &mut op);
        encode_bytes_field(6, &ext, &mut op);

        let mut part = Vec::new();
        encode_bytes_field(1, b"boot", &mut part);
        encode_bytes_field(8, &op, &mut part);

        let mut manifest = Vec::new();
        encode_varint_field(3, 4096, &mut manifest);
        encode_bytes_field(13, &part, &mut manifest);

        let mut blob = Vec::new();
        blob.extend_from_slice(CRAU_MAGIC);
        blob.write_u64::<BigEndian>(2).unwrap();
        blob.write_u64::<BigEndian>(manifest.len() as u64).unwrap();
        blob.write_u32::<BigEndian>(0).unwrap();
        blob.extend_from_slice(&manifest);
        blob.extend_from_slice(&boot_zst);
        blob
    }

    #[test]
    fn extracts_stored_payload_zero_copy_from_zip() {
        let dir = TempDir::new().unwrap();
        let zip_path = dir.path().join("ota.zip");
        let out_dir = dir.path().join("out");

        let boot_raw = vec![0x77u8; 4096];
        let payload = make_synthetic_payload(&boot_raw);
        {
            let mut zw = ZipWriter::new(File::create(&zip_path).unwrap());
            zw.start_file(
                "payload.bin",
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
            )
            .unwrap();
            use std::io::Write as _;
            zw.write_all(&payload).unwrap();
            zw.finish().unwrap();
        }

        let n = try_extract_stored_zip_payload(&zip_path, &out_dir).unwrap();
        assert_eq!(n, Some(1));
        assert_eq!(fs::read(out_dir.join("boot.img")).unwrap(), boot_raw);
    }
}
