mod cli;
mod collectors;
mod commands;
mod config;
mod db;
mod models;
mod pipeline;
mod report;
mod summarize;
mod util;

use anyhow::Result;

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_env("RECAP_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_target(false)
        .without_time()
        .try_init();
}

#[tokio::main]
async fn main() {
    init_tracing();
    let cli = cli::parse();
    if let Err(err) = commands::run(cli).await {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

#[allow(dead_code)]
fn _assert_result(_: Result<()>) {}
