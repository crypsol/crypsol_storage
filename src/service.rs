use std::sync::Arc;

use bytes::Bytes;
use chrono::Utc;
use tokio::sync::Semaphore;

use crate::config::StorageConfig;
use crate::error::Error;
use crate::img::{self, Fit, Job, Processed};
use crate::traits::StorageBackend;
use crate::types::*;

/// High-level storage service that wraps a [`StorageBackend`] and adds
/// image processing, validation, atomic uploads, and download limits.
pub struct StorageService<B: StorageBackend> {
    backend: B,
    config: StorageConfig,
    image_jobs: Arc<Semaphore>,
}

impl<B: StorageBackend> StorageService<B> {
    pub fn new(backend: B, config: StorageConfig) -> Self {
        let permits = config
            .max_concurrent_image_jobs
            .clamp(1, Semaphore::MAX_PERMITS);
        Self {
            backend,
            config,
            image_jobs: Arc::new(Semaphore::new(permits)),
        }
    }

    /// Returns a reference to the underlying backend.
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Returns a reference to the service configuration.
    pub fn config(&self) -> &StorageConfig {
        &self.config
    }

    /// Rejects sizes outside `1..=max_image_dimension` and outputs whose RGBA buffer would not
    /// fit in `max_image_alloc`: the input limits alone still allow a 10000x10000 output.
    fn validate_output_dimensions(&self, width: u32, height: u32) -> Result<(), Error> {
        let max = self.config.max_image_dimension;
        if width == 0 || height == 0 || width > max || height > max {
            return Err(Error::InvalidDimensions(width, height, max));
        }
        let bytes = u64::from(width) * u64::from(height) * 4;
        if bytes > self.config.max_image_alloc {
            return Err(Error::ImageProcessing(format!(
                "Output image {width}x{height} needs {bytes} bytes, above max_image_alloc ({})",
                self.config.max_image_alloc
            )));
        }
        Ok(())
    }

    fn put_options(&self, cache_control: &str, content_disposition: Option<&str>) -> PutOptions {
        PutOptions {
            cache_control: Some(cache_control.to_string()),
            content_disposition: content_disposition.map(String::from),
        }
    }

    fn image_job(
        &self,
        content_type: &str,
        size: (u32, u32),
        thumbnail: (u32, u32),
        fit: Fit,
        jpeg_quality: u8,
    ) -> Result<Job, Error> {
        validate_content_type(content_type)?;
        self.validate_output_dimensions(size.0, size.1)?;
        self.validate_output_dimensions(thumbnail.0, thumbnail.1)?;
        Ok(Job {
            declared: img::format_from_content_type(content_type),
            strict_format: self.config.strict_content_type,
            max_alloc: self.config.max_image_alloc,
            max_dimension: self.config.max_image_dimension,
            size,
            thumbnail,
            fit,
            jpeg_quality,
        })
    }

    /// Decodes, resizes and encodes on Tokio's blocking pool (hundreds of milliseconds of CPU
    /// for a phone photo must not stall the async worker), at most
    /// `max_concurrent_image_jobs` at a time.
    async fn process_image(&self, data: &[u8], job: Job) -> Result<Processed, Error> {
        validate_file_size(data.len(), self.config.max_file_size)?;
        let permit = Arc::clone(&self.image_jobs)
            .acquire_owned()
            .await
            .map_err(|e| Error::ImageProcessing(format!("Image task failed: {e}")))?;
        let input = Bytes::copy_from_slice(data);
        tokio::task::spawn_blocking(move || {
            // Held by the blocking task, so a cancelled upload still counts until its CPU work
            // really ends.
            let _permit = permit;
            img::process(&input, &job)
        })
        .await
        .map_err(|e| Error::ImageProcessing(format!("Image task failed: {e}")))?
    }

    /// Deletes an object written by an upload that failed half way. A failure only leaves an
    /// orphan behind, so it is logged rather than replacing the upload error.
    async fn remove_orphan(&self, key: &str) {
        if let Err(e) = self.backend.delete_object(key).await {
            log::warn!("Could not remove {key} after a failed upload, it is orphaned: {e}");
        }
    }

    fn upload_result(&self, key: String, thumbnail_key: String) -> UploadResult {
        UploadResult {
            url: self.backend.public_url(&key),
            thumbnail_url: self.backend.public_url(&thumbnail_key),
            key,
            thumbnail_key,
        }
    }

