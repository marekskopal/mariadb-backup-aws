//! Commit-protocol tests: real child processes (`/bin/sh` scripts standing in for
//! mariadb-dump) against an in-memory object store.

// Test-only style: the fake's counters cannot overflow, its trait methods are async
// because the trait is, and the expected output is easiest to build with `format!`.
#![allow(
    clippy::arithmetic_side_effects,
    clippy::unused_async_trait_impl,
    clippy::format_collect
)]

use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use secrecy::{ExposeSecret, SecretString};

use crate::store::{CompletedPart, ObjectStore, StoreError};
use crate::{Backup, BackupError, DumpCommand, run};

#[derive(Default)]
struct State {
    next_id: u32,
    uploads: HashMap<String, (String, BTreeMap<i32, Vec<u8>>)>,
    objects: HashMap<String, Vec<u8>>,
    aborted: Vec<String>,
    in_flight: usize,
    max_in_flight: usize,
}

#[derive(Default)]
struct FakeStore {
    state: Mutex<State>,
    fail_part: Option<i32>,
    /// Keys whose deletion fails, like Object-Locked objects in a bucket without versioning.
    undeletable: Vec<String>,
}

impl FakeStore {
    fn failing_part(number: i32) -> Self {
        Self {
            fail_part: Some(number),
            ..Self::default()
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }
}

impl ObjectStore for FakeStore {
    async fn create_upload(
        &self,
        key: &str,
        _metadata: &[(String, String)],
    ) -> Result<String, StoreError> {
        let mut state = self.state();
        state.next_id += 1;
        let id = format!("upload-{}", state.next_id);
        state
            .uploads
            .insert(id.clone(), (key.to_owned(), BTreeMap::new()));
        Ok(id)
    }

    async fn upload_part(
        &self,
        _key: &str,
        upload_id: &str,
        number: i32,
        data: Vec<u8>,
    ) -> Result<CompletedPart, StoreError> {
        {
            let mut state = self.state();
            state.in_flight += 1;
            state.max_in_flight = state.max_in_flight.max(state.in_flight);
        }
        tokio::time::sleep(Duration::from_millis(3)).await;
        let mut state = self.state();
        state.in_flight -= 1;
        if self.fail_part == Some(number) {
            return Err(StoreError(format!("injected failure on part {number}")));
        }
        state
            .uploads
            .get_mut(upload_id)
            .unwrap()
            .1
            .insert(number, data);
        Ok(CompletedPart {
            number,
            etag: format!("etag-{number}"),
            checksum_sha256: None,
        })
    }

    async fn complete_upload(
        &self,
        key: &str,
        upload_id: &str,
        parts: Vec<CompletedPart>,
    ) -> Result<(), StoreError> {
        let mut state = self.state();
        if state.objects.contains_key(key) {
            return Err(StoreError("PreconditionFailed: object exists".to_owned()));
        }
        let (_, uploaded) = state.uploads.remove(upload_id).unwrap();
        let numbers: Vec<i32> = parts.iter().map(|p| p.number).collect();
        assert_eq!(
            numbers,
            uploaded.keys().copied().collect::<Vec<_>>(),
            "parts listed in order, none missing"
        );
        let object = uploaded.into_values().flatten().collect();
        state.objects.insert(key.to_owned(), object);
        Ok(())
    }

    async fn abort_upload(&self, _key: &str, upload_id: &str) -> Result<(), StoreError> {
        let mut state = self.state();
        state.uploads.remove(upload_id);
        state.aborted.push(upload_id.to_owned());
        Ok(())
    }
    async fn list_keys(&self, prefix: &str) -> Result<Vec<String>, StoreError> {
        Ok(self
            .state()
            .objects
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect())
    }

    async fn delete_keys(&self, keys: &[String]) -> Result<(), StoreError> {
        let mut state = self.state();
        let mut failed = Vec::new();
        for key in keys {
            if self.undeletable.contains(key) {
                failed.push(key.clone());
            } else {
                state.objects.remove(key);
            }
        }
        if failed.is_empty() {
            Ok(())
        } else {
            Err(StoreError(format!(
                "could not delete {}",
                failed.join(", ")
            )))
        }
    }
}

fn backup(script: &str) -> Backup {
    Backup {
        dump: DumpCommand {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            option_file: SecretString::from("[client]\npassword=\"s3cret\"\n"),
            path: std::env::var_os("PATH"),
        },
        recipients: Vec::new(),
        compression_level: 3,
        key: "backup/2026-12-18/x.sql.zst".into(),
        metadata: Vec::new(),
        part_size: 64 * 1024,
        concurrency: 2,
        timeout: Duration::from_secs(30),
    }
}

async fn never() -> &'static str {
    std::future::pending().await
}

