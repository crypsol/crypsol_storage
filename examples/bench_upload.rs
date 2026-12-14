//! Measures the image upload pipeline (decode, resize, encode, store) on the local backend.
//! Run: `cargo run --release --features local --example bench_upload`

use std::io::Cursor;
use std::time::Instant;

use crypsol_storage::{ImageUploadConfig, LocalBackend, StorageConfig, StorageService};
use image::{ImageFormat, RgbImage};

fn photo(width: u32, height: u32) -> Vec<u8> {
    let img = RgbImage::from_fn(width, height, |x, y| {
        image::Rgb([(x % 251) as u8, (y % 241) as u8, ((x ^ y) % 239) as u8])
    });
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Jpeg).expect("encode");
    out.into_inner()
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let dir = tempfile::tempdir().expect("tmp");
    let config = StorageConfig {
        max_file_size: 50 * 1024 * 1024,
        ..StorageConfig::default()
    };
    let service = StorageService::new(
        LocalBackend::new(dir.path(), "http://localhost/files"),
        config,
    );
    let data = photo(4000, 3000);
    let upload = ImageUploadConfig {
        width: 1200,
        height: 900,
        thumbnail_width: 200,
        thumbnail_height: 150,
        maintain_aspect_ratio: true,
        ..ImageUploadConfig::default()
    };

    service
        .upload_image_with_config(&data, "image/jpeg", &upload)
        .await
        .expect("warm-up");
    let runs = 5;
    let started = Instant::now();
    for _ in 0..runs {
        service
            .upload_image_with_config(&data, "image/jpeg", &upload)
            .await
            .expect("upload");
    }
    let per_upload = started.elapsed() / runs;
    println!(
        "input {} KiB, 4000x3000 -> 1200x900 + 200x150: {per_upload:?} per upload",
        data.len() / 1024
    );

    // A web server worker is a single-threaded runtime: anything that blocks it stalls every
    // other request on that worker. Measure the longest gap a 1 ms ticker sees during an upload.
    let local = tokio::task::LocalSet::new();
    let stall = local
        .run_until(async {
            let done = std::rc::Rc::new(std::cell::Cell::new(false));
            let flag = done.clone();
            let ticker = tokio::task::spawn_local(async move {
                let mut worst = std::time::Duration::ZERO;
                let mut last = Instant::now();
                while !flag.get() {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    worst = worst.max(last.elapsed());
                    last = Instant::now();
                }
                worst
            });
            tokio::task::yield_now().await;
            service
                .upload_image_with_config(&data, "image/jpeg", &upload)
                .await
                .expect("upload");
            done.set(true);
            ticker.await.expect("ticker")
        })
        .await;
    println!("longest stall of other tasks on the same worker during one upload: {stall:?}");
}
