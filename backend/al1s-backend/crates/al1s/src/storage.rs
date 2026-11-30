use std::time::Duration;

use aws_sdk_s3::Client;
use aws_sdk_s3::config::{
    Credentials, Region, RequestChecksumCalculation, ResponseChecksumValidation,
    retry::RetryConfig, timeout::TimeoutConfig,
};
use aws_sdk_s3::{error::SdkError, presigning::PresigningConfig, primitives::ByteStream};
use chrono::{DateTime, TimeDelta, Utc};
use reqwest::Url;
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncWrite, AsyncWriteExt};

const ARTIFACT_TRANSFER_BUDGET: Duration = Duration::from_secs(15 * 60);
const OBJECT_OPERATION_BUDGET: Duration = Duration::from_secs(60);

#[cfg(test)]
#[path = "../../../../../automation-tests/rust/seaweed_fixture.rs"]
mod seaweed_fixture;
#[cfg(test)]
pub(crate) use seaweed_fixture::seaweed_fixture;

#[derive(Clone)]
pub struct Storage {
    client: Client,
    bucket_probe: Client,
    upload_signer: Client,
    bucket: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageError {
    Unavailable,
    Rejected,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ArtifactError {
    ObjectMissing,
    Mismatch(&'static str),
    Unavailable,
}

#[derive(Serialize)]
pub(crate) struct PresignedUpload {
    method: &'static str,
    url: String,
    headers: std::collections::BTreeMap<&'static str, String>,
    expires_at: DateTime<Utc>,
}

impl Storage {
    pub fn new(
        endpoint: &str,
        bucket: String,
        access: String,
        secret: String,
        probe_timeout: Duration,
    ) -> Result<Self, &'static str> {
        let endpoint = storage_origin(endpoint)?;
        if !(3..=63).contains(&bucket.len())
            || !bucket.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || b".-".contains(&byte)
            })
            || !bucket.as_bytes()[0].is_ascii_alphanumeric()
            || !bucket.as_bytes()[bucket.len() - 1].is_ascii_alphanumeric()
            || bucket.contains("..")
            || bucket.parse::<std::net::Ipv4Addr>().is_ok()
            || access.trim().is_empty()
            || secret.trim().is_empty()
        {
            return Err("invalid S3 bucket or credentials");
        }
        let config = aws_sdk_s3::Config::builder()
            .behavior_version_latest()
            .region(Region::new("us-east-1"))
            .credentials_provider(Credentials::new(access, secret, None, None, "al1s"))
            .endpoint_url(endpoint.as_str())
            .force_path_style(true)
            .retry_config(RetryConfig::disabled())
            .timeout_config(
                TimeoutConfig::builder()
                    .operation_timeout(OBJECT_OPERATION_BUDGET)
                    .build(),
            )
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
            .response_checksum_validation(ResponseChecksumValidation::WhenRequired)
            .build();
        let bucket_probe = Client::from_conf(
            config
                .to_builder()
                .timeout_config(
                    TimeoutConfig::builder()
                        .operation_timeout(probe_timeout)
                        .build(),
                )
                .build(),
        );
        let client = Client::from_conf(config);
        Ok(Self {
            upload_signer: client.clone(),
            client,
            bucket_probe,
            bucket,
        })
    }

