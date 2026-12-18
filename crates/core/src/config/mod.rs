//! Typed, validated configuration (spec §8.1).
//!
//! Precedence is CLI flag > environment variable > config file > default: build a
//! [`Layer`] for each, combine them with [`Layer::merge`] and validate the result with
//! [`Config::from_layer`]. Nothing here reads files; values that point at files (the
//! password file, the recipients file, the TLS CA) are carried as paths for the caller
//! to read.

mod key;

use std::fmt;
use std::num::{NonZeroU8, NonZeroU32};
use std::path::PathBuf;
use std::time::Duration;

use secrecy::SecretString;

pub use self::key::{Key, Layer};
use crate::dump::{self, Databases, DumpOption, Endpoint, Tls};
use crate::naming::Prefix;
use crate::schedule::Schedule;
use crate::values::{parse_bool, parse_bounded, parse_duration, parse_size};

/// A configuration problem, naming the setting it concerns.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{setting} {message}")]
pub struct ConfigError {
    setting: String,
    message: String,
}

impl ConfigError {
    pub(crate) fn new(setting: impl Into<String>, message: String) -> Self {
        Self {
            setting: setting.into(),
            message,
        }
    }

    fn key(key: Key, message: impl fmt::Display) -> Self {
        Self::new(key.env_name(), message.to_string())
    }
}

/// Where the database password comes from.
#[derive(Clone, Debug)]
pub enum PasswordSource {
    /// `DB_PASSWORD`.
    Inline(SecretString),
    /// `DB_PASSWORD_FILE`; read it with [`password_from_file_contents`].
    File(PathBuf),
}

/// Where the age recipients come from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecipientsSource {
    /// `AGE_RECIPIENTS`: already validated.
    Inline(Vec<String>),
    /// `AGE_RECIPIENTS_FILE`; parse its content with [`parse_recipients`].
    File(PathBuf),
}

/// Client-side encryption (spec §6.3). Off by default.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Encryption {
    /// Server-side encryption only.
    None,
    /// age encryption to these public keys.
    Age(RecipientsSource),
}

/// Server-side encryption applied by S3.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sse {
    /// SSE-S3 (`AES256`).
    Aes256,
    /// SSE-KMS with this key.
    Kms { key_id: String },
}

/// S3 Object Lock mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectLockMode {
    Governance,
    Compliance,
}

/// Object Lock applied to each upload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjectLock {
    pub mode: ObjectLockMode,
    pub days: NonZeroU32,
}

/// How old backups are removed (spec §7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retention {
    /// An S3 Lifecycle rule expires them; the tool deletes nothing.
    Lifecycle,
    /// The tool keeps the newest `n` v2 backups and deletes the rest.
    Count(NonZeroU32),
}

/// Log output format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogFormat {
    Text,
    Json,
}

/// Log verbosity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

/// Database settings.
#[derive(Clone, Debug)]
pub struct DbConfig {
    pub endpoint: Endpoint,
    pub user: String,
    pub password: PasswordSource,
    pub databases: Databases,
    pub extra_dump_options: Vec<DumpOption>,
    pub tls: Tls,
}

/// S3 settings. Credentials are not here: they come from the AWS default credential
/// chain (spec §6.1).
#[derive(Clone, Debug)]
pub struct S3Config {
    pub bucket: String,
    pub prefix: Prefix,
    pub region: Option<String>,
    /// Custom endpoint of an S3-compatible server; `None` targets AWS.
    pub endpoint: Option<String>,
    pub expected_bucket_owner: Option<String>,
    pub sse: Sse,
    pub object_lock: Option<ObjectLock>,
}

/// The complete, validated configuration.
#[derive(Clone, Debug)]
pub struct Config {
    pub db: DbConfig,
    pub s3: S3Config,
    pub encryption: Encryption,
    /// zstd level, 1–19.
    pub compression_level: u8,
    /// Multipart part size in bytes, 5 MiB – 5 GiB.
    pub part_size: u64,
    pub upload_concurrency: NonZeroU8,
    pub retention: Retention,
    /// Schedule for `run` (UTC).
    pub schedule: Option<Schedule>,
    pub backup_timeout: Duration,
    pub metadata_databases: bool,
    pub heartbeat_url: Option<String>,
    pub log_format: LogFormat,
    pub log_level: LogLevel,
    pub allow_root: bool,
}

