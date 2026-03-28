# Changelog

All notable changes to this project will be documented in this file.

Format based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
versioning follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.2.0] — 2026-03-28

### Added

- Multi-backend support via the `StorageBackend` trait:
  - `S3Backend` — AWS S3, Cloudflare R2, MinIO, any S3-compatible service
  - `GcsBackend` — Google Cloud Storage (official `google-cloud-storage` crate, gRPC-based)
  - `AzureBackend` — Azure Blob Storage
  - `LocalBackend` — local filesystem for dev/testing
- `StorageService<B>` — high-level service with image processing, validation, and download limits
- `StorageConfig` for upload/download/image limits and cache-control defaults
- Feature flags: `s3` (default), `gcs`, `azure`, `local`, `serde`
- `test_connection()` on `StorageBackend` trait and `StorageService` — verify credentials and reachability before serving traffic
- GCS: service-account JSON string credentials via `GcsBackendBuilder::credentials_json()`, plus ADC support
- GCS: full upload header support — `cache_control` and `content_disposition` applied during upload
- Presigned PUT URLs via `presigned_upload_url()`
- Expiry validation for presigned URLs (1s–7d range)
- Output dimension validation — resize targets are capped against `max_image_dimension`
- Image decompression limits via `image::Limits`
- Path-traversal protection in `LocalBackend`
- Concurrent image + thumbnail deletion with `tokio::join!`
- Download size guard in `download_object()`
- `Content-Disposition: attachment` on raw file uploads
- `extract_key_from_url()` helper
- `DownloadResult`, `PresignedUploadResult`, `RawDownloadResult` types
- `Error::InvalidDimensions`, `Error::InvalidExpiry`, `Error::PresignNotSupported`
- `#[non_exhaustive]` on `Error`
- `docs.rs` all-features metadata
- Tests for path traversal, dimension validation, download limits, test_connection

### Changed

- API is now `StorageService::method()` instead of free functions
- `Error::Backend` replaces provider-specific error variants
- `validate_file_size()` takes an explicit `max` parameter
- `generate_storage_key()` replaces `generate_s3_key()`
- Dimension validation runs before image decoding
- Image + thumbnail deletion runs concurrently
- Trailing slashes trimmed from `public_base_url` in all builders
- Dependencies updated, edition set to 2024

### Removed

- Global S3 client and `once_cell` / `aws-config` / `mime_guess` deps
- Env-var-based configuration (now explicit via builders)

### Security

- `LocalBackend` validates keys to prevent `../` path escape
- Output dimensions capped to prevent CPU/memory abuse
- No more `unsafe` code

## [0.1.0] — 2025-01-21

Initial release.

- AWS S3 backend
- Image upload with resize and thumbnail generation
- Raw file upload
- Content-type and file-size validation
- Presigned GET URLs
- Optional serde support

[0.2.0]: https://github.com/crypsol/crypsol_storage/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/crypsol/crypsol_storage/releases/tag/v0.1.0
