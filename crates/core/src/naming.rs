//! Object keys (spec §4.3):
//! `{prefix}/{YYYY-MM-DD}/{YYYY-MM-DDTHH-MM-SSZ}_{8 hex}.sql.zst[.age]`, in UTC.

use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;

const EXTENSION: &str = ".sql.zst";
const AGE_EXTENSION: &str = ".age";
const DATE_FORMAT: &str = "%Y-%m-%d";
const TIME_FORMAT: &str = "%Y-%m-%dT%H-%M-%SZ";

/// A validated key prefix, stored without leading or trailing slashes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prefix(String);

impl Prefix {
    /// Validates a prefix: surrounding slashes are dropped, and every `/`-separated
    /// segment must be non-empty, not `.` or `..`, and free of control characters.
    pub fn parse(value: &str) -> Result<Self, String> {
        let trimmed = value.trim().trim_matches('/');
        if trimmed.is_empty() {
            return Err("prefix must not be empty".to_owned());
        }
        if trimmed.len() > 512 {
            return Err("prefix must be at most 512 bytes".to_owned());
        }
        for segment in trimmed.split('/') {
            if segment.is_empty() || segment == "." || segment == ".." {
                return Err(format!(
                    "prefix `{trimmed}` has an empty, `.` or `..` segment"
                ));
            }
            if segment.chars().any(char::is_control) {
                return Err("prefix contains a control character".to_owned());
            }
        }

        Ok(Self(trimmed.to_owned()))
    }

    /// The prefix without surrounding slashes.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The prefix with a trailing slash, as used for listing.
    #[must_use]
    pub fn list_prefix(&self) -> String {
        format!("{}/", self.0)
    }
}

/// Builds the key of a new backup taken at `at`. `random` keeps two runs in the same
/// second apart; the upload's `If-None-Match: *` makes a collision fail instead of
/// overwriting.
#[must_use]
pub fn object_key(prefix: &Prefix, at: Timestamp, random: [u8; 4], encrypted: bool) -> String {
    let utc = at.to_zoned_datetime(TimeZone::UTC);
    let [a, b, c, d] = random;

    format!(
        "{prefix}/{date}/{time}_{a:02x}{b:02x}{c:02x}{d:02x}{EXTENSION}{age}",
        prefix = prefix.as_str(),
        date = utc.strftime(DATE_FORMAT),
        time = utc.strftime(TIME_FORMAT),
        age = if encrypted { AGE_EXTENSION } else { "" },
    )
}

/// A key recognised as a v2 backup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackupKey {
    /// When the backup was taken, from the key itself.
    pub taken_at: Timestamp,
    /// Whether the object is age-encrypted.
    pub encrypted: bool,
}

/// Recognises a key written by [`object_key`] under `prefix`. Anything else, such as a
/// v1 `.sql.gz` backup or an unrelated object, gives `None`, so count-based retention
/// can never delete objects it did not create.
#[must_use]
pub fn parse_object_key(prefix: &Prefix, key: &str) -> Option<BackupKey> {
    let rest = key.strip_prefix(&prefix.list_prefix())?;
    let (date, file) = rest.split_once('/')?;

    let (file, encrypted) = match file.strip_suffix(AGE_EXTENSION) {
        Some(file) => (file, true),
        None => (file, false),
    };
    let stem = file.strip_suffix(EXTENSION)?;
    let (time, random) = stem.rsplit_once('_')?;
    if random.len() != 8
        || !random
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }

    let taken_at = DateTime::strptime(TIME_FORMAT, time)
        .ok()?
        .to_zoned_datetime(TimeZone::UTC)
        .ok()?;
    if taken_at.strftime(DATE_FORMAT).to_string() != date
        || taken_at.strftime(TIME_FORMAT).to_string() != time
    {
        return None;
    }

    Some(BackupKey {
        taken_at: taken_at.timestamp(),
        encrypted,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefix(value: &str) -> Prefix {
        Prefix::parse(value).unwrap()
    }

    #[test]
    fn prefixes() {
        assert_eq!(prefix("/backup/db1/").as_str(), "backup/db1");
        assert_eq!(prefix("backup").list_prefix(), "backup/");
        for bad in ["", "/", "a//b", "a/../b", "./a", "a/\nb"] {
            assert!(Prefix::parse(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn keys_round_trip() {
        let at: Timestamp = "2026-12-18T01:00:07Z".parse().unwrap();
        let p = prefix("backup");

        let plain = object_key(&p, at, [0xde, 0xad, 0x00, 0x0f], false);
        assert_eq!(
            plain,
            "backup/2026-12-18/2026-12-18T01-00-07Z_dead000f.sql.zst"
        );
        assert_eq!(
            parse_object_key(&p, &plain),
            Some(BackupKey {
                taken_at: at,
                encrypted: false
            })
        );

        let encrypted = object_key(&p, at, [1, 2, 3, 4], true);
        assert_eq!(
            encrypted,
            "backup/2026-12-18/2026-12-18T01-00-07Z_01020304.sql.zst.age"
        );
        assert_eq!(
            parse_object_key(&p, &encrypted),
            Some(BackupKey {
                taken_at: at,
                encrypted: true
            })
        );
    }

    #[test]
    fn foreign_keys_are_not_recognised() {
        let p = prefix("backup");
        for key in [
            "backup/2026-12-18/2026-12-18_01-00-07_dead000f.sql.gz", // v1
            "other/2026-12-18/2026-12-18T01-00-07Z_dead000f.sql.zst",
            "backup/2026-12-18/2026-12-18T01-00-07Z_DEAD000F.sql.zst",
            "backup/2026-12-18/2026-12-18T01-00-07Z_dead00.sql.zst",
            "backup/2026-12-17/2026-12-18T01-00-07Z_dead000f.sql.zst", // date mismatch
            "backup/2026-12-18/2026-12-18T25-00-07Z_dead000f.sql.zst",
            "backup/2026-12-18/2026-12-18T01-00-07Z_dead000f.sql.zst.age.tmp",
            "backup/x/2026-12-18/2026-12-18T01-00-07Z_dead000f.sql.zst",
            "backup/",
        ] {
            assert_eq!(parse_object_key(&p, key), None, "{key}");
        }
    }
}