const MIN_PART_SIZE: u64 = 5 << 20;
const MAX_PART_SIZE: u64 = 5 << 30;

impl Config {
    /// Validates merged settings into a [`Config`]. Fails on the first problem, naming
    /// the setting.
    pub fn from_layer(layer: &Layer) -> Result<Self, ConfigError> {
        let v = Values(layer);

        Ok(Self {
            db: db_config(&v)?,
            s3: s3_config(&v)?,
            encryption: encryption(&v)?,
            compression_level: v.parse(Key::CompressionLevel, "3", |s| parse_bounded(s, 1, 19))?,
            part_size: v.parse(Key::PartSize, "16MiB", |s| {
                let size = parse_size(s)?;
                if (MIN_PART_SIZE..=MAX_PART_SIZE).contains(&size) {
                    Ok(size)
                } else {
                    Err("must be from 5MiB to 5GiB (S3 multipart limits)".to_owned())
                }
            })?,
            upload_concurrency: v.parse(Key::UploadConcurrency, "2", |s| {
                parse_bounded::<u8>(s, 1, 16)
                    .and_then(|n| NonZeroU8::new(n).ok_or_else(|| "must be at least 1".to_owned()))
            })?,
            retention: retention(&v)?,
            schedule: v.optional(Key::BackupSchedule, Schedule::parse)?,
            backup_timeout: v.parse(Key::BackupTimeout, "6h", parse_duration)?,
            metadata_databases: v.parse(Key::BackupMetadataDatabases, "false", parse_bool)?,
            heartbeat_url: v.optional(Key::HeartbeatUrl, |s| https_url(s, false))?,
            log_format: log_format(&v)?,
            log_level: log_level(&v)?,
            allow_root: v.parse(Key::AllowRoot, "false", parse_bool)?,
        })
    }
}

/// The settings `list` and `restore` need: storage and logging only. They run on an
/// operator's machine, which has no database settings.
#[derive(Clone, Debug)]
pub struct StorageConfig {
    pub s3: S3Config,
    pub log_format: LogFormat,
    pub log_level: LogLevel,
}

impl StorageConfig {
    /// Validates only the storage and logging settings; database and backup settings
    /// are ignored.
    pub fn from_layer(layer: &Layer) -> Result<Self, ConfigError> {
        let v = Values(layer);
        Ok(Self {
            s3: s3_config(&v)?,
            log_format: log_format(&v)?,
            log_level: log_level(&v)?,
        })
    }
}

fn log_format(v: &Values<'_>) -> Result<LogFormat, ConfigError> {
    v.parse(Key::LogFormat, "text", |s| match s.trim() {
        "text" => Ok(LogFormat::Text),
        "json" => Ok(LogFormat::Json),
        _ => Err("must be text or json".to_owned()),
    })
}

fn log_level(v: &Values<'_>) -> Result<LogLevel, ConfigError> {
    v.parse(Key::LogLevel, "info", |s| match s.trim() {
        "error" => Ok(LogLevel::Error),
        "warn" => Ok(LogLevel::Warn),
        "info" => Ok(LogLevel::Info),
        "debug" => Ok(LogLevel::Debug),
        "trace" => Ok(LogLevel::Trace),
        _ => Err("must be error, warn, info, debug or trace".to_owned()),
    })
}

/// Typed access to a merged layer.
struct Values<'a>(&'a Layer);

impl Values<'_> {
    fn get(&self, key: Key) -> Option<&str> {
        self.0.get(key)
    }

    fn required(&self, key: Key) -> Result<&str, ConfigError> {
        self.get(key)
            .ok_or_else(|| ConfigError::key(key, "must be set"))
    }

    fn parse<T>(
        &self,
        key: Key,
        default: &str,
        parse: impl Fn(&str) -> Result<T, String>,
    ) -> Result<T, ConfigError> {
        parse(self.get(key).unwrap_or(default)).map_err(|message| ConfigError::key(key, message))
    }

    fn optional<T>(
        &self,
        key: Key,
        parse: impl Fn(&str) -> Result<T, String>,
    ) -> Result<Option<T>, ConfigError> {
        self.get(key)
            .map(|value| parse(value).map_err(|message| ConfigError::key(key, message)))
            .transpose()
    }

    fn exclusive(&self, a: Key, b: Key) -> Result<(), ConfigError> {
        if self.get(a).is_some() && self.get(b).is_some() {
            return Err(ConfigError::key(
                a,
                format_args!("and {} must not both be set", b.env_name()),
            ));
        }
        Ok(())
    }
}

