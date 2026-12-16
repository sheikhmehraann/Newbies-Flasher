# Newbies Flasher

Flashing Script By Mehraan — rewritten in Rust (`nf-cli` + `rapidflasher`).

GitHub Actions builder that takes a firmware archive link, extracts and converts images (including pure-Rust sparse image decoding and multi-threaded ZSTD compression), packs a recovery-flashable ZIP powered by RapidFlasher (static ARM64 Rust `update-binary`), and uploads the result to Gofile.

## Usage (GitHub Actions)

1. Go to **Actions -> Build Flashable ZIP -> Run workflow**.
2. Fill in the inputs:
   - **IMGS.zip Link**: Direct link, Transsion FRBox share URL (`https://frbox.transsion.com/disk/s/...?pwd=...`), Gofile, Pixeldrain, Google Drive, MediaFire, Mega, Dropbox, or SourceForge URL.
   - **Device Name**: Display name shown in recovery.
   - **Codename**: Device codename (comma-separated if multiple, e.g. `X6871` or `alioth,aliothin`).
   - **Version**: ROM or firmware version.
   - **Maintainer**: Maintainer name shown in recovery.
   - **Zst Compression**: `0` = raw, `1` = fastest, `3` = default, `19` = max (slow).
   - **Zip Compression**: `0` = store (fastest), `1`-`9` = deflate for non-`.zst` files.
   - **AVB Vbmeta**: `skip`, `enable`, or `disable` (verity and verification).
   - **Flash Both Slots**: When enabled, flashes static A/B firmware partitions to both `_a` and `_b` slots.
3. Download the built ZIP from the Gofile link in the workflow summary.

Optional repo secrets (`Settings -> Secrets and variables -> Actions`):
- `GOFILE_TOKEN`: Upload to your Gofile account.
- `GOFILE_FOLDER_ID`: Upload into a specific Gofile folder.

## Rust Workspace Layout

- `Cargo.toml` - workspace root (`rapidflasher` + `nf-cli`).
- `rapidflasher/` - static ARM64 Rust `update-binary` (recovery script interpreter, streaming ZSTD/GZIP/sparse flasher, dynamic partition unmounting/resizing/remapping, MD5 & SHA-256 verification).
- `nf-cli/` - static x86_64 Rust host CLI (`bin/nf`) replacing all legacy Bash/Python tooling (`download`, `extract`, `build`, `upload`, `gofile-resolve`, `gofile-servers`).
- `template/` - prebuilt recovery binaries (`update-binary`, `avbctl`, `lpdump`, `lpmake`, `lptools`).
- `scripts/` - thin backward-compatible wrapper scripts delegating to `bin/nf`.
- `bin/` - prebuilt static x86_64 binaries (`nf`, `otaripper`, and legacy host tools).
- `.github/workflows/build-flashable.yml` - downloads, extracts, builds, and uploads the flashable ZIP using `./bin/nf`.
- `.github/workflows/update-tools.yml` - runs workspace tests, compiles static ARM64 `update-binary` and x86_64 `bin/nf`, executes QEMU ARM64 E2E verification, and commits updated binaries.
- `.github/workflows/test-rust-suite.yml` - CI test suite (unit/integration tests, musl cross-compilation, and QEMU ARM64 E2E verification).

## Local Usage (Linux x86_64)

```bash
./bin/nf build \
  --work-dir /path/to/imgs \
  --output /path/to/flashable.zip \
  --device "Infinix GT 20 Pro" \
  --codename "X6871" \
  --version "16.3.0.155SP22(IN009PF001AZ)" \
  --maintainer "Mehraan" \
  --zst-level 3 \
  --zip-level 0 \
  --vbmeta skip
```

Legacy `./scripts/build-flashable.sh`, `./scripts/download.sh`, `./scripts/extract.sh`, and `./scripts/upload-gofile.sh` continue to work with the exact same CLI arguments.
