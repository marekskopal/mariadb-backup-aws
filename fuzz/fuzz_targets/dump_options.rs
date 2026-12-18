#![no_main]
//! Whatever DB_DUMP_OPTIONS holds, an accepted option is a long option in normalised
//! form, and never one that redirects output, loads files or changes the connection.

use libfuzzer_sys::fuzz_target;
use mariadb_backup_aws_core::dump::parse_dump_options;

const FORBIDDEN: &[&str] = &[
    "result", "tab", "xml", "defaults", "plugin", "default-auth", "password", "user", "host", "port",
    "socket", "ssl", "tables", "force", "log-error", "loose",
];

fuzz_target!(|input: &str| {
    let Ok(options) = parse_dump_options(input) else { return };

    for option in options {
        let option = option.as_str();
        let name = option.strip_prefix("--").expect("long option").split('=').next().unwrap();
        assert!(!name.is_empty() && !name.contains('_'), "{option}");
        assert!(!FORBIDDEN.iter().any(|f| name.starts_with(f)), "{option}");
    }
});
