use crate::{PagePlacement, PdfPageRow, ZoomMode};
use std::ops::Range;

const TOP_MARGIN: f32 = 14.0;
const PAGE_GAP: f32 = 28.0;

/// Size inside Slint's centered, aspect-preserving Image, including raster rounding.
pub fn image_size(page: &PagePlacement, row: &PdfPageRow) -> (f32, f32) {
    let aspect = row.raster_width.max(1) as f32 / row.raster_height.max(1) as f32;
    (
        page.width.min(page.height * aspect),
        page.height.min(page.width / aspect),
    )
}

#[derive(Default)]
pub struct PageLayout {
    pub pages: Vec<PagePlacement>,
    pub width: f32,
    pub height: f32,
}

impl PageLayout {
    pub fn new(
        width: f32,
        height: f32,
        mode: ZoomMode,
        zoom: f32,
        sizes: impl IntoIterator<Item = (f32, f32)>,
    ) -> Self {
        let available_width = (width - 20.0).max(0.0);
        let available_height = (height - TOP_MARGIN - PAGE_GAP).max(0.0);
        let mut content_width = width;
        let mut y = TOP_MARGIN;
        let pages = sizes
            .into_iter()
            .map(|(width, height)| {
                let scale = match mode {
                    ZoomMode::Manual => {
                        (available_width.min(795.0) / width).min(1072.0 / height) * zoom
                    }
                    ZoomMode::FitWidth => available_width / width,
                    ZoomMode::FitPage => (available_width / width).min(available_height / height),
                };
                let page = PagePlacement {
                    y,
                    width: width * scale,
                    height: height * scale,
                };
                if mode == ZoomMode::Manual {
                    content_width = content_width.max(page.width + 20.0);
                }
                y += page.height + PAGE_GAP;
                page
            })
            .collect();
        Self {
            pages,
            width: content_width,
            height: y,
        }
    }

    /// Sheet edges on whole physical pixels, so each bitmap is shown 1:1.
    pub fn snapped(mut self, scale: f32) -> Self {
        if scale.is_finite() && scale > 0.0 {
            let snap = |value: f32| (value * scale).round() / scale;
            for page in &mut self.pages {
                page.y = snap(page.y);
                page.width = snap(page.width);
                page.height = snap(page.height);
            }
        }
        self
    }

    pub fn visible(&self, top: f32, height: f32) -> Range<usize> {
        let first = self
            .pages
            .partition_point(|page| page.y + page.height + PAGE_GAP <= top);
        let end = self.pages.partition_point(|page| page.y < top + height);
        first..end.max(first)
    }

    pub fn scroll_limit(&self, viewport_height: f32) -> f32 {
        (self.height - viewport_height).max(0.0)
    }

    pub fn remap_top(&self, top: f32, resized: &Self) -> f32 {
        if top <= TOP_MARGIN {
            return top;
        }
        let index = self.visible(top, 1.0).start;
        let (Some(old), Some(new)) = (self.pages.get(index), resized.pages.get(index)) else {
            return top;
        };
        let offset = top - old.y;
        if offset < 0.0 || old.height == 0.0 {
            return new.y;
        }
        // Scale the position on the sheet and keep the offset in the fixed inter-page gap.
        let fraction = (offset / old.height).min(1.0);
        new.y + fraction * new.height + (offset - old.height).max(0.0)
    }
}