fn db_config(v: &Values<'_>) -> Result<DbConfig, ConfigError> {
    v.exclusive(Key::DbHost, Key::DbSocket)?;
    v.exclusive(Key::DbPassword, Key::DbPasswordFile)?;

    let endpoint = if let Some(socket) = v.get(Key::DbSocket) {
        if v.get(Key::DbPort).is_some() {
            return Err(ConfigError::key(
                Key::DbPort,
                "has no effect with DB_SOCKET; remove it",
            ));
        }
        Endpoint::Socket(PathBuf::from(socket.trim()))
    } else {
        let host = v
            .get(Key::DbHost)
            .ok_or_else(|| ConfigError::key(Key::DbHost, "or DB_SOCKET must be set"))?;
        Endpoint::Tcp {
            host: plain_text(host).map_err(|m| ConfigError::key(Key::DbHost, m))?,
            port: v.parse(Key::DbPort, "3306", |s| parse_bounded(s, 1, u16::MAX))?,
        }
    };

    let password = match (v.get(Key::DbPassword), v.get(Key::DbPasswordFile)) {
        (Some(password), None) => {
            if password.contains('\0') {
                return Err(ConfigError::key(Key::DbPassword, "contains a NUL byte"));
            }
            PasswordSource::Inline(SecretString::from(password.to_owned()))
        }
        (None, Some(path)) => PasswordSource::File(PathBuf::from(path.trim())),
        _ => {
            return Err(ConfigError::key(
                Key::DbPasswordFile,
                "or DB_PASSWORD must be set",
            ));
        }
    };

    let tls = match v.get(Key::DbTls).map_or("verify", str::trim) {
        "verify" => Tls::Verify {
            ca: v.get(Key::DbTlsCa).map(|ca| PathBuf::from(ca.trim())),
        },
        other => {
            if v.get(Key::DbTlsCa).is_some() {
                return Err(ConfigError::key(
                    Key::DbTlsCa,
                    "is only used with DB_TLS=verify",
                ));
            }
            match other {
                "required" => Tls::Required,
                "disabled" => Tls::Disabled,
                _ => {
                    return Err(ConfigError::key(
                        Key::DbTls,
                        "must be verify, required or disabled",
                    ));
                }
            }
        }
    };

    Ok(DbConfig {
        endpoint,
        user: plain_text(v.required(Key::DbUser)?).map_err(|m| ConfigError::key(Key::DbUser, m))?,
        password,
        databases: v.parse(Key::DbDatabases, "", dump::parse_databases)?,
        extra_dump_options: v.parse(Key::DbDumpOptions, "", dump::parse_dump_options)?,
        tls,
    })
}

