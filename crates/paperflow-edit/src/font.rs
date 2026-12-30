use crate::{Error, Result, checkpoint, cmap, digest, pdf, require};
use lopdf::{Dictionary, Document, Object};
use std::{collections::BTreeMap, sync::atomic::AtomicBool};

#[derive(Debug)]
pub(crate) struct Font {
    pub name: String,
    pub map: Option<cmap::Map>,
    program: Vec<u8>,
    widths: BTreeMap<u16, f64>,
    default_width: f64,
    pub program_hash: [u8; 32],
    pub cmap_hash: [u8; 32],
}
fn latin(name: &str) -> bool {
    matches!(
        name,
        "Helvetica"
            | "Helvetica-Bold"
            | "Helvetica-Oblique"
            | "Helvetica-BoldOblique"
            | "Courier"
            | "Courier-Bold"
            | "Courier-Oblique"
            | "Courier-BoldOblique"
            | "Times-Roman"
            | "Times-Bold"
            | "Times-Italic"
            | "Times-BoldItalic"
    )
}
pub(crate) fn widths(doc: &Document, font: &Dictionary) -> Result<(BTreeMap<u16, f64>, f64)> {
    let mut result = BTreeMap::new();
    if let Some(value) = pdf::opt(doc, font, b"W")? {
        let entries = pdf::array(value)?;
        require(entries.len() <= 8192 * 3, "invalid_cid_widths")?;
        let mut i = 0;
        while i < entries.len() {
            require(i + 1 < entries.len(), "invalid_cid_widths")?;
            let first = pdf::integer(&entries[i], 65535)?;
            let following = pdf::resolve(doc, &entries[i + 1])?;
            let values = if let Object::Array(array) = following {
                require(array.len() <= 8192, "too_many_cid_widths")?;
                i += 2;
                array.iter().map(pdf::number).collect::<Result<Vec<_>>>()?
            } else {
                require(i + 2 < entries.len(), "invalid_cid_widths")?;
                let last = pdf::integer(following, 65535)?;
                require(
                    first <= last && last - first < 8192,
                    "invalid_cid_width_range",
                )?;
                let width = pdf::number(&entries[i + 2])?;
                i += 3;
                vec![width; (last - first + 1) as usize]
            };
            for (offset, value) in values.into_iter().enumerate() {
                let id = first + offset as u32;
                require(
                    id <= 65535 && !result.contains_key(&(id as u16)),
                    "overlapping_cid_widths",
                )?;
                require(result.len() < 8192, "too_many_cid_widths")?;
                result.insert(id as u16, value);
            }
        }
    }
    let default = pdf::opt(doc, font, b"DW")?
        .map(pdf::number)
        .transpose()?
        .unwrap_or(1000.0);
    Ok((result, default))
}
impl Font {
    pub fn native_qualified(&self) -> bool {
        self.map.is_some() || matches!(self.name.as_str(), "Helvetica" | "Courier" | "Times-Roman")
    }
    pub fn fingerprint(&self) -> [u8; 32] {
        digest(
            format!(
                "{}:{:?}:{:?}:{:?}:{}",
                self.name, self.program_hash, self.cmap_hash, self.widths, self.default_width
            )
            .as_bytes(),
        )
    }
    pub fn encode(&self, text: &str, cancel: &AtomicBool) -> Result<Vec<u8>> {
        self.qualify(text, text, cancel)?;
        if let Some(map) = &self.map {
            let mut encoded = Vec::with_capacity(text.chars().count() * 2);
            for c in text.chars() {
                checkpoint(cancel)?;
                encoded.extend_from_slice(
                    &map.reverse
                        .get(&c)
                        .ok_or_else(|| Error::new("replacement_not_encodable"))?
                        .to_be_bytes(),
                );
            }
            Ok(encoded)
        } else {
            Ok(text.as_bytes().to_vec())
        }
    }
    pub fn retained_cost(&self) -> usize {
        self.program.len()
            + self.name.len()
            + std::mem::size_of::<Self>()
            + self.map.as_ref().map_or(0, |map| map.forward.len() * 128)
    }
    pub(crate) fn glyph_width(&self, c: char) -> Result<f32> {
        let id = self
            .map
            .as_ref()
            .and_then(|m| m.reverse.get(&c))
            .ok_or_else(|| Error::new("replacement_not_encodable"))?;
        Ok(*self.widths.get(id).unwrap_or(&self.default_width) as f32 / 1000.)
    }
    pub(crate) fn advance(&self, text: &str, cancel: &AtomicBool) -> Result<f64> {
        self.qualify(text, text, cancel)?;
        let map = self
            .map
            .as_ref()
            .ok_or_else(|| Error::new("type1_profile_unavailable"))?;
        Ok(text
            .chars()
            .map(|c| {
                self.widths
                    .get(&map.reverse[&c])
                    .copied()
                    .unwrap_or(self.default_width)
            })
            .sum())
    }
    pub fn parse(doc: &Document, value: &Object, cancel: &AtomicBool) -> Result<Self> {
        checkpoint(cancel)?;
        let font = pdf::dict(doc, value)?;
        let name = String::from_utf8(
            pdf::get(doc, font, b"BaseFont")?
                .as_name()
                .map_err(|_| Error::new("invalid_font_name"))?
                .to_vec(),
        )
        .map_err(|_| Error::new("invalid_font_name"))?;
        let bytes = name.as_bytes();
        require(
            !(bytes.len() > 7 && bytes[6] == b'+' && bytes[..6].iter().all(u8::is_ascii_uppercase)),
            "subset_font_requires_encoding_audit",
        )?;
        if pdf::is_name(font.get(b"Subtype").ok(), b"Type1") {
            require(
                latin(&name) && pdf::is_name(font.get(b"Encoding").ok(), b"WinAnsiEncoding"),
                "unqualified_simple_font_encoding",
            )?;
            require(
                ![b"ToUnicode".as_slice(), b"Widths", b"FontDescriptor"]
                    .iter()
                    .any(|key| font.has(key)),
                "simple_font_overrides_require_audit",
            )?;
            return Ok(Self {
                name,
                map: None,
                program: Vec::new(),
                widths: BTreeMap::new(),
                default_width: 1000.0,
                program_hash: [0; 32],
                cmap_hash: [0; 32],
            });
        }
        require(
            pdf::is_name(font.get(b"Subtype").ok(), b"Type0")
                && pdf::is_name(font.get(b"Encoding").ok(), b"Identity-H"),
            "unqualified_composite_encoding",
        )?;
        let children = pdf::array(pdf::get(doc, font, b"DescendantFonts")?)?;
        require(children.len() == 1, "unqualified_descendant_fonts")?;
        let child = pdf::dict(doc, &children[0])?;
        require(
            pdf::is_name(child.get(b"Subtype").ok(), b"CIDFontType2"),
            "unqualified_cid_font_type",
        )?;
        require(
            pdf::opt(doc, child, b"CIDToGIDMap")?
                .is_none_or(|v| pdf::is_name(Some(v), b"Identity")),
            "custom_cid_to_gid_map",
        )?;
        require(
            !child.has(b"W2") && !child.has(b"DW2"),
            "vertical_font_metrics",
        )?;
        let descriptor = pdf::dict(doc, pdf::get(doc, child, b"FontDescriptor")?)?;
        let program = pdf::stream_bytes(
            doc,
            descriptor
                .get(b"FontFile2")
                .map_err(|_| Error::new("embedded_truetype_required"))?,
            8 * 1024 * 1024,
        )?;
        let face = ttf_parser::Face::parse(&program, 0)
            .map_err(|_| Error::new("unreadable_truetype_program"))?;
        require(
            !face.is_variable() && face.tables().glyf.is_some(),
            "variable_or_non_glyf_font",
        )?;
        let stream = pdf::get(doc, font, b"ToUnicode")
            .map_err(|_| Error::new("missing_tounicode"))?
            .as_stream()
            .map_err(|_| Error::new("missing_tounicode"))?;
        require(!stream.dict.has(b"UseCMap"), "external_cmap_requires_audit")?;
        let map_bytes = pdf::decoded(stream, 256 * 1024)?;
        let map = cmap::parse(&pdf::operations(&map_bytes, cancel)?, cancel)?;
        let (widths, default_width) = widths(doc, child)?;
        Ok(Self {
            name,
            map: Some(map),
            program_hash: digest(&program),
            cmap_hash: digest(&map_bytes),
            program,
            widths,
            default_width,
        })
    }
    pub fn decode(&self, bytes: &[u8]) -> Result<String> {
        if let Some(map) = &self.map {
            require(
                bytes.len().is_multiple_of(2),
                "odd_length_identity_h_string",
            )?;
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|p| {
                    map.forward
                        .get(&u16::from_be_bytes([p[0], p[1]]))
                        .copied()
                        .ok_or_else(|| Error::new("content_cid_missing_from_tounicode"))
                })
                .collect()
        } else {
            require(
                bytes.iter().all(|v| (32..=126).contains(v)),
                "non_ascii_standard_font_content",
            )?;
            String::from_utf8(bytes.to_vec())
                .map_err(|_| Error::new("non_ascii_standard_font_content"))
        }
    }
    pub fn qualify(&self, expected: &str, replacement: &str, cancel: &AtomicBool) -> Result<()> {
        let Some(map) = &self.map else {
            if let Some(c) = expected
                .chars()
                .chain(replacement.chars())
                .find(|c| !c.is_ascii())
            {
                return Err(Error::detail(
                    "russian_requires_embedded_font",
                    format!("U+{:04X}", u32::from(c)),
                ));
            }
            return Ok(());
        };
        let face = ttf_parser::Face::parse(&self.program, 0)
            .map_err(|_| Error::new("unreadable_truetype_program"))?;
        for c in expected.chars().chain(replacement.chars()) {
            checkpoint(cancel)?;
            let cid = map.reverse.get(&c).ok_or_else(|| {
                Error::detail(
                    "replacement_not_encodable",
                    format!("U+{:04X}", u32::from(c)),
                )
            })?;
            let glyph = face.glyph_index(c).filter(|id| id.0 != 0).ok_or_else(|| {
                Error::detail("missing_glyphs", format!("U+{:04X}", u32::from(c)))
            })?;
            require(glyph.0 == *cid, "cid_to_glyph_disagrees_with_font_cmap")?;
            require(!face.is_color_glyph(glyph), "colored_glyph_requires_audit")?;
            let advance = face
                .glyph_hor_advance(glyph)
                .ok_or_else(|| Error::new("missing_font_advance"))?;
            let width = f64::from(advance) * 1000.0 / f64::from(face.units_per_em());
            require(
                (self.widths.get(cid).copied().unwrap_or(self.default_width) - width).abs() <= 2.0,
                "pdf_width_disagrees_with_font",
            )?;
        }
        Ok(())
    }
}
