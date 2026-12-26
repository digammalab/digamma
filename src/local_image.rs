//! Shared bounds and orientation handling for local Markdown images and PDF stamps.
use image::{ImageFormat, ImageReader};
use std::io::{self, Cursor, Read};
use std::path::Path;
pub(crate) const MAX_FILE: u64 = 32 * 1024 * 1024;
pub(crate) const MAX_PIXELS: u64 = 24_000_000;

pub(crate) fn bytes(path: &Path) -> io::Result<Vec<u8>> {
    let f = std::fs::File::open(path)?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::other("Нужен файл изображения"));
    }
    let mut v = Vec::new();
    f.take(MAX_FILE + 1).read_to_end(&mut v)?;
    if v.len() as u64 > MAX_FILE {
        return Err(io::Error::other("Изображение больше 32 МиБ"));
    }
    Ok(v)
}

pub(crate) fn decode(data: &[u8]) -> io::Result<(image::DynamicImage, ImageFormat)> {
    let format = image::guess_format(data)
        .map_err(|_| io::Error::other("Неизвестный формат изображения"))?;
    if !matches!(
        format,
        ImageFormat::Png
            | ImageFormat::Jpeg
            | ImageFormat::WebP
            | ImageFormat::Bmp
            | ImageFormat::Gif
    ) {
        return Err(io::Error::other("Нужен PNG, JPEG, WebP, BMP или GIF"));
    }
    let reader = || ImageReader::with_format(Cursor::new(data), format);
    let (w, h) = reader().into_dimensions().map_err(io::Error::other)?;
    if w as u64 * h as u64 > MAX_PIXELS || w.max(h) > 16384 {
        return Err(io::Error::other("Слишком большое разрешение изображения"));
    }
    let mut input = reader();
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(160 * 1024 * 1024);
    input.limits(limits);
    let mut decoder = input.into_decoder().map_err(io::Error::other)?;
    use image::ImageDecoder;
    let orientation = decoder.orientation().ok();
    let mut pic = image::DynamicImage::from_decoder(decoder).map_err(io::Error::other)?;
    if let Some(turn) = orientation {
        pic.apply_orientation(turn);
    }
    Ok((pic, format))
}
