//! `Image.Service` — image normalization before a base64 image is stored in a
//! message, tool part or model request (port of `image/image.ts` and
//! `image/photon.ts`). Limits come from `attachment.image`; defaults mirror
//! upstream: 2000x2000, 5 MiB of base64 and automatic resizing.

use std::io::Cursor;

use base64::Engine as _;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{GenericImageView, ImageFormat};

use crate::config::schema::Config;
use crate::session::prompt_input::{ImageError, ImageNormalizer};
use crate::tool::def::BoxFuture;

const JPEG_QUALITIES: [u8; 5] = [80, 85, 70, 55, 40];
const DEFAULT_MAX_WIDTH: u32 = 2000;
const DEFAULT_MAX_HEIGHT: u32 = 2000;
const DEFAULT_MAX_BASE64_BYTES: usize = 5 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageLimits {
    pub auto_resize: bool,
    pub max_width: u32,
    pub max_height: u32,
    pub max_base64_bytes: usize,
}

impl Default for ImageLimits {
    fn default() -> Self {
        ImageLimits {
            auto_resize: true,
            max_width: DEFAULT_MAX_WIDTH,
            max_height: DEFAULT_MAX_HEIGHT,
            max_base64_bytes: DEFAULT_MAX_BASE64_BYTES,
        }
    }
}

impl ImageLimits {
    pub fn from_config(config: &Config) -> Self {
        let mut limits = ImageLimits::default();
        let Some(image) = config.attachment.as_ref().and_then(|a| a.image.as_ref()) else {
            return limits;
        };
        if let Some(auto_resize) = image.auto_resize {
            limits.auto_resize = auto_resize;
        }
        if let Some(max_width) = image.max_width {
            limits.max_width = max_width.get().min(u32::MAX as u64) as u32;
        }
        if let Some(max_height) = image.max_height {
            limits.max_height = max_height.get().min(u32::MAX as u64) as u32;
        }
        if let Some(max_base64_bytes) = image.max_base64_bytes {
            limits.max_base64_bytes = max_base64_bytes.get().min(usize::MAX as u64) as usize;
        }
        limits
    }
}

pub struct ImageResizer {
    limits: ImageLimits,
}

impl ImageResizer {
    pub fn new(limits: ImageLimits) -> Self {
        ImageResizer { limits }
    }

    pub fn from_config(config: &Config) -> Self {
        ImageResizer::new(ImageLimits::from_config(config))
    }
}

fn split_data_url(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("data:")?;
    let (header, data) = rest.split_once(',')?;
    let mut parts = header.split(';');
    let mime = parts.next()?.trim();
    if mime.is_empty() || !parts.any(|p| p.trim().eq_ignore_ascii_case("base64")) {
        return None;
    }
    Some((mime, data))
}

fn decode_error(resource: &str) -> ImageError {
    ImageError::Invalid(format!("Image could not be decoded: {resource}"))
}

fn size_error(
    resource: &str,
    width: u32,
    height: u32,
    bytes: usize,
    limits: &ImageLimits,
) -> ImageError {
    ImageError::Invalid(format!(
        "Image {resource} is {width}x{height} with base64 size {bytes}, exceeding configured \
         limits {}x{}/{} bytes",
        limits.max_width, limits.max_height, limits.max_base64_bytes
    ))
}

fn resize_sizes(width: u32, height: u32, max_width: u32, max_height: u32) -> Vec<(u32, u32)> {
    let scale = (max_width as f64 / width as f64)
        .min(max_height as f64 / height as f64)
        .min(1.0);
    let mut sizes = Vec::new();
    let mut next = (
        ((width as f64 * scale).round() as u32).max(1),
        ((height as f64 * scale).round() as u32).max(1),
    );
    for _ in 0..32 {
        if sizes.contains(&next) {
            break;
        }
        sizes.push(next);
        next = (
            if next.0 == 1 {
                1
            } else {
                ((next.0 as f64 * 0.75).floor() as u32).max(1)
            },
            if next.1 == 1 {
                1
            } else {
                ((next.1 as f64 * 0.75).floor() as u32).max(1)
            },
        );
    }
    sizes
}