    pub fn with_public_endpoint(mut self, endpoint: &str) -> Result<Self, &'static str> {
        let endpoint = storage_origin(endpoint)?;
        self.upload_signer = Client::from_conf(
            self.client
                .config()
                .to_builder()
                .endpoint_url(endpoint.as_str())
                .build(),
        );
        Ok(self)
    }

    pub(crate) async fn presign_upload(
        &self,
        key: &str,
        media_type: &str,
        sha256: &str,
        lifetime: TimeDelta,
    ) -> Result<PresignedUpload, ArtifactError> {
        let now = Utc::now();
        let seconds = lifetime.num_seconds().clamp(1, 3600);
        let signing = PresigningConfig::builder()
            .start_time(now.into())
            .expires_in(Duration::from_secs(seconds as u64))
            .build()
            .map_err(|_| ArtifactError::Unavailable)?;
        let request = self
            .upload_signer
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .content_type(media_type)
            .metadata("sha256", sha256)
            .presigned(signing)
            .await
            .map_err(|_| ArtifactError::Unavailable)?;
        Ok(PresignedUpload {
            method: "PUT",
            url: request.uri().to_owned(),
            headers: [
                ("Content-Type", media_type.to_owned()),
                ("x-amz-meta-sha256", sha256.to_owned()),
            ]
            .into_iter()
            .collect(),
            expires_at: now + TimeDelta::seconds(seconds),
        })
    }

    pub(crate) async fn finalize_artifact(
        &self,
        source_key: &str,
        destination_key: &str,
        size: i64,
        sha256: &str,
        media_type: &str,
    ) -> Result<(), ArtifactError> {
        if source_key == destination_key || !(0..=5 * 1024i64.pow(3)).contains(&size) {
            return Err(ArtifactError::Mismatch("Invalid artifact bounds"));
        }
        let response = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(source_key)
            .send()
            .await
            .map_err(|error| {
                if error
                    .raw_response()
                    .is_some_and(|raw| raw.status().as_u16() == 404)
                {
                    ArtifactError::ObjectMissing
                } else {
                    ArtifactError::Unavailable
                }
            })?;
        if response.content_length() != Some(size)
            || !same_media_type(
                response
                    .content_type()
                    .unwrap_or("application/octet-stream"),
                media_type,
            )
        {
            return Err(ArtifactError::Mismatch("Uploaded object metadata mismatch"));
        }
        let (file, path) = tempfile::NamedTempFile::new()
            .map_err(|_| ArtifactError::Unavailable)?
            .into_parts();
        let mut file = tokio::fs::File::from_std(file);
        let mut stream = response.body;
        let mut remaining = size as u64;
        let mut digest = Sha256::new();
        let transfer = async {
            while let Some(chunk) = stream
                .try_next()
                .await
                .map_err(|_| ArtifactError::Unavailable)?
            {
                let Some(next) = remaining.checked_sub(chunk.len() as u64) else {
                    return Err(ArtifactError::Mismatch("Uploaded object is too long"));
                };
                remaining = next;
                digest.update(&chunk);
                file.write_all(&chunk)
                    .await
                    .map_err(|_| ArtifactError::Unavailable)?;
            }
            if remaining != 0 || sha256 != format!("{:x}", digest.finalize()) {
                return Err(ArtifactError::Mismatch("Uploaded object digest mismatch"));
            }
            file.flush().await.map_err(|_| ArtifactError::Unavailable)?;
            drop(file);
            let body = ByteStream::from_path(path.as_ref() as &std::path::Path)
                .await
                .map_err(|_| ArtifactError::Unavailable)?;
            self.client
                .put_object()
                .bucket(&self.bucket)
                .key(destination_key)
                .content_type(media_type)
                .body(body)
                .customize()
                .config_override(
                    aws_sdk_s3::config::Builder::new().timeout_config(
                        TimeoutConfig::builder()
                            .operation_timeout(ARTIFACT_TRANSFER_BUDGET)
                            .build(),
                    ),
                )
                .send()
                .await
                .map_err(|_| ArtifactError::Unavailable)?;
            Ok(())
        };
        tokio::time::timeout(ARTIFACT_TRANSFER_BUDGET, transfer)
            .await
            .map_err(|_| ArtifactError::Unavailable)?
    }

    pub async fn ensure_bucket(&self) -> Result<(), StorageError> {
        match self
            .bucket_probe
            .head_bucket()
            .bucket(&self.bucket)
            .send()
            .await
        {
            Ok(_) => return Ok(()),
            Err(error)
                if error
                    .raw_response()
                    .is_some_and(|raw| raw.status().as_u16() == 404) => {}
            Err(error) => {
                return Err(classify(
                    error.raw_response().map(|raw| raw.status().as_u16()),
                ));
            }
        }
        match self
            .bucket_probe
            .create_bucket()
            .bucket(&self.bucket)
            .send()
            .await
        {
            Ok(_) => Ok(()),
            Err(error)
                if error
                    .raw_response()
                    .is_some_and(|raw| raw.status().as_u16() == 409) =>
            {
                // Another initializer may have won, or the bucket is inaccessible.
                self.check().await
            }
            Err(error) => Err(classify(
                error.raw_response().map(|raw| raw.status().as_u16()),
            )),
        }
    }

    pub async fn check(&self) -> Result<(), StorageError> {
        self.bucket_probe
            .head_bucket()
            .bucket(&self.bucket)
            .send()
            .await
            .map(|_| ())
            .map_err(|error| classify(error.raw_response().map(|raw| raw.status().as_u16())))
    }

    pub(crate) async fn put_object(
        &self,
        key: &str,
        media_type: &str,
        body: Vec<u8>,
    ) -> Result<(), ArtifactError> {
        self.client
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .content_type(media_type)
            .body(ByteStream::from(body))
            .send()
            .await
            .map(|_| ())
            .map_err(|_| ArtifactError::Unavailable)
    }

    pub(crate) async fn put_and_head(
        &self,
        key: &str,
        media_type: &str,
        body: Vec<u8>,
    ) -> Result<(Option<i64>, Option<String>), ArtifactError> {
        self.put_object(key, media_type, body).await?;
        let head = self
            .client
            .head_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .map_err(|_| ArtifactError::Unavailable)?;
        Ok((
            head.content_length(),
            head.content_type().map(str::to_owned),
        ))
    }

    pub(crate) async fn fetch_import_archive(
        &self,
        key: &str,
        size: i64,
        sha256: &str,
    ) -> Result<std::fs::File, ArtifactError> {
        let mut file = tokio::fs::File::from_std(
            tempfile::tempfile().map_err(|_| ArtifactError::Unavailable)?,
        );
        tokio::time::timeout(
            ARTIFACT_TRANSFER_BUDGET,
            self.copy_verified_object(key, size, sha256, &mut file),
        )
        .await
        .map_err(|_| ArtifactError::Unavailable)??;
        Ok(file.into_std().await)
    }

    pub(crate) async fn copy_verified_object(
        &self,
        key: &str,
        size: i64,
        sha256: &str,
        writer: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), ArtifactError> {
        let response = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .map_err(|error| {
                if error
                    .raw_response()
                    .is_some_and(|raw| raw.status().as_u16() == 404)
                {
                    ArtifactError::ObjectMissing
                } else {
                    ArtifactError::Unavailable
                }
            })?;
        if response
            .content_length()
            .is_some_and(|actual| actual != size)
        {
            return Err(ArtifactError::Mismatch("Stored object length mismatch"));
        }
        let mut body = response.body;
        let mut remaining = size;
        let mut digest = Sha256::new();
        while let Some(chunk) = body
            .try_next()
            .await
            .map_err(|_| ArtifactError::Unavailable)?
        {
            remaining = remaining
                .checked_sub(chunk.len() as i64)
                .filter(|count| *count >= 0)
                .ok_or(ArtifactError::Mismatch("Stored object is too long"))?;
            digest.update(&chunk);
            writer
                .write_all(&chunk)
                .await
                .map_err(|_| ArtifactError::Unavailable)?;
        }
        if remaining != 0 || format!("{:x}", digest.finalize()) != sha256 {
            return Err(ArtifactError::Mismatch("Stored object digest mismatch"));
        }
        writer.flush().await.map_err(|_| ArtifactError::Unavailable)
    }

    pub(crate) async fn delete(&self, key: &str) -> Result<(), &'static str> {
        self.client
            .delete_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .map(|_| ())
            .map_err(|error| match error {
                SdkError::TimeoutError(_) => "ReadTimeoutError",
                SdkError::ConstructionFailure(_) => "ParamValidationError",
                error if error.raw_response().is_some() => "ClientError",
                _ => "EndpointConnectionError",
            })
    }

    pub(crate) async fn get_range(
        &self,
        key: &str,
        start: i64,
        end: i64,
    ) -> Result<Vec<u8>, StorageError> {
        let size = end
            .checked_sub(start)
            .and_then(|n| n.checked_add(1))
            .filter(|&n| start >= 0 && n > 0 && n <= crate::terminal_blobs::RANGE_LIMIT as i64)
            .ok_or(StorageError::Rejected)? as usize;
        let response = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .range(format!("bytes={start}-{end}"))
            .send()
            .await
            .map_err(|error| classify(error.raw_response().map(|raw| raw.status().as_u16())))?;
        read_fixed(response.body, size).await
    }

    pub(crate) async fn get_bounded(
        &self,
        key: &str,
        max_bytes: usize,
    ) -> Result<(Vec<u8>, String), ArtifactError> {
        let response = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .map_err(|error| {
                if error
                    .raw_response()
                    .is_some_and(|raw| raw.status().as_u16() == 404)
                {
                    ArtifactError::ObjectMissing
                } else {
                    ArtifactError::Unavailable
                }
            })?;
        let size = response
            .content_length()
            .and_then(|size| usize::try_from(size).ok())
            .filter(|size| (1..=max_bytes).contains(size))
            .ok_or(ArtifactError::Mismatch("Invalid object size"))?;
        let media = response.content_type().unwrap_or_default().to_owned();
        let body = read_fixed(response.body, size)
            .await
            .map_err(|error| match error {
                StorageError::Unavailable => ArtifactError::Unavailable,
                StorageError::Rejected => ArtifactError::Mismatch("Stored object length mismatch"),
            })?;
        Ok((body, media))
    }
}