fn s3_config(v: &Values<'_>) -> Result<S3Config, ConfigError> {
    let allow_insecure = v.parse(Key::S3AllowInsecureEndpoint, "false", parse_bool)?;

    let sse = match v.get(Key::S3Sse).map_or("AES256", str::trim) {
        "AES256" => {
            if v.get(Key::S3SseKmsKeyId).is_some() {
                return Err(ConfigError::key(
                    Key::S3SseKmsKeyId,
                    "is only used with S3_SSE=aws:kms",
                ));
            }
            Sse::Aes256
        }
        "aws:kms" => Sse::Kms {
            key_id: v.required(Key::S3SseKmsKeyId)?.trim().to_owned(),
        },
        _ => return Err(ConfigError::key(Key::S3Sse, "must be AES256 or aws:kms")),
    };

    let object_lock = match (v.get(Key::S3ObjectLockMode), v.get(Key::S3ObjectLockDays)) {
        (None, None) => None,
        (Some(mode), Some(_)) => Some(ObjectLock {
            mode: match mode.trim() {
                "GOVERNANCE" => ObjectLockMode::Governance,
                "COMPLIANCE" => ObjectLockMode::Compliance,
                _ => {
                    return Err(ConfigError::key(
                        Key::S3ObjectLockMode,
                        "must be GOVERNANCE or COMPLIANCE",
                    ));
                }
            },
            days: v.parse(Key::S3ObjectLockDays, "", |s| {
                parse_bounded::<u32>(s, 1, 36_500)
                    .and_then(|n| NonZeroU32::new(n).ok_or_else(|| "must be at least 1".to_owned()))
            })?,
        }),
        _ => {
            return Err(ConfigError::key(
                Key::S3ObjectLockMode,
                "and S3_OBJECT_LOCK_DAYS must be set together",
            ));
        }
    };

    Ok(S3Config {
        bucket: v.parse(Key::S3Bucket, "", bucket_name).map_err(|e| {
            if v.get(Key::S3Bucket).is_none() {
                ConfigError::key(Key::S3Bucket, "must be set")
            } else {
                e
            }
        })?,
        prefix: v.parse(Key::S3Prefix, "backup", Prefix::parse)?,
        region: v.optional(Key::AwsRegion, |s| {
            let s = s.trim();
            if s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            {
                Ok(s.to_owned())
            } else {
                Err("must look like eu-central-1".to_owned())
            }
        })?,
        endpoint: v.optional(Key::S3Endpoint, |s| https_url(s, allow_insecure))?,
        expected_bucket_owner: v.optional(Key::S3ExpectedBucketOwner, |s| {
            let s = s.trim();
            if s.len() == 12 && s.bytes().all(|b| b.is_ascii_digit()) {
                Ok(s.to_owned())
            } else {
                Err("must be a 12-digit AWS account ID".to_owned())
            }
        })?,
        sse,
        object_lock,
    })
}

fn encryption(v: &Values<'_>) -> Result<Encryption, ConfigError> {
    v.exclusive(Key::AgeRecipients, Key::AgeRecipientsFile)?;
    let has_recipients =
        v.get(Key::AgeRecipients).is_some() || v.get(Key::AgeRecipientsFile).is_some();

    match v.get(Key::Encryption).map_or("none", str::trim) {
        "none" if has_recipients => Err(ConfigError::key(
            Key::Encryption,
            "is none, but age recipients are set; set ENCRYPTION=age to encrypt, or remove the recipients",
        )),
        "none" => Ok(Encryption::None),
        "age" => {
            if let Some(path) = v.get(Key::AgeRecipientsFile) {
                return Ok(Encryption::Age(RecipientsSource::File(PathBuf::from(
                    path.trim(),
                ))));
            }
            let recipients = v.get(Key::AgeRecipients).ok_or_else(|| {
                ConfigError::key(
                    Key::AgeRecipients,
                    "or AGE_RECIPIENTS_FILE must be set when ENCRYPTION=age",
                )
            })?;
            Ok(Encryption::Age(RecipientsSource::Inline(
                parse_recipients(recipients)
                    .map_err(|m| ConfigError::key(Key::AgeRecipients, m))?,
            )))
        }
        _ => Err(ConfigError::key(Key::Encryption, "must be none or age")),
    }
}

fn retention(v: &Values<'_>) -> Result<Retention, ConfigError> {
    match v.get(Key::RetentionMode).map_or("lifecycle", str::trim) {
        "lifecycle" => {
            if v.get(Key::RetentionCount).is_some() {
                return Err(ConfigError::key(
                    Key::RetentionCount,
                    "is only used with RETENTION_MODE=count",
                ));
            }
            Ok(Retention::Lifecycle)
        }
        "count" => {
            v.required(Key::RetentionCount)?;
            Ok(Retention::Count(v.parse(Key::RetentionCount, "", |s| {
                parse_bounded::<u32>(s, 1, 100_000)
                    .and_then(|n| NonZeroU32::new(n).ok_or_else(|| "must be at least 1".to_owned()))
            })?))
        }
        _ => Err(ConfigError::key(
            Key::RetentionMode,
            "must be lifecycle or count",
        )),
    }
}

