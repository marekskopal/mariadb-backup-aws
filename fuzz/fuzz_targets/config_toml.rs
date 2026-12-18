#![no_main]
//! Parsing a config file and validating it must never panic.

use libfuzzer_sys::fuzz_target;
use mariadb_backup_aws_core::config::{Config, Layer};

fuzz_target!(|input: &str| {
    if let Ok(layer) = Layer::from_toml(input) {
        let _ = Config::from_layer(&layer);
    }
});
