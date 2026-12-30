//! Bounded installed TrueType discovery and explicit, portable PDF embedding.
use crate::{
    Error, Result, checkpoint, digest,
    font::Font,
    formatting::{FontChoice, FontToken},
    pdf, require,
    session::Key,
};
use lopdf::{Document, Object, Stream, dictionary};
use std::{
    collections::BTreeMap,
    fs::File,
    io::Read,
    path::PathBuf,
    sync::{OnceLock, atomic::AtomicBool},
};
const PREFIX: &[u8] = b"@installed:";
struct Installed {
    path: PathBuf,
    name: String,
    family: String,
    weight: u16,
    italic: bool,
    hash: [u8; 32],
    id: Vec<u8>,
}
static INDEX: OnceLock<Vec<Installed>> = OnceLock::new();
fn bytes(path: &PathBuf) -> Result<Vec<u8>> {
    let f = File::open(path).map_err(|e| Error::detail("system_font_read", e))?;
    require(
        f.metadata()
            .map_err(|e| Error::detail("system_font_read", e))?
            .len()
            <= 8 * 1024 * 1024,
        "system_font_limit",
    )?;
    let mut b = Vec::new();
    f.take(8 * 1024 * 1024 + 1)
        .read_to_end(&mut b)
        .map_err(|e| Error::detail("system_font_read", e))?;
    require(b.len() <= 8 * 1024 * 1024, "system_font_limit")?;
    Ok(b)
}
fn face(data: &[u8]) -> Result<ttf_parser::Face<'_>> {
    let f = ttf_parser::Face::parse(data, 0).map_err(|_| Error::new("system_font_unsupported"))?;
    require(
        !f.is_variable() && f.tables().glyf.is_some(),
        "system_font_unsupported",
    )?;
    let os = f
        .tables()
        .os2
        .ok_or_else(|| Error::new("system_font_embedding_permission"))?;
    require(
        matches!(
            os.permissions(),
            Some(ttf_parser::Permissions::Installable | ttf_parser::Permissions::Editable)
        ) && os.is_outline_embedding_allowed(),
        "system_font_embedding_permission",
    )?;
    Ok(f)
}
fn index() -> &'static [Installed] {
    INDEX.get_or_init(|| {
        let mut dirs = Vec::new();
        #[cfg(windows)]
        {
            if let Some(w) = std::env::var_os("WINDIR") {
                dirs.push(PathBuf::from(w).join("Fonts"));
            }
            if let Some(w) = std::env::var_os("LOCALAPPDATA") {
                dirs.push(PathBuf::from(w).join("Microsoft/Windows/Fonts"));
            }
        }
        #[cfg(not(windows))]
        {
            dirs.push(PathBuf::from("/usr/share/fonts/truetype/dejavu"));
            dirs.push(PathBuf::from("/Library/Fonts"));
        }
        let mut paths = Vec::new();
        for d in dirs {
            if let Ok(items) = std::fs::read_dir(d) {
                paths.extend(
                    items
                        .flatten()
                        .take(2048)
                        .map(|p| p.path())
                        .filter(|p| p.extension().is_some_and(|s| s.eq_ignore_ascii_case("ttf"))),
                );
            }
        }
        paths.sort_by_key(|p| {
            let name = p
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_lowercase();
            let preferred = [
                "times.ttf",
                "timesbd.ttf",
                "timesi.ttf",
                "timesbi.ttf",
                "arial.ttf",
                "arialbd.ttf",
                "ariali.ttf",
                "cour.ttf",
                "courbd.ttf",
                "segoeui.ttf",
                "dejavuserif.ttf",
                "dejavusans.ttf",
            ]
            .contains(&name.as_str());
            (!preferred, name)
        });
        let mut cost = 0usize;
        let mut result = Vec::new();
        for path in paths.into_iter().take(1024) {
            if result.len() >= 256 || cost >= 192 * 1024 * 1024 {
                break;
            }
            let Ok(data) = bytes(&path) else {
                continue;
            };
            cost += data.len();
            let Ok(f) = face(&data) else {
                continue;
            };
            let Some(name) = f
                .names()
                .into_iter()
                .filter(|n| n.name_id == ttf_parser::name_id::POST_SCRIPT_NAME)
                .find_map(|n| n.to_string())
            else {
                continue;
            };
            if name.len() > 120
                || !name.is_ascii()
                || name.chars().any(|c| c.is_control() || c.is_whitespace())
            {
                continue;
            }
            let hash = digest(&data);
            let mut id = PREFIX.to_vec();
            id.extend_from_slice(crate::hex(&hash).as_bytes());
            let family = f
                .names()
                .into_iter()
                .filter(|n| n.name_id == ttf_parser::name_id::FAMILY)
                .find_map(|n| n.to_string())
                .unwrap_or_else(|| name.clone());
            result.push(Installed {
                family,
                weight: f.weight().to_number(),
                italic: f.is_italic(),
                path,
                name,
                hash,
                id,
            });
        }
        result
    })
}
pub(crate) fn is_installed(token: &FontToken) -> bool {
    token.resource.starts_with(PREFIX)
}
pub(crate) fn choices(key: Key, page: u32, cancel: &AtomicBool) -> Result<Vec<FontChoice>> {
    checkpoint(cancel)?;
    let mut out = Vec::new();
    for f in index() {
        checkpoint(cancel)?;
        out.push(FontChoice {
            token: FontToken {
                key,
                page,
                resource: f.id.clone(),
                fingerprint: f.hash,
            },
            name: format!("{} · ПК", f.name),
            embedded: false,
        });
    }
    Ok(out)
}
impl FontToken {
    /// Resolve the same installed face used for embedding, without reading files on the UI thread.
    pub fn display_face(&self) -> Option<(&'static str, u16, bool)> {
        let f = INDEX
            .get()?
            .iter()
            .find(|f| f.hash == self.fingerprint && f.id == self.resource)?;
        Some((&f.family, f.weight, f.italic))
    }
}
/// Assign only missing characters. Try the matching face first, then
/// faces with the same weight and slant. Every chosen file is checked
/// again by embed() before it is added to the page.
pub(crate) fn fallbacks(
    source: &str,
    choices: &[FontChoice],
    needed: &std::collections::BTreeSet<char>,
    cancel: &AtomicBool,
) -> Result<BTreeMap<char, usize>> {
    let preferred = crate::paragraph::preferred_font(source, choices)
        .ok_or_else(|| Error::new("paragraph_glyph"))?;
    let result = select_faces(preferred, choices.len(), needed, cancel)?;
    if let Some(c) = needed.iter().find(|c| !result.contains_key(*c)) {
        return Err(Error::detail(
            "system_font_missing_glyph",
            format!("U+{:04X}", *c as u32),
        ));
    }
    Ok(result)
}