/// Parses age recipients separated by commas, whitespace or newlines; `#` starts a
/// comment line, as in age's recipients files.
///
/// Only post-quantum hybrid recipients (`age1pq1…`, ML-KEM-768 + X25519) are accepted.
/// Backups are long-lived, so they are exactly the data a "harvest now, decrypt later"
/// attacker stores, and the age crate already gates encryption to classic X25519 keys
/// behind a `legacy` feature that it plans to switch off by default. This checks the
/// form; the cryptographic parse happens when the encryptor is built.
pub fn parse_recipients(value: &str) -> Result<Vec<String>, String> {
    const BECH32: &str = "qpzry9x8gf2tvdw0s3jn54khce6mua7l";
    /// A post-quantum recipient is about 1,960 characters; anything much shorter is not one.
    const MIN_LENGTH: usize = 1_000;

    let recipients: Vec<String> = value
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .flat_map(|line| line.split(|c: char| c == ',' || c.is_whitespace()))
        .filter(|r| !r.is_empty())
        .map(str::to_owned)
        .collect();
    if recipients.is_empty() {
        return Err("contains no recipients".to_owned());
    }
    for recipient in &recipients {
        let shown: String = recipient.chars().take(16).collect();
        if recipient.starts_with("AGE-SECRET-KEY") {
            return Err(format!(
                "`{shown}…` is a private key; configure the public key (age1pq1…) and keep the \
                 private key offline"
            ));
        }
        let valid = recipient.strip_prefix("age1pq1").is_some_and(|data| {
            data.len() >= MIN_LENGTH && data.chars().all(|c| BECH32.contains(c))
        });
        if !valid {
            let hint = if recipient.starts_with("age1") {
                "; classic X25519 keys (age1…) are not accepted, generate a post-quantum key \
                 with `mariadb-backup-aws keygen` or `age-keygen -pq`"
            } else {
                ""
            };
            return Err(format!(
                "`{shown}…` is not an age post-quantum public key (age1pq1…){hint}"
            ));
        }
    }

    Ok(recipients)
}

/// Turns the content of a password file into the password: one trailing `\n` or `\r\n`
/// is removed (editors and `echo` add one); everything else is kept verbatim.
pub fn password_from_file_contents(contents: String) -> Result<SecretString, String> {
    let mut contents = contents;
    if contents.ends_with('\n') {
        contents.pop();
        if contents.ends_with('\r') {
            contents.pop();
        }
    }
    if contents.is_empty() {
        return Err("password file is empty".to_owned());
    }
    if contents.contains('\0') {
        return Err("password file contains a NUL byte".to_owned());
    }

    Ok(SecretString::from(contents))
}

fn plain_text(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.chars().any(char::is_control) {
        return Err("contains a control character".to_owned());
    }
    Ok(value.to_owned())
}

fn https_url(value: &str, allow_http: bool) -> Result<String, String> {
    let value = value.trim();
    let rest = if let Some(rest) = value.strip_prefix("https://") {
        rest
    } else if let Some(rest) = value.strip_prefix("http://") {
        if !allow_http {
            return Err("must use https:// (plain http is only allowed for an S3 endpoint with S3_ALLOW_INSECURE_ENDPOINT=true)".to_owned());
        }
        rest
    } else {
        return Err("must start with https://".to_owned());
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() {
        return Err("has no host".to_owned());
    }
    if authority.contains('@') {
        return Err("must not contain credentials".to_owned());
    }
    if value.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("contains whitespace or a control character".to_owned());
    }

    Ok(value.to_owned())
}

fn bucket_name(value: &str) -> Result<String, String> {
    let value = value.trim();
    let valid_chars = value
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.');
    let edges_ok = value.starts_with(|c: char| c.is_ascii_alphanumeric())
        && value.ends_with(|c: char| c.is_ascii_alphanumeric());
    if !(3..=63).contains(&value.len()) || !valid_chars || !edges_ok || value.contains("..") {
        return Err(
            "is not a valid S3 bucket name (3-63 characters: a-z, 0-9, `.` and `-`)".to_owned(),
        );
    }

    Ok(value.to_owned())
}

#[cfg(test)]
mod tests;
