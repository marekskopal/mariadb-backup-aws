#![no_main]
//! The shell-word splitter must never panic, and quoting each word back must
//! reproduce the same words.

use libfuzzer_sys::fuzz_target;
use mariadb_backup_aws_core::dump::split_shell_words;

fuzz_target!(|input: &str| {
    let Ok(words) = split_shell_words(input) else { return };

    let requoted: Vec<String> = words.iter().map(|w| format!("'{}'", w.replace('\'', r"'\''"))).collect();
    assert_eq!(split_shell_words(&requoted.join(" ")).unwrap(), words);
});
