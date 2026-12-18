//! `keygen`: a post-quantum age key pair, in the format of `age-keygen -pq`.

use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::ExitCode;

use age::secrecy::ExposeSecret;
use jiff::Timestamp;

use crate::backup::EXIT_INTERNAL;

/// Writes the identity to `output` (created with mode 0600, never overwritten) or stdout,
/// and the public key to stderr.
pub fn run(output: Option<&Path>) -> ExitCode {
    let identity = age::pq::Identity::generate();
    let public = identity.to_public().to_string();
    let secret = identity.to_string();
    let content = format!(
        "# created: {}\n# public key: {public}\n{}\n",
        Timestamp::now()
            .round(jiff::Unit::Second)
            .unwrap_or_else(|_| Timestamp::now()),
        secret.expose_secret()
    );

    let written = match output {
        Some(path) => OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .and_then(|mut file| file.write_all(content.as_bytes())),
        None => std::io::stdout().write_all(content.as_bytes()),
    };
    if let Err(error) = written {
        eprintln!("error: cannot write the key: {error}");
        return ExitCode::from(EXIT_INTERNAL);
    }

    eprintln!("Public key: {public}");
    eprintln!(
        "Configure the public key as AGE_RECIPIENTS. Keep the private key (AGE-SECRET-KEY-PQ-1…) \
         offline, away from the backup host, and store a second copy: without it no backup \
         can be restored."
    );
    ExitCode::SUCCESS
}