fn encode_b64(encode: impl FnOnce(&mut Vec<u8>) -> image::ImageResult<()>) -> Option<String> {
    let mut bytes = Vec::new();
    encode(&mut bytes).ok()?;
    Some(base64::engine::general_purpose::STANDARD.encode(&bytes))
}

fn normalize_sync(
    resource: &str,
    mime: &str,
    url: &str,
    limits: &ImageLimits,
) -> Result<(String, String), ImageError> {
    let (_, data) = split_data_url(url).ok_or_else(|| decode_error(resource))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|_| decode_error(resource))?;
    let decoded = image::load_from_memory(&bytes).map_err(|_| decode_error(resource))?;
    let (width, height) = decoded.dimensions();
    let base64_len = data.len();
    if width <= limits.max_width
        && height <= limits.max_height
        && base64_len <= limits.max_base64_bytes
    {
        return Ok((mime.to_string(), url.to_string()));
    }
    if !limits.auto_resize {
        return Err(size_error(resource, width, height, base64_len, limits));
    }
    for (w, h) in resize_sizes(width, height, limits.max_width, limits.max_height) {
        let resized = decoded.resize_exact(w, h, FilterType::Lanczos3);
        if let Some(candidate) =
            encode_b64(|out| resized.write_to(&mut Cursor::new(out), ImageFormat::Png))
        {
            if candidate.len() <= limits.max_base64_bytes {
                return Ok((
                    "image/png".to_string(),
                    format!("data:image/png;base64,{candidate}"),
                ));
            }
        }
        let rgb = resized.to_rgb8();
        for quality in JPEG_QUALITIES {
            if let Some(candidate) = encode_b64(|out| {
                JpegEncoder::new_with_quality(&mut Cursor::new(out), quality).encode_image(&rgb)
            }) {
                if candidate.len() <= limits.max_base64_bytes {
                    return Ok((
                        "image/jpeg".to_string(),
                        format!("data:image/jpeg;base64,{candidate}"),
                    ));
                }
            }
        }
    }
    Err(size_error(resource, width, height, base64_len, limits))
}

impl ImageNormalizer for ImageResizer {
    fn normalize_url<'a>(
        &'a self,
        resource: String,
        mime: String,
        url: String,
    ) -> BoxFuture<'a, Result<(String, String), ImageError>> {
        let limits = self.limits;
        Box::pin(async move {
            tokio::task::spawn_blocking(move || normalize_sync(&resource, &mime, &url, &limits))
                .await
                .map_err(|_| ImageError::Invalid("image resize task failed".to_string()))?
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::DynamicImage;

    fn png(width: u32, height: u32) -> String {
        let img = image::RgbaImage::from_fn(width, height, |x, y| {
            image::Rgba([(x % 256) as u8, (y % 256) as u8, 0xAA, 0xFF])
        });
        let mut out = Vec::new();
        DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&out)
        )
    }

    #[test]
    fn a_small_image_keeps_its_bytes() {
        let url = png(4, 4);
        let resizer = ImageResizer::new(ImageLimits::default());
        let out = normalize_sync("small.png", "image/png", &url, &resizer.limits).unwrap();
        assert_eq!(out, ("image/png".to_string(), url));
    }

    #[test]
    fn an_oversized_image_is_resized_within_the_limits() {
        let url = png(40, 40);
        let limits = ImageLimits {
            auto_resize: true,
            max_width: 8,
            max_height: 8,
            max_base64_bytes: 4096,
        };
        let out = normalize_sync("big.png", "image/png", &url, &limits).unwrap();
        let (_, data) = split_data_url(&out.1).unwrap();
        let decoded = image::load_from_memory(
            &base64::engine::general_purpose::STANDARD
                .decode(data)
                .unwrap(),
        )
        .unwrap();
        assert!(decoded.width() <= 8 && decoded.height() <= 8);
        assert!(out.1.len() <= 4096);
    }

    #[test]
    fn a_broken_data_url_is_invalid() {
        let resizer = ImageResizer::new(ImageLimits::default());
        assert_eq!(
            normalize_sync("x.png", "image/png", "not-a-data-url", &resizer.limits),
            Err(ImageError::Invalid(
                "Image could not be decoded: x.png".to_string()
            ))
        );
    }
}
