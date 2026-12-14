use std::sync::Arc;
use std::time::Duration;

use aws_sdk_s3::Client as S3Client;
use aws_sdk_s3::config::retry::RetryConfig;
use aws_sdk_s3::config::timeout::TimeoutConfig;
use aws_sdk_s3::config::{BehaviorVersion, Credentials, Region, SharedCredentialsProvider};
use aws_sdk_s3::error::SdkError;
use aws_sdk_s3::operation::get_object::{GetObjectError, GetObjectOutput};
use aws_sdk_s3::operation::head_object::HeadObjectError;
use aws_sdk_s3::operation::put_object::builders::PutObjectFluentBuilder;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::ServerSideEncryption;
use bytes::{Bytes, BytesMut};

use crate::error::Error;
use crate::traits::{StorageBackend, ensure_within};
use crate::types::{PutOptions, RawDownloadResult, encode_key_path};

/// Server-side encryption applied to every object written by the backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum S3Encryption {
    /// SSE-S3: keys managed by S3 (`AES256`).
    S3Managed,
    /// SSE-KMS with the bucket's default key, or the given key id/ARN.
    Kms { key_id: Option<String> },
}

/// S3-compatible storage backend.
///
/// Works with AWS S3, Cloudflare R2, MinIO, and any other S3-compatible
/// service — just provide a custom `endpoint` via the builder.
pub struct S3Backend {
    client: Arc<S3Client>,
    bucket: String,
    public_base_url: String,
    encryption: Option<S3Encryption>,
}

/// Builder for [`S3Backend`].
pub struct S3BackendBuilder {
    region: String,
    bucket: Option<String>,
    access_key: Option<String>,
    secret_key: Option<String>,
    endpoint: Option<String>,
    public_base_url: Option<String>,
    encryption: Option<S3Encryption>,
    connect_timeout: Duration,
    attempt_timeout: Duration,
    operation_timeout: Duration,
    max_attempts: u32,
}

impl S3Backend {
    pub fn builder() -> S3BackendBuilder {
        S3BackendBuilder {
            region: "us-east-1".to_string(),
            bucket: None,
            access_key: None,
            secret_key: None,
            endpoint: None,
            public_base_url: None,
            encryption: None,
            connect_timeout: Duration::from_secs(3),
            attempt_timeout: Duration::from_secs(30),
            operation_timeout: Duration::from_secs(90),
            max_attempts: 3,
        }
    }
}

impl S3BackendBuilder {
    pub fn region(mut self, region: &str) -> Self {
        self.region = region.to_string();
        self
    }

    pub fn bucket(mut self, bucket: &str) -> Self {
        self.bucket = Some(bucket.to_string());
        self
    }

    /// Static access keys. On AWS infrastructure prefer
    /// [`build_with_default_credentials`](Self::build_with_default_credentials) (IAM role).
    pub fn credentials(mut self, access_key: &str, secret_key: &str) -> Self {
        self.access_key = Some(access_key.to_string());
        self.secret_key = Some(secret_key.to_string());
        self
    }

    /// Set a custom endpoint URL (required for R2, MinIO, etc.).
    pub fn endpoint(mut self, endpoint: &str) -> Self {
        self.endpoint = Some(endpoint.to_string());
        self
    }

    /// Override the base URL used to construct public URLs.
    ///
    /// Defaults to `https://{bucket}.s3.{region}.amazonaws.com` for AWS, or
    /// `{endpoint}/{bucket}` when a custom endpoint is set.
    pub fn public_base_url(mut self, url: &str) -> Self {
        self.public_base_url = Some(url.trim_end_matches('/').to_string());
        self
    }

    /// Encrypt every uploaded object at rest (SSE-S3 or SSE-KMS).
    pub fn server_side_encryption(mut self, encryption: S3Encryption) -> Self {
        self.encryption = Some(encryption);
        self
    }

    /// Time allowed to establish a connection (default 3 s).
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Time allowed for one attempt (default 30 s) and for the whole call including
    /// retries (default 90 s). Without them a stalled connection can hang a request forever.
    pub fn timeouts(mut self, attempt: Duration, operation: Duration) -> Self {
        self.attempt_timeout = attempt;
        self.operation_timeout = operation;
        self
    }

