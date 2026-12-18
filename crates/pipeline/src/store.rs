//! The object store the pipeline uploads to: S3 in production ([`crate::s3::S3Store`]),
//! an in-memory fake in tests. Only the four multipart calls are needed.

use std::future::Future;

/// A part S3 accepted, as `CompleteMultipartUpload` needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletedPart {
    pub number: i32,
    pub etag: String,
    pub checksum_sha256: Option<String>,
}

/// An object store error, with the full cause chain already rendered.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct StoreError(pub String);

/// Multipart upload operations.
pub trait ObjectStore: Send + Sync + 'static {
    /// Starts a multipart upload and returns its upload ID.
    fn create_upload(
        &self,
        key: &str,
        metadata: &[(String, String)],
    ) -> impl Future<Output = Result<String, StoreError>> + Send;

    /// Uploads one part.
    fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        number: i32,
        data: Vec<u8>,
    ) -> impl Future<Output = Result<CompletedPart, StoreError>> + Send;

    /// Completes the upload; only now does the object become visible. Must fail rather
    /// than overwrite an existing object.
    fn complete_upload(
        &self,
        key: &str,
        upload_id: &str,
        parts: Vec<CompletedPart>,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;

    /// Aborts the upload and discards its parts.
    fn abort_upload(
        &self,
        key: &str,
        upload_id: &str,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;

    /// Lists every key under `prefix` (all pages).
    fn list_keys(
        &self,
        prefix: &str,
    ) -> impl Future<Output = Result<Vec<String>, StoreError>> + Send;

    /// Deletes the given keys. Fails if any of them could not be deleted, naming them.
    fn delete_keys(&self, keys: &[String]) -> impl Future<Output = Result<(), StoreError>> + Send;
}
