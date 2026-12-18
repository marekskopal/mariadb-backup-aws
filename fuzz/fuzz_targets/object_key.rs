#![no_main]
//! Key parsing must never panic, and every key it accepts must be exactly the key
//! object_key would write for the parsed time, so retention can only ever touch keys
//! this tool created.

use jiff::Timestamp;
use libfuzzer_sys::fuzz_target;
use mariadb_backup_aws_core::naming::{object_key, parse_object_key, Prefix};

fuzz_target!(|input: (&str, &str, i64, [u8; 4], bool)| {
    let (prefix, key, seconds, random, encrypted) = input;
    let Ok(prefix) = Prefix::parse(prefix) else { return };

    if let Some(parsed) = parse_object_key(&prefix, key) {
        let suffix = key.rsplit_once('_').unwrap().1.get(..8).unwrap();
        let random: Vec<u8> = (0..4).map(|i| u8::from_str_radix(&suffix[i * 2..i * 2 + 2], 16).unwrap()).collect();
        let rebuilt = object_key(&prefix, parsed.taken_at, random.try_into().unwrap(), parsed.encrypted);
        assert_eq!(rebuilt, key);
    }

    if let Ok(at) = Timestamp::from_second(seconds.rem_euclid(253_402_300_799)) {
        let key = object_key(&prefix, at, random, encrypted);
        let parsed = parse_object_key(&prefix, &key).expect("own key parses");
        assert_eq!((parsed.taken_at, parsed.encrypted), (at, encrypted));
    }
});
