use once_cell::sync::Lazy;
use std::env;
use std::sync::Arc;

use aws_config::{Region, SdkConfig};
use aws_sdk_s3::Client as S3Client;
use aws_sdk_s3::config::{Credentials, SharedCredentialsProvider};
use aws_sdk_s3::error::SdkError;
use aws_sdk_s3::operation::head_object::HeadObjectError;
use aws_sdk_s3::operation::put_object::PutObjectOutput;
use aws_sdk_s3::primitives::ByteStream;

use bytes::Bytes;
use chrono::Utc;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat, ImageReader};
use std::io::Cursor;
use uuid::Uuid;

/// Allowed image MIME types for upload validation.
pub const ALLOWED_IMAGE_TYPES: &[&str] = &["image/jpeg", "image/png", "image/gif", "image/webp"];

/// Maximum file size in bytes (default: 5MB).
static MAX_FILE_SIZE: Lazy<usize> = Lazy::new(|| {
    env::var("S3_MAX_FILE_SIZE_MB")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .map(|mb| mb * 1024 * 1024)
        .unwrap_or(5 * 1024 * 1024)
});

/// Default bucket name from environment.
static DEFAULT_BUCKET: Lazy<String> =
    Lazy::new(|| env::var("S3_BUCKET_NAME").unwrap_or_else(|_| "crypsol-storage".to_string()));

/// Base URL for public access (CDN or S3 public URL).
static PUBLIC_BASE_URL: Lazy<String> = Lazy::new(|| {
    env::var("S3_PUBLIC_BASE_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            let region = env::var("S3_AWS_REGION").unwrap_or_else(|_| "us-east-1".to_string());
            let bucket = DEFAULT_BUCKET.clone();
            format!("https://{bucket}.s3.{region}.amazonaws.com")
        })
});

/// Profile image dimensions (full size).
pub const PROFILE_IMAGE_SIZE: u32 = 200;

/// Profile thumbnail dimensions.
pub const THUMBNAIL_SIZE: u32 = 50;

/// A globally shared S3 client. Credentials and region are loaded from environment variables.
///
/// # Panics
/// Panics if `S3_AWS_ACCESS_KEY` or `S3_AWS_SECRET_KEY` environment variables are not set.
/// This is intentional to fail fast rather than silently using invalid credentials.
static GLOBAL_S3_CLIENT: Lazy<Arc<S3Client>> = Lazy::new(|| {
    let region_str = env::var("S3_AWS_REGION").unwrap_or_else(|_| "us-east-1".to_string());
    let region = Region::new(region_str);

    let access_key = env::var("S3_AWS_ACCESS_KEY").unwrap_or_else(|_| {
        panic!(
            "S3_AWS_ACCESS_KEY environment variable is required. \
             Please set it before using crypsol_storage."
        )
    });

    let secret_key = env::var("S3_AWS_SECRET_KEY").unwrap_or_else(|_| {
        panic!(
            "S3_AWS_SECRET_KEY environment variable is required. \
             Please set it before using crypsol_storage."
        )
    });

    let credentials = Credentials::new(access_key, secret_key, None, None, "crypsol_storage");
    let creds_provider = SharedCredentialsProvider::new(credentials);

    let config = SdkConfig::builder()
        .region(region)
        .credentials_provider(creds_provider)
        .build();

    Arc::new(S3Client::new(&config))
});

/// Custom error type for storage-related failures.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Missing environment variable: {0}")]
    EnvVarMissing(String),

    #[error("AWS S3 error: {0}")]
    AwsS3(String),

    #[error("Invalid file type: {0}. Allowed types: {1}")]
    InvalidFileType(String, String),

    #[error("File size exceeds maximum allowed: {0} bytes (max: {1} bytes)")]
    FileTooLarge(usize, usize),

    #[error("Image processing error: {0}")]
    ImageProcessing(String),

    #[error("Invalid image dimensions")]
    InvalidDimensions,

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

/// Result of a successful image upload containing both URLs.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct UploadResult {
    /// Full-size image URL (200x200 for profile images).
    pub url: String,
    /// Thumbnail URL (50x50 for profile images).
    pub thumbnail_url: String,
    /// The S3 key for the full-size image.
    pub key: String,
    /// The S3 key for the thumbnail.
    pub thumbnail_key: String,
}

