//! Older Type 1 subsets can have sequential custom character codes
//! and meaningful glyph names, but no Unicode map. Decode only recognized
//! producers with consistent widths. Never replace an existing map.
use super::*;
use lopdf::Dictionary;

#[derive(Clone, Copy)]
enum Scheme {
    Adv,
    Mstt,
    Cyrillic,
    Song,
}

// Older Song subsets use the original glyph indices in /Differences.
// The converter identifies related 8-bit banks by the same TTxxxxx
// prefix. A numeric gNNNN name alone is not evidence of this ordering.
fn song_bank(family: &str) -> Option<(&str, &str)> {
    let (face, suffix) = family.split_once('o')?;
    (face.len() == 7
        && face.starts_with("TT")
        && face[2..].bytes().all(|c| c.is_ascii_hexdigit())
        && suffix.len() == 11
        && suffix.bytes().all(|c| c.is_ascii_digit()))
    .then(|| (face, &suffix[..2]))
}

fn character(scheme: Scheme, name: &str) -> Option<char> {
    let name = name.strip_suffix("._").unwrap_or(name);
    match scheme {
        Scheme::Adv => match name.strip_prefix('C')?.parse::<u32>().ok()? {
            code @ 32..=126 => char::from_u32(code),
            128 => Some('ﬀ'),
            129 => Some('ﬃ'),
            174 => Some('ﬁ'),
            175 => Some('ﬂ'),
            177 => Some('–'),
            _ => None,
        },
        Scheme::Song => match name.strip_prefix('g')?.parse::<u32>().ok()? {
            103 => Some('·'),
            263 => Some('℃'),
            451 => Some('、'),
            452 => Some('。'),
            708 => Some('（'),
            709 => Some('）'),
            712 => Some('，'),
            726 => Some('：'),
            727 => Some('；'),
            n @ 980..=21881 => char::from_u32(0x4e00 + n - 980),
            _ => None,
        },
        Scheme::Cyrillic => {
            let code = name.strip_prefix('g')?.parse::<u32>().ok()?;
            if !(570..=633).contains(&code) {
                return None;
            }
            char::from_u32(code - 570 + 0x410)
        }
        Scheme::Mstt => {
            let hex = name.strip_prefix('G')?;
            if hex.len() != 2 {
                return None;
            }
            match u8::from_str_radix(hex, 16).ok()? {
                n @ 32..=126 => Some(n as char),
                n @ 192..=255 => char::from_u32(u32::from(n) - 192 + 0x410),
                0x91 => Some('‘'),
                0x92 => Some('’'),
                0x93 => Some('“'),
                0x94 => Some('”'),
                0x96 => Some('–'),
                0x97 => Some('—'),
                0xa0 => Some('\u{a0}'),
                0xa8 => Some('Ё'),
                0xb8 => Some('ё'),
                0xb9 => Some('№'),
                0xa9 => Some('©'),
                0xab => Some('«'),
                0xbb => Some('»'),
                _ => None,
            }
        }
    }
}

// These fonts only list C128 in Differences. Their Russian alphabet
// occupies consecutive slots, including Ё after Е. In particular 0xAD
// is a capital Л and must never be treated as a discretionary hyphen.
fn russian_adv(
    family: &str,
    first: usize,
    widths: &[Value],
    differences: &[Value],
) -> Option<Vec<(u8, char)>> {
    if first != 33
        || differences.len() != 2
        || differences[0].as_i64().ok()? != 128
        || differences[1].as_name().ok()? != b"C128"
    {
        return None;
    }
    let (length, a, zh, i, ya, number) = match family {
        "Advntimes" => (204, 770, 718, 552, 500, 989),
        "Advntimes-b" => (204, 718, 718, 500, 500, 1052),
        "Advntimes-i" => (211, 718, 989, 500, 552, 1052),
        _ => return None,
    };
    if widths.len() != length
        || [
            (161, a),
            (168, 989),
            (173, 770),
            (192, 1156),
            (194, 500),
            (201, zh),
            (203, i),
            (226, ya),
            (229, number),
            (235, 500),
            (236, 1000),
        ]
        .iter()
        .any(|&(n, w)| pdf::number(&widths[n - first]).ok() != Some(f64::from(w)))
    {
        return None;
    }
    let letters = "АБВГДЕЁЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯабвгдеёжзийклмнопрстуфхцчшщъыьэюя";
    Some(
        (33u8..=126)
            .map(|c| (c, c as char))
            .chain((161u8..=226).zip(letters.chars()))
            .chain([(229, '№'), (235, '–'), (236, '—')])
            .collect(),
    )
}

