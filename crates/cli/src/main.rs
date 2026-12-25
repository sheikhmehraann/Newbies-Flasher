mod build;
mod download;
mod extract;
mod gofile_api;
mod hosts;
mod http;
mod naming;
mod payload;
mod sparse;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "newbies-flasher", version, about = "Android recovery flashable ZIP builder")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    Download {
        url: String,
        output: PathBuf,
        #[arg(long, default_value_t = 48)]
        connections: usize,
    },
    Extract {
        archive: PathBuf,
        out_dir: PathBuf,
    },
    Build {
        #[arg(long)]
        work_dir: PathBuf,
        #[arg(long)]
        output: Option<PathBuf>,
        #[arg(long, default_value = "Unknown")]
        device: String,
        #[arg(long, default_value = "device")]
        codename: String,
        #[arg(long, default_value = "1.0")]
        version: String,
        #[arg(long, default_value = "Mehraan")]
        maintainer: String,
        #[arg(long, default_value_t = 3)]
        zst_level: i32,
        #[arg(long, default_value_t = 0)]
        zip_level: u8,
        #[arg(long, default_value = "skip")]
        vbmeta: String,
        #[arg(long)]
        assets_dir: Option<PathBuf>,
    },
    Upload {
        file: PathBuf,
        #[arg(long, env = "GOFILE_TOKEN")]
        token: Option<String>,
        #[arg(long, env = "GOFILE_FOLDER_ID")]
        folder_id: Option<String>,
        #[arg(long, env = "GOFILE_ZONE", default_value = "auto")]
        zone: String,
    },
    ProbeGofile {
        #[arg(default_value = "auto")]
        zone: String,
        #[arg(default_value_t = 4)]
        top: usize,
    },
}

fn default_assets_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(bin_dir) = exe.parent()
    {
        for base in [bin_dir, bin_dir.parent().unwrap_or(bin_dir)] {
            let cand = base.join("assets");
            if cand.exists() {
                return cand;
            }
        }
    }
    PathBuf::from("assets")
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Download {
            url,
            output,
            connections,
        } => download::download_url(&url, &output, connections),
        Commands::Extract { archive, out_dir } => extract::extract_archive(&archive, &out_dir),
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
            assets_dir,
        } => {
            let cfg = build::BuildConfig {
                work_dir,
                output,
                device,
                codename,
                version,
                maintainer,
                zst_level: zst_level.clamp(0, 22),
                zip_level: zip_level.min(9),
                vbmeta,
                assets_dir: assets_dir.unwrap_or_else(default_assets_dir),
            };
            let built = build::build_flashable(&cfg)?;
            println!("{}", built.display());
            Ok(())
        }
        Commands::Upload {
            file,
            token,
            folder_id,
            zone,
        } => {
            let res = gofile_api::upload_file(&file, token.as_deref(), folder_id.as_deref(), &zone)?;
            println!(
                "[upload] Link: {} (server: {}, sha256: {})",
                res.download_page, res.server, res.sha256
            );
            Ok(())
        }
        Commands::ProbeGofile { zone, top } => {
            let servers = gofile_api::rank_servers(&zone, top)?;
            for (srv, ms) in servers {
                println!("{}\t{} ms", srv, ms);
            }
            Ok(())
        }
    }
}
