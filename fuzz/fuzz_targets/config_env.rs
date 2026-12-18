#![no_main]
//! Arbitrary environments: lines of NAME=value, where names are drawn from the known
//! keys so the fuzzer reaches validation instead of mostly unknown names.

use libfuzzer_sys::fuzz_target;
use mariadb_backup_aws_core::config::{Config, Key, Layer};

fuzz_target!(|input: &str| {
    let vars = input.lines().filter_map(|line| {
        let (index, value) = line.split_once('=')?;
        let key = Key::ALL.get(usize::from(*index.as_bytes().first()?) % Key::ALL.len())?;
        Some((key.env_name(), value.to_owned()))
    });
    if let Ok(layer) = Layer::from_env(vars) {
        let _ = Config::from_layer(&layer);
    }
});
