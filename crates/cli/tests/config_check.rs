//! `config check` through the real binary: precedence, v1 names, secrets kept out of the
//! output, files the configuration points at, and exit code 2 for configuration errors.

#![allow(clippy::expect_used)]

use std::path::PathBuf;
use std::process::{Command, Output};

const VALID: &[(&str, &str)] = &[
    ("DB_HOST", "db.internal"),
    ("DB_USER", "backup"),
    ("DB_PASSWORD", "s3cr3t-Pa55"),
    ("S3_BUCKET", "my-backups"),
];

fn check(args: &[&str], env: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mariadb-backup-aws"))
        .args(["config", "check", "--offline"])
        .args(args)
        .env_clear()
        .envs(env.iter().copied())
        .output()
        .expect("failed to start the mariadb-backup-aws binary")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn with<'a>(extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut env = VALID.to_vec();
    env.extend_from_slice(extra);
    env
}

/// A file in a fresh temporary directory, removed when dropped.
struct TempFile(PathBuf);

impl TempFile {
    fn new(name: &str, content: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("mba-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join(name);
        std::fs::write(&path, content).expect("write temp file");
        Self(path)
    }

    fn path(&self) -> &str {
        self.0.to_str().expect("temp path is UTF-8")
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if let Some(dir) = self.0.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

#[test]
fn valid_configuration_passes_without_printing_the_password() {
    let output = check(&[], VALID);

    assert!(output.status.success(), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(out.contains("configuration is valid"), "{out}");
    assert!(out.contains("db.internal:3306 as backup"), "{out}");
    assert!(out.contains("client-side encryption OFF"), "{out}");
    assert!(!out.contains("s3cr3t"), "password leaked:\n{out}");
}

#[test]
fn missing_setting_exits_with_code_2() {
    let output = check(&[], &VALID[..3]);

    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("S3_BUCKET must be set"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn v1_variable_names_the_replacement() {
    let output = check(&[], &with(&[("AWS_ROOT_PATH", "backup")]));

    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("renamed to S3_PREFIX"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn flags_override_the_environment() {
    let output = check(&["--db-host", "from-flag", "--db-port", "3307"], VALID);

    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("from-flag:3307"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn dump_option_bypasses_are_rejected_from_a_flag() {
    let output = check(&["--db-dump-options", "--result=/tmp/x"], VALID);

    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("is not allowed"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn config_file_is_the_lowest_layer_and_cannot_hold_secrets() {
    let file = TempFile::new(
        "config.toml",
        "db_host = \"from-file\"\ndb_port = 3310\ns3_prefix = \"prod\"\n",
    );
    let env: Vec<_> = VALID
        .iter()
        .copied()
        .filter(|(k, _)| *k != "DB_HOST")
        .collect();

    let output = check(&["--config", file.path()], &env);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("from-file:3310"),
        "{}",
        stdout(&output)
    );
    assert!(
        stdout(&output).contains("s3://my-backups/prod/"),
        "{}",
        stdout(&output)
    );

    // CONFIG_FILE works as well, and the environment wins over the file.
    let output = check(&[], &with(&[("CONFIG_FILE", file.path())]));
    assert!(
        stdout(&output).contains("db.internal:3310"),
        "{}",
        stdout(&output)
    );

    let secret = TempFile::new("secret.toml", "db_password = \"x\"\n");
    let output = check(&["--config", secret.path()], VALID);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("must not be stored in the config file"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn password_file_is_read_and_checked() {
    let file = TempFile::new("db-password", "from-file\n");
    let env: Vec<_> = VALID
        .iter()
        .copied()
        .filter(|(k, _)| *k != "DB_PASSWORD")
        .chain([("DB_PASSWORD_FILE", file.path())])
        .collect();

    let output = check(&[], &env);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains(&format!("password from {}", file.path())));

    let missing: Vec<_> = env
        .iter()
        .map(|&(k, v)| {
            if k == "DB_PASSWORD_FILE" {
                (k, "/nonexistent/pw")
            } else {
                (k, v)
            }
        })
        .collect();
    let output = check(&[], &missing);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("cannot be read"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn encryption_with_a_recipients_file() {
    let recipients = TempFile::new(
        "recipients.txt",
        &format!(
            "# ops\n{}",
            include_str!("../../core/tests/data/pq-recipient.txt")
        ),
    );
    let output = check(
        &["--encryption", "age"],
        &with(&[("AGE_RECIPIENTS_FILE", recipients.path())]),
    );

    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("age to 1 recipient(s)"),
        "{}",
        stdout(&output)
    );
}
