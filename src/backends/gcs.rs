use bytes::{Bytes, BytesMut};

use google_cloud_auth::credentials::service_account::Builder as CredentialsBuilder;
use google_cloud_gax::error::rpc::Code;
use google_cloud_storage::client::{Storage, StorageControl};
use google_cloud_storage::read_object::ReadObjectResponse;

use crate::error::Error;
use crate::traits::{StorageBackend, ensure_within};
use crate::types::{PutOptions, RawDownloadResult, encode_key_path};

/// Google Cloud Storage backend.
///
/// Uses the official `google-cloud-storage` crate (gRPC-based). Supports
/// both Application Default Credentials (ADC) and explicit service-account
/// JSON key credentials.
pub struct GcsBackend {
    storage: Storage,
    control: StorageControl,
    /// Fully qualified bucket name: `projects/_/buckets/{bucket}`
    bucket_path: String,
    public_base_url: String,
}

/// Credential source for [`GcsBackendBuilder`].
pub enum GcsCredentials {
    /// Use Application Default Credentials (ADC).
    Adc,
    /// Service-account JSON key as a raw string.
    ServiceAccountJson(String),
}

/// Builder for [`GcsBackend`].
///
/// # Credentials
///
/// By default the builder uses Application Default Credentials (ADC).
/// To authenticate with an explicit service-account JSON key, call
/// [`credentials_json`](GcsBackendBuilder::credentials_json) with the
/// raw JSON string:
///
/// ```rust,no_run
/// # async fn run() -> Result<(), crypsol_storage::Error> {
/// use crypsol_storage::GcsBackend;
///
/// let json = std::fs::read_to_string("service-account.json").unwrap();
/// let backend = GcsBackend::builder()
///     .bucket("my-bucket")
///     .credentials_json(json)
///     .build()
///     .await?;
/// # Ok(())
/// # }
/// ```
pub struct GcsBackendBuilder {
    bucket: Option<String>,
    public_base_url: Option<String>,
    credentials: GcsCredentials,
}

impl GcsBackend {
    pub fn builder() -> GcsBackendBuilder {
        GcsBackendBuilder {
            bucket: None,
            public_base_url: None,
            credentials: GcsCredentials::Adc,
        }
    }
}

impl GcsBackendBuilder {
    pub fn bucket(mut self, bucket: &str) -> Self {
        self.bucket = Some(bucket.to_string());
        self
    }

    pub fn public_base_url(mut self, url: &str) -> Self {
        self.public_base_url = Some(url.trim_end_matches('/').to_string());
        self
    }

    /// Authenticate using a service-account JSON key string.
    ///
    /// This accepts the raw JSON content of a GCP service-account key file.
    /// If not called, the builder falls back to Application Default
    /// Credentials (ADC).
    pub fn credentials_json(mut self, json: impl Into<String>) -> Self {
        self.credentials = GcsCredentials::ServiceAccountJson(json.into());
        self
    }

    pub async fn build(self) -> Result<GcsBackend, Error> {
        let bucket = self
            .bucket
            .ok_or_else(|| Error::ConfigError("bucket is required".into()))?;

        let bucket_path = format!("projects/_/buckets/{bucket}");

        let (storage, control) = match self.credentials {
            GcsCredentials::Adc => {
                let s = Storage::builder().build().await.map_err(|e| {
                    Error::ConfigError(format!("GCS Storage client build failed: {e}"))
                })?;
                let c = StorageControl::builder().build().await.map_err(|e| {
                    Error::ConfigError(format!("GCS StorageControl client build failed: {e}"))
                })?;
                (s, c)
            }
            GcsCredentials::ServiceAccountJson(ref json_str) => {
                let json_value: serde_json::Value =
                    serde_json::from_str(json_str).map_err(|e| {
                        Error::ConfigError(format!("Invalid GCS credentials JSON: {e}"))
                    })?;

                let creds = CredentialsBuilder::new(json_value.clone())
                    .build()
                    .map_err(|e| {
                        Error::ConfigError(format!("GCS credentials build failed: {e}"))
                    })?;

                let creds2 = CredentialsBuilder::new(json_value).build().map_err(|e| {
                    Error::ConfigError(format!("GCS credentials build failed: {e}"))
                })?;

                let s = Storage::builder()
                    .with_credentials(creds)
                    .build()
                    .await
                    .map_err(|e| {
                        Error::ConfigError(format!("GCS Storage client build failed: {e}"))
                    })?;
                let c = StorageControl::builder()
                    .with_credentials(creds2)
                    .build()
                    .await
                    .map_err(|e| {
                        Error::ConfigError(format!("GCS StorageControl client build failed: {e}"))
                    })?;
                (s, c)
            }
        };

        let public_base_url = self
            .public_base_url
            .unwrap_or_else(|| format!("https://storage.googleapis.com/{bucket}"));

        Ok(GcsBackend {
            storage,
            control,
            bucket_path,
            public_base_url,
        })
    }
}