fn mapping(
    doc: &Document,
    font: &Dictionary,
    sibling: Option<&[(u8, char)]>,
    song_faces: &std::collections::BTreeSet<String>,
) -> Option<Vec<(u8, char)>> {
    if font.has(b"ToUnicode") || !pdf::is_name(font.get(b"Subtype").ok(), b"Type1") {
        return None;
    }
    let family = std::str::from_utf8(font.get(b"BaseFont").ok()?.as_name().ok()?)
        .ok()?
        .rsplit('+')
        .next()?;
    let desc = pdf::dict(doc, pdf::get(doc, font, b"FontDescriptor").ok()?).ok()?;
    let stream = pdf::get(doc, desc, b"FontFile3").ok()?.as_stream().ok()?;
    if !pdf::is_name(stream.dict.get(b"Subtype").ok(), b"Type1C") {
        return None;
    }
    let enc = pdf::dict(doc, pdf::get(doc, font, b"Encoding").ok()?).ok()?;
    let differences = pdf::array(pdf::get(doc, enc, b"Differences").ok()?).ok()?;
    let widths = pdf::array(pdf::get(doc, font, b"Widths").ok()?).ok()?;
    let first = pdf::integer(font.get(b"FirstChar").ok()?, 255).ok()? as usize;
    if differences.len() > 512 || widths.len() > 256 {
        return None;
    }
    // A stressed letter may use a separate one-glyph resource with
    // the same producer's glyph name. Only reuse a verified alphabet
    // when the main subset contains that letter and the width matches.
    if let Some(alphabet) = sibling {
        if family.starts_with("MSTT")
            && first == 1
            && widths.len() == 1
            && differences.len() == 2
            && differences[0].as_i64().ok()? == 1
            && differences[1].as_name().ok()? == b"GFB"
            && alphabet.iter().any(|&(_, c)| c == 'ы')
            && (640.0..=700.0).contains(&pdf::number(&widths[0]).ok()?)
        {
            return Some(vec![(1, 'ы')]);
        }
        return None;
    }
    if matches!(family, "Advntimes" | "Advntimes-b" | "Advntimes-i") {
        return russian_adv(family, first, widths, differences);
    }
    if first > 8 {
        return None;
    }
    let scheme = match family {
        "AdvPSTim" | "AdvPSTim-I" | "AdvPSTim-B" | "AdvPSTim-BI" => Scheme::Adv,
        "TimesNewRoman" | "TimesNewRoman,Bold" | "TimesNewRoman,Italic" | "Arial,Bold" => {
            Scheme::Cyrillic
        }
        f if f.starts_with("MSTT") => Scheme::Mstt,
        f if song_bank(f).is_some() => Scheme::Song,
        _ => return None,
    };
    if matches!(scheme, Scheme::Song)
        && (first != 1
            || widths.len() < 100
            || differences.len() != 2 * widths.len()
            || desc.get(b"FontName").ok()?.as_name().ok()?
                != font.get(b"BaseFont").ok()?.as_name().ok()?
            || pdf::number(desc.get(b"Ascent").ok()?).ok()? != 709.
            || pdf::number(desc.get(b"Descent").ok()?).ok()? != -241.
            || differences
                .as_chunks::<2>()
                .0
                .iter()
                .enumerate()
                .any(|(i, pair)| pair[0].as_i64().ok() != Some((i + 1) as i64))
            || widths.iter().any(|w| pdf::number(w).ok() != Some(1000.)))
    {
        return None;
    }
    let mut next = 256;
    let mut codes = Vec::new();
    let mut metrics = std::collections::BTreeMap::new();
    for item in differences {
        if let Ok(n) = item.as_i64() {
            next = usize::try_from(n).ok()?;
            continue;
        }
        let name = std::str::from_utf8(item.as_name().ok()?).ok()?;
        let ch = character(scheme, name)?;
        let w = pdf::number(widths.get(next.checked_sub(first)?)?).ok()?;
        let code = u8::try_from(next).ok()?;
        if codes.last().is_some_and(|&(prev, _)| prev >= code) || !(0.0..=2000.).contains(&w) {
            return None;
        }
        codes.push((code, ch));
        metrics.insert(ch, w);
        next += 1;
    }
    // Reject similar-looking glyph ID schemes. Verify multiple independent
    // anchors, including a narrow glyph or space, in the actual subset.
    let near = |ch, expected: f64| metrics.get(&ch).is_some_and(|w| (w - expected).abs() <= 3.);
    let known = match scheme {
        Scheme::Song => {
            let (face, bank) = song_bank(family)?;
            metrics.len() == codes.len()
                && match bank {
                    "00" => "、。（），：；".chars().all(|c| metrics.contains_key(&c)),
                    "01" => song_faces.contains(face),
                    _ => false,
                }
        }
        Scheme::Adv => near('i', 270.) && near('t', 333.) && near('a', 500.) && near('e', 437.),
        Scheme::Mstt => {
            metrics
                .keys()
                .filter(|&&c| ('А'..='я').contains(&c))
                .count()
                >= 20
                && (245.0..=255.).contains(metrics.get(&' ')?)
                && (near('а', 447.) || near('а', 490.))
                && (near('о', 504.) || near('о', 490.))
        }
        Scheme::Cyrillic => match family {
            "Arial,Bold" => {
                near('е', 556.) && near('с', 556.) && near('и', 615.) && near('т', 490.)
            }
            "TimesNewRoman,Italic" => {
                near('е', 444.) && near('о', 500.) && near('и', 500.) && near('т', 722.)
            }
            "TimesNewRoman,Bold" => {
                near('е', 444.) && near('о', 500.) && near('и', 576.) && near('т', 491.)
            }
            _ => near('е', 444.) && near('о', 500.) && near('и', 535.) && near('т', 437.),
        },
    };
    (known && metrics.len() >= 16).then_some(codes)
}

