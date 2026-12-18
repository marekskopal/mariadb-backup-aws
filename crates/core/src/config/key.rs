//! Configuration keys and the layers they are read from (spec §8.1).

use std::collections::BTreeMap;

use super::ConfigError;

macro_rules! keys {
    ($($variant:ident => $env:literal),+ $(,)?) => {
        /// A configuration setting. Its environment variable is the canonical name; in a
        /// config file the same name is written in lower case.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum Key { $($variant),+ }

        impl Key {
            /// Every key.
            pub const ALL: &'static [Key] = &[$(Key::$variant),+];

            /// The environment variable name, e.g. `DB_HOST`.
            #[must_use]
            pub const fn env_name(self) -> &'static str {
                match self { $(Key::$variant => $env),+ }
            }
        }
    };
}

keys! {
    DbHost => "DB_HOST",
    DbPort => "DB_PORT",
    DbSocket => "DB_SOCKET",
    DbUser => "DB_USER",
    DbPassword => "DB_PASSWORD",
    DbPasswordFile => "DB_PASSWORD_FILE",
    DbDatabases => "DB_DATABASES",
    DbDumpOptions => "DB_DUMP_OPTIONS",
    DbTls => "DB_TLS",
    DbTlsCa => "DB_TLS_CA",
    DbConnectTimeout => "DB_CONNECT_TIMEOUT",
    S3Bucket => "S3_BUCKET",
    S3Prefix => "S3_PREFIX",
    AwsRegion => "AWS_REGION",
    S3Endpoint => "S3_ENDPOINT",
    S3AllowInsecureEndpoint => "S3_ALLOW_INSECURE_ENDPOINT",
    S3ExpectedBucketOwner => "S3_EXPECTED_BUCKET_OWNER",
    S3Sse => "S3_SSE",
    S3SseKmsKeyId => "S3_SSE_KMS_KEY_ID",
    S3ObjectLockMode => "S3_OBJECT_LOCK_MODE",
    S3ObjectLockDays => "S3_OBJECT_LOCK_DAYS",
    Encryption => "ENCRYPTION",
    AgeRecipients => "AGE_RECIPIENTS",
    AgeRecipientsFile => "AGE_RECIPIENTS_FILE",
    CompressionLevel => "COMPRESSION_LEVEL",
    PartSize => "PART_SIZE",
    UploadConcurrency => "UPLOAD_CONCURRENCY",
    RetentionMode => "RETENTION_MODE",
    RetentionCount => "RETENTION_COUNT",
    BackupSchedule => "BACKUP_SCHEDULE",
    BackupTimeout => "BACKUP_TIMEOUT",
    BackupMetadataDatabases => "BACKUP_METADATA_DATABASES",
    HeartbeatUrl => "HEARTBEAT_URL",
    LogFormat => "LOG_FORMAT",
    LogLevel => "LOG_LEVEL",
    AllowRoot => "ALLOW_ROOT",
}

impl Key {
    /// Secrets may come only from the environment, never from a config file (use the
    /// `*_FILE` variant to point at a secret file instead) or a command-line flag.
    #[must_use]
    pub const fn is_secret(self) -> bool {
        matches!(self, Key::DbPassword)
    }

    /// The key a config file uses: the environment name in lower case.
    #[must_use]
    pub fn file_name(self) -> String {
        self.env_name().to_ascii_lowercase()
    }

    fn from_file_name(name: &str) -> Option<Key> {
        Key::ALL.iter().copied().find(|key| key.file_name() == name)
    }
}

/// v1 environment variables that v2 renamed or removed. Starting with one of them set
/// is an error, so an upgrade cannot silently drop a setting (spec §12).
const REMOVED_ENV: &[(&str, &str)] = &[
    (
        "AWS_ACCESS_KEY",
        "renamed to AWS_ACCESS_KEY_ID (or better, use an IAM role)",
    ),
    ("AWS_BUCKET", "renamed to S3_BUCKET"),
    ("AWS_ROOT_PATH", "renamed to S3_PREFIX"),
    ("AWS_ENDPOINT", "renamed to S3_ENDPOINT"),
    ("DB_DATABASE", "renamed to DB_DATABASES"),
    (
        "AWS_MAX_BACKUPS",
        "replaced by RETENTION_MODE=count with RETENTION_COUNT, or an S3 Lifecycle rule (RETENTION_MODE=lifecycle)",
    ),
];

/// One source of settings. Empty values count as unset, so a Compose file passing
/// `${DB_PORT}` for an unset variable falls through to the next layer or the default.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Layer {
    values: BTreeMap<Key, String>,
}

impl Layer {
    /// Sets a value; an empty or all-whitespace value is ignored.
    pub fn set(&mut self, key: Key, value: impl Into<String>) {
        let value = value.into();
        if !value.trim().is_empty() {
            self.values.insert(key, value);
        }
    }

    /// The value of `key`, if set in this layer.
    #[must_use]
    pub fn get(&self, key: Key) -> Option<&str> {
        self.values.get(&key).map(String::as_str)
    }

