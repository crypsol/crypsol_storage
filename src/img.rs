//! Image pipeline: decode with limits and EXIF orientation, resize with SIMD
//! (`fast_image_resize`), encode. Everything here is CPU-bound and synchronous; the service
//! runs it on Tokio's blocking pool so it never stalls an async worker.

use std::borrow::Cow;
use std::io::Cursor;

use fast_image_resize::{FilterType, ResizeAlg, ResizeOptions, Resizer};
use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, Rgb, RgbImage};

use crate::error::Error;

/// How an image is fitted into the requested box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fit {
    /// Stretch to exactly the requested size.
    Exact,
    /// Keep the aspect ratio; the result fits inside the box.
    Contain,
    /// Keep the aspect ratio; fill the box and crop the overflow around the centre.
    Cover,
}

pub struct Job {
    pub declared: ImageFormat,
    pub strict_format: bool,
    pub max_alloc: u64,
    pub max_dimension: u32,
    pub size: (u32, u32),
    pub thumbnail: (u32, u32),
    pub fit: Fit,
    pub jpeg_quality: u8,
}

pub struct Processed {
    pub main: Vec<u8>,
    pub thumbnail: Vec<u8>,
}

pub fn process(data: &[u8], job: &Job) -> Result<Processed, Error> {
    let original = load_image(data, job)?;
    let main = resize(&original, job.size, job.fit)?;
    // A thumbnail is cheaper and identical in shape when derived from the already-resized
    // main image, as long as that image is large enough and has the same aspect ratio.
    let same_aspect = u64::from(job.size.0) * u64::from(job.thumbnail.1)
        == u64::from(job.size.1) * u64::from(job.thumbnail.0);
    let source = if main.width() >= job.thumbnail.0
        && main.height() >= job.thumbnail.1
        && (same_aspect || job.fit == Fit::Exact)
    {
        &main
    } else {
        &original
    };
    let thumbnail = resize(source, job.thumbnail, job.fit)?;
    Ok(Processed {
        main: encode(&main, job.declared, job.jpeg_quality)?,
        thumbnail: encode(&thumbnail, job.declared, job.jpeg_quality)?,
    })
}

/// Decodes with allocation and dimension limits, verifies the real format, and applies the
/// EXIF orientation so photos taken on phones are not sideways.
pub fn load_image(data: &[u8], job: &Job) -> Result<DynamicImage, Error> {
    let mut reader = ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .map_err(|e| Error::ImageProcessing(format!("Failed to read image: {e}")))?;
    let detected = reader.format();
    if job.strict_format && detected != Some(job.declared) {
        let found = detected.map_or_else(|| "unknown".to_owned(), |f| format!("{f:?}"));
        return Err(Error::InvalidFileType(
            format!("content does not match the declared type (detected {found})"),
            format!("{:?}", job.declared),
        ));
    }
    let mut limits = Limits::default();
    limits.max_alloc = Some(job.max_alloc);
    limits.max_image_width = Some(job.max_dimension);
    limits.max_image_height = Some(job.max_dimension);
    reader.limits(limits);

    let mut decoder = reader
        .into_decoder()
        .map_err(|e| Error::ImageProcessing(format!("Failed to decode image: {e}")))?;
    let orientation = decoder.orientation().ok();
    let mut image = DynamicImage::from_decoder(decoder)
        .map_err(|e| Error::ImageProcessing(format!("Failed to decode image: {e}")))?;
    if let Some(orientation) = orientation {
        image.apply_orientation(orientation);
    }
    Ok(image)
}

fn contain_size(width: u32, height: u32, box_w: u32, box_h: u32) -> (u32, u32) {
    let scale = f64::min(
        f64::from(box_w) / f64::from(width),
        f64::from(box_h) / f64::from(height),
    );
    let fit = |v: u32| ((f64::from(v) * scale).round() as u32).max(1);
    (fit(width), fit(height))
}

pub fn resize(
    image: &DynamicImage,
    (width, height): (u32, u32),
    fit: Fit,
) -> Result<DynamicImage, Error> {
    // The SIMD resizer handles 8/16-bit and float layouts; anything else is normalised first.
    let normalised;
    let source = if fast_image_resize::IntoImageView::pixel_type(image).is_some() {
        image
    } else {
        normalised = DynamicImage::ImageRgba8(image.to_rgba8());
        &normalised
    };
    let (dst_w, dst_h) = match fit {
        Fit::Contain => contain_size(source.width(), source.height(), width, height),
        Fit::Exact | Fit::Cover => (width, height),
    };
    let mut options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3));
    if fit == Fit::Cover {
        options = options.fit_into_destination(Some((0.5, 0.5)));
    }
    let mut destination = DynamicImage::new(dst_w, dst_h, source.color());
    Resizer::new()
        .resize(source, &mut destination, &options)
        .map_err(|e| Error::ImageProcessing(format!("Failed to resize image: {e}")))?;
    Ok(destination)
}