fn decode(object: &[u8], identity: Option<&dyn age::Identity>) -> Vec<u8> {
    let compressed = match identity {
        None => object.to_vec(),
        Some(identity) => {
            let decryptor = age::Decryptor::new(object).unwrap();
            let mut plain = Vec::new();
            decryptor
                .decrypt(std::iter::once(identity))
                .unwrap()
                .read_to_end(&mut plain)
                .unwrap();
            plain
        }
    };
    zstd::decode_all(compressed.as_slice()).unwrap()
}

fn only_object(store: &FakeStore) -> Vec<u8> {
    let state = store.state();
    assert_eq!(state.objects.len(), 1);
    assert_eq!(state.aborted, Vec::<String>::new());
    state.objects.values().next().unwrap().clone()
}

fn assert_nothing_stored(store: &FakeStore) {
    let state = store.state();
    assert!(
        state.objects.is_empty(),
        "no object may exist after a failure"
    );
    assert!(state.uploads.is_empty(), "the upload must be aborted");
    assert_eq!(state.aborted.len(), 1);
}

#[tokio::test]
async fn successful_dump_is_compressed_and_stored() {
    let store = Arc::new(FakeStore::default());

    let summary = run(
        Arc::clone(&store),
        backup("cat >/dev/null; printf 'CREATE TABLE t;'"),
        never(),
    )
    .await
    .unwrap();

    assert_eq!(decode(&only_object(&store), None), b"CREATE TABLE t;");
    assert_eq!(summary.stats.bytes_in, 15);
    assert_eq!(summary.stats.parts, 1);
}

#[tokio::test]
async fn option_file_reaches_the_child_on_stdin() {
    let store = Arc::new(FakeStore::default());

    run(Arc::clone(&store), backup("cat"), never())
        .await
        .unwrap();

    assert_eq!(
        decode(&only_object(&store), None),
        b"[client]\npassword=\"s3cret\"\n"
    );
}

#[tokio::test]
async fn a_child_that_ignores_stdin_still_works() {
    // The option file write then fails with EPIPE, which must not fail the backup.
    let store = Arc::new(FakeStore::default());

    run(Arc::clone(&store), backup("exec 0<&-; printf ok"), never())
        .await
        .unwrap();

    assert_eq!(decode(&only_object(&store), None), b"ok");
}

#[tokio::test]
async fn child_gets_only_path_from_the_environment() {
    let store = Arc::new(FakeStore::default());

    run(Arc::clone(&store), backup("cat >/dev/null; env"), never())
        .await
        .unwrap();

    let env = String::from_utf8(decode(&only_object(&store), None)).unwrap();
    assert!(env.contains("PATH="), "{env}");
    // cargo sets CARGO_* for this test process; none of it may leak into the child.
    assert!(!env.contains("CARGO"), "{env}");
}

#[tokio::test]
async fn large_dump_is_split_into_ordered_parts_with_bounded_concurrency() {
    let store = Arc::new(FakeStore::default());
    let mut request = backup("cat >/dev/null; seq 1 200000");
    request.part_size = 4 * 1024;
    request.concurrency = 3;

    let summary = run(Arc::clone(&store), request, never()).await.unwrap();

    let expected: String = (1..=200_000).map(|n| format!("{n}\n")).collect();
    assert_eq!(decode(&only_object(&store), None), expected.as_bytes());
    assert!(summary.stats.parts > 10, "{summary:?}");
    let max_in_flight = store.state().max_in_flight;
    assert!(
        (2..=3).contains(&max_in_flight),
        "max in flight {max_in_flight}"
    );
}

#[tokio::test]
async fn encrypted_to_a_post_quantum_key() {
    let identity = age::pq::Identity::generate();
    let store = Arc::new(FakeStore::default());
    let mut request = backup("cat >/dev/null; printf secret-rows");
    request.recipients = crate::parse_recipients(&[identity.to_public().to_string()]).unwrap();

    run(Arc::clone(&store), request, never()).await.unwrap();

    let object = only_object(&store);
    assert!(object.starts_with(b"age-encryption.org/v1"));
    assert!(
        !object.windows(11).any(|w| w == b"secret-rows"),
        "plaintext visible"
    );
    assert_eq!(decode(&object, Some(&identity)), b"secret-rows");
}

#[test]
fn only_post_quantum_recipients_are_accepted() {
    let post_quantum = age::pq::Identity::generate().to_public().to_string();
    assert_eq!(
        crate::parse_recipients(&[post_quantum.clone(), post_quantum])
            .unwrap()
            .len(),
        2
    );

    let classic = "age1ql3z7hjy54pw3hyww5ayyfg7zqgvc7w3j2elw8zmrj2kg5sfn9aqmcac8p".to_owned();
    assert!(crate::parse_recipients(&[classic]).is_err());
    assert!(crate::parse_recipients(&["age1pq1notakey".to_owned()]).is_err());
}

