//! Connectivity check for `config check`: run `mariadb-dump` with an argument list that
//! logs in and walks the databases but writes nothing (`dump::check_args`).

use std::process::Stdio;
use std::time::Duration;

use secrecy::ExposeSecret;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::DumpCommand;

/// Succeeds when `mariadb-dump` can log in and read the selected databases.
pub async fn check_database(dump: DumpCommand, timeout: Duration) -> Result<(), String> {
    let mut command = tokio::process::Command::new(&dump.program);
    command
        .args(&dump.args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(path) = &dump.path {
        command.env("PATH", path);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot start {}: {error}", dump.program.display()))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or("the check process has no stdin pipe")?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or("the check process has no stderr pipe")?;
    let option_file = dump.option_file;
    let run = async move {
        // EPIPE is fine: the client may exit before reading everything.
        let _ = stdin
            .write_all(option_file.expose_secret().as_bytes())
            .await;
        drop(stdin);
        let mut errors = String::new();
        let _ = stderr.read_to_string(&mut errors).await;
        (child.wait().await, errors)
    };

    let (status, errors) = tokio::time::timeout(timeout, run)
        .await
        .map_err(|_| format!("mariadb-dump did not finish within {}s", timeout.as_secs()))?;
    let status = status.map_err(|error| format!("cannot wait for mariadb-dump: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("mariadb-dump {status}: {}", errors.trim()))
    }
}