fn select_faces(
    preferred: usize,
    count: usize,
    needed: &std::collections::BTreeSet<char>,
    cancel: &AtomicBool,
) -> Result<BTreeMap<char, usize>> {
    let mut order = (0..count).collect::<Vec<_>>();
    let desired = &index()[preferred];
    order.sort_by_key(|&i| {
        let f = &index()[i];
        (
            i != preferred,
            f.italic != desired.italic,
            (f.weight >= 600) != (desired.weight >= 600),
            f.family != desired.family,
            f.weight.abs_diff(desired.weight),
            i,
        )
    });
    let mut remaining = needed.clone();
    let mut result = BTreeMap::new();
    for i in order {
        if remaining.is_empty() {
            break;
        }
        checkpoint(cancel)?;
        let item = &index()[i];
        let Ok(data) = bytes(&item.path) else {
            continue;
        };
        let Ok(face) = face(&data) else { continue };
        let mut ids = std::collections::BTreeSet::new();
        remaining.retain(|&c| {
            if let Some(g) = face.glyph_index(c)
                && g.0 != 0
                && !face.is_color_glyph(g)
                && face.glyph_hor_advance(g).is_some()
                && ids.insert(g.0)
            {
                result.insert(c, i);
                false
            } else {
                true
            }
        });
    }
    Ok(result)
}
/// Character metrics in em units for an embedded Type 0 font in a new PDF.
#[derive(Clone, Copy)]
pub struct PrintGlyph {
    pub font: lopdf::ObjectId,
    pub id: u16,
    pub advance: f32,
}