#[tokio::test]
async fn failed_dump_stores_nothing() {
    // The v0.2.0 regression: output followed by a failure must not become a backup.
    let store = Arc::new(FakeStore::default());
    let script = "cat >/dev/null; printf 'CREATE TABLE half'; echo 'Got error: 1045: Access denied' >&2; exit 2";

    let error = run(Arc::clone(&store), backup(script), never())
        .await
        .unwrap_err();

    assert!(
        matches!(&error, BackupError::Dump(m) if m.contains("Access denied") && m.contains("exit status: 2")),
        "{error}"
    );
    assert_nothing_stored(&store);
}

#[tokio::test]
async fn empty_dump_stores_nothing() {
    let store = Arc::new(FakeStore::default());

    let error = run(
        Arc::clone(&store),
        backup("cat >/dev/null; exit 0"),
        never(),
    )
    .await
    .unwrap_err();

    assert!(
        matches!(&error, BackupError::Dump(m) if m.contains("wrote nothing")),
        "{error}"
    );
    assert_nothing_stored(&store);
}

#[tokio::test]
async fn missing_program_stores_nothing() {
    let store = Arc::new(FakeStore::default());
    let mut request = backup("");
    request.dump.program = "/nonexistent/mariadb-dump".into();

    let error = run(Arc::clone(&store), request, never()).await.unwrap_err();

    assert!(
        matches!(&error, BackupError::Dump(m) if m.contains("cannot start")),
        "{error}"
    );
    assert_nothing_stored(&store);
}

#[tokio::test]
async fn failed_part_upload_stores_nothing() {
    let store = Arc::new(FakeStore::failing_part(3));
    let mut request = backup("cat >/dev/null; seq 1 200000");
    request.part_size = 4 * 1024;

    let error = run(Arc::clone(&store), request, never()).await.unwrap_err();

    assert!(
        matches!(&error, BackupError::Upload(m) if m.contains("part 3")),
        "{error}"
    );
    assert_nothing_stored(&store);
}

#[tokio::test]
async fn timeout_kills_the_dump_and_stores_nothing() {
    let store = Arc::new(FakeStore::default());
    let mut request = backup("cat >/dev/null; printf start; sleep 60");
    request.timeout = Duration::from_millis(300);
    let started = Instant::now();

    let error = run(Arc::clone(&store), request, never()).await.unwrap_err();

    assert!(matches!(error, BackupError::Timeout(_)), "{error}");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the dump was not killed"
    );
    assert_nothing_stored(&store);
}

#[tokio::test]
async fn signal_stops_the_backup_and_stores_nothing() {
    let store = Arc::new(FakeStore::default());
    let signal = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        "SIGTERM"
    };

    let error = run(
        Arc::clone(&store),
        backup("cat >/dev/null; sleep 60"),
        signal,
    )
    .await
    .unwrap_err();

    assert!(
        matches!(error, BackupError::Interrupted("SIGTERM")),
        "{error}"
    );
    assert_nothing_stored(&store);
}

#[tokio::test]
async fn an_existing_object_is_never_overwritten() {
    let store = Arc::new(FakeStore::default());
    run(
        Arc::clone(&store),
        backup("cat >/dev/null; printf first"),
        never(),
    )
    .await
    .unwrap();

    let error = run(
        Arc::clone(&store),
        backup("cat >/dev/null; printf second"),
        never(),
    )
    .await
    .unwrap_err();

    assert!(
        matches!(&error, BackupError::Upload(m) if m.contains("PreconditionFailed")),
        "{error}"
    );
    let state = store.state();
    assert_eq!(
        decode(state.objects.values().next().unwrap(), None),
        b"first"
    );
    assert_eq!(state.aborted.len(), 1);
}

#[test]
fn option_file_is_redacted_in_debug_output() {
    let request = backup("true");
    assert_eq!(
        request.dump.option_file.expose_secret(),
        "[client]\npassword=\"s3cret\"\n"
    );
    assert!(!format!("{:?}", request.dump.option_file).contains("s3cret"));
}

mod retention {
    use std::num::NonZeroU32;

    use mariadb_backup_aws_core::naming::Prefix;

    use super::*;

    const OLD: [&str; 3] = [
        "backup/2026-12-01/2026-12-01T01-00-00Z_00000001.sql.zst",
        "backup/2026-12-02/2026-12-02T01-00-00Z_00000002.sql.zst.age",
        "backup/2026-12-03/2026-12-03T01-00-00Z_00000003.sql.zst",
    ];
    const NEW: &str = "backup/2026-12-04/2026-12-04T01-00-00Z_00000004.sql.zst";
    const V1: &str = "backup/2026-11-30/2026-11-30_01-00-00_deadbeef.sql.gz";

