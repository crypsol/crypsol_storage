use std::future::Future;

use bytes::Bytes;

use crate::error::Error;
use crate::types::{PutOptions, RawDownloadResult};

/// Trait for storage backends.
///
/// Implementations provide the low-level storage operations;
/// [`StorageService`](crate::StorageService) adds image processing,
/// validation, and higher-level orchestration on top.
pub trait StorageBackend: Send + Sync {
    /// Upload an object.
    fn put_object(
        &self,
        key: &str,
        data: Bytes,
        content_type: &str,
        options: &PutOptions,
    ) -> impl Future<Output = Result<(), Error>> + Send;

    /// Download an object.
    fn get_object(
        &self,
        key: &str,
    ) -> impl Future<Output = Result<RawDownloadResult, Error>> + Send;

    /// Download an object of at most `max_bytes`.
    ///
    /// The default implementation downloads first and checks afterwards. Backends override it
    /// to reject from the reported size before the body is read, and to stop reading a body
    /// that grows past the limit, so an oversized object never fills memory.
    fn get_object_limited(
        &self,
        key: &str,
        max_bytes: u64,
    ) -> impl Future<Output = Result<RawDownloadResult, Error>> + Send {
        async move {
            let raw = self.get_object(key).await?;
            ensure_within(raw.data.len() as u64, max_bytes)?;
            Ok(raw)
        }
    }

    /// Delete an object.
    fn delete_object(&self, key: &str) -> impl Future<Output = Result<(), Error>> + Send;

    /// Check whether an object exists.
    fn exists(&self, key: &str) -> impl Future<Output = Result<bool, Error>> + Send;

    /// Generate a presigned GET URL.
    fn presigned_get_url(
        &self,
        key: &str,
        expires_in_secs: u64,
    ) -> impl Future<Output = Result<String, Error>> + Send;

    /// Generate a presigned PUT URL.
    ///
    /// The signature binds the content type, the exact `content_length`, the
    /// `content_disposition` (when given) and the backend's server-side encryption, so the
    /// client cannot upload something larger, rendered inline, or unencrypted. Returns the URL
    /// and the signed headers, as `(name, value)`, that the client must send with the PUT.
    fn presigned_put_url(
        &self,
        key: &str,
        content_type: &str,
        content_length: u64,
        content_disposition: Option<&str>,
        expires_in_secs: u64,
    ) -> impl Future<Output = Result<(String, Vec<(String, String)>), Error>> + Send;

    /// Return the public URL for a key.
    fn public_url(&self, key: &str) -> String;

    /// Verify that the backend is reachable and credentials are valid.
    fn test_connection(&self) -> impl Future<Output = Result<(), Error>> + Send;
}

/// Shared size check for downloads.
pub(crate) fn ensure_within(size: u64, max_bytes: u64) -> Result<(), Error> {
    if size > max_bytes {
        return Err(Error::FileTooLarge(
            usize::try_from(size).unwrap_or(usize::MAX),
            usize::try_from(max_bytes).unwrap_or(usize::MAX),
        ));
    }
    Ok(())
}
