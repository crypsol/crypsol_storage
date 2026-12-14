# Changelog

All notable changes to this project will be documented in this file.

Format based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
versioning follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.3.0] — 2026-12-13

### Changed

- Image decode, resize and encode run on Tokio's blocking pool instead of the async worker.
  Measured (4000x3000 JPEG to 1200x900 + 200x150, release build): 414 ms to 93 ms per upload,
  and other tasks on the same single-threaded worker stalled 483 ms before, 2.2 ms now.
- Resizing uses `fast_image_resize` (SIMD Lanczos3); the thumbnail is derived from the resized
  image when the shapes allow it.
- `upload_image_with_config` (new generated key) uploads image and thumbnail concurrently; if
  either fails the other is deleted. A failed cleanup delete is logged at `warn` with the key
  instead of being silently ignored, and the upload error is returned.
- **Breaking:** `upload_image_with_key` (caller-supplied key that may already exist) uploads the
  thumbnail first, then the image, and never deletes. Before, a failed thumbnail upload deleted
  the freshly overwritten image and left the key with no image at all.
- **Breaking:** `presigned_upload_url` takes the declared `content_length` (validated against
  `max_file_size`); `StorageBackend::presigned_put_url` takes `content_length` and
  `content_disposition` and returns the URL plus the signed headers. S3 signs
  `Content-Length`, the configured SSE (and KMS key id) and, for non-image content types,
  `Content-Disposition: attachment`.
- **Breaking:** `generate_thumbnail_key` only looks at the last path segment. Before,
  `users/john.doe/avatar` gave `users/john_thumb.doe/avatar`, outside the caller's prefix; now
  it gives `users/john.doe/avatar_thumb`, and dotfiles such as `a/.hidden` give
  `a/.hidden_thumb`.
- Public URLs percent-encode key segments (spaces, `#`, `?`, non-ASCII); `extract_key_from_url`
  decodes them.
- EXIF orientation is applied, so phone photos are no longer sideways.
- **Breaking:** images whose real format differs from the declared content type are rejected
  (`StorageConfig::strict_content_type`, default `true`).
- JPEG output flattens transparency onto white (transparent PNG sent as JPEG used to fail) and
  uses `ImageUploadConfig::jpeg_quality` (default 85).
- `tokio` features reduced to `rt`, `macros`, `fs`, `sync`.
- The `gcs` feature depends directly on `google-cloud-gax` (already a transitive dependency) for
  typed error codes.
- Output sizes must fit `max_image_alloc` (`width * height * 4` bytes, main and thumbnail)
  before any decoding; a 10000x10000 output (~381 MiB) is rejected by default.
- JPEG encoding of RGB and grayscale images no longer copies the image first.

### Added

- `ImageUploadConfig::crop_to_fill` (cover-and-crop) and `jpeg_quality`.
- `StorageConfig::max_concurrent_image_jobs` (default: available CPU parallelism, at least 1)
  bounds concurrent image processing; further uploads wait asynchronously.
- `StorageConfig::overwrite_cache_control` (default `no-cache`) for `upload_image_with_key`, so
  CDNs do not serve a replaced image for a year; generated keys keep `default_cache_control`.
- `PresignedUploadResult::required_headers`: headers the client must send with the presigned PUT.
- `StorageBackend::get_object_limited` (default method); S3, GCS, Azure and local reject
  oversized objects before reading the body, and S3, GCS and Azure stop reading if the body
  exceeds the limit anyway.
- `Error::NotFound` (all backends) and `Error::InvalidKey`; `validate_key`, `MAX_KEY_BYTES`,
  `DEFAULT_JPEG_QUALITY`.
- S3: `build_with_default_credentials()` (environment, profile, web identity, ECS, EC2 instance
  profile), `connect_timeout`, `timeouts`, `max_attempts`, `server_side_encryption` (SSE-S3 /
  SSE-KMS).

### Fixed

- Keys are validated on every operation (no `..`, leading `/`, empty segments, backslashes or
  control characters).
- Local backend writes atomically (temporary file + rename), treats deleting a missing object as
  success, and reports missing objects as `NotFound`.
- GCS and Azure detect missing objects from typed error status instead of searching the error
  text for "404". On Azure a 404 named `ContainerNotFound` (or any code other than
  `BlobNotFound`) is a backend error; a 404 without an error code is still a missing blob.
  Deleting a missing object succeeds on both. On GCS a missing bucket also reports "not found",
  so call `test_connection()` at startup to catch a misconfigured bucket.
- GCS takes the content type from the read response instead of a second metadata request.
  Azure returns the stored content type instead of `application/octet-stream`; to get it and the
  size before downloading, every Azure download now makes two requests (HEAD, then GET).

### Migration notes

- Thumbnail keys: for caller-supplied keys whose last segment has no extension but a parent
  segment contains a dot (e.g. `users/john.doe/avatar`), 0.2 stored the thumbnail at
  `users/john_thumb.doe/avatar`; 0.3 uses `users/john.doe/avatar_thumb`. Thumbnails written by 0.2
  under such keys are not found or deleted by 0.3 and need a one-off cleanup.
- `public_url` percent-encodes key segments and `extract_key_from_url` decodes them. A 0.2-era URL
  whose key contained a raw `%` no longer extracts.
- `max_concurrent_image_jobs` limits each `StorageService` instance, not the process: share one
  instance (e.g. in an `Arc`) for a process-wide limit.
- Browsers set `Content-Length` themselves (`fetch`/XHR forbid setting it); send the other
  `required_headers` of a presigned upload explicitly.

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