    /// Attempts per call, including the first (default 3, standard retry with backoff).
    pub fn max_attempts(mut self, attempts: u32) -> Self {
        self.max_attempts = attempts.max(1);
        self
    }

    /// Builds with the static credentials given to [`credentials`](Self::credentials).
    pub fn build(self) -> Result<S3Backend, Error> {
        let access_key = self
            .access_key
            .clone()
            .ok_or_else(|| Error::ConfigError("access_key is required".into()))?;
        let secret_key = self
            .secret_key
            .clone()
            .ok_or_else(|| Error::ConfigError("secret_key is required".into()))?;
        let credentials = SharedCredentialsProvider::new(Credentials::new(
            &access_key,
            &secret_key,
            None,
            None,
            "crypsol_storage",
        ));
        let base = aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .credentials_provider(credentials);
        self.finish(base)
    }

    /// Builds with the AWS default credential chain: environment, shared profile, web
    /// identity, ECS task role or EC2 instance profile. Static credentials, if set, win.
    pub async fn build_with_default_credentials(self) -> Result<S3Backend, Error> {
        if self.access_key.is_some() && self.secret_key.is_some() {
            return self.build();
        }
        let shared = aws_config::defaults(BehaviorVersion::latest())
            .region(Region::new(self.region.clone()))
            .load()
            .await;
        self.finish(aws_sdk_s3::config::Builder::from(&shared))
    }

    fn finish(self, base: aws_sdk_s3::config::Builder) -> Result<S3Backend, Error> {
        let bucket = self
            .bucket
            .ok_or_else(|| Error::ConfigError("bucket is required".into()))?;
        let timeouts = TimeoutConfig::builder()
            .connect_timeout(self.connect_timeout)
            .operation_attempt_timeout(self.attempt_timeout)
            .operation_timeout(self.operation_timeout)
            .build();
        let mut cfg = base
            .region(Region::new(self.region.clone()))
            .force_path_style(self.endpoint.is_some())
            .timeout_config(timeouts)
            .retry_config(RetryConfig::standard().with_max_attempts(self.max_attempts));
        if let Some(endpoint) = &self.endpoint {
            cfg = cfg.endpoint_url(endpoint);
        }

        let public_base_url = self
            .public_base_url
            .unwrap_or_else(|| match &self.endpoint {
                Some(ep) => format!("{}/{bucket}", ep.trim_end_matches('/')),
                None => format!("https://{bucket}.s3.{}.amazonaws.com", self.region),
            });

        Ok(S3Backend {
            client: Arc::new(S3Client::from_conf(cfg.build())),
            bucket,
            public_base_url,
            encryption: self.encryption,
        })
    }
}

fn get_error(key: &str, e: SdkError<GetObjectError>) -> Error {
    match &e {
        SdkError::ServiceError(service)
            if matches!(service.err(), GetObjectError::NoSuchKey(_)) =>
        {
            Error::NotFound(key.to_string())
        }
        _ => Error::Backend(format!("S3 download failed: {e}")),
    }
}

fn content_type(output: &GetObjectOutput) -> String {
    output
        .content_type()
        .unwrap_or("application/octet-stream")
        .to_string()
}

impl S3Backend {
    fn encrypted(&self, builder: PutObjectFluentBuilder) -> PutObjectFluentBuilder {
        match &self.encryption {
            Some(S3Encryption::S3Managed) => {
                builder.server_side_encryption(ServerSideEncryption::Aes256)
            }
            Some(S3Encryption::Kms { key_id }) => builder
                .server_side_encryption(ServerSideEncryption::AwsKms)
                .set_ssekms_key_id(key_id.clone()),
            None => builder,
        }
    }

    async fn fetch(&self, key: &str) -> Result<GetObjectOutput, Error> {
        self.client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .map_err(|e| get_error(key, e))
    }
}

impl StorageBackend for S3Backend {
    async fn put_object(
        &self,
        key: &str,
        data: Bytes,
        content_type: &str,
        options: &PutOptions,
    ) -> Result<(), Error> {
        let mut builder = self
            .client
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .body(ByteStream::from(data))
            .content_type(content_type);

        if let Some(ref cc) = options.cache_control {
            builder = builder.cache_control(cc);
        }
        if let Some(ref cd) = options.content_disposition {
            builder = builder.content_disposition(cd);
        }

        self.encrypted(builder)
            .send()
            .await
            .map_err(|e| Error::Backend(format!("S3 upload failed: {e}")))?;
        Ok(())
    }

