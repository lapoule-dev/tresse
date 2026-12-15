//! `tresse-pop`: the PoP daemon.

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use tresse_crypto::{StaticKeypair, from_hex, to_hex};
use tresse_pop::PopConfig;

#[derive(Parser)]
#[command(version, about = "tresse PoP daemon")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the PoP.
    Run {
        #[arg(short, long)]
        config: PathBuf,
    },
    /// Print a new private key and its public key.
    Keygen,
    /// Print the public key of a private key read from standard input.
    Pubkey,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    match Cli::parse().cmd {
        Cmd::Keygen => {
            let k = StaticKeypair::generate().map_err(|e| format!("{e:?}"))?;
            println!("private_key = \"{}\"", to_hex(&k.private));
            println!("public_key = \"{}\"", to_hex(&k.public));
        }
        Cmd::Pubkey => {
            let mut s = String::new();
            std::io::stdin().read_line(&mut s)?;
            let private = from_hex(&s).ok_or("expected 64 hex digits")?;
            println!("{}", to_hex(&StaticKeypair::from_private(private).public));
        }
        Cmd::Run { config } => {
            let cfg = PopConfig::from_toml(&std::fs::read_to_string(config)?)?;
            run(cfg).await?;
        }
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn run(cfg: PopConfig) -> Result<(), Box<dyn std::error::Error>> {
    use std::sync::Arc;
    use tresse_io::{BindSpec, TunSpec, bind_udp, open_tun};

    let socket = bind_udp(&BindSpec::any(cfg.listen))?;
    let tun = Arc::new(open_tun(&TunSpec {
        name: cfg.tun.name.clone(),
        ipv4: (cfg.tun.address, cfg.tun.prefix),
        mtu: cfg.tun.mtu,
    })?);
    let (pop, handle) = tresse_pop::Pop::new(&cfg, socket, tun)?;
    tracing::info!(listen = %handle.local_addr(), "tresse-pop up");
    tokio::select! {
        r = pop.run() => r?,
        _ = tokio::signal::ctrl_c() => {}
    }
    Ok(())
}

/// The PoP runs on Linux (and macOS for development); this target has no TUN.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
async fn run(_cfg: PopConfig) -> Result<(), Box<dyn std::error::Error>> {
    Err("tresse-pop needs a TUN device: Linux or macOS".into())
}