/// Reuse the editor's audited TrueType files, permissions, fallback order,
/// widths and ToUnicode maps. Missing glyphs are left to the caller.
pub fn embed_print_font(
    doc: &mut Document,
    family: &str,
    bold: bool,
    italic: bool,
    chars: &std::collections::BTreeSet<char>,
) -> Result<BTreeMap<char, PrintGlyph>> {
    let preferred = index()
        .iter()
        .enumerate()
        .min_by_key(|(_, f)| {
            (
                !f.family.eq_ignore_ascii_case(family),
                !matches!(f.family.as_str(), "Arial" | "DejaVu Sans"),
                f.italic != italic,
                f.weight.abs_diff(if bold { 700 } else { 400 }),
            )
        })
        .map(|(i, _)| i)
        .ok_or_else(|| Error::new("system_font_missing"))?;
    let cancel = AtomicBool::new(false);
    let mut groups = BTreeMap::<usize, String>::new();
    let selected = select_faces(preferred, index().len(), chars, &cancel)?;
    for (&c, &i) in &selected {
        groups.entry(i).or_default().push(c);
    }
    let mut glyphs = BTreeMap::new();
    for (i, text) in groups {
        let (font, codes) = add_font(doc, &index()[i], &text, &cancel)?;
        for (id, (c, width)) in codes {
            // add_font includes the editor alphabet. Do not let an extra
            // mapping in a fallback face take priority over the selected face.
            if selected.get(&c) != Some(&i) {
                continue;
            }
            glyphs.insert(
                c,
                PrintGlyph {
                    font,
                    id,
                    advance: width / 1000.,
                },
            );
        }
    }
    Ok(glyphs)
}
pub(crate) struct Import {
    pub resource: Vec<u8>,
    pub font: Font,
    pub original_resources: Object,
}
pub(crate) fn embed(
    doc: &mut Document,
    token: &FontToken,
    text: &str,
    cancel: &AtomicBool,
) -> Result<Import> {
    checkpoint(cancel)?;
    let f = index()
        .iter()
        .find(|f| f.id == token.resource && f.hash == token.fingerprint)
        .ok_or_else(|| Error::new("system_font_stale"))?;
    let (font, _) = add_font(doc, f, text, cancel)?;
    let (id, _) = crate::audit::annotation_page(doc, token.page)?;
    let original_resources = pdf::inherited(doc, id, b"Resources")?
        .ok_or_else(|| Error::new("missing_page_resources"))?
        .clone();
    let mut resources = pdf::dict(doc, &original_resources)?.clone();
    let mut fonts = pdf::opt(doc, &resources, b"Font")?
        .map(|v| pdf::dict(doc, v).cloned())
        .transpose()?
        .unwrap_or_default();
    let resource = (0..128)
        .map(|n| format!("PFInstalled{n}").into_bytes())
        .find(|n| !fonts.has(n))
        .ok_or_else(|| Error::new("format_invalid_font"))?;
    fonts.set(resource.clone(), font);
    resources.set("Font", fonts);
    doc.get_dictionary_mut(id)
        .map_err(|_| Error::new("invalid_page_reference"))?
        .set("Resources", resources);
    let decoded = Font::parse(doc, &Object::Reference(font), cancel)?;
    decoded.qualify(text, text, cancel)?;
    Ok(Import {
        resource,
        font: decoded,
        original_resources,
    })
}

