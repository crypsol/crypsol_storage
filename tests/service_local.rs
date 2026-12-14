//! StorageService end to end on the local backend.
#![cfg(feature = "local")]

use std::io::Cursor;
use std::sync::Mutex;

use bytes::Bytes;
use crypsol_storage::{
    Error, ImageUploadConfig, LocalBackend, PutOptions, RawDownloadResult, StorageBackend,
    StorageConfig, StorageService, UploadResult,
};
use image::{GenericImageView, ImageFormat, RgbImage};

fn jpeg(width: u32, height: u32) -> Vec<u8> {
    let img = RgbImage::from_fn(width, height, |x, y| {
        image::Rgb([(x % 256) as u8, (y % 256) as u8, 90])
    });
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Jpeg).expect("jpeg");
    out.into_inner()
}

fn png(width: u32, height: u32) -> Vec<u8> {
    let img = RgbImage::from_pixel(width, height, image::Rgb([1, 2, 3]));
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Png).expect("png");
    out.into_inner()
}

fn service(dir: &std::path::Path) -> StorageService<LocalBackend> {
    StorageService::new(
        LocalBackend::new(dir, "http://localhost/files"),
        StorageConfig::default(),
    )
}

#[tokio::test]
async fn uploads_resized_image_and_thumbnail() {
    let dir = tempfile::tempdir().expect("tmp");
    let svc = service(dir.path());
    let config = ImageUploadConfig {
        width: 120,
        height: 80,
        thumbnail_width: 30,
        thumbnail_height: 20,
        crop_to_fill: true,
        ..ImageUploadConfig::default()
    };
    let result = svc
        .upload_image_with_config(&jpeg(600, 300), "image/jpeg", &config)
        .await
        .expect("upload");

    let main = svc.download_object(&result.key).await.expect("main");
    let thumb = svc
        .download_object(&result.thumbnail_key)
        .await
        .expect("thumb");
    assert_eq!(
        image::load_from_memory(&main.data)
            .expect("decode")
            .dimensions(),
        (120, 80)
    );
    assert_eq!(
        image::load_from_memory(&thumb.data)
            .expect("decode")
            .dimensions(),
        (30, 20)
    );
    assert_eq!(main.content_type, "image/jpeg");
    assert!(result.url.starts_with("http://localhost/files/profiles/"));
}

