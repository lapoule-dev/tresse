//! `tresse-ctl`: query a running client.

use std::path::PathBuf;

use clap::Parser;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Parser)]
#[command(version, about = "Query a running tresse client")]
struct Cli {
    /// Control socket of the client.
    #[arg(short, long, default_value = "/run/tresse/client.sock")]
    socket: PathBuf,
    /// Command: status, or metrics (Prometheus text format).
    #[arg(default_value = "status")]
    command: String,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    #[cfg(unix)]
    {
        let mut s = tokio::net::UnixStream::connect(&cli.socket).await?;
        s.write_all(format!("{}\n", cli.command).as_bytes()).await?;
        let mut out = String::new();
        s.read_to_string(&mut out).await?;
        print!("{out}");
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = cli;
        Err("tresse-ctl needs Unix sockets".into())
    }
}