/// JPEG has no alpha channel: transparent pixels are composited onto white instead of
/// failing to encode or turning black.
fn flatten_for_jpeg(image: &DynamicImage) -> Cow<'_, DynamicImage> {
    match image {
        DynamicImage::ImageLuma8(_) | DynamicImage::ImageRgb8(_) => Cow::Borrowed(image),
        _ if !image.color().has_alpha() => Cow::Owned(DynamicImage::ImageRgb8(image.to_rgb8())),
        _ => {
            let rgba = image.to_rgba8();
            Cow::Owned(DynamicImage::ImageRgb8(RgbImage::from_fn(
                rgba.width(),
                rgba.height(),
                |x, y| {
                    let [r, g, b, a] = rgba.get_pixel(x, y).0;
                    let blend = |c: u8| {
                        ((u16::from(c) * u16::from(a) + 255 * (255 - u16::from(a))) / 255) as u8
                    };
                    Rgb([blend(r), blend(g), blend(b)])
                },
            )))
        }
    }
}

pub fn encode(
    image: &DynamicImage,
    format: ImageFormat,
    jpeg_quality: u8,
) -> Result<Vec<u8>, Error> {
    let mut buffer = Vec::new();
    let result = if format == ImageFormat::Jpeg {
        flatten_for_jpeg(image).write_with_encoder(JpegEncoder::new_with_quality(
            &mut buffer,
            jpeg_quality.clamp(1, 100),
        ))
    } else {
        image.write_to(&mut Cursor::new(&mut buffer), format)
    };
    result.map_err(|e| Error::ImageProcessing(format!("Failed to encode image: {e}")))?;
    Ok(buffer)
}

/// Determines the `ImageFormat` from a MIME content type.
pub fn format_from_content_type(content_type: &str) -> ImageFormat {
    match content_type {
        "image/png" => ImageFormat::Png,
        "image/gif" => ImageFormat::Gif,
        "image/webp" => ImageFormat::WebP,
        _ => ImageFormat::Jpeg,
    }
}

/// Returns the file extension for a MIME content type.
pub fn extension_from_content_type(content_type: &str) -> &str {
    match content_type {
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "jpg",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{GenericImageView, RgbaImage};

    fn job(declared: ImageFormat, fit: Fit) -> Job {
        Job {
            declared,
            strict_format: true,
            max_alloc: 64 << 20,
            max_dimension: 10_000,
            size: (100, 50),
            thumbnail: (20, 10),
            fit,
            jpeg_quality: 85,
        }
    }

    fn png(width: u32, height: u32, alpha: u8) -> Vec<u8> {
        let img = RgbaImage::from_pixel(width, height, image::Rgba([200, 10, 10, alpha]));
        let mut out = Cursor::new(Vec::new());
        img.write_to(&mut out, ImageFormat::Png).expect("png");
        out.into_inner()
    }

    #[test]
    fn contain_keeps_aspect_ratio() {
        assert_eq!(contain_size(400, 100, 100, 50), (100, 25));
        assert_eq!(contain_size(100, 400, 100, 50), (13, 50));
        assert_eq!(contain_size(1, 10_000, 100, 50), (1, 50));
    }

    #[test]
    fn fits_produce_expected_sizes() {
        let image =
            load_image(&png(400, 100, 255), &job(ImageFormat::Png, Fit::Exact)).expect("load");
        assert_eq!(
            resize(&image, (100, 50), Fit::Exact)
                .expect("exact")
                .dimensions(),
            (100, 50)
        );
        assert_eq!(
            resize(&image, (100, 50), Fit::Contain)
                .expect("contain")
                .dimensions(),
            (100, 25)
        );
        assert_eq!(
            resize(&image, (100, 50), Fit::Cover)
                .expect("cover")
                .dimensions(),
            (100, 50)
        );
    }

    #[test]
    fn mismatched_content_is_rejected() {
        let err = load_image(&png(10, 10, 255), &job(ImageFormat::Jpeg, Fit::Exact))
            .expect_err("must fail");
        assert!(matches!(err, Error::InvalidFileType(..)));
        let mut lenient = job(ImageFormat::Jpeg, Fit::Exact);
        lenient.strict_format = false;
        assert!(load_image(&png(10, 10, 255), &lenient).is_ok());
    }

    #[test]
    fn jpeg_ready_images_are_encoded_without_a_copy() {
        let rgb = DynamicImage::ImageRgb8(RgbImage::new(4, 4));
        let luma = DynamicImage::ImageLuma8(image::GrayImage::new(4, 4));
        let rgba = DynamicImage::ImageRgba8(RgbaImage::new(4, 4));
        assert!(matches!(flatten_for_jpeg(&rgb), Cow::Borrowed(_)));
        assert!(matches!(flatten_for_jpeg(&luma), Cow::Borrowed(_)));
        assert!(matches!(flatten_for_jpeg(&rgba), Cow::Owned(_)));
    }

    #[test]
    fn transparent_png_encodes_as_jpeg_on_white() {
        let mut lenient = job(ImageFormat::Jpeg, Fit::Exact);
        lenient.strict_format = false;
        let out = process(&png(40, 20, 0), &lenient).expect("process");
        let decoded = image::load_from_memory(&out.main).expect("jpeg").to_rgb8();
        let p = decoded.get_pixel(50, 25).0;
        assert!(
            p.iter().all(|c| *c > 240),
            "transparent pixels become white, got {p:?}"
        );
        assert_eq!(
            image::load_from_memory(&out.thumbnail)
                .expect("thumb")
                .dimensions(),
            (20, 10)
        );
    }
}
