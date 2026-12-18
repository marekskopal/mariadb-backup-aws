#![no_main]
//! Option-file quoting must round-trip through a model of MariaDB's reader, and the
//! quoted value must stay on one line, so a password can never inject another option.

use libfuzzer_sys::fuzz_target;
use mariadb_backup_aws_core::dump::quote;

/// How MariaDB reads a double-quoted option value (mysys/my_default.c): the value runs
/// to the closing quote, and backslash escapes \n \r \t \b \s \\ \" \' are decoded.
fn unquote(quoted: &str) -> String {
    let inner = quoted.strip_prefix('"').and_then(|s| s.strip_suffix('"')).expect("quoted");
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '"' {
            panic!("unescaped quote inside {quoted:?}");
        }
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next().expect("dangling backslash") {
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'b' => out.push('\u{8}'),
            's' => out.push(' '),
            other => out.push(other),
        }
    }
    out
}

fuzz_target!(|input: &str| {
    match quote(input) {
        None => assert!(input.contains('\0')),
        Some(quoted) => {
            assert!(!quoted.contains('\n') && !quoted.contains('\r'), "{quoted:?}");
            assert_eq!(unquote(&quoted), input);
        }
    }
});
