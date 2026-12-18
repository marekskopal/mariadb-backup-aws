//! Retention decisions (spec §7), free of I/O.

use std::num::NonZeroU32;

use crate::naming::{Prefix, parse_object_key};

/// The keys count-based retention deletes: the oldest v2 backups beyond `keep`.
///
/// Safety rules: only keys this tool wrote under `prefix` are considered (a v1 `.sql.gz`
/// or an unrelated object is never touched), the order comes from the time in the key
/// rather than from S3 metadata, and `just_uploaded` is never selected, even if a clock
/// that went backwards makes it look old.
#[must_use]
pub fn select_for_deletion(
    prefix: &Prefix,
    keys: impl IntoIterator<Item = String>,
    keep: NonZeroU32,
    just_uploaded: &str,
) -> Vec<String> {
    let mut backups: Vec<_> = keys
        .into_iter()
        .filter_map(|key| parse_object_key(prefix, &key).map(|parsed| (parsed.taken_at, key)))
        .collect();
    backups.sort();
    backups.dedup();

    let keep = usize::try_from(keep.get()).unwrap_or(usize::MAX);
    let surplus = backups.len().saturating_sub(keep);
    backups
        .into_iter()
        .take(surplus)
        .map(|(_, key)| key)
        .filter(|key| key != just_uploaded)
        .collect()
}

/// The part of an S3 Lifecycle rule that matters here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LifecycleRule {
    pub enabled: bool,
    /// Key prefix the rule is limited to; `None` or empty means the whole bucket.
    pub prefix: Option<String>,
    /// Whether the rule also filters on tags or object size. Such a rule may skip our
    /// objects, so it is not counted.
    pub other_filters: bool,
    pub expiration_days: Option<i32>,
    pub abort_incomplete_upload_days: Option<i32>,
}

/// What the bucket's Lifecycle rules do for backups under a prefix.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LifecycleCoverage {
    /// The shortest expiration of a rule covering the prefix.
    pub expiration_days: Option<i32>,
    /// Whether incomplete multipart uploads under the prefix get cleaned up.
    pub aborts_incomplete_uploads: bool,
}

/// Evaluates which enabled rules cover every key under `prefix`.
#[must_use]
pub fn lifecycle_coverage(rules: &[LifecycleRule], prefix: &Prefix) -> LifecycleCoverage {
    let ours = prefix.list_prefix();
    let covering = rules.iter().filter(|rule| {
        rule.enabled
            && !rule.other_filters
            && rule
                .prefix
                .as_deref()
                .is_none_or(|rule_prefix| ours.starts_with(rule_prefix))
    });

    covering.fold(LifecycleCoverage::default(), |coverage, rule| {
        LifecycleCoverage {
            expiration_days: match (coverage.expiration_days, rule.expiration_days) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            },
            aborts_incomplete_uploads: coverage.aborts_incomplete_uploads
                || rule.abort_incomplete_upload_days.is_some(),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefix() -> Prefix {
        Prefix::parse("backup").unwrap()
    }

    fn key(time: &str, random: &str) -> String {
        format!("backup/{}/{time}_{random}.sql.zst", time.get(..10).unwrap())
    }

    fn keep(n: u32) -> NonZeroU32 {
        NonZeroU32::new(n).unwrap()
    }

    #[test]
    fn deletes_the_oldest_surplus_by_key_time() {
        let keys = vec![
            key("2026-12-03T01-00-00Z", "00000003"),
            key("2026-12-01T01-00-00Z", "00000001"),
            key("2026-12-04T01-00-00Z", "00000004"),
            key("2026-12-02T01-00-00Z", "00000002"),
        ];
        let newest = keys[2].clone();

        assert_eq!(
            select_for_deletion(&prefix(), keys.clone(), keep(2), &newest),
            [
                key("2026-12-01T01-00-00Z", "00000001"),
                key("2026-12-02T01-00-00Z", "00000002")
            ],
        );
        assert_eq!(
            select_for_deletion(&prefix(), keys.clone(), keep(4), &newest),
            Vec::<String>::new()
        );
        assert_eq!(
            select_for_deletion(&prefix(), keys, keep(10), &newest),
            Vec::<String>::new()
        );
    }

    #[test]
    fn never_touches_foreign_objects() {
        let keys = vec![
            "backup/2026-12-01/2026-12-01_01-00-00_deadbeef.sql.gz".to_owned(), // v1
            "backup/notes.txt".to_owned(),
            "other/2026-12-01/2026-12-01T01-00-00Z_00000001.sql.zst".to_owned(),
            key("2026-12-02T01-00-00Z", "00000002"),
            key("2026-12-03T01-00-00Z", "00000003"),
        ];

        assert_eq!(
            select_for_deletion(&prefix(), keys, keep(1), "unrelated"),
            [key("2026-12-02T01-00-00Z", "00000002")],
        );
    }

    #[test]
    fn never_deletes_the_backup_just_uploaded() {
        // A clock that went backwards makes the new backup look like the oldest.
        let just_uploaded = key("2026-11-01T01-00-00Z", "0000000a");
        let keys = vec![
            just_uploaded.clone(),
            key("2026-12-01T01-00-00Z", "00000001"),
            key("2026-12-02T01-00-00Z", "00000002"),
        ];

        let deleted = select_for_deletion(&prefix(), keys, keep(1), &just_uploaded);

        assert_eq!(deleted, [key("2026-12-01T01-00-00Z", "00000001")]);
    }

    #[test]
    fn encrypted_and_plain_backups_count_together() {
        let keys = vec![
            format!("{}.age", key("2026-12-01T01-00-00Z", "00000001")),
            key("2026-12-02T01-00-00Z", "00000002"),
        ];

        assert_eq!(
            select_for_deletion(&prefix(), keys.clone(), keep(1), "x"),
            [keys[0].clone()]
        );
    }

    fn rule(prefix: Option<&str>, expiration: Option<i32>, abort: Option<i32>) -> LifecycleRule {
        LifecycleRule {
            enabled: true,
            prefix: prefix.map(str::to_owned),
            other_filters: false,
            expiration_days: expiration,
            abort_incomplete_upload_days: abort,
        }
    }

    #[test]
    fn lifecycle_rules_that_cover_the_prefix() {
        let p = Prefix::parse("prod/db").unwrap();

        assert_eq!(lifecycle_coverage(&[], &p), LifecycleCoverage::default());
        assert_eq!(
            lifecycle_coverage(&[rule(None, Some(35), Some(1))], &p),
            LifecycleCoverage {
                expiration_days: Some(35),
                aborts_incomplete_uploads: true
            },
        );
        assert_eq!(
            lifecycle_coverage(
                &[
                    rule(Some("prod/"), Some(40), None),
                    rule(Some("prod/db/"), Some(35), None)
                ],
                &p
            )
            .expiration_days,
            Some(35),
        );
        // Rules for other prefixes, disabled rules and tag-filtered rules do not count.
        let mut disabled = rule(None, Some(1), Some(1));
        disabled.enabled = false;
        let mut tagged = rule(None, Some(1), None);
        tagged.other_filters = true;
        assert_eq!(
            lifecycle_coverage(
                &[
                    rule(Some("staging/"), Some(1), Some(1)),
                    rule(Some("prod/dbx"), Some(1), None),
                    disabled,
                    tagged
                ],
                &p
            ),
            LifecycleCoverage::default(),
        );
    }
}