fn cmap(codes: &[(u8, char)]) -> Vec<u8> {
    use std::fmt::Write;
    let mut data = String::from(
        "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n/CMapName /Digamma-UCS def\n/CMapType 2 def\n1 begincodespacerange\n<00> <FF>\nendcodespacerange\n",
    );
    for chunk in codes.chunks(100) {
        writeln!(data, "{} beginbfchar", chunk.len()).unwrap();
        for &(code, ch) in chunk {
            writeln!(data, "<{code:02X}> <{:04X}>", ch as u32).unwrap();
        }
        data.push_str("endbfchar\n");
    }
    data.push_str("endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n");
    data.into_bytes()
}

// Create a private revision for this page only. The session, shared font
// dictionaries and the original bytes stay intact. Subsequent edits see
// ToUnicode and do not append another resource revision.
pub(in crate::paragraph) fn recover(
    doc: &mut Document,
    source: &[u8],
    id: ObjectId,
    cancel: &AtomicBool,
) -> Result<Option<Vec<u8>>> {
    let Some(res) = pdf::inherited(doc, id, b"Resources")? else {
        return Ok(None);
    };
    let Ok(resources) = pdf::dict(doc, res) else {
        return Ok(None);
    };
    let Ok(fonts) = pdf::get(doc, resources, b"Font").and_then(|v| pdf::dict(doc, v)) else {
        return Ok(None);
    };
    if fonts.len() > 256 {
        return Ok(None);
    }
    let mut updates = vec![];
    let mut alphabet = None;
    let mut song_faces = std::collections::BTreeSet::new();
    let mut banks = Vec::new();
    for (name, item) in fonts.iter() {
        checkpoint(cancel)?;
        let Ok(font) = pdf::dict(doc, item) else {
            continue;
        };
        let face = font
            .get(b"BaseFont")
            .ok()
            .and_then(|v| v.as_name().ok())
            .and_then(|s| std::str::from_utf8(s).ok())
            .and_then(|s| song_bank(s.rsplit('+').next()?));
        if matches!(face, Some((_, "01"))) {
            banks.push((name, font));
            continue;
        }
        if let Some(map) = mapping(doc, font, None, &song_faces) {
            if let Some((id, "00")) = face {
                song_faces.insert(id.to_owned());
            }
            if font
                .get(b"BaseFont")
                .ok()
                .and_then(|f| f.as_name().ok())
                .is_some_and(|s| s.windows(4).any(|p| p == b"MSTT"))
                && map.iter().any(|&(_, c)| c == 'ы')
            {
                alphabet = Some(map.clone());
            }
            updates.push((name.clone(), font.clone(), cmap(&map)));
        }
    }
    for (name, font) in banks {
        if let Some(map) = mapping(doc, font, None, &song_faces) {
            updates.push((name.clone(), font.clone(), cmap(&map)));
        }
    }
    if let Some(alphabet) = alphabet.as_deref() {
        for (name, item) in fonts.iter() {
            if let Ok(font) = pdf::dict(doc, item)
                && let Some(map) = mapping(doc, font, Some(alphabet), &song_faces)
            {
                updates.push((name.clone(), font.clone(), cmap(&map)));
            }
        }
    }
    if updates.is_empty() {
        return Ok(None);
    }
    let mut resources = resources.clone();
    let mut fonts = fonts.clone();
    let mut page = doc
        .get_dictionary(id)
        .map_err(|_| Error::new("invalid_page_reference"))?
        .clone();
    let first = doc
        .max_id
        .checked_add(1)
        .filter(|v| *v < u32::MAX - 1024)
        .ok_or_else(|| Error::new("too_many_pdf_objects"))?;
    for (name, mut font, map) in updates {
        font.set("ToUnicode", stream(doc, map));
        fonts.set(name, doc.add_object(font));
    }
    resources.set("Font", doc.add_object(fonts));
    page.set("Resources", doc.add_object(resources));
    append(source, doc, id, page, first, cancel).map(Some)
}
