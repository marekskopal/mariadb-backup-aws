use secrecy::ExposeSecret;

use super::*;

/// The post-quantum test recipient from the age crate's own test suite.
const RECIPIENT: &str = include_str!("../../tests/data/pq-recipient.txt");
const X25519_RECIPIENT: &str = "age1ql3z7hjy54pw3hyww5ayyfg7zqgvc7w3j2elw8zmrj2kg5sfn9aqmcac8p";

fn layer(pairs: &[(&str, &str)]) -> Layer {
    Layer::from_env(pairs.iter().copied()).unwrap()
}

fn minimal() -> Vec<(&'static str, &'static str)> {
    vec![
        ("DB_HOST", "db"),
        ("DB_USER", "backup"),
        ("DB_PASSWORD", "secret"),
        ("S3_BUCKET", "my-backups"),
    ]
}

fn config(extra: &[(&'static str, &'static str)]) -> Result<Config, ConfigError> {
    let mut pairs = minimal();
    pairs.extend_from_slice(extra);
    Config::from_layer(&layer(&pairs))
}

fn error(extra: &[(&'static str, &'static str)]) -> String {
    config(extra).unwrap_err().to_string()
}

#[test]
fn defaults() {
    let config = config(&[]).unwrap();

    assert_eq!(
        config.db.endpoint,
        Endpoint::Tcp {
            host: "db".into(),
            port: 3306
        }
    );
    assert!(
        matches!(&config.db.password, PasswordSource::Inline(p) if p.expose_secret() == "secret")
    );
    assert_eq!(config.db.databases, Databases::All);
    assert_eq!(config.db.tls, Tls::Verify { ca: None });
    assert_eq!(config.s3.prefix.as_str(), "backup");
    assert_eq!(config.s3.sse, Sse::Aes256);
    assert_eq!(config.s3.endpoint, None);
    assert_eq!(config.encryption, Encryption::None);
    assert_eq!(config.compression_level, 3);
    assert_eq!(config.part_size, 16 << 20);
    assert_eq!(config.upload_concurrency.get(), 2);
    assert_eq!(config.retention, Retention::Lifecycle);
    assert_eq!(config.backup_timeout, Duration::from_hours(6));
    assert_eq!(config.log_format, LogFormat::Text);
    assert_eq!(config.log_level, LogLevel::Info);
    assert!(!config.allow_root);
    assert!(!config.metadata_databases);
}

#[test]
fn required_settings_are_named() {
    for (missing, expected) in [
        ("DB_HOST", "DB_HOST or DB_SOCKET must be set"),
        ("DB_USER", "DB_USER must be set"),
        ("DB_PASSWORD", "DB_PASSWORD_FILE or DB_PASSWORD must be set"),
        ("S3_BUCKET", "S3_BUCKET must be set"),
    ] {
        let pairs: Vec<_> = minimal()
            .into_iter()
            .filter(|(k, _)| *k != missing)
            .collect();
        let error = Config::from_layer(&layer(&pairs)).unwrap_err().to_string();
        assert_eq!(error, expected);
    }
}

#[test]
fn password_sources_are_exclusive() {
    assert!(error(&[("DB_PASSWORD_FILE", "/run/secrets/db")]).contains("must not both be set"));

    let pairs: Vec<_> = minimal()
        .into_iter()
        .filter(|(k, _)| *k != "DB_PASSWORD")
        .chain([("DB_PASSWORD_FILE", "/run/secrets/db")])
        .collect();
    let config = Config::from_layer(&layer(&pairs)).unwrap();
    assert!(
        matches!(config.db.password, PasswordSource::File(p) if p == std::path::Path::new("/run/secrets/db"))
    );
}

#[test]
fn socket_endpoint() {
    let pairs: Vec<_> = minimal()
        .into_iter()
        .filter(|(k, _)| *k != "DB_HOST")
        .chain([("DB_SOCKET", "/run/mysqld/mysqld.sock")])
        .collect();
    let config = Config::from_layer(&layer(&pairs)).unwrap();
    assert_eq!(
        config.db.endpoint,
        Endpoint::Socket("/run/mysqld/mysqld.sock".into())
    );

    assert!(error(&[("DB_SOCKET", "/x")]).contains("must not both be set"));
}

