//! Loading the configuration: command-line flags > environment > config file > defaults
//! (spec §8.1), and reading the files the configuration points at.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use clap::Args;
use mariadb_backup_aws_core::config::{
    self, Config, Encryption, Key, Layer, PasswordSource, RecipientsSource, Retention, Sse,
    StorageConfig,
};
use mariadb_backup_aws_core::dump::{Databases, Endpoint, Tls};
use secrecy::SecretString;

/// Settings that can be given as flags. Secrets have no flag: anything on the command
/// line is visible to every user of the host.
// The doc comments are the --help text, where backticks would show literally.
#[allow(clippy::doc_markdown)]
#[derive(Debug, Default, Args)]
pub struct Flags {
    /// TOML config file (or CONFIG_FILE); keys are the setting names in lower case.
    #[arg(long, global = true, value_name = "FILE")]
    config: Option<PathBuf>,
    /// Database host (DB_HOST).
    #[arg(long, global = true, value_name = "HOST")]
    db_host: Option<String>,
    /// Database port (DB_PORT, default 3306).
    #[arg(long, global = true, value_name = "PORT")]
    db_port: Option<String>,
    /// Database Unix socket instead of host and port (DB_SOCKET).
    #[arg(long, global = true, value_name = "PATH")]
    db_socket: Option<String>,
    /// Database user (DB_USER).
    #[arg(long, global = true, value_name = "USER")]
    db_user: Option<String>,
    /// Comma-separated databases; all when empty (DB_DATABASES).
    #[arg(long, global = true, value_name = "LIST")]
    db_databases: Option<String>,
    /// Extra mariadb-dump options from the allowlist (DB_DUMP_OPTIONS).
    #[arg(
        long,
        global = true,
        value_name = "OPTIONS",
        allow_hyphen_values = true
    )]
    db_dump_options: Option<String>,
    /// verify, required or disabled (DB_TLS, default verify).
    #[arg(long, global = true, value_name = "MODE")]
    db_tls: Option<String>,
    /// CA certificate for DB_TLS=verify (DB_TLS_CA).
    #[arg(long, global = true, value_name = "FILE")]
    db_tls_ca: Option<String>,
    /// S3 bucket (S3_BUCKET).
    #[arg(long, global = true, value_name = "BUCKET")]
    s3_bucket: Option<String>,
    /// Key prefix (S3_PREFIX, default backup).
    #[arg(long, global = true, value_name = "PREFIX")]
    s3_prefix: Option<String>,
    /// AWS region (AWS_REGION).
    #[arg(long, global = true, value_name = "REGION")]
    aws_region: Option<String>,
    /// Endpoint of an S3-compatible server (S3_ENDPOINT).
    #[arg(long, global = true, value_name = "URL")]
    s3_endpoint: Option<String>,
    /// none or age (ENCRYPTION, default none).
    #[arg(long, global = true, value_name = "MODE")]
    encryption: Option<String>,
    /// age public key; repeat for several (AGE_RECIPIENTS).
    #[arg(long, global = true, value_name = "AGE1…")]
    age_recipient: Vec<String>,
    /// Cron expression for `run`, in UTC (BACKUP_SCHEDULE).
    #[arg(long, global = true, value_name = "CRON")]
    schedule: Option<String>,
    /// text or json (LOG_FORMAT, default text).
    #[arg(long, global = true, value_name = "FORMAT")]
    log_format: Option<String>,
}

impl Flags {
    fn layer(&self) -> Layer {
        let mut layer = Layer::default();
        let pairs = [
            (Key::DbHost, &self.db_host),
            (Key::DbPort, &self.db_port),
            (Key::DbSocket, &self.db_socket),
            (Key::DbUser, &self.db_user),
            (Key::DbDatabases, &self.db_databases),
            (Key::DbDumpOptions, &self.db_dump_options),
            (Key::DbTls, &self.db_tls),
            (Key::DbTlsCa, &self.db_tls_ca),
            (Key::S3Bucket, &self.s3_bucket),
            (Key::S3Prefix, &self.s3_prefix),
            (Key::AwsRegion, &self.aws_region),
            (Key::S3Endpoint, &self.s3_endpoint),
            (Key::Encryption, &self.encryption),
            (Key::BackupSchedule, &self.schedule),
            (Key::LogFormat, &self.log_format),
        ];
        for (key, value) in pairs {
            if let Some(value) = value {
                layer.set(key, value.clone());
            }
        }
        if !self.age_recipient.is_empty() {
            layer.set(Key::AgeRecipients, self.age_recipient.join(","));
        }

        layer
    }
}

/// The configuration with the files it points at already read.
pub struct Loaded {
    pub config: Config,
    pub password: SecretString,
    /// age recipients when encryption is on.
    pub recipients: Option<Vec<String>>,
}