async fn read_fixed(mut stream: ByteStream, size: usize) -> Result<Vec<u8>, StorageError> {
    let mut bytes = Vec::with_capacity(size);
    let read = async {
        while let Some(part) = stream
            .try_next()
            .await
            .map_err(|_| StorageError::Unavailable)?
        {
            if part.len() > size - bytes.len() {
                return Err(StorageError::Rejected);
            }
            bytes.extend_from_slice(&part);
        }
        if bytes.len() == size {
            Ok(bytes)
        } else {
            Err(StorageError::Rejected)
        }
    };
    tokio::time::timeout(Duration::from_secs(15), read)
        .await
        .map_err(|_| StorageError::Unavailable)?
}

pub(crate) fn same_media_type(left: &str, right: &str) -> bool {
    fn base(value: &str) -> &str {
        value.split(';').next().unwrap_or_default().trim()
    }
    base(left).eq_ignore_ascii_case(base(right))
}

fn storage_origin(endpoint: &str) -> Result<Url, &'static str> {
    let endpoint = Url::parse(endpoint).map_err(|_| "invalid S3 endpoint")?;
    if !matches!(endpoint.scheme(), "http" | "https")
        || endpoint.host().is_none()
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
        || endpoint.path() != "/"
    {
        return Err("invalid S3 endpoint");
    }
    Ok(endpoint)
}

fn classify(status: Option<u16>) -> StorageError {
    match status {
        None | Some(408 | 429 | 500..=599) => StorageError::Unavailable,
        Some(_) => StorageError::Rejected,
    }
}
