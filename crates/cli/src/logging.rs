//! Log output on stderr, as text or JSON (`LOG_FORMAT`, `LOG_LEVEL`).

use std::io::IsTerminal;

use mariadb_backup_aws_core::config::{LogFormat, LogLevel};
use tracing::level_filters::LevelFilter;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt;

/// Installs the global subscriber. `LOG_LEVEL` applies to this tool; dependencies (the
/// AWS SDK, hyper, …) log at `warn` and above only, so `debug` stays readable.
pub fn init(format: LogFormat, level: LogLevel) {
    let level = match level {
        LogLevel::Error => LevelFilter::ERROR,
        LogLevel::Warn => LevelFilter::WARN,
        LogLevel::Info => LevelFilter::INFO,
        LogLevel::Debug => LevelFilter::DEBUG,
        LogLevel::Trace => LevelFilter::TRACE,
    };
    // A prefix match: also covers mariadb_backup_aws_core and _pipeline.
    let filter = Targets::new()
        .with_target("mariadb_backup_aws", level)
        .with_default(LevelFilter::WARN.min(level));
    let builder = tracing_subscriber::fmt()
        .with_max_level(LevelFilter::TRACE)
        .with_writer(std::io::stderr)
        .with_target(false);

    // A second init (only possible in tests) keeps the first subscriber.
    let _ = match format {
        LogFormat::Text => tracing::subscriber::set_global_default(
            builder
                .with_ansi(std::io::stderr().is_terminal())
                .finish()
                .with(filter),
        ),
        LogFormat::Json => tracing::subscriber::set_global_default(
            builder.json().with_ansi(false).finish().with(filter),
        ),
    };
}