#[tokio::test]
async fn rejects_content_that_does_not_match_its_declared_type() {
    let dir = tempfile::tempdir().expect("tmp");
    let svc = service(dir.path());
    let err = svc
        .upload_image_with_config(&png(50, 50), "image/jpeg", &ImageUploadConfig::default())
        .await
        .expect_err("mismatch");
    assert!(matches!(err, Error::InvalidFileType(..)), "{err:?}");

    let lenient = StorageService::new(
        LocalBackend::new(dir.path(), "http://localhost/files"),
        StorageConfig {
            strict_content_type: false,
            ..StorageConfig::default()
        },
    );
    assert!(
        lenient
            .upload_image_with_config(&png(50, 50), "image/jpeg", &ImageUploadConfig::default())
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn rejects_unsafe_keys_everywhere() {
    let dir = tempfile::tempdir().expect("tmp");
    let svc = service(dir.path());
    for key in [
        "../escape.jpg",
        "/abs.jpg",
        "a//b.jpg",
        "a/./b.jpg",
        "",
        "a\\b.jpg",
    ] {
        let err = svc
            .upload_image_with_key(&jpeg(20, 20), "image/jpeg", key, 10, 10, 5, 5)
            .await
            .expect_err(key);
        assert!(matches!(err, Error::InvalidKey(_)), "{key}: {err:?}");
        assert!(
            matches!(svc.download_object(key).await, Err(Error::InvalidKey(_))),
            "{key}"
        );
        assert!(
            matches!(svc.delete_file(key).await, Err(Error::InvalidKey(_))),
            "{key}"
        );
    }
}

#[tokio::test]
async fn downloads_respect_limits_and_report_missing_objects() {
    let dir = tempfile::tempdir().expect("tmp");
    let backend = LocalBackend::new(dir.path(), "http://localhost/files");
    backend
        .put_object(
            "docs/big.bin",
            Bytes::from(vec![7u8; 4096]),
            "application/octet-stream",
            &PutOptions::default(),
        )
        .await
        .expect("put");
    let svc = StorageService::new(
        backend,
        StorageConfig {
            max_download_size: 1024,
            ..StorageConfig::default()
        },
    );

    assert!(matches!(
        svc.download_object("docs/big.bin").await,
        Err(Error::FileTooLarge(4096, 1024))
    ));
    assert!(matches!(
        svc.download_object("docs/missing.bin").await,
        Err(Error::NotFound(_))
    ));
    svc.delete_file("docs/missing.bin")
        .await
        .expect("deleting a missing object is not an error");
    assert!(!svc.file_exists("docs/missing.bin").await.expect("exists"));
    let leftovers: Vec<_> = std::fs::read_dir(dir.path().join("docs"))
        .expect("dir")
        .map(|e| e.expect("entry").file_name())
        .collect();
    assert_eq!(
        leftovers.len(),
        1,
        "atomic writes leave no temporary files: {leftovers:?}"
    );
}

fn is_thumbnail(key: &str) -> bool {
    key.contains("_thumb")
}

fn is_main(key: &str) -> bool {
    !is_thumbnail(key)
}

fn never(_: &str) -> bool {
    false
}

/// Local backend with injected faults: writes to keys matching `fail_put` fail, every delete
/// fails when `fail_delete` is set. Records deleted keys and the Cache-Control of each write.
struct Faulty {
    inner: LocalBackend,
    fail_put: fn(&str) -> bool,
    fail_delete: bool,
    deleted: Mutex<Vec<String>>,
    cache_control: Mutex<Vec<(String, Option<String>)>>,
}

impl Faulty {
    fn new(dir: &std::path::Path, fail_put: fn(&str) -> bool, fail_delete: bool) -> Self {
        Self {
            inner: LocalBackend::new(dir, "http://localhost/files"),
            fail_put,
            fail_delete,
            deleted: Mutex::new(Vec::new()),
            cache_control: Mutex::new(Vec::new()),
        }
    }

    fn deleted(&self) -> Vec<String> {
        self.deleted.lock().expect("lock").clone()
    }
}

impl StorageBackend for Faulty {
    async fn put_object(
        &self,
        key: &str,
        data: Bytes,
        content_type: &str,
        options: &PutOptions,
    ) -> Result<(), Error> {
        if (self.fail_put)(key) {
            return Err(Error::Backend("injected put failure".into()));
        }
        self.cache_control
            .lock()
            .expect("lock")
            .push((key.to_string(), options.cache_control.clone()));
        self.inner
            .put_object(key, data, content_type, options)
            .await
    }
    async fn get_object(&self, key: &str) -> Result<RawDownloadResult, Error> {
        self.inner.get_object(key).await
    }
    async fn delete_object(&self, key: &str) -> Result<(), Error> {
        self.deleted.lock().expect("lock").push(key.to_string());
        if self.fail_delete {
            return Err(Error::Backend("injected delete failure".into()));
        }
        self.inner.delete_object(key).await
    }
    async fn exists(&self, key: &str) -> Result<bool, Error> {
        self.inner.exists(key).await
    }
    async fn presigned_get_url(&self, key: &str, expires: u64) -> Result<String, Error> {
        self.inner.presigned_get_url(key, expires).await
    }
    async fn presigned_put_url(
        &self,
        key: &str,
        content_type: &str,
        content_length: u64,
        content_disposition: Option<&str>,
        expires: u64,
    ) -> Result<(String, Vec<(String, String)>), Error> {
        self.inner
            .presigned_put_url(
                key,
                content_type,
                content_length,
                content_disposition,
                expires,
            )
            .await
    }
    fn public_url(&self, key: &str) -> String {
        self.inner.public_url(key)
    }
    async fn test_connection(&self) -> Result<(), Error> {
        self.inner.test_connection().await
    }
}

async fn dimensions(dir: &std::path::Path, key: &str) -> (u32, u32) {
    let raw = service(dir).download_object(key).await.expect(key);
    image::load_from_memory(&raw.data)
        .expect("decode")
        .dimensions()
}

/// Stores a 20x20 image with a 10x10 thumbnail under `avatars/u1.jpg`.
async fn existing_avatar(dir: &std::path::Path) {
    service(dir)
        .upload_image_with_key(
            &jpeg(40, 40),
            "image/jpeg",
            "avatars/u1.jpg",
            20,
            20,
            10,
            10,
        )
        .await
        .expect("first upload");
}

async fn overwrite_avatar(svc: &StorageService<Faulty>) -> Result<UploadResult, Error> {
    svc.upload_image_with_key(
        &jpeg(40, 40),
        "image/jpeg",
        "avatars/u1.jpg",
        30,
        30,
        15,
        15,
    )
    .await
}

#[tokio::test]
async fn failed_thumbnail_removes_the_main_image_of_a_new_key() {
    let dir = tempfile::tempdir().expect("tmp");
    let svc = StorageService::new(
        Faulty::new(dir.path(), is_thumbnail, false),
        StorageConfig::default(),
    );
    let err = svc
        .upload_image_with_config(&jpeg(40, 40), "image/jpeg", &ImageUploadConfig::default())
        .await
        .expect_err("thumbnail fails");
    assert!(matches!(err, Error::Backend(_)));
    let deleted = svc.backend().deleted();
    assert_eq!(deleted.len(), 1, "{deleted:?}");
    assert!(is_main(&deleted[0]));
    assert!(
        !svc.file_exists(&deleted[0]).await.expect("exists"),
        "no orphaned main image"
    );
}

#[tokio::test]
async fn failed_cleanup_keeps_the_upload_error() {
    let dir = tempfile::tempdir().expect("tmp");
    let svc = StorageService::new(
        Faulty::new(dir.path(), is_thumbnail, true),
        StorageConfig::default(),
    );
    let err = svc
        .upload_image_with_config(&jpeg(40, 40), "image/jpeg", &ImageUploadConfig::default())
        .await
        .expect_err("thumbnail fails");
    assert!(err.to_string().contains("injected put failure"), "{err}");
    assert_eq!(svc.backend().deleted().len(), 1);
}

#[tokio::test]
async fn overwrite_with_failing_thumbnail_keeps_the_previous_images() {
    let dir = tempfile::tempdir().expect("tmp");
    existing_avatar(dir.path()).await;
    let svc = StorageService::new(
        Faulty::new(dir.path(), is_thumbnail, false),
        StorageConfig::default(),
    );
    overwrite_avatar(&svc).await.expect_err("thumbnail fails");
    assert!(svc.backend().deleted().is_empty());
    assert_eq!(dimensions(dir.path(), "avatars/u1.jpg").await, (20, 20));
    assert_eq!(
        dimensions(dir.path(), "avatars/u1_thumb.jpg").await,
        (10, 10)
    );
}

#[tokio::test]
async fn overwrite_with_failing_main_keeps_the_previous_main_image() {
    let dir = tempfile::tempdir().expect("tmp");
    existing_avatar(dir.path()).await;
    let svc = StorageService::new(
        Faulty::new(dir.path(), is_main, false),
        StorageConfig::default(),
    );
    overwrite_avatar(&svc).await.expect_err("main image fails");
    assert!(svc.backend().deleted().is_empty());
    assert_eq!(dimensions(dir.path(), "avatars/u1.jpg").await, (20, 20));
    assert_eq!(
        dimensions(dir.path(), "avatars/u1_thumb.jpg").await,
        (15, 15),
        "only the thumbnail is new; a retry converges"
    );
}

#[tokio::test]
async fn overwritable_keys_are_not_cached_for_a_year() {
    let dir = tempfile::tempdir().expect("tmp");
    let svc = StorageService::new(
        Faulty::new(dir.path(), never, false),
        StorageConfig::default(),
    );
    overwrite_avatar(&svc).await.expect("upload with key");
    svc.upload_image_with_config(&jpeg(40, 40), "image/jpeg", &ImageUploadConfig::default())
        .await
        .expect("upload with config");

    let writes = svc.backend().cache_control.lock().expect("lock").clone();
    assert_eq!(writes.len(), 4, "{writes:?}");
    for (key, cache_control) in writes {
        let expected = if key.starts_with("avatars/") {
            "no-cache"
        } else {
            "max-age=31536000"
        };
        assert_eq!(cache_control.as_deref(), Some(expected), "{key}");
    }
}
