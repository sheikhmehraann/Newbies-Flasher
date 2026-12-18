# Newbies Flasher

Pure-Rust Android recovery flashable ZIP builder and static ARM64 recovery flasher.

## Features

- Dual-slot A/B flashing always enabled for all slotted partitions.
- Root-level image packaging with no `firmware/` or `images/` subdirectory.
- Full multi-threaded ZSTD compression (`--zst-level 1..22`) and ZIP Deflate compression (`--zip-level 0..9`).
- Zero-copy parallel `payload.bin` (CrAU v2) decoding directly from `STORED` OTA ZIPs and Android sparse image decoding.
- Output naming: `<codename>-<version>-Flashable.zip` (for example `X6871-16.3.0.155SP22-IN009PF001AZ-Flashable.zip`).
- Concurrent 32-connection HTTP Range downloader (direct, FRBox, GoFile, Pixeldrain, Google Drive, MediaFire, Dropbox, SourceForge, OneDrive, Archive.org) and latency-probed streaming `rustls` GoFile uploader.
- Static ARM64 recovery `update-binary` supporting `phhusson/lptools` syntax, `liblp` `super` partition cleanup, and optional post-flash verification.

## Layout

- `crates/cli` - host CLI (`bin/newbies-flasher`).
- `crates/flasher` - static ARM64 recovery `update-binary` (`assets/META-INF/com/google/android/update-binary`).
- `assets/META-INF/bin/` - static ARM64 `avbctl` and `lptools`.
- `.github/workflows/ci.yml` - unit tests, static musl builds, QEMU ARM64 E2E verification, and binary publishing.
- `.github/workflows/build.yml` - download, extract, build flashable ZIP, and upload to GoFile.

## CLI Usage

```bash
./bin/newbies-flasher build \
  --work-dir ./imgs \
  --output ./out \
  --device "Infinix GT 20 Pro" \
  --codename "X6871" \
  --version "16.3.0.155SP22(IN009PF001AZ)" \
  --zst-level 3 \
  --zip-level 0 \
  --vbmeta skip
```

Other subcommands:

```bash
./bin/newbies-flasher download <url> <output_file>
./bin/newbies-flasher extract <archive> <out_dir>
./bin/newbies-flasher upload <file>
./bin/newbies-flasher probe-gofile auto 4
```
