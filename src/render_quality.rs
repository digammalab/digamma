//! Physical-pixel planning and request identities, independent of Slint/decoders.
use crate::document_reader::{MAX_RASTER_BYTES, MAX_RASTER_EDGE, RenderSize};
use crate::document_version::Key;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RasterRequest {
    pub serial: u64,
    pub size: RenderSize,
    pub preview: bool,
}

pub struct RasterViewport {
    pub key: Key,
    pub targets: HashMap<usize, RenderSize>,
}

impl RasterViewport {
    pub fn accepts(&self, key: Key, index: usize, request: RasterRequest) -> bool {
        self.key == key
            && self
                .targets
                .get(&index)
                .is_some_and(|target| request.preview || *target == request.size)
    }
}

/// Exactly the physical pixels the sheet occupies. Any other size makes the UI
/// resample the page, which blurs text (bitmap too big) or thins it (much too
/// big). Re-rendering during a window resize is held back by the caller's delay.
pub fn target_size(width: f32, height: f32, scale_factor: f32) -> Option<RenderSize> {
    if ![width, height, scale_factor]
        .into_iter()
        .all(|n| n.is_finite() && n > 0.0)
    {
        return None;
    }
    let scale = f64::from(scale_factor);
    Some(fit(
        (f64::from(width) * scale).round().max(1.0),
        (f64::from(height) * scale).round().max(1.0),
        MAX_RASTER_EDGE,
        MAX_RASTER_EDGE,
    ))
}

fn fit(width: f64, height: f64, max_width: u32, max_height: u32) -> RenderSize {
    let pixel_budget = (MAX_RASTER_BYTES / 4) as f64;
    let scale = (f64::from(max_width) / width)
        .min(f64::from(max_height) / height)
        .min((pixel_budget / (width * height)).sqrt())
        .min(1.0);
    let size = RenderSize {
        width: (width * scale).floor().max(1.0) as u32,
        height: (height * scale).floor().max(1.0) as u32,
    };
    debug_assert!(size.validate().is_ok());
    size
}

pub fn preview_size(target: RenderSize) -> RenderSize {
    fit(f64::from(target.width), f64::from(target.height), 950, 1350)
}

/// A bitmap is final only at the exact size; a larger one must be redrawn too.
pub fn matches(width: u32, height: u32, target: RenderSize) -> bool {
    width == target.width && height == target.height
}
