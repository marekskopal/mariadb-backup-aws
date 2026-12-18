//! [`ObjectStore`] on S3 or an S3-compatible server (spec §4.3, §6, §7).

use std::collections::HashMap;
use std::time::{Duration, SystemTime};

use aws_config::BehaviorVersion;
use aws_config::meta::region::RegionProviderChain;
use aws_config::retry::RetryConfig;
use aws_sdk_s3::Client;
use aws_sdk_s3::error::DisplayErrorContext;
use aws_sdk_s3::primitives::{ByteStream, DateTime};
use aws_sdk_s3::types::{
    ChecksumAlgorithm, CompletedMultipartUpload, ObjectLockMode, ServerSideEncryption,
};
use mariadb_backup_aws_core::config::{self, ObjectLock, S3Config, Sse};

use crate::store::{CompletedPart, ObjectStore, StoreError};

/// Region used for a custom endpoint when none is configured: S3-compatible servers
/// usually ignore it, but `SigV4` needs one.
const FALLBACK_REGION: &str = "us-east-1";

/// S3 client plus the per-request settings every call needs.
pub struct S3Store {
    client: Client,
    bucket: String,
    expected_bucket_owner: Option<String>,
    sse: Sse,
    object_lock: Option<ObjectLock>,
}

impl S3Store {
    /// Builds the client from the AWS default credential chain (environment, profile,
    /// IAM role, …) with standard retries (5 attempts, exponential backoff).
    pub async fn new(config: &S3Config) -> Self {
        let mut loader = aws_config::defaults(BehaviorVersion::latest())
            .retry_config(RetryConfig::standard().with_max_attempts(5));
        if let Some(region) = &config.region {
            loader = loader.region(aws_config::Region::new(region.clone()));
        } else if config.endpoint.is_some() {
            loader =
                loader.region(RegionProviderChain::default_provider().or_else(FALLBACK_REGION));
        }
        let shared = loader.load().await;

        let mut builder = aws_sdk_s3::config::Builder::from(&shared);
        if let Some(endpoint) = &config.endpoint {
            // S3-compatible servers are reached by host or IP and cannot serve AWS's
            // virtual-hosted `{bucket}.{host}` addressing.
            builder = builder.endpoint_url(endpoint).force_path_style(true);
        }

        Self {
            client: Client::from_conf(builder.build()),
            bucket: config.bucket.clone(),
            expected_bucket_owner: config.expected_bucket_owner.clone(),
            sse: config.sse.clone(),
            object_lock: config.object_lock,
        }
    }
}

fn error(error: impl std::error::Error) -> StoreError {
    StoreError(DisplayErrorContext(error).to_string())
}

impl ObjectStore for S3Store {
    async fn create_upload(
        &self,
        key: &str,
        metadata: &[(String, String)],
    ) -> Result<String, StoreError> {
        let mut request = self
            .client
            .create_multipart_upload()
            .bucket(&self.bucket)
            .key(key)
            .set_expected_bucket_owner(self.expected_bucket_owner.clone())
            .checksum_algorithm(ChecksumAlgorithm::Sha256)
            .content_type("application/octet-stream")
            .set_metadata(Some(metadata.iter().cloned().collect::<HashMap<_, _>>()));

        request = match &self.sse {
            Sse::Aes256 => request.server_side_encryption(ServerSideEncryption::Aes256),
            Sse::Kms { key_id } => request
                .server_side_encryption(ServerSideEncryption::AwsKms)
                .ssekms_key_id(key_id),
        };

        if let Some(lock) = self.object_lock {
            let days = Duration::from_secs(u64::from(lock.days.get()).saturating_mul(86_400));
            let until = SystemTime::now().checked_add(days).ok_or_else(|| {
                StoreError("S3_OBJECT_LOCK_DAYS is too far in the future".to_owned())
            })?;
            request = request
                .object_lock_mode(match lock.mode {
                    config::ObjectLockMode::Governance => ObjectLockMode::Governance,
                    config::ObjectLockMode::Compliance => ObjectLockMode::Compliance,
                })
                .object_lock_retain_until_date(DateTime::from(until));
        }

        let output = request.send().await.map_err(error)?;
        output
            .upload_id
            .ok_or_else(|| StoreError("S3 returned no upload ID".to_owned()))
    }

    async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        number: i32,
        data: Vec<u8>,
    ) -> Result<CompletedPart, StoreError> {
        let output = self
            .client
            .upload_part()
            .bucket(&self.bucket)
            .key(key)
            .upload_id(upload_id)
            .part_number(number)
            .set_expected_bucket_owner(self.expected_bucket_owner.clone())
            .checksum_algorithm(ChecksumAlgorithm::Sha256)
            .body(ByteStream::from(data))
            .send()
            .await
            .map_err(error)?;

        Ok(CompletedPart {
            number,
            etag: output
                .e_tag
                .ok_or_else(|| StoreError(format!("S3 returned no ETag for part {number}")))?,
            checksum_sha256: output.checksum_sha256,
        })
    }

    async fn complete_upload(
        &self,
        key: &str,
        upload_id: &str,
        parts: Vec<CompletedPart>,
    ) -> Result<(), StoreError> {
        let parts = parts
            .into_iter()
            .map(|part| {
                aws_sdk_s3::types::CompletedPart::builder()
                    .part_number(part.number)
                    .e_tag(part.etag)
                    .set_checksum_sha256(part.checksum_sha256)
                    .build()
            })
            .collect();

        self.client
            .complete_multipart_upload()
            .bucket(&self.bucket)
            .key(key)
            .upload_id(upload_id)
            .set_expected_bucket_owner(self.expected_bucket_owner.clone())
            .multipart_upload(
                CompletedMultipartUpload::builder()
                    .set_parts(Some(parts))
                    .build(),
            )
            // Never overwrite: an existing object with this key makes the upload fail.
            .if_none_match("*")
            .send()
            .await
            .map_err(error)?;

        Ok(())
    }

    async fn abort_upload(&self, key: &str, upload_id: &str) -> Result<(), StoreError> {
        self.client
            .abort_multipart_upload()
            .bucket(&self.bucket)
            .key(key)
            .upload_id(upload_id)
            .set_expected_bucket_owner(self.expected_bucket_owner.clone())
            .send()
            .await
            .map_err(error)?;

        Ok(())
    }
}
