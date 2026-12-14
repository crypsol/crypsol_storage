# Crypsol Storage

Multi-cloud storage library for Rust. Upload files, process images, generate thumbnails — works with AWS S3, GCS, Azure Blob, Cloudflare R2, MinIO, and local filesystem.

[![Crates.io](https://img.shields.io/crates/v/crypsol_storage.svg)](https://crates.io/crates/crypsol_storage)
[![docs.rs](https://docs.rs/crypsol_storage/badge.svg)](https://docs.rs/crypsol_storage)
[![MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)

## Features

- Upload any file — PDFs, videos, ZIPs, whatever you need
- Image processing with automatic resize and thumbnail generation: SIMD Lanczos3 resize, EXIF
  orientation applied, exact / contain / cover (crop) fitting, configurable JPEG quality
- Image work runs on Tokio's blocking pool, so an upload never stalls other requests on the
  same async worker, with a bounded number of images processed at once
- Declared content type must match the real image format (blocks polyglot uploads)
- Supports JPEG, PNG, GIF, WebP
- Download size limits enforced before the body is read (all backends)
- S3: IAM role / default credential chain, timeouts and retries, SSE-S3 / SSE-KMS
- Presigned GET/PUT URLs for temporary access (S3); presigned PUTs bind size, encryption and
  `Content-Disposition`
- File size, image dimension, and content-type validation
- `test_connection()` on every backend — verify credentials and reachability before serving traffic
- Fully async with Tokio
- Optional serde support for API responses

## Installation

```toml
[dependencies]
crypsol_storage = "0.3"
```

Feature flags:

| Flag    | Default | Description |
|---------|---------|-------------|
| `s3`    | **yes** | AWS S3 / R2 / MinIO |
| `gcs`   | no      | Google Cloud Storage |
| `azure` | no      | Azure Blob Storage |
| `local` | no      | Local filesystem (dev/testing) |
| `serde` | no      | `Serialize`/`Deserialize` on result types |

```toml
crypsol_storage = { version = "0.3", features = ["s3", "local", "serde"] }
```

## Usage

### Setting up a backend

On AWS (EC2, ECS, Lambda) use the default credential chain so no static keys are needed:

```rust
use std::time::Duration;
use crypsol_storage::{S3Backend, S3Encryption};

let backend = S3Backend::builder()
    .region("me-central-1")
    .bucket("my-bucket")
    .server_side_encryption(S3Encryption::Kms { key_id: None })
    .timeouts(Duration::from_secs(30), Duration::from_secs(90)) // per attempt, whole call
    .max_attempts(3)
    .build_with_default_credentials()
    .await?;
```

With static keys:

```rust
use crypsol_storage::{S3Backend, StorageConfig, StorageService};

let backend = S3Backend::builder()
    .region("us-east-1")
    .bucket("my-bucket")
    .credentials("AKID...", "secret...")
    .build()?;

let service = StorageService::new(backend, StorageConfig::default());
```

R2, MinIO, or any S3-compatible service — just pass an endpoint:

```rust
let backend = S3Backend::builder()
    .region("auto")
    .bucket("my-bucket")
    .credentials("key", "secret")
    .endpoint("https://account.r2.cloudflarestorage.com")
    .public_base_url("https://cdn.example.com")
    .build()?;
```

### Uploading images

Images are resized and a thumbnail is generated automatically.

```rust
use crypsol_storage::ImageUploadConfig;

// Default: 200x200 main, 50x50 thumbnail
let result = service
    .upload_image_with_config(&image_bytes, "image/jpeg", &ImageUploadConfig::default())
    .await?;

println!("Image:     {}", result.url);
println!("Thumbnail: {}", result.thumbnail_url);
```

Custom dimensions:

```rust
let config = ImageUploadConfig {
    width: 800,
    height: 600,
    thumbnail_width: 150,
    thumbnail_height: 150,
    folder: "products".into(),
    maintain_aspect_ratio: true, // fit inside the box
    crop_to_fill: false,         // true: fill the box and crop the overflow (avatars, cards)
    jpeg_quality: 85,
};

let result = service
    .upload_image_with_config(&data, "image/png", &config)
    .await?;
```

Fixed, caller-chosen key (for example one avatar per user), resized exactly:

```rust
let result = service
    .upload_image_with_key(&data, "image/jpeg", "avatars/user-42.jpg", 200, 200, 50, 50)
    .await?;
```

The two image methods differ on failure because one may overwrite existing objects:

- `upload_image_with_config` writes to a new unique key: image and thumbnail are stored
  concurrently, and if one fails the other is deleted. Cache-Control is
  `default_cache_control` (one year by default).
- `upload_image_with_key` may overwrite an existing image, so it never deletes: the thumbnail
  is written first, then the image. If the thumbnail fails nothing changed; if the image fails
  the old image stays next to a new thumbnail. The error is returned and a retry converges.
  Cache-Control is `overwrite_cache_control` (`no-cache` by default) so caches revalidate.

The thumbnail key inserts `_thumb` before the extension of the last path segment:
`users/john.doe/avatar.png` becomes `users/john.doe/avatar_thumb.png`.

### Uploading files

Any file type works — PDF, MP4, ZIP, DOCX, etc. No processing, just a straight upload.

```rust
let result = service
    .upload_file(&pdf_bytes, "application/pdf", "documents", "pdf")
    .await?;

let result = service
    .upload_file(&video, "video/mp4", "media", "mp4")
    .await?;
```

### Download and delete

```rust
let file = service.download_object("docs/2026/03/28/report.pdf").await?;
println!("{} bytes", file.data.len());

service.delete_file("docs/2026/03/28/report.pdf").await?;

// Images: deletes both main and thumbnail
service.delete_image_with_thumbnail("profiles/2026/03/28/avatar.jpg").await?;
```

### Presigned URLs (S3 only)

```rust
let url = service.presigned_get_url("private/doc.pdf", 3600).await?;

// The client declares the exact size up front; it must be at most `max_file_size`.
let upload = service
    .presigned_upload_url("uploads/file.pdf", "application/pdf", pdf_len, 3600)
    .await?;

// The signature covers these headers, so the client must send every one of them with
// its PUT (e.g. content-type, content-length, content-disposition, SSE headers).
for (name, value) in &upload.required_headers {
    println!("{name}: {value}");
}
```

The signed request binds `Content-Type`, the exact `Content-Length`, the backend's
server-side encryption (and KMS key id), and `Content-Disposition: attachment` for anything
that is not an allowed image type. Browsers set `Content-Length` themselves (`fetch`/XHR do not
allow setting it), so from a browser send the other headers explicitly. GCS, Azure and local
return `Error::PresignNotSupported`.

### Connection check

Verify that credentials are valid and the bucket is reachable before serving traffic:

```rust
service.test_connection().await?;
```

## Other backends

### Google Cloud Storage

```rust
use crypsol_storage::{GcsBackend, StorageService, StorageConfig};

// Using Application Default Credentials (ADC)
let backend = GcsBackend::builder()
    .bucket("my-gcs-bucket")
    .build()
    .await?;
let service = StorageService::new(backend, StorageConfig::default());
```

Or authenticate with a service-account JSON key directly:

```rust
let json = std::fs::read_to_string("service-account.json")?;
let backend = GcsBackend::builder()
    .bucket("my-gcs-bucket")
    .credentials_json(json)
    .build()
    .await?;
```

### Azure Blob Storage

```rust
use crypsol_storage::{AzureBackend, StorageService, StorageConfig};

let backend = AzureBackend::builder()
    .account("myaccount")
    .container("mycontainer")
    .access_key("base64key...")
    .build()?;
let service = StorageService::new(backend, StorageConfig::default());
```

### Local filesystem

Good for development and tests.

```rust
use crypsol_storage::{LocalBackend, StorageService, StorageConfig};

let backend = LocalBackend::new("/tmp/storage", "http://localhost:8080/files");
let service = StorageService::new(backend, StorageConfig::default());
```

## Configuration

All limits are controlled through `StorageConfig`:

| Field                   | Default            | Description |
|-------------------------|--------------------|-------------|
| `max_file_size`         | 5 MB               | Max upload size |
| `max_download_size`     | 100 MB             | Max download size |
| `max_image_alloc`       | 50 MB              | Max decoded image memory; each output also needs `width * height * 4` bytes within it |
| `max_image_dimension`   | 10,000 px          | Max image dimension (input and output) |
| `default_cache_control` | `max-age=31536000` | Cache-Control for uploads under generated keys |
| `overwrite_cache_control` | `no-cache`       | Cache-Control for `upload_image_with_key` (keys that may be overwritten) |
| `strict_content_type`   | `true`             | Reject images whose real format differs from the declared type |
| `max_concurrent_image_jobs` | CPU parallelism (at least 1) | Images processed at once; further uploads wait asynchronously |

Keys passed to any method are validated: no empty, `.` or `..` segments, no leading `/`,
no backslashes or control characters, at most 1024 bytes (`Error::InvalidKey`).

Public URLs percent-encode each key segment (everything except RFC 3986 unreserved characters
and `/`), so keys containing spaces, `#`, `?` or non-ASCII characters stay valid URLs;
`extract_key_from_url` decodes them back.

If you want users to control upload size via env in your app:

```rust
let max_upload_mb: usize = std::env::var("STORAGE_MAX_UPLOAD_MB")
    .ok()
    .and_then(|v| v.parse::<usize>().ok())
    .unwrap_or(5);

let config = StorageConfig {
    max_file_size: max_upload_mb * 1024 * 1024,
    ..StorageConfig::default()
};
```

## Environment variables

Credentials are passed through builders, not read from env directly. Most apps will load them from the environment though — see [`example.env`](example.env) for a template.

```rust
let backend = S3Backend::builder()
    .region(&std::env::var("STORAGE_S3_REGION").unwrap())
    .bucket(&std::env::var("STORAGE_S3_BUCKET").unwrap())
    .credentials(
        &std::env::var("STORAGE_S3_ACCESS_KEY").unwrap(),
        &std::env::var("STORAGE_S3_SECRET_KEY").unwrap(),
    )
    .build()?;
```

| Variable | Backend | Required | Description |
|----------|---------|----------|-------------|
| `STORAGE_S3_REGION` | S3 / R2 / MinIO | yes | Region (`us-east-1`, `auto` for R2) |
| `STORAGE_S3_BUCKET` | S3 / R2 / MinIO | yes | Bucket name |
| `STORAGE_S3_ACCESS_KEY` | S3 / R2 / MinIO | yes | Access key ID |
| `STORAGE_S3_SECRET_KEY` | S3 / R2 / MinIO | yes | Secret access key |
| `STORAGE_S3_ENDPOINT` | R2 / MinIO | no | Custom endpoint URL |
| `STORAGE_S3_PUBLIC_URL` | S3 / R2 / MinIO | no | Public URL override (CDN) |
| `GOOGLE_APPLICATION_CREDENTIALS` | GCS | no | Path to service-account JSON (ADC) |
| `STORAGE_GCS_CREDENTIALS_JSON` | GCS | no | Raw service-account JSON string |
| `STORAGE_GCS_BUCKET` | GCS | yes | Bucket name |
| `STORAGE_GCS_PUBLIC_URL` | GCS | no | Public URL override |
| `STORAGE_AZURE_ACCOUNT` | Azure | yes | Account name |
| `STORAGE_AZURE_CONTAINER` | Azure | yes | Container name |
| `STORAGE_AZURE_ACCESS_KEY` | Azure | yes | Account key |
| `STORAGE_AZURE_PUBLIC_URL` | Azure | no | Public URL override |
| `STORAGE_LOCAL_BASE_DIR` | Local | yes | Storage directory |
| `STORAGE_LOCAL_PUBLIC_URL` | Local | yes | Base URL for file access |

## Error handling

```rust
use crypsol_storage::Error;

match service.upload_image_with_config(&data, ct, &cfg).await {
    Ok(result) => println!("Uploaded: {}", result.url),
    Err(Error::InvalidFileType(got, _)) => eprintln!("Bad type: {got}"),
    Err(Error::FileTooLarge(size, max)) => eprintln!("Too large: {size}/{max}"),
    Err(Error::InvalidDimensions(w, h, max)) => eprintln!("{w}x{h} exceeds {max}"),
    Err(Error::ImageProcessing(msg)) => eprintln!("Image error: {msg}"),
    Err(Error::NotFound(key)) => eprintln!("No such object: {key}"),
    Err(Error::InvalidKey(msg)) => eprintln!("Bad key: {msg}"),
    Err(Error::Backend(msg)) => eprintln!("Backend: {msg}"),
    Err(e) => eprintln!("{e}"),
}
```

## Backend parity

Not every backend supports every feature:

| Capability            | S3  | GCS     | Azure   | Local   |
|-----------------------|-----|---------|---------|---------|
| Upload headers        | yes | yes     | partial | no      |
| Download content-type | yes | yes     | yes     | guessed |
| Presigned URLs        | yes | no      | no      | no      |
| `Error::NotFound`     | yes | yes     | yes     | yes     |
| Size limit before read| yes | yes     | yes     | yes     |
| Server-side encryption| yes | provider default | provider default | no |
| test_connection()     | yes | yes     | yes     | yes     |

GCS, Azure and local treat deleting a missing object as success. On Azure a missing container
is reported as `Error::Backend`, never as a missing object.

## License

MIT — see [LICENSE](LICENSE).