/// Merges flags > environment > config file. The error is ready to print.
fn merged(
    flags: &Flags,
    env: impl IntoIterator<Item = (OsString, OsString)>,
) -> Result<Layer, String> {
    let env: Vec<(String, String)> = env
        .into_iter()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string())))
        .map(|(name, value)| match value {
            Ok(value) => Ok((name, value)),
            Err(_) if Key::ALL.iter().any(|key| key.env_name() == name) => {
                Err(format!("{name} is not valid UTF-8"))
            }
            Err(_) => Ok((name, String::new())),
        })
        .collect::<Result<_, _>>()?;

    let config_file = flags.config.clone().or_else(|| {
        env.iter()
            .find(|(name, value)| name == "CONFIG_FILE" && !value.trim().is_empty())
            .map(|(_, value)| PathBuf::from(value))
    });
    let file_layer = match &config_file {
        Some(path) => {
            let content = read(path, "config file")?;
            Layer::from_toml(&content).map_err(|error| format!("{}: {error}", path.display()))?
        }
        None => Layer::default(),
    };
    let env_layer = Layer::from_env(env).map_err(|error| error.to_string())?;

    Ok(Layer::merge(&[&flags.layer(), &env_layer, &file_layer]))
}

/// The storage settings only, for `list` and `restore`.
pub fn load_storage(
    flags: &Flags,
    env: impl IntoIterator<Item = (OsString, OsString)>,
) -> Result<StorageConfig, String> {
    StorageConfig::from_layer(&merged(flags, env)?).map_err(|error| error.to_string())
}

/// Loads and validates the configuration. The error is ready to print.
pub fn load(
    flags: &Flags,
    env: impl IntoIterator<Item = (OsString, OsString)>,
) -> Result<Loaded, String> {
    let config = Config::from_layer(&merged(flags, env)?).map_err(|error| error.to_string())?;

    let password = match &config.db.password {
        PasswordSource::Inline(password) => password.clone(),
        PasswordSource::File(path) => {
            config::password_from_file_contents(read(path, "DB_PASSWORD_FILE")?)
                .map_err(|error| format!("DB_PASSWORD_FILE {}: {error}", path.display()))?
        }
    };
    let recipients = match &config.encryption {
        Encryption::None => None,
        Encryption::Age(RecipientsSource::Inline(recipients)) => Some(recipients.clone()),
        Encryption::Age(RecipientsSource::File(path)) => Some(
            config::parse_recipients(&read(path, "AGE_RECIPIENTS_FILE")?)
                .map_err(|error| format!("AGE_RECIPIENTS_FILE {}: {error}", path.display()))?,
        ),
    };

    Ok(Loaded {
        config,
        password,
        recipients,
    })
}

fn read(path: &Path, what: &str) -> Result<String, String> {
    std::fs::read_to_string(path)
        .map_err(|error| format!("{what} {}: cannot be read: {error}", path.display()))
}

/// A human-readable summary for `config check`. Contains no secrets.
#[must_use]
pub fn summary(loaded: &Loaded) -> String {
    let c = &loaded.config;
    let mut out = String::new();

    let endpoint = match &c.db.endpoint {
        Endpoint::Tcp { host, port } => format!("{host}:{port}"),
        Endpoint::Socket(path) => format!("socket {}", path.display()),
    };
    let password = match &c.db.password {
        PasswordSource::Inline(_) => "from DB_PASSWORD".to_owned(),
        PasswordSource::File(path) => format!("from {}", path.display()),
    };
    let databases = match &c.db.databases {
        Databases::All => "all databases".to_owned(),
        Databases::List(names) => names.join(", "),
    };
    let tls = match &c.db.tls {
        Tls::Verify { ca: None } => "verify".to_owned(),
        Tls::Verify { ca: Some(ca) } => format!("verify against {}", ca.display()),
        Tls::Required => "required, certificate NOT verified".to_owned(),
        Tls::Disabled => "DISABLED".to_owned(),
    };
    let _ = writeln!(
        out,
        "database     {endpoint} as {} (password {password})",
        c.db.user
    );
    let _ = writeln!(out, "dump         {databases}; TLS {tls}");
    if !c.db.extra_dump_options.is_empty() {
        let options: Vec<&str> =
            c.db.extra_dump_options
                .iter()
                .map(mariadb_backup_aws_core::dump::DumpOption::as_str)
                .collect();
        let _ = writeln!(out, "dump options {}", options.join(" "));
    }

    let _ = writeln!(
        out,
        "storage      s3://{}/{}/ on {}{}",
        c.s3.bucket,
        c.s3.prefix.as_str(),
        c.s3.endpoint.as_deref().unwrap_or("AWS"),
        c.s3.region
            .as_deref()
            .map_or_else(String::new, |r| format!(" ({r})")),
    );
    let sse = match &c.s3.sse {
        Sse::Aes256 => "SSE-S3".to_owned(),
        Sse::Kms { key_id } => format!("SSE-KMS {key_id}"),
    };
    let encryption = match &loaded.recipients {
        None => "client-side encryption OFF (recommended: ENCRYPTION=age)".to_owned(),
        Some(recipients) => format!("age to {} recipient(s)", recipients.len()),
    };
    let _ = writeln!(out, "encryption   {sse}; {encryption}");
    let retention = match c.retention {
        Retention::Lifecycle => "S3 Lifecycle rule (the tool deletes nothing)".to_owned(),
        Retention::Count(n) => format!("keep the newest {n} backups"),
    };
    let _ = writeln!(out, "retention    {retention}");

    out
}
