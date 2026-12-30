use color_eyre::eyre::Result;

mod actions;
mod baseline;
mod cli;
mod commands;
mod inbound;
mod journal;
mod limits;
mod orchestrator;
mod performance;
mod profile;
mod progress;
mod recovery;
mod remote;
mod resolution;
mod root;
mod rpc;
mod rustsync;
mod scan;
mod session;
mod state;
mod sync;
mod sync_error;
mod transport;
mod utils;

use cli::Command;
use std::path::PathBuf;

#[tokio::main]
#[quit::main]
pub async fn main() {
    let _ = color_eyre::install();
    if let Err(report) = run().await {
        sync_error::print_cli_error(report);
        quit::with_code(1);
    }
}

async fn run() -> Result<()> {
    match cli::parse_from_env()? {
        Command::Help => commands::show_help(),
        Command::Version { verbose } => commands::version(verbose),
        Command::License => commands::license(),
        Command::Server => return rpc::server().await,
        Command::Snapshot { profile, statefile } => {
            return commands::snapshot(profile, statefile).await;
        }
        Command::Inspect { statefile } => return commands::inspect(statefile),
        Command::Changes {
            profile,
            statefile,
            depth,
        } => {
            return commands::changes(profile, statefile, depth).await;
        }
        Command::Info { profile } => return commands::info(profile),
        Command::Walk { path } => return commands::walk(path).await,
        Command::Recover {
            target,
            remote,
            clear,
            yes,
        } => {
            if remote {
                return orchestrator::recover_remote(target, clear, yes).await;
            }
            return commands::recover(target, clear, yes);
        }
        Command::Sync {
            profile,
            path,
            options,
        } => match orchestrator::sync(profile, path, options).await? {
            orchestrator::SyncOutcome::Success => return Ok(()),
            orchestrator::SyncOutcome::UserAbort => quit::with_code(1),
            orchestrator::SyncOutcome::Interrupted => quit::with_code(6),
        },
    }
    Ok(())
}

pub(crate) fn full(s: &String) -> Result<PathBuf> {
    Ok(PathBuf::from(shellexpand::full(s)?.into_owned()))
}
