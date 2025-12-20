use crypsol_storage::storage;

#[test]
fn test_validate_content_type_valid() {
    assert!(storage::validate_content_type("image/jpeg").is_ok());
    assert!(storage::validate_content_type("image/png").is_ok());
    assert!(storage::validate_content_type("image/gif").is_ok());
    assert!(storage::validate_content_type("image/webp").is_ok());
}

#[test]
fn test_validate_content_type_invalid() {
    assert!(storage::validate_content_type("application/pdf").is_err());
    assert!(storage::validate_content_type("text/plain").is_err());
    assert!(storage::validate_content_type("image/bmp").is_err());
}

#[test]
fn test_validate_file_size_within_limit() {
    let size = 1024 * 1024;
    assert!(storage::validate_file_size(size).is_ok());
}

#[test]
fn test_generate_s3_key_format() {
    let key = storage::generate_s3_key("profiles", "jpg");
    assert!(key.starts_with("profiles/"));
    assert!(key.ends_with(".jpg"));
    assert!(key.contains('/'));
}

#[test]
fn test_generate_thumbnail_key() {
    let key = "profiles/2025/01/21/abc123.jpg";
    let thumb = storage::generate_thumbnail_key(key);
    assert_eq!(thumb, "profiles/2025/01/21/abc123_thumb.jpg");
}

#[test]
fn test_generate_thumbnail_key_no_extension() {
    let key = "profiles/2025/01/21/abc123";
    let thumb = storage::generate_thumbnail_key(key);
    assert_eq!(thumb, "profiles/2025/01/21/abc123_thumb");
}

#[test]
fn test_get_public_url() {
    let key = "profiles/2025/01/21/test.jpg";
    let url = storage::get_public_url(key);
    assert!(url.contains(key));
    assert!(url.starts_with("https://"));
}

#[test]
fn test_image_upload_config_default() {
    let config = storage::ImageUploadConfig::default();
    assert_eq!(config.width, storage::PROFILE_IMAGE_SIZE);
    assert_eq!(config.height, storage::PROFILE_IMAGE_SIZE);
    assert_eq!(config.thumbnail_width, storage::THUMBNAIL_SIZE);
    assert_eq!(config.thumbnail_height, storage::THUMBNAIL_SIZE);
    assert_eq!(config.folder, "profiles");
    assert!(!config.maintain_aspect_ratio);
}

#[test]
fn test_allowed_image_types() {
    assert!(storage::ALLOWED_IMAGE_TYPES.contains(&"image/jpeg"));
    assert!(storage::ALLOWED_IMAGE_TYPES.contains(&"image/png"));
    assert!(storage::ALLOWED_IMAGE_TYPES.contains(&"image/gif"));
    assert!(storage::ALLOWED_IMAGE_TYPES.contains(&"image/webp"));
    assert!(!storage::ALLOWED_IMAGE_TYPES.contains(&"image/bmp"));
}

#[test]
fn test_constants() {
    assert_eq!(storage::PROFILE_IMAGE_SIZE, 200);
    assert_eq!(storage::THUMBNAIL_SIZE, 50);
}