/// Result of a generic file upload.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct FileUploadResult {
    /// Public URL of the uploaded file.
    pub url: String,
    /// The S3 key of the uploaded file.
    pub key: String,
    /// Content type of the uploaded file.
    pub content_type: String,
}

/// Configuration for image upload operations.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ImageUploadConfig {
    /// Target width for the main image.
    pub width: u32,
    /// Target height for the main image.
    pub height: u32,
    /// Target width for the thumbnail.
    pub thumbnail_width: u32,
    /// Target height for the thumbnail.
    pub thumbnail_height: u32,
    /// S3 folder path (e.g., "profiles", "documents").
    pub folder: String,
    /// Whether to maintain aspect ratio.
    pub maintain_aspect_ratio: bool,
}

impl Default for ImageUploadConfig {
    fn default() -> Self {
        Self {
            width: PROFILE_IMAGE_SIZE,
            height: PROFILE_IMAGE_SIZE,
            thumbnail_width: THUMBNAIL_SIZE,
            thumbnail_height: THUMBNAIL_SIZE,
            folder: "profiles".to_string(),
            maintain_aspect_ratio: false,
        }
    }
}

/// Validates the content type against allowed image types.
pub fn validate_content_type(content_type: &str) -> Result<(), Error> {
    if !ALLOWED_IMAGE_TYPES.contains(&content_type) {
        return Err(Error::InvalidFileType(
            content_type.to_string(),
            ALLOWED_IMAGE_TYPES.join(", "),
        ));
    }
    Ok(())
}

/// Validates the file size against the maximum allowed.
pub fn validate_file_size(size: usize) -> Result<(), Error> {
    let max = *MAX_FILE_SIZE;
    if size > max {
        return Err(Error::FileTooLarge(size, max));
    }
    Ok(())
}

/// Generates a unique S3 key for file storage.
/// Format: {folder}/{date}/{uuid}.{extension}
pub fn generate_s3_key(folder: &str, extension: &str) -> String {
    let date = Utc::now().format("%Y/%m/%d");
    let uuid = Uuid::new_v4();
    format!("{folder}/{date}/{uuid}.{extension}")
}

/// Generates the thumbnail key from the main image key.
pub fn generate_thumbnail_key(key: &str) -> String {
    if let Some(pos) = key.rfind('.') {
        format!("{}_thumb{}", &key[..pos], &key[pos..])
    } else {
        format!("{key}_thumb")
    }
}

/// Returns the public URL for a given S3 key.
pub fn get_public_url(key: &str) -> String {
    format!("{}/{key}", *PUBLIC_BASE_URL)
}

/// Returns the default S3 bucket name.
pub fn get_default_bucket() -> &'static str {
    DEFAULT_BUCKET.as_str()
}

/// Returns the maximum file size in bytes.
pub fn get_max_file_size() -> usize {
    *MAX_FILE_SIZE
}

/// Loads and validates an image from bytes.
fn load_image(data: &[u8]) -> Result<DynamicImage, Error> {
    let reader = ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .map_err(|e| Error::ImageProcessing(format!("Failed to guess image format: {e}")))?;

    reader
        .decode()
        .map_err(|e| Error::ImageProcessing(format!("Failed to decode image: {e}")))
}

/// Resizes an image to the specified dimensions.
fn resize_image(
    img: &DynamicImage,
    width: u32,
    height: u32,
    maintain_aspect: bool,
) -> DynamicImage {
    if maintain_aspect {
        img.resize(width, height, FilterType::Lanczos3)
    } else {
        img.resize_exact(width, height, FilterType::Lanczos3)
    }
}

/// Encodes an image to the specified format and returns bytes.
fn encode_image(img: &DynamicImage, format: ImageFormat) -> Result<Vec<u8>, Error> {
    let mut buffer = Vec::new();
    let mut cursor = Cursor::new(&mut buffer);

    img.write_to(&mut cursor, format)
        .map_err(|e| Error::ImageProcessing(format!("Failed to encode image: {e}")))?;

    Ok(buffer)
}

/// Determines the image format from content type.
fn format_from_content_type(content_type: &str) -> ImageFormat {
    match content_type {
        "image/png" => ImageFormat::Png,
        "image/gif" => ImageFormat::Gif,
        "image/webp" => ImageFormat::WebP,
        _ => ImageFormat::Jpeg,
    }
}