type Codes = BTreeMap<u16, (char, f32)>;
fn add_font(
    doc: &mut Document,
    f: &Installed,
    text: &str,
    cancel: &AtomicBool,
) -> Result<(lopdf::ObjectId, Codes)> {
    let data = bytes(&f.path)?;
    require(digest(&data) == f.hash, "system_font_stale")?;
    let parsed = face(&data)?;
    let scale = 1000.0 / f32::from(parsed.units_per_em());
    let mut codes = BTreeMap::new();
    for c in text.chars() {
        checkpoint(cancel)?;
        let gid = parsed.glyph_index(c).filter(|g| g.0 != 0).ok_or_else(|| {
            Error::detail(
                "system_font_missing_glyph",
                format!("U+{:04X}", u32::from(c)),
            )
        })?;
        require(!parsed.is_color_glyph(gid), "system_font_unsupported")?;
        if let Some((old, _)) = codes.get(&gid.0) {
            require(*old == c, "system_font_ambiguous_glyph")?;
        }
        let width = f32::from(
            parsed
                .glyph_hor_advance(gid)
                .ok_or_else(|| Error::new("missing_font_advance"))?,
        ) * scale;
        codes.insert(gid.0, (c, width));
    }
    // Include the supported alphabet, so the embedded font remains editable
    // after reopening on a machine without the original installed font.
    for c in (32..=126)
        .chain(0xa0..=0x24f)
        .chain(0x386..=0x3ff)
        .chain(0x400..=0x4ff)
        .chain(0x2000..=0x2030)
        .chain(0x2070..=0x208e)
        .chain([0x2116])
        .chain(0x2190..=0x21d4)
        .chain(0x2200..=0x2265)
        .filter_map(char::from_u32)
    {
        checkpoint(cancel)?;
        if !crate::supported_text(&c.to_string()) {
            continue;
        }
        let Some(g) = parsed.glyph_index(c).filter(|g| g.0 != 0) else {
            continue;
        };
        if codes.contains_key(&g.0) || parsed.is_color_glyph(g) {
            continue;
        }
        if let Some(w) = parsed.glyph_hor_advance(g) {
            codes.insert(g.0, (c, f32::from(w) * scale));
        }
    }
    let mut cmap = format!(
        "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n\
         /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
         /CMapName /PaperflowInstalled{} def\n/CMapType 2 def\n\
         1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n",
        doc.max_id,
    );
    let entries: Vec<_> = codes.iter().collect();
    for chunk in entries.chunks(100) {
        cmap.push_str(&format!("{} beginbfchar\n", chunk.len()));
        for (gid, (c, _)) in chunk {
            let unicode = c
                .encode_utf16(&mut [0u16; 2])
                .iter()
                .map(|u| format!("{u:04X}"))
                .collect::<String>();
            cmap.push_str(&format!("<{gid:04X}> <{unicode}>\n"));
        }
        cmap.push_str("endbfchar\n");
    }
    cmap.push_str("endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n");
    let bb = parsed.global_bounding_box();
    let bbox = vec![
        Object::Real(f32::from(bb.x_min) * scale),
        Object::Real(f32::from(bb.y_min) * scale),
        Object::Real(f32::from(bb.x_max) * scale),
        Object::Real(f32::from(bb.y_max) * scale),
    ];
    let ascent = f32::from(parsed.ascender()) * scale;
    let descent = f32::from(parsed.descender()) * scale;
    let italic = parsed.italic_angle();
    let mut program = Stream::new(dictionary! {"Length1"=>data.len() as i64}, data);
    program
        .compress()
        .map_err(|e| Error::detail("system_font_encode", e))?;
    let file = doc.add_object(program);
    let descriptor=doc.add_object(dictionary!{"Type"=>"FontDescriptor","FontName"=>Object::Name(f.name.as_bytes().to_vec()),"Flags"=>32,"FontBBox"=>bbox,"ItalicAngle"=>italic,"Ascent"=>ascent,"Descent"=>descent,"CapHeight"=>ascent,"StemV"=>80,"FontFile2"=>file});
    let mut widths = Vec::new();
    for (gid, (_, w)) in &codes {
        widths.push(Object::Integer(i64::from(*gid)));
        widths.push(Object::Array(vec![Object::Real(*w)]));
    }
    let child=doc.add_object(dictionary!{"Type"=>"Font","Subtype"=>"CIDFontType2","BaseFont"=>Object::Name(f.name.as_bytes().to_vec()),"CIDSystemInfo"=>dictionary!{"Registry"=>Object::string_literal("Adobe"),"Ordering"=>Object::string_literal("Identity"),"Supplement"=>0},"FontDescriptor"=>descriptor,"CIDToGIDMap"=>"Identity","W"=>widths,"DW"=>1000});
    let unicode = doc.add_object(Stream::new(dictionary! {}, cmap.into_bytes()));
    let font=doc.add_object(dictionary!{"Type"=>"Font","Subtype"=>"Type0","BaseFont"=>Object::Name(f.name.as_bytes().to_vec()),"Encoding"=>"Identity-H","DescendantFonts"=>vec![Object::Reference(child)],"ToUnicode"=>unicode});
    Ok((font, codes))
}