    /// Uploads an image with a caller-supplied key, resized exactly to the given sizes.
    ///
    /// The key may already hold an image, so nothing is ever deleted: the thumbnail is written
    /// first and the main image second. If the thumbnail fails nothing visible changed; if the
    /// main image fails the previous main image stays and only the thumbnail is new. Either
    /// way the error is returned and a retry converges. Objects get
    /// [`StorageConfig::overwrite_cache_control`] so caches do not keep a replaced image.
    #[allow(clippy::too_many_arguments)]
    pub async fn upload_image_with_key(
        &self,
        data: &[u8],
        content_type: &str,
        key: &str,
        width: u32,
        height: u32,
        thumbnail_width: u32,
        thumbnail_height: u32,
    ) -> Result<UploadResult, Error> {
        let job = self.image_job(
            content_type,
            (width, height),
            (thumbnail_width, thumbnail_height),
            Fit::Exact,
            DEFAULT_JPEG_QUALITY,
        )?;
        validate_key(key)?;
        let processed = self.process_image(data, job).await?;

        let thumbnail_key = generate_thumbnail_key(key);
        let options = self.put_options(&self.config.overwrite_cache_control, None);
        log::debug!("Uploading thumbnail {thumbnail_key}, then image {key}");
        self.backend
            .put_object(
                &thumbnail_key,
                Bytes::from(processed.thumbnail),
                content_type,
                &options,
            )
            .await?;
        self.backend
            .put_object(key, Bytes::from(processed.main), content_type, &options)
            .await?;
        log::info!("Uploaded image {key}");

        Ok(self.upload_result(key.to_string(), thumbnail_key))
    }

    /// Uploads an image using an [`ImageUploadConfig`] under a newly generated unique key.
    ///
    /// The key is new, so image and thumbnail are stored concurrently and, if either upload
    /// fails, the other one is deleted so no orphaned object remains. Objects get
    /// [`StorageConfig::default_cache_control`], which suits keys that never change content.
    pub async fn upload_image_with_config(
        &self,
        data: &[u8],
        content_type: &str,
        config: &ImageUploadConfig,
    ) -> Result<UploadResult, Error> {
        let fit = if config.crop_to_fill {
            Fit::Cover
        } else if config.maintain_aspect_ratio {
            Fit::Contain
        } else {
            Fit::Exact
        };
        let job = self.image_job(
            content_type,
            (config.width, config.height),
            (config.thumbnail_width, config.thumbnail_height),
            fit,
            config.jpeg_quality,
        )?;
        let key = generate_storage_key(
            &config.folder,
            img::extension_from_content_type(content_type),
        );
        validate_key(&key)?;
        let processed = self.process_image(data, job).await?;

        let thumbnail_key = generate_thumbnail_key(&key);
        let options = self.put_options(&self.config.default_cache_control, None);
        log::debug!("Uploading image {key} and thumbnail {thumbnail_key}");
        let (main, thumb) = tokio::join!(
            self.backend
                .put_object(&key, Bytes::from(processed.main), content_type, &options),
            self.backend.put_object(
                &thumbnail_key,
                Bytes::from(processed.thumbnail),
                content_type,
                &options
            ),
        );
        match (main, thumb) {
            (Ok(()), Ok(())) => {}
            (Err(e), Ok(())) => {
                log::warn!("Image upload failed, removing thumbnail {thumbnail_key}");
                self.remove_orphan(&thumbnail_key).await;
                return Err(e);
            }
            (Ok(()), Err(e)) => {
                log::warn!("Thumbnail upload failed, removing image {key}");
                self.remove_orphan(&key).await;
                return Err(e);
            }
            (Err(e), Err(thumb_error)) => {
                log::warn!("Thumbnail upload {thumbnail_key} also failed: {thumb_error}");
                return Err(e);
            }
        }
        log::info!("Uploaded image {key}");

        Ok(self.upload_result(key, thumbnail_key))
    }

    /// Uploads a raw file without image processing.
    ///
    /// Sets `Content-Disposition: attachment` to prevent browsers from
    /// rendering uploaded content inline (mitigates stored-XSS).
    pub async fn upload_file(
        &self,
        data: &[u8],
        content_type: &str,
        folder: &str,
        extension: &str,
    ) -> Result<FileUploadResult, Error> {
        validate_file_size(data.len(), self.config.max_file_size)?;

        let key = generate_storage_key(folder, extension);
        validate_key(&key)?;
        let options = self.put_options(&self.config.default_cache_control, Some("attachment"));

        log::debug!("Uploading file: {key}");
        self.backend
            .put_object(&key, Bytes::copy_from_slice(data), content_type, &options)
            .await?;

        log::info!("Successfully uploaded file: {key}");

        Ok(FileUploadResult {
            url: self.backend.public_url(&key),
            key,
            content_type: content_type.to_string(),
        })
    }

    /// Downloads an object of at most `max_download_size` bytes. Backends that report the size
    /// up front reject oversized objects before reading the body.
    pub async fn download_object(&self, key: &str) -> Result<DownloadResult, Error> {
        validate_key(key)?;
        log::debug!("Downloading object: {key}");

        let raw = self
            .backend
            .get_object_limited(key, self.config.max_download_size)
            .await?;
        log::info!("Downloaded object: {key} ({} bytes)", raw.data.len());

        Ok(DownloadResult {
            data: raw.data,
            content_type: raw.content_type,
            content_length: raw.content_length,
        })
    }

    /// Deletes a single object.
    pub async fn delete_file(&self, key: &str) -> Result<(), Error> {
        validate_key(key)?;
        log::debug!("Deleting file: {key}");
        self.backend.delete_object(key).await?;
        log::info!("Deleted file: {key}");
        Ok(())
    }

