use bytes::Bytes;
use chrono::Utc;
use uuid::Uuid;

use crate::error::Error;

/// Allowed image MIME types for upload validation.
pub const ALLOWED_IMAGE_TYPES: &[&str] = &["image/jpeg", "image/png", "image/gif", "image/webp"];

/// Maximum presigned URL expiry in seconds (7 days).
pub const MAX_PRESIGN_EXPIRY_SECS: u64 = 604_800;

/// Profile image dimensions (full size).
pub const PROFILE_IMAGE_SIZE: u32 = 200;

/// Profile thumbnail dimensions.
pub const THUMBNAIL_SIZE: u32 = 50;

/// JPEG quality used when none is configured.
pub const DEFAULT_JPEG_QUALITY: u8 = 85;

/// Longest key accepted (S3 and GCS limit object names to 1024 bytes).
pub const MAX_KEY_BYTES: usize = 1024;

/// Options for object upload.
#[derive(Debug, Clone, Default)]
pub struct PutOptions {
    /// Content-Disposition header value (e.g. "attachment").
    pub content_disposition: Option<String>,
    /// Cache-Control header value (e.g. "max-age=31536000").
    pub cache_control: Option<String>,
}

/// Raw result from a storage backend `get_object` call.
#[derive(Debug, Clone)]
pub struct RawDownloadResult {
    pub data: Bytes,
    pub content_type: String,
    pub content_length: Option<i64>,
}

/// Result of a successful image upload containing both URLs.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct UploadResult {
    pub url: String,
    pub thumbnail_url: String,
    pub key: String,
    pub thumbnail_key: String,
}

/// Result of a generic file upload.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct FileUploadResult {
    pub url: String,
    pub key: String,
    pub content_type: String,
}

/// Result of downloading an object.
///
/// Serde serialization skips the `data` field since raw bytes are not
/// meaningful in JSON; use this struct in-process and serialize metadata only.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DownloadResult {
    #[cfg_attr(feature = "serde", serde(skip))]
    pub data: Bytes,
    pub content_type: String,
    pub content_length: Option<i64>,
}

/// Configuration for image upload operations.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ImageUploadConfig {
    pub width: u32,
    pub height: u32,
    pub thumbnail_width: u32,
    pub thumbnail_height: u32,
    pub folder: String,
    /// Keep the aspect ratio and fit inside the box (ignored when `crop_to_fill` is set).
    pub maintain_aspect_ratio: bool,
    /// Keep the aspect ratio, fill the whole box and crop the overflow around the centre.
    /// Usually what avatars and cards want.
    pub crop_to_fill: bool,
    /// JPEG quality 1..=100 (default 85). Other formats ignore it.
    pub jpeg_quality: u8,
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
            crop_to_fill: false,
            jpeg_quality: DEFAULT_JPEG_QUALITY,
        }
    }
}

/// Result of a presigned upload URL generation.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PresignedUploadResult {
    pub presigned_url: String,
    pub key: String,
    pub public_url: String,
    pub expires_at: i64,
    /// Headers covered by the signature, as `(name, value)`. The client must send exactly
    /// these with its PUT or the storage provider rejects the upload.
    pub required_headers: Vec<(String, String)>,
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

/// Validates the file size against the provided maximum.
pub fn validate_file_size(size: usize, max: usize) -> Result<(), Error> {
    if size > max {
        return Err(Error::FileTooLarge(size, max));
    }
    Ok(())
}

/// Validates presigned URL expiry is within the 7-day limit.
pub fn validate_expiry(expires_in_secs: u64) -> Result<(), Error> {
    if expires_in_secs == 0 || expires_in_secs > MAX_PRESIGN_EXPIRY_SECS {
        return Err(Error::InvalidExpiry(
            expires_in_secs,
            MAX_PRESIGN_EXPIRY_SECS,
        ));
    }
    Ok(())
}

/// Rejects keys that are empty, too long, absolute, contain `.`/`..` segments, empty
/// segments, backslashes or control characters. Such keys can escape a prefix on
/// filesystem-like backends or create objects that tools and URLs handle inconsistently.
pub fn validate_key(key: &str) -> Result<(), Error> {
    let problem = if key.is_empty() {
        Some("must not be empty")
    } else if key.len() > MAX_KEY_BYTES {
        Some("must be at most 1024 bytes")
    } else if key.starts_with('/') {
        Some("must not start with '/'")
    } else if key.chars().any(|c| c.is_control() || c == '\\') {
        Some("must not contain control characters or backslashes")
    } else if key
        .split('/')
        .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        Some("must not contain empty, '.' or '..' segments")
    } else {
        None
    };
    match problem {
        Some(reason) => Err(Error::InvalidKey(format!("{key:?} {reason}"))),
        None => Ok(()),
    }
}

/// Generates a unique storage key.
/// Format: `{folder}/{YYYY/MM/DD}/{uuid}.{extension}`
pub fn generate_storage_key(folder: &str, extension: &str) -> String {
    let date = Utc::now().format("%Y/%m/%d");
    let uuid = Uuid::new_v4();
    format!("{folder}/{date}/{uuid}.{extension}")
}

/// Generates the thumbnail key from the main image key by inserting `_thumb` before the
/// extension of the last path segment (`a/b.jpg` -> `a/b_thumb.jpg`, `a/b` -> `a/b_thumb`).
pub fn generate_thumbnail_key(key: &str) -> String {
    // Only the file name may change: a dot in a parent segment ("users/john.doe/avatar")
    // must not move the thumbnail under a different prefix.
    let name_start = key.rfind('/').map_or(0, |slash| slash + 1);
    match key[name_start..].rfind('.') {
        // A leading dot marks a hidden file (".hidden"), not an extension.
        Some(dot) if dot > 0 => {
            let (stem, extension) = key.split_at(name_start + dot);
            format!("{stem}_thumb{extension}")
        }
        _ => format!("{key}_thumb"),
    }
}

/// Percent-encodes a key for use as a URL path: RFC 3986 unreserved characters and `/` are
/// kept, everything else (`?`, `#`, spaces, non-ASCII) is encoded so it stays part of the path.
pub(crate) fn encode_key_path(key: &str) -> String {
    let mut encoded = String::with_capacity(key.len());
    for byte in key.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Reverses [`encode_key_path`]. Returns `None` for malformed escapes or non-UTF-8 results.
pub(crate) fn decode_key_path(path: &str) -> Option<String> {
    let mut decoded = Vec::with_capacity(path.len());
    let mut bytes = path.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            decoded.push(u8::try_from(high * 16 + low).ok()?);
        } else {
            decoded.push(byte);
        }
    }
    String::from_utf8(decoded).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_paths_round_trip() {
        for key in [
            "plain/file.jpg",
            "with space/a b.png",
            "hash#and?query/x.jpg",
            "unicode/caf\u{e9}/\u{1f600}.png",
            "percent/100%.txt",
            "a+b=c&d/e.jpg",
        ] {
            let encoded = encode_key_path(key);
            assert!(
                !encoded.contains([' ', '#', '?']) && encoded.is_ascii(),
                "{encoded}"
            );
            assert_eq!(decode_key_path(&encoded).as_deref(), Some(key));
        }
        assert_eq!(encode_key_path("a b/c#d?e"), "a%20b/c%23d%3Fe");
    }

    #[test]
    fn malformed_escapes_are_rejected() {
        assert_eq!(decode_key_path("a%2"), None);
        assert_eq!(decode_key_path("a%zz"), None);
        assert_eq!(decode_key_path("%FF"), None);
    }
}
