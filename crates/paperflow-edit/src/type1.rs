//! Bounded, non-executing Type1 font inspection for existing embedded glyphs.
//! FontFile is never executed here. Only its CharStrings names are inspected.
use crate::{Error, Result, checkpoint, pdf, require};
use lopdf::{Dictionary, Document, Encoding, Object};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::atomic::AtomicBool,
};

pub(crate) struct Font {
    pub name: String,
    map: BTreeMap<u8, String>,
    reverse: BTreeMap<String, u8>,
    widths: BTreeMap<u8, f64>,
}
fn token<'a>(data: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    while *pos < data.len() {
        if data[*pos].is_ascii_whitespace() {
            *pos += 1;
            continue;
        }
        if data[*pos] == b'%' {
            while *pos < data.len() && data[*pos] != b'\n' {
                *pos += 1;
            }
            continue;
        }
        break;
    }
    let start = *pos;
    if start == data.len() {
        return None;
    }
    *pos += 1;
    while *pos < data.len() && !data[*pos].is_ascii_whitespace() {
        *pos += 1;
    }
    Some(&data[start..*pos])
}
fn charset(
    data: &[u8],
    length1: usize,
    length2: usize,
    cancel: &AtomicBool,
) -> Result<BTreeSet<Vec<u8>>> {
    require(
        length1 >= 16
            && length1
                .checked_add(length2)
                .is_some_and(|n| n <= data.len()),
        "type1_program_bounds",
    )?;
    let mut plain = Vec::with_capacity(length2);
    let mut r = 55665u16;
    for (i, c) in data[length1..length1 + length2].iter().copied().enumerate() {
        if i % 4096 == 0 {
            checkpoint(cancel)?;
        }
        plain.push(c ^ (r >> 8) as u8);
        r = (u16::from(c).wrapping_add(r))
            .wrapping_mul(52845)
            .wrapping_add(22719);
    }
    let start = plain
        .windows(12)
        .position(|s| s == b"/CharStrings")
        .ok_or_else(|| Error::new("type1_charstrings_unavailable"))?;
    let mut p = start + 12;
    let count = token(&plain, &mut p)
        .and_then(|b| std::str::from_utf8(b).ok())
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| *n > 0 && *n <= 4096)
        .ok_or_else(|| Error::new("type1_charstrings_unavailable"))?;
    require(
        token(&plain, &mut p) == Some(b"dict"),
        "type1_charstrings_unavailable",
    )?;
    if token(&plain, &mut p) == Some(b"dup") {
        require(
            token(&plain, &mut p) == Some(b"begin"),
            "type1_charstrings_unavailable",
        )?;
    } else {
        return Err(Error::new("type1_charstrings_unavailable"));
    }
    let mut names = BTreeSet::new();
    loop {
        checkpoint(cancel)?;
        let name =
            token(&plain, &mut p).ok_or_else(|| Error::new("type1_charstrings_unavailable"))?;
        if name == b"end" {
            break;
        }
        require(
            name.starts_with(b"/") && name.len() > 1 && name.len() <= 128 && names.len() < count,
            "type1_charstrings_unavailable",
        )?;
        require(names.insert(name[1..].to_vec()), "type1_duplicate_glyph")?;
        let len = token(&plain, &mut p)
            .and_then(|b| std::str::from_utf8(b).ok())
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|n| *n > 0 && *n <= 1024 * 1024)
            .ok_or_else(|| Error::new("type1_charstrings_unavailable"))?;
        require(
            matches!(token(&plain, &mut p), Some(b"RD" | b"-|")),
            "type1_charstrings_unavailable",
        )?;
        require(
            p < plain.len() && plain[p].is_ascii_whitespace(),
            "type1_charstrings_unavailable",
        )?;
        p += 1;
        require(
            p.checked_add(len).is_some_and(|n| n <= plain.len()),
            "type1_program_bounds",
        )?;
        p += len;
        match token(&plain, &mut p) {
            Some(b"ND" | b"|-") => {}
            Some(b"noaccess") => require(
                token(&plain, &mut p) == Some(b"def"),
                "type1_charstrings_unavailable",
            )?,
            _ => return Err(Error::new("type1_charstrings_unavailable")),
        }
    }
    require(
        names.contains(b".notdef".as_slice()),
        "type1_charstrings_unavailable",
    )?;
    Ok(names)
}
fn glyph_text(name: &[u8], code: u8, encoding: &Encoding<'_>) -> Option<String> {
    let ligature = match name {
        b"ff" => Some("ff"),
        b"fi" => Some("fi"),
        b"fl" => Some("fl"),
        b"ffi" => Some("ffi"),
        b"ffl" => Some("ffl"),
        _ => None,
    };
    ligature.map(str::to_owned).or_else(|| {
        let Encoding::Differences(d) = encoding else {
            return None;
        };
        d.map
            .get(&code)
            .and_then(|g| char::from_u32(u32::from(g.utf16_code_unit())))
            .map(|c| c.to_string())
    })
}
pub(crate) fn base_name(name: &str) -> &str {
    let b = name.as_bytes();
    if b.len() > 7 && b[6] == b'+' && b[..6].iter().all(u8::is_ascii_uppercase) {
        &name[7..]
    } else {
        name
    }
}
impl Font {
    pub fn parse(doc: &Document, font: &Dictionary, cancel: &AtomicBool) -> Result<Self> {
        require(
            pdf::is_name(font.get(b"Subtype").ok(), b"Type1"),
            "type1_profile_unavailable",
        )?;
        let name = std::str::from_utf8(
            pdf::get(doc, font, b"BaseFont")?
                .as_name()
                .map_err(|_| Error::new("invalid_font_name"))?,
        )
        .map_err(|_| Error::new("invalid_font_name"))?
        .to_owned();
        let descriptor = pdf::dict(doc, pdf::get(doc, font, b"FontDescriptor")?)?;
        let file = pdf::get(doc, descriptor, b"FontFile")?
            .as_stream()
            .map_err(|_| Error::new("type1_profile_unavailable"))?;
        let program = pdf::decoded(file, 8 * 1024 * 1024)?;
        let length1 =
            pdf::integer(pdf::get(doc, &file.dict, b"Length1")?, 8 * 1024 * 1024)? as usize;
        let length2 =
            pdf::integer(pdf::get(doc, &file.dict, b"Length2")?, 8 * 1024 * 1024)? as usize;
        let names = charset(&program, length1, length2, cancel)?;
        let encoding = pdf::dict(doc, pdf::get(doc, font, b"Encoding")?)?;
        let differences = pdf::array(pdf::get(doc, encoding, b"Differences")?)?;
        require(differences.len() <= 512, "type1_encoding_limit")?;
        let mut glyphs = BTreeMap::new();
        let mut code = 0u32;
        for value in differences {
            if let Object::Name(name) = value {
                require(code < 256, "type1_encoding_limit")?;
                glyphs.insert(code as u8, name.clone());
                code += 1;
            } else {
                code = pdf::integer(value, 255)?;
            }
        }
        // Force bounded, explicit ToUnicode; no platform or standard encoding guess.
        require(font.has(b"ToUnicode"), "missing_tounicode")?;
        let glyph_encoding = font
            .get_font_encoding_with_limit(doc, 128 * 1024)
            .map_err(|e| Error::detail("type1_tounicode", e))?;
        require(
            matches!(glyph_encoding, Encoding::Differences(_)),
            "type1_profile_unavailable",
        )?;
        let mut unicode_only = font.clone();
        unicode_only.remove(b"Encoding");
        let Encoding::UnicodeMapEncoding(unicode) = unicode_only
            .get_font_encoding_with_limit(doc, 128 * 1024)
            .map_err(|e| Error::detail("type1_tounicode", e))?
        else {
            return Err(Error::new("type1_profile_unavailable"));
        };
        let first = pdf::integer(pdf::get(doc, font, b"FirstChar")?, 255)?;
        let widths_array = pdf::array(pdf::get(doc, font, b"Widths")?)?;
        require(
            widths_array.len() <= 256 && first as usize + widths_array.len() <= 256,
            "type1_widths",
        )?;
        let mut map = BTreeMap::new();
        let mut reverse = BTreeMap::new();
        let mut widths = BTreeMap::new();
        for (i, w) in widths_array.iter().enumerate() {
            checkpoint(cancel)?;
            let code = (first as usize + i) as u8;
            let width = pdf::number(w)?;
            if width <= 0.0 || width > 4000.0 {
                continue;
            }
            // PDFium's simple-font cursor uses integer Widths. Retaining the
            // fractional dictionary values here displaced the next object by
            // 0.035 pt in the user's TeX caption after a shorter replacement.
            let width = width.trunc();
            let Some(name) = glyphs.get(&code).filter(|name| names.contains(*name)) else {
                continue;
            };
            let Some(units) = unicode.get(u32::from(code), 1) else {
                continue;
            };
            let text = String::from_utf16(&units).map_err(|_| Error::new("type1_tounicode"))?;
            if glyph_text(name, code, &glyph_encoding).as_deref() != Some(text.as_str()) {
                continue;
            }
            require(!reverse.contains_key(&text), "type1_ambiguous_encoding")?;
            reverse.insert(text.clone(), code);
            map.insert(code, text);
            widths.insert(code, width);
        }
        require(!map.is_empty(), "type1_profile_unavailable")?;
        Ok(Self {
            name,
            map,
            reverse,
            widths,
        })
    }
    pub fn show(&self, op: &lopdf::content::Operation) -> Result<(String, f64, f64, Vec<Object>)> {
        let mut text = String::new();
        let mut advance = 0.0;
        let mut gaps = Vec::new();
        let mut prefix = Vec::new();
        let mut seen = false;
        let parts = if op.operator == "TJ" {
            pdf::array(
                op.operands
                    .first()
                    .ok_or_else(|| Error::new("type1_show"))?,
            )?
            .to_vec()
        } else {
            vec![
                op.operands
                    .last()
                    .ok_or_else(|| Error::new("type1_show"))?
                    .clone(),
            ]
        };
        for part in &parts {
            if let Object::String(bytes, _) = part {
                for code in bytes {
                    text.push_str(
                        self.map
                            .get(code)
                            .ok_or_else(|| Error::new("type1_missing_glyph"))?,
                    );
                    advance += self.widths[code];
                }
                seen |= !bytes.is_empty();
            } else {
                let n = pdf::number(part)?;
                require(n.abs() <= 100_000.0, "type1_show")?;
                advance -= n;
                if !seen {
                    prefix.push(part.clone());
                } else if (-2000.0..=-120.0).contains(&n) {
                    text.push(' ');
                    gaps.push(-n);
                }
            }
        }
        require(text.len() <= 4096, "type1_show")?;
        gaps.sort_by(f64::total_cmp);
        let space = gaps.get(gaps.len() / 2).copied().unwrap_or(333.0);
        Ok((text, advance, space, prefix))
    }
    pub fn encode(&self, text: &str, space: f64) -> Result<(Vec<Object>, f64)> {
        let mut parts = Vec::new();
        let mut bytes = Vec::new();
        let mut advance = 0.0;
        let mut rest = text;
        while !rest.is_empty() {
            if let Some(after) = rest.strip_prefix(' ') {
                if !bytes.is_empty() {
                    parts.push(Object::String(
                        std::mem::take(&mut bytes),
                        lopdf::StringFormat::Hexadecimal,
                    ));
                }
                parts.push(Object::Real(-space as f32));
                advance += space;
                rest = after;
                continue;
            }
            let (s, code) = self
                .reverse
                .iter()
                .filter(|(s, _)| rest.starts_with(s.as_str()))
                .max_by_key(|(s, _)| s.len())
                .ok_or_else(|| {
                    let code = rest.chars().next().map(u32::from).unwrap_or_default();
                    Error::detail("type1_missing_glyph", format!("U+{code:04X}"))
                })?;
            bytes.push(*code);
            advance += self.widths[code];
            rest = &rest[s.len()..];
        }
        if !bytes.is_empty() {
            parts.push(Object::String(bytes, lopdf::StringFormat::Hexadecimal));
        }
        Ok((parts, advance))
    }
}
