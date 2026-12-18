//! Command-line entrypoint of mariadb-backup-aws (spec §4.1).
//!
//! `config check` validates the configuration; the remaining commands are not
//! implemented yet and exit with code 1.

mod settings;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

/// Exit code for an unexpected internal error, and for commands not implemented yet.
const EXIT_INTERNAL: u8 = 1;
/// Exit code for a configuration error (spec §8.2).
const EXIT_CONFIG: u8 = 2;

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
    /// Stay running and back up on `BACKUP_SCHEDULE`.
    Run,
    /// List the backups under the configured prefix.
    List,
    /// Download a backup and write the plain SQL dump (run on an operator machine).
    Restore {
        /// Object key of the backup, or `latest`.
        key: String,
        /// age identity file, needed for encrypted backups.
        #[arg(long)]
        identity: Option<PathBuf>,
        /// Output file; `-` (the default) writes to stdout.
        #[arg(short, long, default_value = "-")]
        output: String,
    },
    /// Print a fresh age key pair; store the private key offline.
    Keygen,
    /// Configuration commands.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Validate the configuration (connectivity checks follow in a later milestone).
    Check,
}

impl Command {
    fn name(&self) -> &'static str {
        match self {
            Self::Backup => "backup",
            Self::Run => "run",
            Self::List => "list",
            Self::Restore { .. } => "restore",
            Self::Keygen => "keygen",
            Self::Config {
                command: ConfigCommand::Check,
            } => "config check",
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    match cli.command {
        Command::Config {
            command: ConfigCommand::Check,
        } => match settings::load(&cli.flags, std::env::vars_os()) {
            Ok(loaded) => {
                print!("{}", settings::summary(&loaded));
                println!("configuration is valid");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("error: {error}");
                ExitCode::from(EXIT_CONFIG)
            }
        },
        command => {
            eprintln!("error: `{}` is not implemented yet", command.name());
            ExitCode::from(EXIT_INTERNAL)
        }
    }
}