impl StorageBackend for GcsBackend {
    async fn put_object(
        &self,
        key: &str,
        data: Bytes,
        content_type: &str,
        options: &PutOptions,
    ) -> Result<(), Error> {
        let mut builder = self
            .storage
            .write_object(&self.bucket_path, key, data)
            .set_content_type(content_type);

        if let Some(ref cc) = options.cache_control {
            builder = builder.set_cache_control(cc.clone());
        }
        if let Some(ref cd) = options.content_disposition {
            builder = builder.set_content_disposition(cd.clone());
        }

        builder
            .send_buffered()
            .await
            .map_err(|e| Error::Backend(format!("GCS upload failed: {e}")))?;
        Ok(())
    }

    async fn get_object(&self, key: &str) -> Result<RawDownloadResult, Error> {
        self.get_object_limited(key, u64::MAX).await
    }

    /// Rejects from the size in the read response before streaming the body, and stops
    /// streaming once the body exceeds the limit anyway.
    async fn get_object_limited(
        &self,
        key: &str,
        max_bytes: u64,
    ) -> Result<RawDownloadResult, Error> {
        let response = self
            .storage
            .read_object(&self.bucket_path, key)
            .send()
            .await
            .map_err(|e| {
                if is_not_found(&e) {
                    Error::NotFound(key.to_string())
                } else {
                    Error::Backend(format!("GCS download failed: {e}"))
                }
            })?;
        read_limited(response, max_bytes).await
    }

    async fn delete_object(&self, key: &str) -> Result<(), Error> {
        match self
            .control
            .delete_object()
            .set_bucket(&self.bucket_path)
            .set_object(key)
            .send()
            .await
        {
            Ok(()) => Ok(()),
            Err(e) if is_not_found(&e) => Ok(()),
            Err(e) => Err(Error::Backend(format!("GCS delete failed: {e}"))),
        }
    }

    async fn exists(&self, key: &str) -> Result<bool, Error> {
        match self
            .control
            .get_object()
            .set_bucket(&self.bucket_path)
            .set_object(key)
            .send()
            .await
        {
            Ok(_) => Ok(true),
            Err(e) if is_not_found(&e) => Ok(false),
            Err(e) => Err(Error::Backend(format!("GCS exists check failed: {e}"))),
        }
    }

    async fn presigned_get_url(&self, _key: &str, _expires_in_secs: u64) -> Result<String, Error> {
        Err(Error::PresignNotSupported)
    }

    async fn presigned_put_url(
        &self,
        _key: &str,
        _content_type: &str,
        _content_length: u64,
        _content_disposition: Option<&str>,
        _expires_in_secs: u64,
    ) -> Result<(String, Vec<(String, String)>), Error> {
        Err(Error::PresignNotSupported)
    }

    fn public_url(&self, key: &str) -> String {
        format!("{}/{}", self.public_base_url, encode_key_path(key))
    }

