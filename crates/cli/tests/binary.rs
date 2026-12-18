//! Runs the real binary in a subprocess, the successor of v1's `ConsoleEntrypointTest`:
//! v0.3.1 and v1.0.0 shipped an entrypoint that died on every invocation while every
//! test that only exercised library code stayed green.

// clippy's allow-expect-in-tests covers `#[test]` functions only, not helpers like `run`.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::process::{Command, Output};

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mariadb-backup-aws"))
        .args(args)
        .output()
        .expect("failed to start the mariadb-backup-aws binary")
}

#[test]
fn version_prints_the_package_version() {
    let output = run(&["--version"]);

    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        format!("mariadb-backup-aws {}", env!("CARGO_PKG_VERSION")),
    );
}

#[test]
fn help_lists_every_command() {
    let output = run(&["--help"]);

    assert!(output.status.success());
    let help = String::from_utf8_lossy(&output.stdout);
    for command in ["backup", "run", "list", "restore", "keygen", "config"] {
        assert!(
            help.contains(command),
            "`{command}` missing from --help:\n{help}"
        );
    }
}

#[test]
fn usage_error_exits_with_code_2() {
    // Code 2 is the configuration-error code of spec §8.2; clap uses it for usage errors.
    let output = run(&["no-such-command"]);

    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn run_without_a_schedule_is_a_configuration_error() {
    let output = Command::new(env!("CARGO_BIN_EXE_mariadb-backup-aws"))
        .arg("run")
        .env_clear()
        .envs([
            ("DB_HOST", "db"),
            ("DB_USER", "u"),
            ("DB_PASSWORD", "p"),
            ("S3_BUCKET", "my-backups"),
        ])
        .output()
        .expect("failed to start the binary");

    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("BACKUP_SCHEDULE"));
}

#[test]
fn keygen_writes_a_private_key_file_with_mode_0600_and_never_overwrites() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("mba-keygen-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("key.txt");
    let path_str = path.to_str().unwrap();

    let output = run(&["keygen", "--output", path_str]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let content = std::fs::read_to_string(&path).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    let again = run(&["keygen", "--output", path_str]);
    std::fs::remove_dir_all(&dir).unwrap();

    assert_eq!(mode, 0o600);
    assert!(content.contains("# public key: age1pq1"), "{content}");
    let secret = content
        .lines()
        .find(|line| line.starts_with("AGE-SECRET-KEY-PQ-1"))
        .expect("a private key line");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Public key: age1pq1"), "{stderr}");
    assert!(
        !stderr.contains(secret),
        "the private key must not go to stderr"
    );
    assert!(
        output.stdout.is_empty(),
        "with --output nothing goes to stdout"
    );
    assert_ne!(
        again.status.code(),
        Some(0),
        "an existing key file must not be overwritten"
    );
}

#[test]
fn storage_commands_need_no_database_settings() {
    let output = Command::new(env!("CARGO_BIN_EXE_mariadb-backup-aws"))
        .args(["restore", "latest"])
        .env_clear()
        .output()
        .expect("failed to start the binary");

    // Fails on the missing bucket, not on missing database settings.
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("S3_BUCKET must be set"), "{stderr}");
}
