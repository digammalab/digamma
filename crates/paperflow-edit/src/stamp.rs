//! A printable, visible signature. Only pixels go into the PDF, never EXIF or a file path.
use super::{Rect, nums};
use crate::{Result, geometry::Frame, require};
use lopdf::{Dictionary, Document, Stream, dictionary};
use std::sync::Arc;

#[derive(Clone)]
pub struct Stamp {
    pub bounds: Rect,
    pub width: u32,
    pub height: u32,
    /// Straight alpha, row-major from the top left.
    pub rgba: Arc<[u8]>,
}

impl std::fmt::Debug for Stamp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stamp")
            .field("bounds", &self.bounds)
            .finish_non_exhaustive()
    }
}

impl Stamp {
    pub(super) fn draw(
        &self,
        doc: &mut Document,
        dict: &mut Dictionary,
        frame: Frame,
    ) -> Result<()> {
        let (w, h) = frame.size();
        let r = &self.bounds;
        require(
            (1..=2048).contains(&self.width)
                && (1..=2048).contains(&self.height)
                && self.rgba.len() == self.width as usize * self.height as usize * 4
                && r.x >= 0.
                && r.y >= 0.
                && r.width > 0.
                && r.height > 0.
                && r.x + r.width <= 1.00001
                && r.y + r.height <= 1.00001,
            "annotation_geometry",
        )?;
        let (dx, dy) = (w * r.width, h * r.height);
        let (x, y) = (w * r.x, h * (1. - r.y - r.height).max(0.));
        let mut rgb = Vec::with_capacity(self.rgba.len() / 4 * 3);
        let mut alpha = Vec::with_capacity(self.rgba.len() / 4);
        for p in self.rgba.as_chunks::<4>().0 {
            rgb.extend_from_slice(if p[3] == 0 { &[0; 3] } else { &p[..3] });
            alpha.push(p[3]);
        }
        require(alpha.iter().any(|a| *a != 0), "annotation_geometry")?;
        let mut image = dictionary! {
            "Type"=>"XObject", "Subtype"=>"Image", "BitsPerComponent"=>8,
            "Width"=>self.width as i64, "Height"=>self.height as i64, "ColorSpace"=>"DeviceRGB"
        };
        let mut embed = |fields, bytes| {
            let mut stream = Stream::new(fields, bytes);
            let _ = stream.compress();
            doc.add_object(stream)
        };
        if alpha.iter().any(|a| *a != 255) {
            let mut mask = image.clone();
            mask.set("ColorSpace", "DeviceGray");
            image.set("SMask", embed(mask, alpha));
        }
        let id = embed(image, rgb);
        if matches!(doc.version.as_str(), "1.0" | "1.1" | "1.2" | "1.3") {
            doc.version = "1.4".into();
        }
        let mut fields = dictionary! {
            "Type"=>"XObject", "Subtype"=>"Form", "BBox"=>nums([0.,0.,dx,dy]),
            "Resources"=>dictionary!{"XObject"=>dictionary!{"SignatureImage"=>id}}
        };
        if let Some(matrix) = frame.matrix() {
            fields.set("Matrix", matrix);
        }
        let form = Stream::new(
            fields,
            format!("q {dx} 0 0 {dy} 0 0 cm /SignatureImage Do Q\n").into_bytes(),
        );
        dict.set("Subtype", "Stamp");
        dict.set("Name", "DigammaSignature");
        dict.remove(b"C");
        let shown = [x, y, (x + dx).min(w), (y + dy).min(h)];
        dict.set("Rect", nums(frame.rect_to_user(shown)));
        dict.set("AP", dictionary! {"N"=>doc.add_object(form)});
        Ok(())
    }
}
