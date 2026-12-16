//! `tresse-client`: the Linux and macOS client daemon.

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use tresse_client::ClientConfig;
use tresse_crypto::{StaticKeypair, to_hex};

#[derive(Parser)]
#[command(version, about = "tresse client daemon")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the client.
    Run {
        #[arg(short, long)]
        config: PathBuf,
    },
    /// Print a new private key and its public key.
    Keygen,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Sessions are large plain values (ADR 0003): give worker threads room.
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(8 << 20)
        .build()?
        .block_on(real_main())
}

async fn real_main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    match Cli::parse().cmd {
        Cmd::Keygen => {
            let k = StaticKeypair::generate().map_err(|e| format!("{e:?}"))?;
            println!("private_key = \"{}\"", to_hex(&k.private));
            println!("public_key = \"{}\"", to_hex(&k.public));
        }
        Cmd::Run { config } => {
            let cfg = ClientConfig::from_toml(&std::fs::read_to_string(config)?)?;
            run(cfg).await?;
        }
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn run(cfg: ClientConfig) -> std::io::Result<()> {
    tresse_client::run(cfg).await
}

/// Other platforms have their own client (`apps/`).
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
async fn run(_cfg: ClientConfig) -> std::io::Result<()> {
    Err(std::io::Error::other(
        "tresse-client runs on Linux and macOS",
    ))
}