    /// Deletes an image and its associated thumbnail concurrently.
    ///
    /// Both deletions are attempted independently so a failure in one does
    /// not prevent the other from being attempted.
    pub async fn delete_image_with_thumbnail(&self, key: &str) -> Result<(), Error> {
        validate_key(key)?;
        let thumbnail_key = generate_thumbnail_key(key);

        let (main_result, thumb_result) = tokio::join!(
            self.backend.delete_object(key),
            self.backend.delete_object(&thumbnail_key),
        );

        if main_result.is_err() {
            if let Err(ref te) = thumb_result {
                log::warn!("Thumbnail deletion also failed for {thumbnail_key}: {te}");
            }
            return main_result;
        }

        thumb_result
    }

    /// Checks whether an object exists.
    pub async fn file_exists(&self, key: &str) -> Result<bool, Error> {
        validate_key(key)?;
        self.backend.exists(key).await
    }

    /// Generates a presigned GET URL.
    pub async fn presigned_get_url(
        &self,
        key: &str,
        expires_in_secs: u64,
    ) -> Result<String, Error> {
        validate_key(key)?;
        validate_expiry(expires_in_secs)?;
        self.backend.presigned_get_url(key, expires_in_secs).await
    }

    /// Generates a presigned PUT URL for an upload of exactly `content_length` bytes
    /// (at most `max_file_size`).
    ///
    /// The signature binds the content type, the length, the backend's server-side encryption
    /// and, for anything that is not an allowed image type, `Content-Disposition: attachment`
    /// (so uploaded HTML or SVG is not rendered inline). The client must send every header in
    /// [`PresignedUploadResult::required_headers`] with its PUT.
    pub async fn presigned_upload_url(
        &self,
        key: &str,
        content_type: &str,
        content_length: u64,
        expires_in_secs: u64,
    ) -> Result<PresignedUploadResult, Error> {
        validate_key(key)?;
        validate_expiry(expires_in_secs)?;
        validate_file_size(
            usize::try_from(content_length).unwrap_or(usize::MAX),
            self.config.max_file_size,
        )?;
        let content_disposition =
            (!ALLOWED_IMAGE_TYPES.contains(&content_type)).then_some("attachment");

        let (presigned_url, required_headers) = self
            .backend
            .presigned_put_url(
                key,
                content_type,
                content_length,
                content_disposition,
                expires_in_secs,
            )
            .await?;
        let public_url = self.backend.public_url(key);
        // Safe cast: validate_expiry guarantees <= 604_800 which fits in i64.
        let expires_at = Utc::now().timestamp() + expires_in_secs as i64;

        Ok(PresignedUploadResult {
            presigned_url,
            key: key.to_string(),
            public_url,
            expires_at,
            required_headers,
        })
    }

    /// Returns the public URL for a given key.
    pub fn public_url(&self, key: &str) -> String {
        self.backend.public_url(key)
    }

    /// Verifies that the underlying backend is reachable and credentials
    /// are valid.
    pub async fn test_connection(&self) -> Result<(), Error> {
        log::debug!("Testing backend connection");
        self.backend.test_connection().await
    }

    /// Extracts the storage key from a full public URL, undoing the percent-encoding applied
    /// by [`public_url`](Self::public_url).
    pub fn extract_key_from_url(&self, url: &str) -> Option<String> {
        let base = self.backend.public_url("");
        let path = url
            .strip_prefix(base.trim_end_matches('/'))?
            .strip_prefix('/')?;
        decode_key_path(path)
    }
}

#[cfg(all(test, feature = "local"))]
mod tests {
    use std::io::Cursor;
    use std::time::Duration;

    use super::*;
    use crate::backends::local::LocalBackend;

    fn service(dir: &std::path::Path, jobs: usize) -> StorageService<LocalBackend> {
        StorageService::new(
            LocalBackend::new(dir, "http://localhost/files"),
            StorageConfig {
                max_concurrent_image_jobs: jobs,
                ..StorageConfig::default()
            },
        )
    }

    #[tokio::test]
    async fn image_jobs_wait_for_a_free_slot() {
        let dir = tempfile::tempdir().expect("tmp");
        let svc = service(dir.path(), 1);
        let mut jpeg = Cursor::new(Vec::new());
        image::RgbImage::new(20, 20)
            .write_to(&mut jpeg, image::ImageFormat::Jpeg)
            .expect("jpeg");
        let config = ImageUploadConfig::default();

        let busy = Arc::clone(&svc.image_jobs)
            .acquire_owned()
            .await
            .expect("permit");
        let upload = svc.upload_image_with_config(jpeg.get_ref(), "image/jpeg", &config);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), upload)
                .await
                .is_err(),
            "an upload must wait while every slot is taken"
        );
        drop(busy);
        svc.upload_image_with_config(jpeg.get_ref(), "image/jpeg", &config)
            .await
            .expect("upload once a slot is free");
    }

    #[test]
    fn zero_image_jobs_still_allows_one() {
        let dir = tempfile::tempdir().expect("tmp");
        assert_eq!(service(dir.path(), 0).image_jobs.available_permits(), 1);
    }
}