    async fn get_object(&self, key: &str) -> Result<RawDownloadResult, Error> {
        let response = self.fetch(key).await?;
        let content_type = content_type(&response);
        let content_length = response.content_length();
        let body = response
            .body
            .collect()
            .await
            .map_err(|e| Error::Backend(format!("S3 read body failed: {e}")))?;
        Ok(RawDownloadResult {
            data: body.into_bytes(),
            content_type,
            content_length,
        })
    }

    /// Rejects from `Content-Length` before reading, and stops reading if the body exceeds the
    /// limit anyway (a missing or wrong length must not fill memory).
    async fn get_object_limited(
        &self,
        key: &str,
        max_bytes: u64,
    ) -> Result<RawDownloadResult, Error> {
        let mut response = self.fetch(key).await?;
        let content_length = response.content_length();
        if let Some(len) = content_length {
            ensure_within(u64::try_from(len).unwrap_or(0), max_bytes)?;
        }
        let content_type = content_type(&response);
        let capacity = content_length
            .and_then(|l| usize::try_from(l).ok())
            .unwrap_or(0);
        let mut data = BytesMut::with_capacity(capacity);
        while let Some(chunk) = response.body.next().await {
            let chunk = chunk.map_err(|e| Error::Backend(format!("S3 read body failed: {e}")))?;
            ensure_within((data.len() + chunk.len()) as u64, max_bytes)?;
            data.extend_from_slice(&chunk);
        }
        Ok(RawDownloadResult {
            data: data.freeze(),
            content_type,
            content_length,
        })
    }

    async fn delete_object(&self, key: &str) -> Result<(), Error> {
        self.client
            .delete_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .map_err(|e| Error::Backend(format!("S3 delete failed: {e}")))?;
        Ok(())
    }

    async fn exists(&self, key: &str) -> Result<bool, Error> {
        match self
            .client
            .head_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
        {
            Ok(_) => Ok(true),
            Err(SdkError::ServiceError(service))
                if matches!(service.err(), HeadObjectError::NotFound(_)) =>
            {
                Ok(false)
            }
            Err(e) => Err(Error::Backend(format!("S3 exists check failed: {e}"))),
        }
    }

    async fn presigned_get_url(&self, key: &str, expires_in_secs: u64) -> Result<String, Error> {
        let presigning_config = aws_sdk_s3::presigning::PresigningConfig::builder()
            .expires_in(Duration::from_secs(expires_in_secs))
            .build()
            .map_err(|e| Error::Backend(format!("S3 presign config failed: {e}")))?;

        let presigned = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .presigned(presigning_config)
            .await
            .map_err(|e| Error::Backend(format!("S3 presigned GET failed: {e}")))?;

        Ok(presigned.uri().to_string())
    }

    async fn presigned_put_url(
        &self,
        key: &str,
        content_type: &str,
        content_length: u64,
        content_disposition: Option<&str>,
        expires_in_secs: u64,
    ) -> Result<(String, Vec<(String, String)>), Error> {
        let presigning_config = aws_sdk_s3::presigning::PresigningConfig::builder()
            .expires_in(Duration::from_secs(expires_in_secs))
            .build()
            .map_err(|e| Error::Backend(format!("S3 presign config failed: {e}")))?;
        let content_length = i64::try_from(content_length)
            .map_err(|_| Error::Backend(format!("Content length {content_length} too large")))?;

        let builder = self
            .client
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .content_type(content_type)
            .content_length(content_length)
            .set_content_disposition(content_disposition.map(String::from));
        let presigned = self
            .encrypted(builder)
            .presigned(presigning_config)
            .await
            .map_err(|e| Error::Backend(format!("S3 presigned PUT failed: {e}")))?;

        let headers = presigned
            .headers()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        Ok((presigned.uri().to_string(), headers))
    }

    fn public_url(&self, key: &str) -> String {
        format!("{}/{}", self.public_base_url, encode_key_path(key))
    }

    async fn test_connection(&self) -> Result<(), Error> {
        self.client
            .head_bucket()
            .bucket(&self.bucket)
            .send()
            .await
            .map_err(|e| Error::Backend(format!("S3 connection test failed: {e}")))?;
        Ok(())
    }
}