    fn store_with(keys: &[&str], undeletable: &[&str]) -> FakeStore {
        let store = FakeStore {
            undeletable: undeletable.iter().map(|&k| k.to_owned()).collect(),
            ..FakeStore::default()
        };
        store
            .state()
            .objects
            .extend(keys.iter().map(|&k| (k.to_owned(), Vec::new())));
        store
    }

    fn remaining(store: &FakeStore) -> Vec<String> {
        let mut keys: Vec<String> = store.state().objects.keys().cloned().collect();
        keys.sort();
        keys
    }

    #[tokio::test]
    async fn keeps_the_newest_and_leaves_v1_backups_alone() {
        let store = store_with(&[OLD[0], OLD[1], OLD[2], NEW, V1], &[]);
        let prefix = Prefix::parse("backup").unwrap();

        let deleted = crate::retention::apply(&store, &prefix, NonZeroU32::new(2).unwrap(), NEW)
            .await
            .unwrap();

        assert_eq!(deleted, [OLD[0], OLD[1]]);
        assert_eq!(remaining(&store), [V1, OLD[2], NEW]);
    }

    #[tokio::test]
    async fn a_failed_delete_is_reported() {
        let store = store_with(&[OLD[0], NEW], &[OLD[0]]);
        let prefix = Prefix::parse("backup").unwrap();

        let error = crate::retention::apply(&store, &prefix, NonZeroU32::new(1).unwrap(), NEW)
            .await
            .unwrap_err();

        assert!(error.0.contains(OLD[0]), "{error}");
        assert_eq!(remaining(&store), [OLD[0], NEW]);
    }
}

mod restore {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use aws_sdk_s3::primitives::ByteStream;

    use crate::restore::{RestoreError, decode};

    /// A `Write` the test can read back after the decoder thread is done.
    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl Write for Sink {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn compressed(text: &[u8]) -> Vec<u8> {
        zstd::encode_all(text, 3).unwrap()
    }

    fn encrypted(data: &[u8], identity: &age::pq::Identity) -> Vec<u8> {
        let recipient = identity.to_public();
        let encryptor =
            age::Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient))
                .unwrap();
        let mut out = Vec::new();
        let mut writer = encryptor.wrap_output(&mut out).unwrap();
        writer.write_all(data).unwrap();
        writer.finish().unwrap();
        out
    }

    async fn restore(
        object: Vec<u8>,
        identities: Vec<age::pq::Identity>,
    ) -> (Result<u64, RestoreError>, Vec<u8>) {
        let sink = Sink::default();
        let result = decode(ByteStream::from(object), identities, Box::new(sink.clone())).await;
        let written = sink.0.lock().unwrap().clone();
        (result, written)
    }

    #[tokio::test]
    async fn plain_backup() {
        let (result, written) = restore(compressed(b"CREATE TABLE t;"), Vec::new()).await;
        assert_eq!(result.unwrap(), 15);
        assert_eq!(written, b"CREATE TABLE t;");
    }

    #[tokio::test]
    async fn encrypted_backup_with_the_right_key() {
        let identity = age::pq::Identity::generate();
        let object = encrypted(&compressed(b"secret rows"), &identity);

        let (result, written) = restore(object, vec![identity]).await;

        assert_eq!(result.unwrap(), 11);
        assert_eq!(written, b"secret rows");
    }

    #[tokio::test]
    async fn encrypted_backup_without_or_with_the_wrong_key() {
        let identity = age::pq::Identity::generate();
        let object = encrypted(&compressed(b"secret rows"), &identity);

        let (missing, _) = restore(object.clone(), Vec::new()).await;
        assert!(
            matches!(&missing, Err(RestoreError::Decode(m)) if m.contains("--identity")),
            "{missing:?}"
        );

        let (wrong, written) = restore(object, vec![age::pq::Identity::generate()]).await;
        assert!(
            matches!(&wrong, Err(RestoreError::Decode(m)) if m.contains("right private key")),
            "{wrong:?}"
        );
        assert_eq!(written, Vec::<u8>::new());
    }

    #[tokio::test]
    async fn corrupt_or_foreign_data_is_a_decode_error() {
        let (garbage, _) = restore(b"this is not a backup".to_vec(), Vec::new()).await;
        assert!(
            matches!(garbage, Err(RestoreError::Decode(_))),
            "{garbage:?}"
        );

        let mut truncated = compressed(&b"x".repeat(100_000));
        truncated.truncate(truncated.len() / 2);
        let (cut, _) = restore(truncated, Vec::new()).await;
        assert!(matches!(cut, Err(RestoreError::Decode(_))), "{cut:?}");
    }
}
