//! The Agents backend: browser sign-in, the app's reads, replayer control, and the
//! replayer, with the operator commands that set up and check the live table.
//!
//! ```text
//! agent-traces [serve]          # the HTTP server and the replayer role
//! agent-traces setup [--reset]  # create the live table and its Automations
//! ```
//!
//! Configuration is `AGENT_TRACES_*` environment variables; see `config.rs` and the README.

mod activity;
mod arrow_util;
mod auth;
mod calls;
mod clients;
mod config;
mod control;
mod conversations;
mod datasets;
mod db;
mod embedder;
mod engine;
mod events;
mod exposure;
mod fleet;
mod ingest;
mod new_projects;
mod otlp;
mod outcomes;
mod platform;
mod pool_traces;
mod prices;
mod projects;
mod reads;
mod role;
mod rollups;
mod search;
mod selection;
mod server;
mod setup;
mod slices;
mod subagents;
mod traces;

use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::config::{Config, Platform};
use crate::embedder::Embedder;
use crate::platform::{bearer_client, installation_client};

/// Print a line with the local time, as the replayer's log reads.
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {
        println!("[{}] {}", chrono::Local::now().format("%H:%M:%S"), format_args!($($arg)*))
    };
}

#[derive(Parser)]
#[command(
    name = "agent-traces",
    about = "The Agents backend and its operator commands"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the app's routes on AGENT_TRACES_BIND and run the replayer role (the default).
    Serve,
    /// Create the live table and its Automations where they are missing.
    ///
    /// Creating them needs a user's access token in AGENT_TRACES_SETUP_TOKEN: only a user's or a
    /// workload's own credential may create Automations, not the installation's. Without the
    /// token it checks, as the installation, that both are there.
    Setup {
        /// Drop the table and its Automations first.
        #[arg(long)]
        reset: bool,
        /// Seconds between folds.
        #[arg(long, default_value_t = setup::FOLD_EVERY)]
        fold_every: u32,
        /// Seconds between maintenance runs.
        #[arg(long, default_value_t = setup::MAINTAIN_EVERY)]
        maintain_every: u32,
    },
    /// Embed each trace of the replay pool that `pool_traces` lacks, for the indexer to give the
    /// replay's copies of it. Run it again after `build_pool.py` rebuilds the pool.
    EmbedPool,
}

/// The client operator commands act through: the setup token's holder when it is set, else the
/// installation.
async fn operator_client(platform: &Platform) -> Result<spiral::Client> {
    match std::env::var("AGENT_TRACES_SETUP_TOKEN")
        .ok()
        .filter(|t| !t.is_empty())
    {
        Some(token) => {
            log!("acting with AGENT_TRACES_SETUP_TOKEN");
            bearer_client(platform, &token)
        }
        None => {
            log!("acting as installation {}", platform.installation()?.0);
            installation_client(platform).await
        }
    }
}

async fn run(cli: Cli) -> Result<ExitCode> {
    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => {
            server::serve(Config::from_env()?).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Setup {
            reset,
            fold_every,
            maintain_every,
        } => {
            let platform = Platform::from_env()?;
            let client = operator_client(&platform).await?;
            let intervals = setup::Intervals {
                fold_every,
                maintain_every,
            };
            setup::ensure_live(&client, &platform, reset, &intervals).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::EmbedPool => {
            let platform = Platform::from_env()?;
            let client = operator_client(&platform).await?;
            pool_traces::embed_pool(&client, &platform.project, &Embedder::from_env()?).await?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    match run(Cli::parse()).await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("agent-traces: {error:#}");
            ExitCode::FAILURE
        }
    }
}
