//! `ecomrust` CLI binary entry point.

use anyhow::Result;
use clap::Parser;
use ecomrust_cli::{Cli, run};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let output = run(cli).await?;
    println!("{output}");
    Ok(())
}
