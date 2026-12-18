//! Runs the real binary in a subprocess, the successor of v1's `ConsoleEntrypointTest`:
//! v0.3.1 and v1.0.0 shipped an entrypoint that died on every invocation while every
//! test that only exercised library code stayed green.

// clippy's allow-expect-in-tests covers `#[test]` functions only, not helpers like `run`.
#![allow(clippy::expect_used)]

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
fn unimplemented_command_fails_instead_of_pretending_success() {
    let output = run(&["backup"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("not implemented"));
}