#[test]
fn tls_modes() {
    assert_eq!(
        config(&[("DB_TLS", "required")]).unwrap().db.tls,
        Tls::Required
    );
    assert_eq!(
        config(&[("DB_TLS", "disabled")]).unwrap().db.tls,
        Tls::Disabled
    );
    assert_eq!(
        config(&[("DB_TLS_CA", "/ca.pem")]).unwrap().db.tls,
        Tls::Verify {
            ca: Some("/ca.pem".into())
        },
    );
    assert!(
        error(&[("DB_TLS", "disabled"), ("DB_TLS_CA", "/ca.pem")])
            .contains("only used with DB_TLS=verify")
    );
    assert!(error(&[("DB_TLS", "off")]).starts_with("DB_TLS "));
}

#[test]
fn encryption_is_explicit_in_both_directions() {
    assert_eq!(
        config(&[("ENCRYPTION", "age"), ("AGE_RECIPIENTS", RECIPIENT)])
            .unwrap()
            .encryption,
        Encryption::Age(RecipientsSource::Inline(vec![RECIPIENT.trim().to_owned()])),
    );
    assert_eq!(
        config(&[
            ("ENCRYPTION", "age"),
            ("AGE_RECIPIENTS_FILE", "/run/secrets/r")
        ])
        .unwrap()
        .encryption,
        Encryption::Age(RecipientsSource::File("/run/secrets/r".into())),
    );
    // A typo must not silently produce unencrypted backups ...
    assert!(error(&[("AGE_RECIPIENTS", RECIPIENT)]).contains("set ENCRYPTION=age"));
    // ... and asking for encryption without a key must not either.
    assert!(error(&[("ENCRYPTION", "age")]).contains("must be set when ENCRYPTION=age"));
    assert!(
        error(&[
            ("ENCRYPTION", "age"),
            ("AGE_RECIPIENTS", "AGE-SECRET-KEY-PQ-1XYZ")
        ])
        .contains("is a private key")
    );
    assert!(
        error(&[("ENCRYPTION", "age"), ("AGE_RECIPIENTS", X25519_RECIPIENT)])
            .contains("classic X25519 keys")
    );
    assert!(error(&[("ENCRYPTION", "yes")]).starts_with("ENCRYPTION "));
}

#[test]
fn recipients_lists() {
    let recipient = RECIPIENT.trim();
    assert_eq!(
        parse_recipients(&format!("# ops\n{recipient}\n\n{recipient}, {recipient}"))
            .unwrap()
            .len(),
        3,
    );
    assert!(parse_recipients("# only a comment\n").is_err());
    assert!(parse_recipients("age1pq1short").is_err());
    assert!(
        parse_recipients(&recipient.replace('q', "b")).is_err(),
        "b is not bech32"
    );
}

#[test]
fn retention_modes() {
    assert_eq!(
        config(&[("RETENTION_MODE", "count"), ("RETENTION_COUNT", "30")])
            .unwrap()
            .retention,
        Retention::Count(NonZeroU32::new(30).unwrap()),
    );
    assert!(error(&[("RETENTION_MODE", "count")]).contains("RETENTION_COUNT must be set"));
    // The v1 maxBackups=0 bug: zero would delete every backup.
    assert!(
        error(&[("RETENTION_MODE", "count"), ("RETENTION_COUNT", "0")])
            .starts_with("RETENTION_COUNT ")
    );
    assert!(error(&[("RETENTION_COUNT", "30")]).contains("only used with RETENTION_MODE=count"));
}

#[test]
fn s3_settings() {
    let config = config(&[
        ("S3_ENDPOINT", "https://minio.internal:9000"),
        ("S3_EXPECTED_BUCKET_OWNER", "123456789012"),
        ("S3_SSE", "aws:kms"),
        ("S3_SSE_KMS_KEY_ID", "alias/backups"),
        ("S3_OBJECT_LOCK_MODE", "COMPLIANCE"),
        ("S3_OBJECT_LOCK_DAYS", "35"),
        ("S3_PREFIX", "/prod/db/"),
        ("AWS_REGION", "eu-central-1"),
    ])
    .unwrap();
    assert_eq!(
        config.s3.endpoint.as_deref(),
        Some("https://minio.internal:9000")
    );
    assert_eq!(
        config.s3.sse,
        Sse::Kms {
            key_id: "alias/backups".into()
        }
    );
    assert_eq!(
        config.s3.object_lock,
        Some(ObjectLock {
            mode: ObjectLockMode::Compliance,
            days: NonZeroU32::new(35).unwrap()
        }),
    );
    assert_eq!(config.s3.prefix.as_str(), "prod/db");
    assert_eq!(config.s3.region.as_deref(), Some("eu-central-1"));

    assert!(error(&[("S3_ENDPOINT", "http://minio:9000")]).contains("S3_ALLOW_INSECURE_ENDPOINT"));
    assert!(config_ok(&[
        ("S3_ENDPOINT", "http://minio:9000"),
        ("S3_ALLOW_INSECURE_ENDPOINT", "true")
    ]));
    assert!(error(&[("S3_ENDPOINT", "https://user:pw@minio")]).contains("credentials"));
    assert!(error(&[("S3_EXPECTED_BUCKET_OWNER", "12345")]).contains("12-digit"));
    assert!(error(&[("S3_SSE", "aws:kms")]).contains("S3_SSE_KMS_KEY_ID must be set"));
    assert!(error(&[("S3_SSE_KMS_KEY_ID", "k")]).contains("only used with S3_SSE=aws:kms"));
    assert!(error(&[("S3_OBJECT_LOCK_DAYS", "35")]).contains("must be set together"));
}