    async fn test_connection(&self) -> Result<(), Error> {
        self.control
            .get_bucket()
            .set_name(&self.bucket_path)
            .send()
            .await
            .map_err(|e| Error::Backend(format!("GCS connection test failed: {e}")))?;
        Ok(())
    }
}

/// The JSON API (reads) reports a missing object as HTTP 404, gRPC (control) as `NOT_FOUND`.
fn is_not_found(e: &google_cloud_storage::Error) -> bool {
    e.http_status_code() == Some(404) || e.status().is_some_and(|s| s.code == Code::NotFound)
}

/// Reads the body of `response`, taking the content type from the response metadata.
async fn read_limited(
    mut response: ReadObjectResponse,
    max_bytes: u64,
) -> Result<RawDownloadResult, Error> {
    let object = response.object();
    let size = u64::try_from(object.size).unwrap_or(0);
    ensure_within(size, max_bytes)?;
    let mut data = BytesMut::with_capacity(usize::try_from(size).unwrap_or(0));
    while let Some(chunk) = response
        .next()
        .await
        .transpose()
        .map_err(|e| Error::Backend(format!("GCS read stream failed: {e}")))?
    {
        ensure_within((data.len() + chunk.len()) as u64, max_bytes)?;
        data.extend_from_slice(&chunk);
    }
    let content_type = if object.content_type.is_empty() {
        "application/octet-stream".to_string()
    } else {
        object.content_type
    };
    let len = data.len() as i64;
    Ok(RawDownloadResult {
        data: data.freeze(),
        content_type,
        content_length: Some(len),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use google_cloud_gax::error::rpc::Status;
    use google_cloud_storage::http::HeaderMap;
    use google_cloud_storage::model_ext::ObjectHighlights;
    use google_cloud_storage::streaming_source::StreamingSource;

    struct Chunks(Vec<Bytes>);

    impl StreamingSource for Chunks {
        type Error = std::io::Error;

        async fn next(&mut self) -> Option<Result<Bytes, Self::Error>> {
            (!self.0.is_empty()).then(|| Ok(self.0.remove(0)))
        }
    }

    fn response(size: i64, content_type: &str, chunks: &[&'static [u8]]) -> ReadObjectResponse {
        let mut object = ObjectHighlights::default();
        object.size = size;
        object.content_type = content_type.to_string();
        let chunks = chunks.iter().map(|c| Bytes::from_static(c)).collect();
        ReadObjectResponse::from_source(object, Chunks(chunks))
    }

    #[test]
    fn not_found_comes_from_the_typed_status() {
        let http = |code| google_cloud_storage::Error::http(code, HeaderMap::new(), Bytes::new());
        let grpc = |code| google_cloud_storage::Error::service(Status::default().set_code(code));
        assert!(is_not_found(&http(404)));
        assert!(is_not_found(&grpc(Code::NotFound)));
        assert!(!is_not_found(&http(403)));
        assert!(!is_not_found(&grpc(Code::PermissionDenied)));
        let mentions_404 =
            google_cloud_storage::Error::http(500, HeaderMap::new(), Bytes::from_static(b"404"));
        assert!(!is_not_found(&mentions_404));
    }

    #[tokio::test]
    async fn reads_metadata_from_the_read_response() {
        let raw = read_limited(response(5, "image/png", &[b"he", b"llo"]), 5)
            .await
            .expect("read");
        assert_eq!(raw.data.as_ref(), b"hello");
        assert_eq!(raw.content_type, "image/png");
        let raw = read_limited(response(1, "", &[b"x"]), 5)
            .await
            .expect("read");
        assert_eq!(raw.content_type, "application/octet-stream");
    }

    #[tokio::test]
    async fn rejects_oversized_objects_from_size_and_from_body() {
        let declared = read_limited(response(10, "text/plain", &[b"x"]), 5).await;
        assert!(matches!(declared, Err(Error::FileTooLarge(10, 5))));
        let streamed = read_limited(response(1, "text/plain", &[b"abc", b"def"]), 5).await;
        assert!(matches!(streamed, Err(Error::FileTooLarge(6, 5))));
    }
}
