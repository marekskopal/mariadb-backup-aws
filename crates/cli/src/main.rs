//! Command-line entrypoint of mariadb-backup-aws (spec §4.1).

mod backup;
mod check;
mod hardening;
mod heartbeat;
mod keygen;
mod list;
mod logging;
mod restore;
mod settings;
mod shutdown;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::backup::EXIT_CONFIG;

#[derive(Debug, Parser)]
#[command(name = "mariadb-backup-aws", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,

    #[command(flatten)]
    flags: settings::Flags,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run one backup and exit (for cron, Kubernetes `CronJob` or ECS scheduled tasks).
    Backup,
    /// Stay running and back up on `BACKUP_SCHEDULE` (UTC) until SIGINT/SIGTERM.
    Run {
        /// Also back up once right away.
        #[arg(long)]
        run_on_start: bool,
    },
    /// List the backups under the configured prefix.
    List,
    /// Download a backup and write the plain SQL dump (run on an operator machine).
    Restore {
        /// Object key of the backup, or `latest`.
        key: String,
        /// age identity file, needed for encrypted backups.
        #[arg(long)]
        identity: Option<PathBuf>,
        /// Output file (never overwritten); `-` (the default) writes to stdout.
        #[arg(short, long, default_value = "-")]
        output: String,
    },
    /// Print a fresh post-quantum age key pair; store the private key offline.
    Keygen {
        /// Write the key pair to this file (mode 0600, never overwritten) instead of stdout.
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Configuration commands.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Validate the configuration, then check the database, the bucket and the upload
    /// permissions.
    Check {
        /// Only validate the configuration; connect to nothing.
        #[arg(long)]
        offline: bool,
    },
}

fn main() -> ExitCode {
    hardening::apply();
    let cli = Cli::parse();
    let env = std::env::vars_os;

    match cli.command {
        Command::Keygen { output } => keygen::run(output.as_deref()),
        Command::List | Command::Restore { .. } => {
            let storage = match settings::load_storage(&cli.flags, env()) {
                Ok(storage) => storage,
                Err(error) => return config_error(&error),
            };
            logging::init(storage.log_format, storage.log_level);
            match cli.command {
                Command::Restore {
                    key,
                    identity,
                    output,
                } => restore::run(&storage, &key, identity.as_deref(), &output),
                _ => list::run(&storage),
            }
        }
        command => {
            let loaded = match settings::load(&cli.flags, env()) {
                Ok(loaded) => loaded,
                Err(error) => return config_error(&error),
            };
            logging::init(loaded.config.log_format, loaded.config.log_level);
            match command {
                Command::Backup => backup::run_once(&loaded),
                Command::Run { run_on_start } => backup::run_scheduled(&loaded, run_on_start),
                Command::Config {
                    command: ConfigCommand::Check { offline },
                } => {
                    print!("{}", settings::summary(&loaded));
                    println!("configuration is valid");
                    if offline {
                        ExitCode::SUCCESS
                    } else {
                        check::run(&loaded)
                    }
                }
                Command::List | Command::Restore { .. } | Command::Keygen { .. } => {
                    ExitCode::SUCCESS
                }
            }
        }
    }
}

fn config_error(error: &str) -> ExitCode {
    eprintln!("error: {error}");
    ExitCode::from(EXIT_CONFIG)
}
