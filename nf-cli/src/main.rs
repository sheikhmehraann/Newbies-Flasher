use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;

mod build;
mod download;
mod extract;
mod frbox;
mod gofile;
mod sparse;

#[derive(Parser)]
#[command(
    name = "nf",
    version,
    about = "Newbies-Flasher — All-Rust Android Flashable ROM Toolchain"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Download a ROM/IMGS archive from FRBox, Gofile, Pixeldrain, GDrive, MediaFire, Mega, Dropbox, SourceForge, or direct URL
    Download {
        /// Source URL
        url: String,
        /// Destination file path
        output: PathBuf,
    },

    /// Extract ZIP (parallel Rust), ZSTD/TAR.ZST, TAR.GZ, 7z/RAR/XZ, or raw payload.bin
    Extract {
        /// Archive file path
        archive: PathBuf,
        /// Destination directory
        dest: PathBuf,
        /// Delete source archive after successful extraction
        #[arg(long)]
        delete_src: bool,
    },

    /// Build a RapidFlasher recovery-flashable ZIP from extracted partition images or payload.bin
    Build {
        #[arg(long)]
        work_dir: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        device: String,
        #[arg(long)]
        codename: String,
        #[arg(long)]
        version: String,
        #[arg(long, default_value = "")]
        maintainer: String,
        #[arg(long, default_value_t = 3)]
        zst_level: i32,
        #[arg(long, default_value_t = 0)]
        zip_level: u8,
        #[arg(long, default_value = "skip")]
        vbmeta: String,
        #[arg(long)]
        both_slots: bool,
        #[arg(long)]
        delete_src: bool,
        #[arg(long)]
        template_dir: Option<PathBuf>,
    },

    /// Upload a built flashable ZIP to the fastest Gofile storage server
    Upload {
        /// File to upload
        file: PathBuf,
        #[arg(long, env = "GOFILE_TOKEN")]
        token: Option<String>,
        #[arg(long, env = "GOFILE_FOLDER_ID")]
        folder_id: Option<String>,
        #[arg(long, env = "GOFILE_ZONE", default_value = "auto")]
        zone: String,
    },

    /// Resolve a Gofile share link and print JSON metadata
    GofileResolve {
        url: String,
    },

    /// Print fastest ranked Gofile server names
    GofileServers {
        #[arg(default_value = "auto")]
        zone: String,
        #[arg(default_value_t = 3)]
        count: usize,
    },
}

fn default_template_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        // Expect <repo>/bin/nf -> <repo>/template
        if let Some(repo) = exe.parent().and_then(|p| p.parent()) {
            let cand = repo.join("template");
            if cand.is_dir() {
                return cand;
            }
        }
    }
    PathBuf::from("template")
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Download { url, output } => download::download_url(&url, &output),
        Commands::Extract {
            archive,
            dest,
            delete_src,
        } => extract::extract_archive(&archive, &dest, delete_src),
        Commands::Build {
            work_dir,
            output,
            device,
            codename,
            version,
            maintainer,
            zst_level,
            zip_level,
            vbmeta,
            both_slots,
            delete_src,
            template_dir,
        } => {
            let cfg = build::BuildConfig {
                work_dir,
                output_zip: output,
                device,
                codename,
                version,
                maintainer,
                zst_level,
                zip_level,
                vbmeta_mode: vbmeta,
                both_slots,
                delete_src,
                template_dir: template_dir.unwrap_or_else(default_template_dir),
            };
            build::build_flashable(&cfg)
        }
        Commands::Upload {
            file,
            token,
            folder_id,
            zone,
        } => {
            let _ = gofile::upload_file(&file, token.as_deref(), folder_id.as_deref(), &zone)?;
            Ok(())
        }
        Commands::GofileResolve { url } => {
            let env_tok = std::env::var("GOFILE_TOKEN").ok();
            let res = gofile::resolve_link(&url, env_tok.as_deref())?;
            println!("{}", serde_json::to_string(&res).context("serialize json")?);
            Ok(())
        }
        Commands::GofileServers { zone, count } => {
            for srv in gofile::rank_servers(&zone).into_iter().take(count.max(1)) {
                println!("{}", srv);
            }
            Ok(())
        }
    }
}