/// Gets the file extension from content type.
fn extension_from_content_type(content_type: &str) -> &str {
    match content_type {
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "jpg",
    }
}

/// Uploads bytes to S3 with the specified key and content type.
async fn upload_to_s3(
    client: &S3Client,
    bucket: &str,
    key: &str,
    data: Vec<u8>,
    content_type: &str,
) -> Result<PutObjectOutput, Error> {
    let body = ByteStream::from(Bytes::from(data));

    client
        .put_object()
        .bucket(bucket)
        .key(key)
        .body(body)
        .content_type(content_type)
        .cache_control("max-age=31536000")
        .send()
        .await
        .map_err(|e| Error::AwsS3(format!("{e:?}")))
}

/// Uploads an image with a custom S3 key (full control over path).
/// Caller provides the exact key - no automatic path generation.
///
/// # Arguments
/// * `data` - Raw image bytes
/// * `content_type` - MIME type of the image
/// * `key` - Full S3 key (e.g., "profiles/1/2025-12-20.png")
/// * `width` - Target width for the main image
/// * `height` - Target height for the main image
/// * `thumbnail_width` - Target width for the thumbnail
/// * `thumbnail_height` - Target height for the thumbnail
pub async fn upload_image_with_key(
    data: &[u8],
    content_type: &str,
    key: &str,
    width: u32,
    height: u32,
    thumbnail_width: u32,
    thumbnail_height: u32,
) -> Result<UploadResult, Error> {
    validate_content_type(content_type)?;
    validate_file_size(data.len())?;

    let original = load_image(data)?;
    let format = format_from_content_type(content_type);

    let thumbnail_key = generate_thumbnail_key(key);

    let resized = resize_image(&original, width, height, false);
    let thumbnail = resize_image(&original, thumbnail_width, thumbnail_height, false);

    let main_bytes = encode_image(&resized, format)?;
    let thumb_bytes = encode_image(&thumbnail, format)?;

    let client = GLOBAL_S3_CLIENT.clone();
    let bucket = get_default_bucket();

    log::debug!("Uploading image to S3: {key}");
    upload_to_s3(&client, bucket, key, main_bytes, content_type).await?;

    log::debug!("Uploading thumbnail to S3: {thumbnail_key}");
    upload_to_s3(&client, bucket, &thumbnail_key, thumb_bytes, content_type).await?;

    let url = get_public_url(key);
    let thumbnail_url = get_public_url(&thumbnail_key);

    log::info!("Successfully uploaded image: {url}");

    Ok(UploadResult {
        url,
        thumbnail_url,
        key: key.to_string(),
        thumbnail_key,
    })
}

/// Uploads an image with custom configuration.
///
/// # Arguments
/// * `data` - Raw image bytes
/// * `content_type` - MIME type of the image
/// * `config` - Upload configuration including dimensions and folder
pub async fn upload_image_with_config(
    data: &[u8],
    content_type: &str,
    config: &ImageUploadConfig,
) -> Result<UploadResult, Error> {
    validate_content_type(content_type)?;
    validate_file_size(data.len())?;

    let original = load_image(data)?;
    let format = format_from_content_type(content_type);
    let extension = extension_from_content_type(content_type);

    let resized = resize_image(
        &original,
        config.width,
        config.height,
        config.maintain_aspect_ratio,
    );
    let thumbnail = resize_image(
        &original,
        config.thumbnail_width,
        config.thumbnail_height,
        config.maintain_aspect_ratio,
    );

    let main_bytes = encode_image(&resized, format)?;
    let thumb_bytes = encode_image(&thumbnail, format)?;

    let key = generate_s3_key(&config.folder, extension);
    let thumbnail_key = generate_thumbnail_key(&key);

    let client = GLOBAL_S3_CLIENT.clone();
    let bucket = get_default_bucket();

    log::debug!("Uploading main image to S3: {key}");
    upload_to_s3(&client, bucket, &key, main_bytes, content_type).await?;

    log::debug!("Uploading thumbnail to S3: {thumbnail_key}");
    upload_to_s3(&client, bucket, &thumbnail_key, thumb_bytes, content_type).await?;

    let url = get_public_url(&key);
    let thumbnail_url = get_public_url(&thumbnail_key);

    log::info!("Successfully uploaded image: {url}");

    Ok(UploadResult {
        url,
        thumbnail_url,
        key,
        thumbnail_key,
    })
}

