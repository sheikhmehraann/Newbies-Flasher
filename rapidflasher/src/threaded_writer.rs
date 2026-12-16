use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::sync::mpsc;
use std::thread;
use anyhow::{anyhow, Context, Result};

pub struct ThreadedWriter {
    sender: Option<mpsc::SyncSender<Vec<u8>>>,
    handle: Option<thread::JoinHandle<Result<()>>>,
}

impl ThreadedWriter {
    pub fn new(path: String, buf_size: usize) -> Self {
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(4);

        let handle = thread::spawn(move || {
            let file = if path.starts_with("/dev/block/") {
                OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .with_context(|| format!("Failed to open block device {}", path))?
            } else {
                File::create(&path)
                    .with_context(|| format!("Failed to create file {}", path))?
            };
            let mut writer = BufWriter::with_capacity(buf_size, file);

            for chunk in rx {
                writer.write_all(&chunk)?;
            }
            writer.flush()?;
            let _ = writer.get_ref().sync_all();
            Ok(())
        });

        ThreadedWriter {
            sender: Some(tx),
            handle: Some(handle),
        }
    }

    pub fn finish(mut self) -> Result<()> {
        drop(self.sender.take());
        if let Some(h) = self.handle.take() {
            h.join()
                .map_err(|_| anyhow!("ThreadedWriter background thread panicked"))??;
        }
        Ok(())
    }
}

impl Write for ThreadedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let chunk = buf.to_vec();
        if let Some(tx) = &self.sender {
            tx.send(chunk)
                .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, e))?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn writes_and_flushes_regular_file() {
        let dir = tempdir().unwrap();
        let out = dir.path().join("out.bin");
        let mut w = ThreadedWriter::new(out.to_string_lossy().to_string(), 64 * 1024);
        let payload = vec![0xABu8; 256 * 1024];
        w.write_all(&payload).unwrap();
        w.finish().unwrap();
        assert_eq!(fs::read(&out).unwrap(), payload);
    }

    #[test]
    fn surfaces_open_error_without_panic() {
        let w = ThreadedWriter::new("/nonexistent_dir_xyz/out.bin".to_string(), 4096);
        assert!(w.finish().is_err());
    }
}
