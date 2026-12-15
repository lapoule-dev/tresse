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
    use tresse_io::{BindSpec, TunSpec, bind_udp, bind_udp_shards, open_tun, open_tun_queues};

    let spec = TunSpec {
        name: cfg.tun.name.clone(),
        ipv4: (cfg.tun.address, cfg.tun.prefix),
        ipv6: cfg.tun.address6.map(|a| (a, cfg.tun.prefix6)),
        mtu: cfg.tun.mtu,
    };
    let shards = if cfg!(target_os = "linux") {
        cfg.shard_count()
    } else {
        1
    };
    let (pop, handle) = if shards > 1 {
        // One thread per shard: its socket, steered by session id, and its
        // TUN queue (ADR 0019).
        let sockets = bind_udp_shards(&BindSpec::any(cfg.listen), shards)?;
        let queues = open_tun_queues(&spec, shards)?;
        let parts = sockets
            .into_iter()
            .zip(queues)
            .map(|(s, q)| (s, move || q.into_tun()))
            .collect();
        tresse_pop::Pop::sharded(&cfg, parts)?
    } else {
        let socket = bind_udp(&BindSpec::any(cfg.listen))?;
        tresse_pop::Pop::new(&cfg, socket, Arc::new(open_tun(&spec)?))?
    };
    tracing::info!(listen = %handle.local_addr(), shards, "tresse-pop up");
    if shards > 1 {
        // How well the kernel steers to the sessions' shards (ADR 0019).
        let h = handle.clone();
        tokio::spawn(async move {
            let mut last = tresse_pop::CrossShard::default();
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                let c = h.cross_shard();
                if c != last {
                    tracing::info!(
                        datagrams = c.datagrams,
                        packets = c.packets,
                        "cross-shard hops"
                    );
                    last = c;
                }
            }
        });
    }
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
