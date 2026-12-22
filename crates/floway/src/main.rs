//! The Floway single binary. A drop-in replacement for the Node target
//! (`platforms/node/entry.ts`): same environment variables, same database file
//! and migration ledger, same files directory, same HTTP surface.

mod config;
mod serve;
mod static_web;

use clap::{Parser, Subcommand};

/// The musl allocator the release binaries would otherwise use serializes
/// every thread on one lock and takes half again as long on one thread
/// (`bench/results/2026-12-22-p3`).
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Parser)]
#[command(name = "floway", version, about = "Floway LLM gateway")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Apply pending migrations and serve the gateway and dashboard (default).
    Serve,
    /// Apply pending migrations and exit.
    Migrate,
    /// Print the binary version and the Floway commit it is synced to.
    Version,
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_env("FLOWAY_LOG").unwrap_or_else(|_| "info".into()))
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    match cli.command.unwrap_or(Command::Serve) {
        Command::Version => {
            println!(
                "floway {} (synced to Floway {}, SQLite {})",
                env!("CARGO_PKG_VERSION"),
                env!("FLOWAY_SYNCED_COMMIT"),
                floway_gateway_repo::sqlite_version()
            );
            Ok(())
        }
        Command::Migrate => {
            let config = config::Config::from_env(&floway_platform::Env::process())?;
            runtime()?.block_on(serve::migrate_only(config))
        }
        Command::Serve => {
            let config = config::Config::from_env(&floway_platform::Env::process())?;
            let code = runtime()?.block_on(serve::serve(config))?;
            std::process::exit(code)
        }
    }
}

fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread().enable_all().build()?)
}
