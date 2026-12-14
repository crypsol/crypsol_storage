use bytes::{Bytes, BytesMut};
use futures::StreamExt;

use azure_storage::{ErrorKind, StorageCredentials};
use azure_storage_blobs::prelude::*;

use crate::error::Error;
use crate::traits::{StorageBackend, ensure_within};
use crate::types::{PutOptions, RawDownloadResult, encode_key_path};

/// Azure Blob Storage backend.
pub struct AzureBackend {
    container_client: ContainerClient,
    public_base_url: String,
}

/// Builder for [`AzureBackend`].
pub struct AzureBackendBuilder {
    account: Option<String>,
    container: Option<String>,
    access_key: Option<String>,
    public_base_url: Option<String>,
}

impl AzureBackend {
    pub fn builder() -> AzureBackendBuilder {
        AzureBackendBuilder {
            account: None,
            container: None,
            access_key: None,
            public_base_url: None,
        }
    }
}

impl AzureBackendBuilder {
    pub fn account(mut self, account: &str) -> Self {
        self.account = Some(account.to_string());
        self
    }

    pub fn container(mut self, container: &str) -> Self {
        self.container = Some(container.to_string());
        self
    }

    pub fn access_key(mut self, key: &str) -> Self {
        self.access_key = Some(key.to_string());
        self
    }

    pub fn public_base_url(mut self, url: &str) -> Self {
        self.public_base_url = Some(url.trim_end_matches('/').to_string());
        self
    }

    pub fn build(self) -> Result<AzureBackend, Error> {
        let account = self
            .account
            .ok_or_else(|| Error::ConfigError("account is required".into()))?;
        let container = self
            .container
            .ok_or_else(|| Error::ConfigError("container is required".into()))?;
        let access_key = self
            .access_key
            .ok_or_else(|| Error::ConfigError("access_key is required".into()))?;

        let creds = StorageCredentials::access_key(&account, access_key);
        let service = BlobServiceClient::new(&account, creds);
        let container_client = service.container_client(&container);

        let public_base_url = self
            .public_base_url
            .unwrap_or_else(|| format!("https://{account}.blob.core.windows.net/{container}"));

        Ok(AzureBackend {
            container_client,
            public_base_url,
        })
    }
}

impl StorageBackend for AzureBackend {
    async fn put_object(
        &self,
        key: &str,
        data: Bytes,
        content_type: &str,
        options: &PutOptions,
    ) -> Result<(), Error> {
        let mut builder = self
            .container_client
            .blob_client(key)
            .put_block_blob(data)
            .content_type(content_type.to_owned());

        if let Some(ref cd) = options.content_disposition {
            builder = builder.content_disposition(cd.clone());
        }

        if options.cache_control.is_some() {
            log::warn!("Azure backend does not apply cache_control for key: {key}");
        }

        builder
            .await
            .map_err(|e| Error::Backend(format!("Azure upload failed: {e}")))?;
        Ok(())
    }

    async fn get_object(&self, key: &str) -> Result<RawDownloadResult, Error> {
        self.get_object_limited(key, u64::MAX).await
    }

    /// Reads the blob properties first (stored content type and size, so an oversized blob is
    /// rejected before any body is read), then streams the body and stops once it exceeds the
    /// limit, in case the blob was replaced in between.
    async fn get_object_limited(
        &self,
        key: &str,
        max_bytes: u64,
    ) -> Result<RawDownloadResult, Error> {
        let blob = self.container_client.blob_client(key);
        let properties = blob
            .get_properties()
            .await
            .map_err(|e| download_error(key, &e))?
            .blob
            .properties;
        ensure_within(properties.content_length, max_bytes)?;

        let mut data =
            BytesMut::with_capacity(usize::try_from(properties.content_length).unwrap_or(0));
        let mut pages = blob.get().into_stream();
        while let Some(page) = pages.next().await {
            let mut body = page.map_err(|e| download_error(key, &e))?.data;
            while let Some(chunk) = body.next().await {
                let chunk = chunk.map_err(|e| download_error(key, &e))?;
                ensure_within((data.len() + chunk.len()) as u64, max_bytes)?;
                data.extend_from_slice(&chunk);
            }
        }
        let len = data.len() as i64;
        Ok(RawDownloadResult {
            data: data.freeze(),
            content_type: properties.content_type,
            content_length: Some(len),
        })
    }

    async fn delete_object(&self, key: &str) -> Result<(), Error> {
        match self.container_client.blob_client(key).delete().await {
            Ok(_) => Ok(()),
            Err(e) if is_blob_not_found(&e) => Ok(()),
            Err(e) => Err(Error::Backend(format!("Azure delete failed: {e}"))),
        }
    }

    async fn exists(&self, key: &str) -> Result<bool, Error> {
        match self
            .container_client
            .blob_client(key)
            .get_properties()
            .await
        {
            Ok(_) => Ok(true),
            Err(e) if is_blob_not_found(&e) => Ok(false),
            Err(e) => Err(Error::Backend(format!("Azure exists check failed: {e}"))),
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
        self.container_client
            .list_blobs()
            .max_results(std::num::NonZeroU32::new(1).unwrap())
            .into_stream()
            .next()
            .await
            .transpose()
            .map_err(|e| Error::Backend(format!("Azure connection test failed: {e}")))?;
        Ok(())
    }
}

/// A 404 means the blob is missing unless Azure names another cause: `ContainerNotFound` is a
/// configuration problem and must not look like a missing object. A 404 without an error code
/// (a HEAD response has no body to carry one) is treated as a missing blob, as before 0.3.
fn is_blob_not_found(e: &azure_storage::Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::HttpResponse { status, error_code }
            if u16::from(*status) == 404 && matches!(error_code.as_deref(), None | Some("BlobNotFound"))
    )
}

fn download_error(key: &str, e: &azure_storage::Error) -> Error {
    if is_blob_not_found(e) {
        Error::NotFound(key.to_string())
    } else {
        Error::Backend(format!("Azure download failed: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http_error(status: u16, code: Option<&str>) -> azure_storage::Error {
        let status = status.try_into().expect("valid status");
        ErrorKind::http_response(status, code.map(String::from)).into_error()
    }

    #[test]
    fn only_a_missing_blob_is_not_found() {
        assert!(is_blob_not_found(&http_error(404, Some("BlobNotFound"))));
        assert!(!is_blob_not_found(&http_error(
            404,
            Some("ContainerNotFound")
        )));
        assert!(is_blob_not_found(&http_error(404, None)));
        assert!(!is_blob_not_found(&http_error(403, Some("BlobNotFound"))));
        assert!(!is_blob_not_found(
            &ErrorKind::Other.into_error().context("BlobNotFound 404")
        ));
        assert!(matches!(
            download_error("k", &http_error(404, Some("ContainerNotFound"))),
            Error::Backend(_)
        ));
    }
}