/// Uploads a raw file to S3 without image processing.
///
/// # Arguments
/// * `data` - Raw file bytes
/// * `content_type` - MIME type of the file
/// * `folder` - S3 folder path
/// * `extension` - File extension
pub async fn upload_file(
    data: &[u8],
    content_type: &str,
    folder: &str,
    extension: &str,
) -> Result<FileUploadResult, Error> {
    validate_file_size(data.len())?;

    let key = generate_s3_key(folder, extension);
    let client = GLOBAL_S3_CLIENT.clone();
    let bucket = get_default_bucket();

    log::debug!("Uploading file to S3: {key}");
    upload_to_s3(&client, bucket, &key, data.to_vec(), content_type).await?;

    let url = get_public_url(&key);
    log::info!("Successfully uploaded file: {url}");

    Ok(FileUploadResult {
        url,
        key,
        content_type: content_type.to_string(),
    })
}

/// Deletes a file from S3 by its key.
///
/// # Arguments
/// * `key` - The S3 object key to delete
pub async fn delete_file(key: &str) -> Result<(), Error> {
    let client = GLOBAL_S3_CLIENT.clone();
    let bucket = get_default_bucket();

    log::debug!("Deleting file from S3: {key}");

    client
        .delete_object()
        .bucket(bucket)
        .key(key)
        .send()
        .await
        .map_err(|e| Error::AwsS3(format!("{e:?}")))?;

    log::info!("Successfully deleted file: {key}");
    Ok(())
}

/// Deletes an image and its associated thumbnail from S3.
///
/// # Arguments
/// * `key` - The main image S3 key (thumbnail key is auto-generated)
pub async fn delete_image_with_thumbnail(key: &str) -> Result<(), Error> {
    let thumbnail_key = generate_thumbnail_key(key);

    delete_file(key).await?;
    delete_file(&thumbnail_key).await?;

    Ok(())
}

/// Checks if a file exists in S3.
///
/// # Arguments
/// * `key` - The S3 object key to check
pub async fn file_exists(key: &str) -> Result<bool, Error> {
    let client = GLOBAL_S3_CLIENT.clone();
    let bucket = get_default_bucket();

    match client.head_object().bucket(bucket).key(key).send().await {
        Ok(_) => Ok(true),
        Err(sdk_error) => match &sdk_error {
            SdkError::ServiceError(service_err) => match service_err.err() {
                HeadObjectError::NotFound(_) => Ok(false),
                _ => Err(Error::AwsS3(format!("{sdk_error:?}"))),
            },
            _ => Err(Error::AwsS3(format!("{sdk_error:?}"))),
        },
    }
}

/// Generates a presigned URL for temporary access to a private object.
///
/// # Arguments
/// * `key` - The S3 object key
/// * `expires_in_secs` - Number of seconds until the URL expires (max: 604800 = 7 days)
pub async fn generate_presigned_url(key: &str, expires_in_secs: u64) -> Result<String, Error> {
    let client = GLOBAL_S3_CLIENT.clone();
    let bucket = get_default_bucket();

    log::debug!("Generating presigned URL for: {key} (expires in {expires_in_secs}s)");

    let presigned_request = client
        .get_object()
        .bucket(bucket)
        .key(key)
        .presigned(
            aws_sdk_s3::presigning::PresigningConfig::builder()
                .expires_in(std::time::Duration::from_secs(expires_in_secs))
                .build()
                .map_err(|e| Error::AwsS3(format!("Failed to build presigning config: {e}")))?,
        )
        .await
        .map_err(|e| Error::AwsS3(format!("Failed to generate presigned URL: {e}")))?;

    Ok(presigned_request.uri().to_string())
}

/// Extracts S3 key from a full URL.
///
/// # Arguments
/// * `url` - The full S3 URL
pub fn extract_key_from_url(url: &str) -> Option<String> {
    let base = PUBLIC_BASE_URL.as_str();
    if url.starts_with(base) {
        let key = url.strip_prefix(base)?.strip_prefix('/')?;
        Some(key.to_string())
    } else {
        None
    }
}
