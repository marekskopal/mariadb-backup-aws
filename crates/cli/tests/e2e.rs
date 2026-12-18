//! End-to-end: the real binary against a live `MariaDB` and `MinIO` (spec §11).
//!
//!   docker compose -f docker-compose.test.yml run --rm e2e
//!
//! Skipped unless `MARIADB_TEST_*` and `S3_TEST_*` are set; `E2E_REQUIRED=1` (set by the
//! Compose service) turns a skip into a failure, so CI cannot pass by skipping.
//!
//! These pin down the production failure modes: a failed dump must store nothing (v0.2.0
//! stored an empty gzip and rotated good backups out), the option-file quoting must survive
//! a hostile password, and a backup must restore to identical data.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::io::{Read, Write};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::Duration;

use aws_sdk_s3::Client;
use mariadb_backup_aws_core::config::{S3Config, Sse};
use mariadb_backup_aws_core::naming::{Prefix, parse_object_key};
use mariadb_backup_aws_pipeline::s3::S3Store;
use mariadb_backup_aws_pipeline::{Backup, BackupError, DumpCommand};

struct Env {
    db_host: String,
    db_port: String,
    db_user: String,
    db_password: String,
    s3_endpoint: String,
    s3_region: String,
    s3_key: String,
    s3_secret: String,
    s3_bucket: String,
}

impl Env {
    fn load() -> Option<Self> {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let env = (|| {
            Some(Self {
                db_host: var("MARIADB_TEST_HOST")?,
                db_port: var("MARIADB_TEST_PORT").unwrap_or_else(|| "3306".into()),
                db_user: var("MARIADB_TEST_USER")?,
                db_password: var("MARIADB_TEST_PASSWORD")?,
                s3_endpoint: var("S3_TEST_ENDPOINT")?,
                s3_region: var("S3_TEST_REGION").unwrap_or_else(|| "us-east-1".into()),
                s3_key: var("S3_TEST_KEY")?,
                s3_secret: var("S3_TEST_SECRET")?,
                s3_bucket: var("S3_TEST_BUCKET")?,
            })
        })();
        if env.is_none() {
            assert!(
                var("E2E_REQUIRED").is_none(),
                "E2E_REQUIRED is set but MARIADB_TEST_*/S3_TEST_* are missing"
            );
            eprintln!("skipping: MARIADB_TEST_* and S3_TEST_* are not set");
        }
        env
    }