    /// Reads the known variables from an environment. Variables v1 used are rejected
    /// with a message naming their replacement.
    pub fn from_env<I, K, V>(vars: I) -> Result<Self, ConfigError>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: Into<String>,
    {
        let mut layer = Layer::default();
        for (name, value) in vars {
            let name = name.as_ref();
            let value = value.into();
            if let Some((_, replacement)) = REMOVED_ENV.iter().find(|(old, _)| *old == name) {
                if !value.trim().is_empty() {
                    return Err(ConfigError::new(
                        name,
                        format!("is no longer supported: {replacement}"),
                    ));
                }
                continue;
            }
            if let Some(key) = Key::ALL.iter().copied().find(|key| key.env_name() == name) {
                layer.set(key, value);
            }
        }

        Ok(layer)
    }

    /// Parses a TOML config file: a flat table of lower-case keys. Unknown keys and
    /// secrets are rejected. Values may be strings, integers or booleans;
    /// `age_recipients` may also be an array of strings.
    pub fn from_toml(content: &str) -> Result<Self, ConfigError> {
        let table: toml::Table = content.parse().map_err(|error: toml::de::Error| {
            ConfigError::new("config file", error.message().to_owned())
        })?;

        let mut layer = Layer::default();
        for (name, value) in &table {
            let key = Key::from_file_name(name)
                .ok_or_else(|| ConfigError::new(name, "is not a known setting".to_owned()))?;
            if key.is_secret() {
                return Err(ConfigError::new(
                    name,
                    format!(
                        "must not be stored in the config file; use {}_FILE or the environment",
                        key.env_name()
                    ),
                ));
            }
            let value = match value {
                toml::Value::String(s) => s.clone(),
                toml::Value::Integer(i) => i.to_string(),
                toml::Value::Boolean(b) => b.to_string(),
                toml::Value::Array(items) if key == Key::AgeRecipients => items
                    .iter()
                    .map(|item| item.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(|| ConfigError::new(name, "must be a list of strings".to_owned()))?
                    .join(","),
                _ => {
                    return Err(ConfigError::new(
                        name,
                        "must be a string, number or boolean".to_owned(),
                    ));
                }
            };
            layer.set(key, value);
        }

        Ok(layer)
    }

    /// Combines layers, earlier ones taking precedence: pass CLI flags, then the
    /// environment, then the config file.
    #[must_use]
    pub fn merge(layers: &[&Layer]) -> Layer {
        let mut merged = Layer::default();
        for layer in layers.iter().rev() {
            merged
                .values
                .extend(layer.values.iter().map(|(k, v)| (*k, v.clone())));
        }

        merged
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_reads_known_keys_and_skips_empty_values() {
        let layer =
            Layer::from_env([("DB_HOST", "db"), ("DB_PORT", ""), ("PATH", "/bin")]).unwrap();
        assert_eq!(layer.get(Key::DbHost), Some("db"));
        assert_eq!(layer.get(Key::DbPort), None);
    }

    #[test]
    fn env_rejects_v1_names() {
        let error = Layer::from_env([("AWS_MAX_BACKUPS", "30")]).unwrap_err();
        assert!(error.to_string().contains("AWS_MAX_BACKUPS"), "{error}");
        assert!(error.to_string().contains("RETENTION_COUNT"), "{error}");
        // An empty leftover from an old Compose file is harmless.
        assert!(Layer::from_env([("AWS_BUCKET", "")]).is_ok());
    }

    #[test]
    fn toml_file() {
        let layer = Layer::from_toml(
            "db_host = \"db\"\ndb_port = 3307\nallow_root = false\nage_recipients = [\"age1a\", \"age1b\"]\n",
        )
        .unwrap();
        assert_eq!(layer.get(Key::DbHost), Some("db"));
        assert_eq!(layer.get(Key::DbPort), Some("3307"));
        assert_eq!(layer.get(Key::AllowRoot), Some("false"));
        assert_eq!(layer.get(Key::AgeRecipients), Some("age1a,age1b"));
    }

    #[test]
    fn toml_rejects_unknown_keys_secrets_and_tables() {
        assert!(Layer::from_toml("db_hots = \"x\"").is_err());
        assert!(
            Layer::from_toml("DB_HOST = \"x\"").is_err(),
            "keys are lower case"
        );
        assert!(Layer::from_toml("db_password = \"x\"").is_err());
        assert!(Layer::from_toml("[db]\nhost = \"x\"").is_err());
        assert!(Layer::from_toml("db_port = 1.5").is_err());
        assert!(Layer::from_toml("not toml").is_err());
    }

    #[test]
    fn earlier_layers_win() {
        let mut cli = Layer::default();
        cli.set(Key::DbHost, "from-cli");
        let env = Layer::from_env([("DB_HOST", "from-env"), ("DB_USER", "env-user")]).unwrap();
        let file = Layer::from_toml("db_user = \"file-user\"\ndb_port = 3307").unwrap();

        let merged = Layer::merge(&[&cli, &env, &file]);
        assert_eq!(merged.get(Key::DbHost), Some("from-cli"));
        assert_eq!(merged.get(Key::DbUser), Some("env-user"));
        assert_eq!(merged.get(Key::DbPort), Some("3307"));
    }

    #[test]
    fn env_names_are_unique() {
        for (i, a) in Key::ALL.iter().enumerate() {
            assert!(
                Key::ALL
                    .iter()
                    .skip(i + 1)
                    .all(|b| a.env_name() != b.env_name())
            );
        }
    }
}