fn config_ok(extra: &[(&'static str, &'static str)]) -> bool {
    config(extra).is_ok()
}

#[test]
fn bucket_names() {
    for bad in [
        "ab",
        "My-Bucket",
        "-bucket",
        "bucket-",
        "a..b",
        "bucket_name",
    ] {
        let pairs: Vec<_> = minimal()
            .into_iter()
            .map(|(k, v)| if k == "S3_BUCKET" { (k, bad) } else { (k, v) })
            .collect();
        assert!(
            Config::from_layer(&layer(&pairs)).is_err(),
            "{bad:?} should be rejected"
        );
    }
}

#[test]
fn upload_and_heartbeat_settings() {
    assert_eq!(
        config(&[("PART_SIZE", "64MiB")]).unwrap().part_size,
        64 << 20
    );
    assert!(error(&[("PART_SIZE", "1MiB")]).contains("5MiB to 5GiB"));
    assert!(error(&[("UPLOAD_CONCURRENCY", "0")]).starts_with("UPLOAD_CONCURRENCY "));
    assert!(error(&[("COMPRESSION_LEVEL", "22")]).starts_with("COMPRESSION_LEVEL "));
    assert!(config_ok(&[("HEARTBEAT_URL", "https://hc-ping.com/abc")]));
    assert!(error(&[("HEARTBEAT_URL", "http://hc-ping.com/abc")]).contains("https://"));
}

#[test]
fn dump_options_go_through_the_allowlist() {
    assert!(error(&[("DB_DUMP_OPTIONS", "--result-file=/tmp/x")]).starts_with("DB_DUMP_OPTIONS "));
    assert_eq!(
        config(&[("DB_DUMP_OPTIONS", "--skip-lock-tables")])
            .unwrap()
            .db
            .extra_dump_options
            .len(),
        1,
    );
}

#[test]
fn password_files() {
    assert_eq!(
        password_from_file_contents("pw\n".into())
            .unwrap()
            .expose_secret(),
        "pw"
    );
    assert_eq!(
        password_from_file_contents("pw\r\n".into())
            .unwrap()
            .expose_secret(),
        "pw"
    );
    assert_eq!(
        password_from_file_contents("pw \n\n".into())
            .unwrap()
            .expose_secret(),
        "pw \n"
    );
    assert!(password_from_file_contents("\n".into()).is_err());
    assert!(password_from_file_contents("a\0b".into()).is_err());
}

#[test]
fn debug_output_never_shows_the_password() {
    let config = config(&[]).unwrap();
    assert!(!format!("{config:?}").contains("secret"));
}

#[test]
fn schedules_are_validated() {
    assert_eq!(
        config(&[("BACKUP_SCHEDULE", "0 1 * * *")])
            .unwrap()
            .schedule
            .unwrap()
            .as_str(),
        "0 1 * * *"
    );
    assert!(error(&[("BACKUP_SCHEDULE", "0 25 * * *")]).starts_with("BACKUP_SCHEDULE "));
}

#[test]
fn storage_config_needs_no_database_settings() {
    let storage = StorageConfig::from_layer(&layer(&[
        ("S3_BUCKET", "my-backups"),
        ("S3_PREFIX", "prod"),
    ]))
    .unwrap();
    assert_eq!(storage.s3.prefix.as_str(), "prod");
    assert!(StorageConfig::from_layer(&layer(&[])).is_err());
}