    /// Runs SQL as the admin user and returns its tab-separated output.
    fn sql(&self, statements: &str) -> String {
        let output = self.mariadb(&[&format!("--execute={statements}")], None);
        assert!(
            output.status.success(),
            "SQL failed: {}\n{statements}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    /// Feeds a dump to the `mariadb` client, as an operator restoring it would.
    fn restore(&self, dump: &[u8]) {
        let output = self.mariadb(&[], Some(dump));
        assert!(
            output.status.success(),
            "restore failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn mariadb(&self, args: &[&str], stdin: Option<&[u8]>) -> Output {
        let mut child = Command::new("mariadb")
            .args([
                "--host",
                &self.db_host,
                "--port",
                &self.db_port,
                "--user",
                &self.db_user,
            ])
            .arg(format!("--password={}", self.db_password))
            .args(["--batch", "--skip-column-names"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the mariadb client must be installed");
        let mut pipe = child.stdin.take().unwrap();
        if let Some(input) = stdin {
            pipe.write_all(input).unwrap();
        }
        drop(pipe);
        child.wait_with_output().unwrap()
    }

    async fn s3(&self) -> Client {
        let credentials =
            aws_sdk_s3::config::Credentials::new(&self.s3_key, &self.s3_secret, None, None, "e2e");
        let config = aws_sdk_s3::Config::builder()
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
            .region(aws_sdk_s3::config::Region::new(self.s3_region.clone()))
            .credentials_provider(credentials)
            .endpoint_url(&self.s3_endpoint)
            .force_path_style(true)
            .build();
        let client = Client::from_conf(config);
        if let Err(error) = client.create_bucket().bucket(&self.s3_bucket).send().await {
            let error = aws_sdk_s3::error::DisplayErrorContext(error).to_string();
            assert!(
                error.contains("BucketAlreadyOwnedByYou") || error.contains("BucketAlreadyExists"),
                "{error}"
            );
        }
        client
    }

    /// The binary with a clean environment pointing at the test servers.
    fn backup(&self, prefix: &str, extra: &[(&str, &str)]) -> Output {
        self.command(&["backup"], prefix, extra).output().unwrap()
    }

    /// The binary with `args`, a clean environment pointing at the test servers, and
    /// `extra` on top (an empty value removes a variable).
    fn command(&self, args: &[&str], prefix: &str, extra: &[(&str, &str)]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mariadb-backup-aws"));
        command
            .args(args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .envs([
                ("DB_HOST", self.db_host.as_str()),
                ("DB_PORT", &self.db_port),
                ("DB_USER", &self.db_user),
                ("DB_PASSWORD", &self.db_password),
                ("S3_BUCKET", &self.s3_bucket),
                ("S3_PREFIX", prefix),
                ("S3_ENDPOINT", &self.s3_endpoint),
                ("S3_ALLOW_INSECURE_ENDPOINT", "true"),
                ("AWS_REGION", &self.s3_region),
                ("AWS_ACCESS_KEY_ID", &self.s3_key),
                ("AWS_SECRET_ACCESS_KEY", &self.s3_secret),
                ("AWS_EC2_METADATA_DISABLED", "true"),
                ("LOG_LEVEL", "debug"),
                // The e2e container runs as root; the refusal itself is tested below.
                ("ALLOW_ROOT", "true"),
            ]);
        for (name, value) in extra {
            if value.is_empty() {
                command.env_remove(name);
            } else {
                command.env(name, value);
            }
        }
        command
    }
}

fn random_name(prefix: &str) -> String {
    let mut bytes = [0_u8; 4];
    getrandom::fill(&mut bytes).unwrap();
    format!("{prefix}_{:08x}", u32::from_be_bytes(bytes))
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Creates a database with data, a view, a routine, a trigger and an event, and returns
/// a fingerprint of its content to compare after a restore.
fn seed(env: &Env, database: &str, random_rows: u32) -> String {
    env.sql(&format!(
        "CREATE DATABASE `{database}`; USE `{database}`;
         CREATE TABLE t (id INT PRIMARY KEY, name VARCHAR(64), data BLOB) ENGINE=InnoDB;
         INSERT INTO t VALUES (1, 'Žluťoučký kůň', UNHEX('00FF10')), (2, 'it''s \"quoted\"', NULL);
         INSERT INTO t SELECT seq, CONCAT('row ', seq), RANDOM_BYTES(1024) FROM seq_3_to_{last};
         CREATE VIEW v AS SELECT id, name FROM t WHERE id < 10;
         CREATE PROCEDURE p() SELECT COUNT(*) FROM t;
         CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW SET NEW.name = UPPER(NEW.name);
         CREATE EVENT ev ON SCHEDULE EVERY 1 DAY DO DELETE FROM t WHERE id < 0;",
        last = random_rows.saturating_add(2),
    ));
    fingerprint(env, database)
}

fn fingerprint(env: &Env, database: &str) -> String {
    env.sql(&format!(
        "CHECKSUM TABLE `{database}`.t EXTENDED;
         SELECT COUNT(*) FROM `{database}`.t;
         SELECT ROUTINE_NAME FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = '{database}';
         SELECT TRIGGER_NAME FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = '{database}';
         SELECT EVENT_NAME FROM information_schema.EVENTS WHERE EVENT_SCHEMA = '{database}';
         SELECT TABLE_NAME FROM information_schema.VIEWS WHERE TABLE_SCHEMA = '{database}';"
    ))
}

/// Lists the keys under a prefix.
async fn keys(s3: &Client, bucket: &str, prefix: &str) -> Vec<String> {
    let listed = s3
        .list_objects_v2()
        .bucket(bucket)
        .prefix(format!("{prefix}/"))
        .send()
        .await
        .unwrap();
    listed
        .contents()
        .iter()
        .filter_map(|o| o.key().map(str::to_owned))
        .collect()
}

async fn pending_uploads(s3: &Client, bucket: &str, prefix: &str) -> usize {
    let listed = s3
        .list_multipart_uploads()
        .bucket(bucket)
        .prefix(format!("{prefix}/"))
        .send()
        .await
        .unwrap();
    listed.uploads().len()
}

async fn download(s3: &Client, bucket: &str, key: &str) -> Vec<u8> {
    let object = s3
        .get_object()
        .bucket(bucket)
        .key(key)
        .send()
        .await
        .unwrap();
    object.body.collect().await.unwrap().into_bytes().to_vec()
}

fn decode(object: &[u8], identity: Option<&dyn age::Identity>) -> Vec<u8> {
    let compressed = match identity {
        None => object.to_vec(),
        Some(identity) => {
            let mut plain = Vec::new();
            age::Decryptor::new(object)
                .unwrap()
                .decrypt(std::iter::once(identity))
                .unwrap()
                .read_to_end(&mut plain)
                .unwrap();
            plain
        }
    };
    zstd::decode_all(compressed.as_slice()).unwrap()
}

/// Backs up a seeded database, drops it, restores the dump and compares. The dump is
/// decoded in the test and also restored with the binary's `restore latest`, whose
/// output must be identical. `identity_file` holds the private key for encrypted runs.
async fn round_trip(
    extra: &[(&str, &str)],
    identity: Option<&dyn age::Identity>,
    identity_file: Option<&str>,
    random_rows: u32,
) -> (Vec<u8>, Client, String, String) {
    let env = Env::load().unwrap();
    let s3 = env.s3().await;
    let database = random_name("e2e");
    let prefix = random_name("rt");
    let before = seed(&env, &database, random_rows);

    let mut settings = vec![("DB_DATABASES", database.as_str())];
    settings.extend_from_slice(extra);
    let output = env.backup(&prefix, &settings);
    assert!(
        output.status.success(),
        "backup failed:\n{}",
        stderr(&output)
    );

    let keys = keys(&s3, &env.s3_bucket, &prefix).await;
    assert_eq!(keys.len(), 1, "{keys:?}");
    let key = keys[0].clone();
    let parsed = parse_object_key(&Prefix::parse(&prefix).unwrap(), &key)
        .expect("key follows the naming scheme");
    assert_eq!(parsed.encrypted, identity.is_some());

    let object = download(&s3, &env.s3_bucket, &key).await;
    let dump = decode(&object, identity);
    let restored_file = std::env::temp_dir().join(random_name("restore"));
    let restored_path = restored_file.to_str().unwrap();
    let mut restore_args = vec!["restore", "latest", "-o", restored_path];
    if let Some(file) = identity_file {
        restore_args.extend(["--identity", file]);
    }
    let restored = env.command(&restore_args, &prefix, &[]).output().unwrap();
    assert!(
        restored.status.success(),
        "restore failed:\n{}",
        stderr(&restored)
    );
    assert_eq!(
        std::fs::read(&restored_file).unwrap(),
        dump,
        "`restore` output differs"
    );
    std::fs::remove_file(&restored_file).unwrap();
    let text = String::from_utf8_lossy(&dump);
    assert!(
        text.contains(&format!(
            "CREATE DATABASE /*!32312 IF NOT EXISTS*/ `{database}`"
        )),
        "dump lacks CREATE DATABASE"
    );

    env.sql(&format!("DROP DATABASE `{database}`"));
    env.restore(&dump);
    assert_eq!(
        fingerprint(&env, &database),
        before,
        "restored data differs"
    );
    env.sql(&format!("DROP DATABASE `{database}`"));

    (object, s3, env.s3_bucket.clone(), key)
}

#[tokio::test(flavor = "multi_thread")]
async fn backup_restores_to_identical_data() {
    if Env::load().is_none() {
        return;
    }

    let (object, s3, bucket, key) = round_trip(&[], None, None, 50).await;

    assert!(object.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]), "zstd magic");
    let head = s3
        .head_object()
        .bucket(&bucket)
        .key(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(
        head.server_side_encryption()
            .map(aws_sdk_s3::types::ServerSideEncryption::as_str),
        Some("AES256")
    );
    let metadata = head.metadata().unwrap();
    assert_eq!(metadata.get("format").map(String::as_str), Some("2"));
    assert_eq!(metadata.get("encryption").map(String::as_str), Some("none"));
    assert_eq!(
        metadata.get("databases"),
        None,
        "database names are not stored by default"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn encrypted_backup_restores_with_the_private_key() {
    if Env::load().is_none() {
        return;
    }
    let identity = age::pq::Identity::generate();
    let recipient = identity.to_public().to_string();
    let identity_file = std::env::temp_dir().join(random_name("identity"));
    std::fs::write(
        &identity_file,
        format!(
            "# test key\n{}\n",
            secrecy::ExposeSecret::expose_secret(&identity.to_string())
        ),
    )
    .unwrap();

    let (object, ..) = round_trip(
        &[("ENCRYPTION", "age"), ("AGE_RECIPIENTS", &recipient)],
        Some(&identity),
        identity_file.to_str(),
        50,
    )
    .await;
    std::fs::remove_file(&identity_file).unwrap();

    assert!(
        object.starts_with(b"age-encryption.org/v1\n-> mlkem768x25519"),
        "post-quantum stanza"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn large_backup_is_uploaded_in_several_parts() {
    if Env::load().is_none() {
        return;
    }

    // ~12 MiB of random rows, hex-encoded by --hex-blob, against 5 MiB parts.
    let (_, s3, bucket, key) = round_trip(&[("PART_SIZE", "5MiB")], None, None, 12_000).await;

    let head = s3
        .head_object()
        .bucket(&bucket)
        .key(&key)
        .part_number(1)
        .send()
        .await
        .unwrap();
    assert!(
        head.parts_count().unwrap_or(1) >= 2,
        "expected a multipart object, got {:?}",
        head.parts_count()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_dump_stores_nothing() {
    let Some(env) = Env::load() else { return };
    let s3 = env.s3().await;
    let prefix = random_name("fail");

    let output = env.backup(&prefix, &[("DB_PASSWORD", "wrong-password")]);

    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("Access denied"),
        "{}",
        stderr(&output)
    );
    assert_eq!(
        keys(&s3, &env.s3_bucket, &prefix).await,
        Vec::<String>::new()
    );
    assert_eq!(
        pending_uploads(&s3, &env.s3_bucket, &prefix).await,
        0,
        "the multipart upload must be aborted"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn hostile_password_survives_option_file_quoting() {
    let Some(env) = Env::load() else { return };
    let s3 = env.s3().await;
    let database = random_name("pw");
    let user = random_name("u");
    // Quote, backslash, comment char, shell syntax, newline and a trailing space.
    let password = "p\"a\\s#s 'x;$(id)`y`\nz ";
    let literal = password
        .replace('\\', "\\\\")
        .replace('\'', "\\'")
        .replace('\n', "\\n");
    seed(&env, &database, 1);
    env.sql(&format!(
        "CREATE USER '{user}'@'%' IDENTIFIED BY '{literal}';
         GRANT SELECT, SHOW VIEW, TRIGGER, EVENT, LOCK TABLES, SHOW CREATE ROUTINE ON `{database}`.* TO '{user}'@'%';"
    ));
    let password_file = std::env::temp_dir().join(random_name("pw"));
    std::fs::write(&password_file, format!("{password}\n")).unwrap();
    let prefix = random_name("pw");

    let output = env.backup(
        &prefix,
        &[
            ("DB_USER", &user),
            ("DB_PASSWORD", ""),
            ("DB_PASSWORD_FILE", password_file.to_str().unwrap()),
            ("DB_DATABASES", &database),
        ],
    );

    std::fs::remove_file(&password_file).unwrap();
    env.sql(&format!(
        "DROP USER '{user}'@'%'; DROP DATABASE `{database}`"
    ));
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(keys(&s3, &env.s3_bucket, &prefix).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn existing_object_is_never_overwritten() {
    let Some(env) = Env::load() else { return };
    let s3 = env.s3().await;
    let key = format!("{}/fixed.sql.zst", random_name("collide"));
    let store = Arc::new(
        S3Store::new(&S3Config {
            bucket: env.s3_bucket.clone(),
            prefix: Prefix::parse("unused").unwrap(),
            region: Some(env.s3_region.clone()),
            endpoint: Some(env.s3_endpoint.clone()),
            expected_bucket_owner: None,
            sse: Sse::Aes256,
            object_lock: None,
        })
        .await,
    );
    let request = |text: &str| Backup {
        dump: DumpCommand {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), format!("cat >/dev/null; printf {text}")],
            option_file: secrecy::SecretString::from(String::new()),
            path: std::env::var_os("PATH"),
        },
        recipients: Vec::new(),
        compression_level: 3,
        key: key.clone(),
        metadata: Vec::new(),
        part_size: 5 << 20,
        concurrency: 2,
        timeout: Duration::from_secs(60),
    };
    // S3Store uses the AWS default credential chain; the e2e Compose service sets
    // AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY for this in-process store.
    let pending = std::future::pending::<&'static str>;

    mariadb_backup_aws_pipeline::run(Arc::clone(&store), request("first"), pending())
        .await
        .unwrap();
    let error = mariadb_backup_aws_pipeline::run(Arc::clone(&store), request("second"), pending())
        .await
        .unwrap_err();

    assert!(
        matches!(&error, BackupError::Upload(m) if m.contains("PreconditionFailed") || m.contains("412")),
        "{error}"
    );
    assert_eq!(
        decode(&download(&s3, &env.s3_bucket, &key).await, None),
        b"first"
    );
}

/// A fresh bucket for tests that change bucket-wide settings (Lifecycle, Object Lock).
async fn fresh_bucket(s3: &Client, object_lock: bool) -> String {
    let bucket = random_name("e2e").replace('_', "-");
    s3.create_bucket()
        .bucket(&bucket)
        .object_lock_enabled_for_bucket(object_lock)
        .send()
        .await
        .unwrap();
    bucket
}

async fn put_empty(s3: &Client, bucket: &str, key: &str) {
    s3.put_object()
        .bucket(bucket)
        .key(key)
        .body(Vec::new().into())
        .send()
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn count_retention_deletes_only_the_oldest_own_backups() {
    let Some(env) = Env::load() else { return };
    let s3 = env.s3().await;
    let database = random_name("ret");
    seed(&env, &database, 1);
    let prefix = random_name("ret");
    let old: Vec<String> = (1..=3)
        .map(|day| format!("{prefix}/2026-01-0{day}/2026-01-0{day}T01-00-00Z_0000000{day}.sql.zst"))
        .collect();
    let v1 = format!("{prefix}/2026-01-01/2026-01-01_01-00-00_deadbeef.sql.gz");
    let unrelated = format!("{prefix}/README.txt");
    for key in old.iter().chain([&v1, &unrelated]) {
        put_empty(&s3, &env.s3_bucket, key).await;
    }

    let output = env.backup(
        &prefix,
        &[
            ("DB_DATABASES", &database),
            ("RETENTION_MODE", "count"),
            ("RETENTION_COUNT", "2"),
        ],
    );

    env.sql(&format!("DROP DATABASE `{database}`"));
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("deleted 2 old backup(s)"),
        "{}",
        stderr(&output)
    );
    let mut remaining = keys(&s3, &env.s3_bucket, &prefix).await;
    remaining.sort();
    assert_eq!(remaining.len(), 4, "{remaining:?}");
    assert!(
        remaining.contains(&old[2]) && remaining.contains(&v1) && remaining.contains(&unrelated),
        "{remaining:?}"
    );
    assert!(
        !remaining.contains(&old[0]) && !remaining.contains(&old[1]),
        "{remaining:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn lifecycle_mode_checks_the_bucket_rules() {
    use aws_sdk_s3::types::{
        BucketLifecycleConfiguration, ExpirationStatus, LifecycleExpiration, LifecycleRule,
        LifecycleRuleFilter,
    };

    let Some(env) = Env::load() else { return };
    let s3 = env.s3().await;
    let bucket = fresh_bucket(&s3, false).await;
    let database = random_name("lc");
    seed(&env, &database, 1);
    let run = || {
        env.backup(
            "prod",
            &[("S3_BUCKET", &bucket), ("DB_DATABASES", &database)],
        )
    };

    let without_rule = run();
    assert!(without_rule.status.success(), "{}", stderr(&without_rule));
    assert!(
        stderr(&without_rule).contains("no enabled S3 Lifecycle rule"),
        "{}",
        stderr(&without_rule)
    );

    let rule = LifecycleRule::builder()
        .id("expire-backups")
        .status(ExpirationStatus::Enabled)
        .filter(LifecycleRuleFilter::builder().prefix("prod/").build())
        .expiration(LifecycleExpiration::builder().days(35).build())
        .build()
        .unwrap();
    s3.put_bucket_lifecycle_configuration()
        .bucket(&bucket)
        .lifecycle_configuration(
            BucketLifecycleConfiguration::builder()
                .rules(rule)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    let with_rule = run();
    env.sql(&format!("DROP DATABASE `{database}`"));
    assert!(with_rule.status.success(), "{}", stderr(&with_rule));
    assert!(
        !stderr(&with_rule).contains("no enabled S3 Lifecycle rule"),
        "{}",
        stderr(&with_rule)
    );
    assert!(
        stderr(&with_rule).contains("an S3 Lifecycle rule expires backups"),
        "{}",
        stderr(&with_rule)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn object_lock_keeps_backups_even_when_retention_deletes_them() {
    let Some(env) = Env::load() else { return };
    let s3 = env.s3().await;
    let bucket = fresh_bucket(&s3, true).await;
    let database = random_name("lock");
    seed(&env, &database, 1);
    let run = || {
        env.backup(
            "locked",
            &[
                ("S3_BUCKET", &bucket),
                ("DB_DATABASES", &database),
                ("S3_OBJECT_LOCK_MODE", "GOVERNANCE"),
                ("S3_OBJECT_LOCK_DAYS", "1"),
                ("RETENTION_MODE", "count"),
                ("RETENTION_COUNT", "1"),
            ],
        )
    };

    let first = run();
    assert!(first.status.success(), "{}", stderr(&first));
    let first_key = keys(&s3, &bucket, "locked").await.pop().unwrap();
    let head = s3
        .head_object()
        .bucket(&bucket)
        .key(&first_key)
        .send()
        .await
        .unwrap();
    assert_eq!(
        head.object_lock_mode()
            .map(aws_sdk_s3::types::ObjectLockMode::as_str),
        Some("GOVERNANCE")
    );
    assert!(head.object_lock_retain_until_date().is_some());

    // One second later, so the second key sorts after the first.
    std::thread::sleep(Duration::from_millis(1100));
    let second = run();
    env.sql(&format!("DROP DATABASE `{database}`"));
    assert!(second.status.success(), "{}", stderr(&second));

    // Retention removed the first backup from the listing, but in a locked (versioned)
    // bucket a delete only adds a delete marker: the locked data version survives, which
    // is what protects backups from stolen credentials.
    let listed = keys(&s3, &bucket, "locked").await;
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert!(!listed.contains(&first_key));
    let versions = s3
        .list_object_versions()
        .bucket(&bucket)
        .prefix(&first_key)
        .send()
        .await
        .unwrap();
    assert_eq!(
        versions.versions().len(),
        1,
        "the locked version of {first_key} must survive"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn sse_kms_is_applied() {
    let Some(env) = Env::load() else { return };
    let s3 = env.s3().await;
    let database = random_name("kms");
    seed(&env, &database, 1);
    let prefix = random_name("kms");

    // MinIO's built-in KMS key from docker-compose.test.yml.
    let output = env.backup(
        &prefix,
        &[
            ("DB_DATABASES", &database),
            ("S3_SSE", "aws:kms"),
            ("S3_SSE_KMS_KEY_ID", "mariadb-backup-test-key"),
        ],
    );

    env.sql(&format!("DROP DATABASE `{database}`"));
    assert!(output.status.success(), "{}", stderr(&output));
    let key = keys(&s3, &env.s3_bucket, &prefix).await.pop().unwrap();
    let head = s3
        .head_object()
        .bucket(&env.s3_bucket)
        .key(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(
        head.server_side_encryption()
            .map(aws_sdk_s3::types::ServerSideEncryption::as_str),
        Some("aws:kms")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn restore_with_the_wrong_key_fails_and_leaves_no_file() {
    let Some(env) = Env::load() else { return };
    env.s3().await;
    let database = random_name("wk");
    seed(&env, &database, 1);
    let prefix = random_name("wk");
    let right = age::pq::Identity::generate();
    let recipient = right.to_public().to_string();
    let output = env.backup(
        &prefix,
        &[
            ("DB_DATABASES", &database),
            ("ENCRYPTION", "age"),
            ("AGE_RECIPIENTS", &recipient),
        ],
    );
    env.sql(&format!("DROP DATABASE `{database}`"));
    assert!(output.status.success(), "{}", stderr(&output));

    let wrong_file = std::env::temp_dir().join(random_name("wrong"));
    let wrong = age::pq::Identity::generate();
    std::fs::write(
        &wrong_file,
        secrecy::ExposeSecret::expose_secret(&wrong.to_string()),
    )
    .unwrap();
    let target = std::env::temp_dir().join(random_name("out"));
    let restore = env
        .command(
            &[
                "restore",
                "latest",
                "-o",
                target.to_str().unwrap(),
                "--identity",
                wrong_file.to_str().unwrap(),
            ],
            &prefix,
            &[],
        )
        .output()
        .unwrap();
    let without_key = env
        .command(&["restore", "latest"], &prefix, &[])
        .stdout(Stdio::piped())
        .output()
        .unwrap();
    std::fs::remove_file(&wrong_file).unwrap();

    assert_eq!(restore.status.code(), Some(7), "{}", stderr(&restore));
    assert!(
        !target.exists(),
        "a failed restore must not leave a partial dump"
    );
    assert_eq!(
        without_key.status.code(),
        Some(7),
        "{}",
        stderr(&without_key)
    );
    assert!(
        stderr(&without_key).contains("--identity"),
        "{}",
        stderr(&without_key)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn list_shows_the_backups() {
    let Some(env) = Env::load() else { return };
    let s3 = env.s3().await;
    let database = random_name("ls");
    seed(&env, &database, 1);
    let prefix = random_name("ls");
    let output = env.backup(&prefix, &[("DB_DATABASES", &database)]);
    env.sql(&format!("DROP DATABASE `{database}`"));
    assert!(output.status.success(), "{}", stderr(&output));
    put_empty(&s3, &env.s3_bucket, &format!("{prefix}/README.txt")).await;

    let listed = env.command(&["list"], &prefix, &[]).output().unwrap();

    assert!(listed.status.success(), "{}", stderr(&listed));
    let stdout = String::from_utf8_lossy(&listed.stdout);
    let key = keys(&s3, &env.s3_bucket, &prefix)
        .await
        .into_iter()
        .find(|k| k.ends_with(".sql.zst"))
        .unwrap();
    assert!(stdout.contains(&key), "{stdout}");
    assert!(!stdout.contains("README"), "{stdout}");
    assert!(
        stderr(&listed).contains("1 backup(s)") && stderr(&listed).contains("1 other object(s)"),
        "{}",
        stderr(&listed)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn config_check_reaches_the_database_and_the_bucket() {
    let Some(env) = Env::load() else { return };
    let s3 = env.s3().await;
    let prefix = random_name("cc");

    let ok = env
        .command(&["config", "check"], &prefix, &[])
        .output()
        .unwrap();
    let wrong = env
        .command(&["config", "check"], &prefix, &[("DB_PASSWORD", "wrong")])
        .output()
        .unwrap();

    let ok_out = String::from_utf8_lossy(&ok.stdout);
    assert!(ok.status.success(), "{ok_out}\n{}", stderr(&ok));
    for line in ["database     ok", "bucket       ok", "upload       ok"] {
        assert!(ok_out.contains(line), "missing {line:?}:\n{ok_out}");
    }
    assert_eq!(
        pending_uploads(&s3, &env.s3_bucket, &prefix).await,
        0,
        "the test upload must be aborted"
    );
    assert_eq!(
        wrong.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&wrong.stdout)
    );
    assert!(String::from_utf8_lossy(&wrong.stdout).contains("Access denied"));
}

#[tokio::test(flavor = "multi_thread")]
async fn run_mode_backs_up_on_start_and_stops_on_sigterm() {
    use std::io::{BufRead, BufReader};

    let Some(env) = Env::load() else { return };
    let s3 = env.s3().await;
    let database = random_name("run");
    seed(&env, &database, 1);
    let prefix = random_name("run");
    let mut child = env
        .command(
            &["run", "--run-on-start"],
            &prefix,
            &[
                ("DB_DATABASES", &database),
                ("BACKUP_SCHEDULE", "0 0 1 1 *"),
                ("LOG_LEVEL", "info"),
            ],
        )
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Wait until the first backup finished and the scheduler sleeps until next year.
    let mut log = String::new();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    while let Some(Ok(line)) = lines.next() {
        log.push_str(&line);
        log.push('\n');
        if line.contains("next backup") {
            break;
        }
    }
    let term = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    let status = child.wait().unwrap();
    env.sql(&format!("DROP DATABASE `{database}`"));

    assert!(term.success());
    assert!(log.contains("backup completed"), "{log}");
    assert!(log.contains("next=2027-01-01T00:00:00Z"), "{log}");
    assert_eq!(
        status.code(),
        Some(0),
        "a scheduler stopped between runs exits 0\n{log}"
    );
    assert_eq!(keys(&s3, &env.s3_bucket, &prefix).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn backup_refuses_to_run_as_root() {
    let Some(env) = Env::load() else { return };
    let uid = Command::new("id").arg("-u").output().unwrap();
    if String::from_utf8_lossy(&uid.stdout).trim() != "0" {
        eprintln!("skipping: not running as root");
        return;
    }

    let output = env.backup(&random_name("root"), &[("ALLOW_ROOT", "")]);

    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("refusing to run as root"),
        "{}",
        stderr(&output)
    );
}
