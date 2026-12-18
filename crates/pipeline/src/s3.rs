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
    ChecksumAlgorithm, CompletedMultipartUpload, Delete, ExpirationStatus, ObjectIdentifier,
    ObjectLockMode, ServerSideEncryption,
};
use mariadb_backup_aws_core::config::{self, ObjectLock, S3Config, Sse};
use mariadb_backup_aws_core::retention::LifecycleRule;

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

    /// The bucket's Lifecycle rules; `Ok(None)` when it has none.
    pub async fn lifecycle_rules(&self) -> Result<Option<Vec<LifecycleRule>>, StoreError> {
        let output = match self
            .client
            .get_bucket_lifecycle_configuration()
            .bucket(&self.bucket)
            .set_expected_bucket_owner(self.expected_bucket_owner.clone())
            .send()
            .await
        {
            Ok(output) => output,
            Err(error)
                if error
                    .raw_response()
                    .is_some_and(|r| r.status().as_u16() == 404) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(self::error(error)),
        };

        Ok(Some(
            output
                .rules()
                .iter()
                .map(|rule| {
                    let filter = rule.filter();
                    #[allow(
                        deprecated,
                        reason = "a rule written with the legacy top-level Prefix still applies"
                    )]
                    let legacy_prefix = rule.prefix();
                    LifecycleRule {
                        enabled: rule.status() == &ExpirationStatus::Enabled,
                        prefix: filter
                            .and_then(|f| f.prefix())
                            .or(legacy_prefix)
                            .map(str::to_owned),
                        other_filters: filter.is_some_and(|f| {
                            f.tag().is_some()
                                || f.and().is_some()
                                || f.object_size_greater_than().is_some()
                                || f.object_size_less_than().is_some()
                        }),
                        expiration_days: rule.expiration().and_then(aws_sdk_s3::types::LifecycleExpiration::days),
                        abort_incomplete_upload_days: rule
                            .abort_incomplete_multipart_upload()
                            .and_then(aws_sdk_s3::types::AbortIncompleteMultipartUpload::days_after_initiation),
                    }
                })
                .collect(),
        ))
    }
}

impl S3Store {
    /// Every object under `prefix` with its size in bytes.
    pub async fn list_objects(&self, prefix: &str) -> Result<Vec<(String, i64)>, StoreError> {
        let mut pages = self
            .client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(prefix)
            .set_expected_bucket_owner(self.expected_bucket_owner.clone())
            .into_paginator()
            .send();

        let mut objects = Vec::new();
        while let Some(page) = pages.next().await {
            let page = page.map_err(error)?;
            objects.extend(
                page.contents().iter().filter_map(|object| {
                    Some((object.key()?.to_owned(), object.size().unwrap_or(0)))
                }),
            );
        }
        Ok(objects)
    }

    /// Starts downloading an object.
    pub async fn download(&self, key: &str) -> Result<ByteStream, StoreError> {
        let output = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .set_expected_bucket_owner(self.expected_bucket_owner.clone())
            .send()
            .await
            .map_err(error)?;
        Ok(output.body)
    }

    /// Checks that the bucket exists and is reachable with these credentials.
    pub async fn check_bucket(&self) -> Result<(), StoreError> {
        self.client
            .head_bucket()
            .bucket(&self.bucket)
            .set_expected_bucket_owner(self.expected_bucket_owner.clone())
            .send()
            .await
            .map_err(error)?;
        Ok(())
    }

    /// Checks the upload permissions without leaving anything behind: starts a
    /// multipart upload with the configured encryption and lock settings, then aborts it.
    pub async fn check_upload(&self, key: &str) -> Result<(), StoreError> {
        let upload_id = self.create_upload(key, &[]).await?;
        self.abort_upload(key, &upload_id).await
    }
}

/// `DeleteObjects` takes at most 1,000 keys per request.
const DELETE_BATCH: usize = 1_000;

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

    async fn list_keys(&self, prefix: &str) -> Result<Vec<String>, StoreError> {
        let mut pages = self
            .client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(prefix)
            .set_expected_bucket_owner(self.expected_bucket_owner.clone())
            .into_paginator()
            .send();

        let mut keys = Vec::new();
        while let Some(page) = pages.next().await {
            let page = page.map_err(error)?;
            keys.extend(
                page.contents()
                    .iter()
                    .filter_map(|object| object.key().map(str::to_owned)),
            );
        }
        Ok(keys)
    }

    async fn delete_keys(&self, keys: &[String]) -> Result<(), StoreError> {
        let mut failed = Vec::new();
        for batch in keys.chunks(DELETE_BATCH) {
            let objects = batch
                .iter()
                .map(|key| ObjectIdentifier::builder().key(key).build().map_err(error))
                .collect::<Result<Vec<_>, _>>()?;
            let output = self
                .client
                .delete_objects()
                .bucket(&self.bucket)
                .set_expected_bucket_owner(self.expected_bucket_owner.clone())
                .delete(
                    Delete::builder()
                        .set_objects(Some(objects))
                        .quiet(true)
                        .build()
                        .map_err(error)?,
                )
                .send()
                .await
                .map_err(error)?;
            failed.extend(output.errors().iter().map(|e| {
                format!(
                    "{}: {}",
                    e.key().unwrap_or("?"),
                    e.message().or(e.code()).unwrap_or("unknown error")
                )
            }));
        }

        if failed.is_empty() {
            Ok(())
        } else {
            Err(StoreError(format!(
                "could not delete {}",
                failed.join("; ")
            )))
        }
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
