#![no_main]
//! The cron parser must never panic, and for any accepted schedule the next run must be
//! strictly later, on a whole minute, and itself a valid slot (asking again from one
//! minute before it returns the same time).

use jiff::{Timestamp, ToSpan};
use libfuzzer_sys::fuzz_target;
use mariadb_backup_aws_core::schedule::Schedule;

fuzz_target!(|input: (&str, i64)| {
    let (source, seconds) = input;
    let Ok(schedule) = Schedule::parse(source) else { return };
    let Ok(after) = Timestamp::from_second(seconds.rem_euclid(4_102_444_800)) else { return };

    if let Some(next) = schedule.next_after(after) {
        assert!(next > after);
        assert_eq!(next.as_second() % 60, 0);
        assert_eq!(next.subsec_nanosecond(), 0);
        let before = next.checked_sub(1.minute()).unwrap();
        assert_eq!(schedule.next_after(before), Some(next));
    }
});
