use std::io::IsTerminal;

use clap::Parser;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = conflux::cli::Cli::parse();
    #[cfg(windows)]
    if matches!(cli.command, Some(conflux::cli::Command::Serve))
        && let Err(e) = conflux::supervisor::log_to_file()
    {
        eprintln!("could not open the log file: {e:#}");
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("CONFLUX_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_ansi(std::io::stdout().is_terminal())
        .init();
    conflux::cli::run(cli).await
}
