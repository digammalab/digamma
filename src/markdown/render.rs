//! Keep one row per physical line, including blank lines and the final LF.
//! Parser ranges determine context. Display strings never replace the source.
use super::callout;
use super::*;
use pulldown_cmark::{Alignment, Event, LinkType, Options, Parser, Tag};

// StyledText stores inline colours literally. Only the screen preview of
// coloured spans needs a second palette. Preserve source, links and code.
fn dark_style(md: &str) -> Option<slint::StyledText> {
    if !md.contains("<font color=\"#") {
        return None;
    }
    let mut preview = String::new();
    let mut last = 0;
    for (event, span) in Parser::new_ext(
        md,
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_WIKILINKS,
    )
    .into_offset_iter()
    {
        let Event::InlineHtml(tag) = event else {
            continue;
        };
        let Some(color) = tag
            .strip_prefix("<font color=\"")
            .and_then(|s| s.strip_suffix("\">"))
        else {
            continue;
        };
        if let Some(ink) = dark_ink(color) {
            preview.push_str(&md[last..span.start]);
            preview.push_str(&format!("<font color=\"{ink}\">"));
            last = span.end;
        }
    }
    if last == 0 {
        return None;
    }
    preview.push_str(&md[last..]);
    slint::StyledText::from_markdown(&preview).ok()
}

fn dark_ink(color: &str) -> Option<String> {
    // Keep tag colours in sync with Desk.palette and the three formatting tools.
    const DARK: [&str; 6] = [
        "#82EFCF", "#9ECEFF", "#FFA694", "#CCB0FF", "#FFA6D4", "#FFD374",
    ];
    let color = color.to_ascii_uppercase();
    let tag = match color.as_str() {
        "#23966A" => Some(0),
        "#4785DB" => Some(1),
        "#D95555" => Some(2),
        _ => super::desk::index::COLORS.iter().position(|c| *c == color),
    };
    if let Some(i) = tag {
        return Some(DARK[i].to_owned());
    }
    let hex = color.strip_prefix('#')?;
    let [_, r, g, b] = u32::from_str_radix(hex, 16).ok()?.to_be_bytes();
    // Lift dark custom colours toward white without changing the order of
    // the channels. Keep already bright author colours intact.
    let luma = 0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b);
    // #b8b8b8 still contrasts with the active search fill and the selection.
    const MIN_LUMA: f32 = 184.0;
    if luma >= MIN_LUMA {
        return None;
    }
    let factor = (255.0 - MIN_LUMA) / (255.0 - luma);
    let [r, g, b] = [r, g, b].map(|v| (255.0 - f32::from(255 - v) * factor).round() as u8);
    Some(format!("#{r:02X}{g:02X}{b:02X}"))
}

fn inline(raw: &str, bold: bool) -> NoteCell {
    let mut cell = NoteCell {
        raw: raw.into(),
        value: raw.into(),
        ..Default::default()
    };
    if !bold && !raw.contains(['#', '<', '*', '_', '~', '`', '[', '\\', '&']) {
        return cell;
    }
    let mut plain = String::new();
    let mut list_prefix = "";
    let mut photos = Vec::new();
    let mut image_markup_end = 0;
    let mut md = String::new();
    let mut last = 0;
    for (event, span) in Parser::new_ext(
        raw,
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_WIKILINKS,
    )
    .into_offset_iter()
    {
        if span.start < image_markup_end {
            continue;
        }
        if let Event::Start(Tag::Link { dest_url, .. }) = &event
            && super::links::file_link(dest_url)
            && raw.len() <= 8192
        {
            cell.link_source = raw.into();
        }
        match event {
            Event::Text(s) | Event::Code(s) => plain.push_str(&s),
            // A list marker is structural, so it never arrives as Event::Text.
            // Photo rows display plain rather than StyledText. Keep the exact
            // spelling, indentation and separator from this physical line.
            Event::Start(Tag::List(Some(_))) if plain.is_empty() && list_prefix.is_empty() => {
                let marker = raw.trim_start();
                if let Some(space) = marker.find([' ', '\t']) {
                    let body = marker[space..].trim_start();
                    list_prefix = &raw[..raw.len() - body.len()];
                }
            }
            Event::Start(Tag::Image {
                dest_url, title, ..
            }) => {
                if photos.len() < 32 {
                    let syntax = &raw[span.clone()];
                    let photo = super::media::item(&dest_url, syntax, &title);
                    // Alt text is read on failure. Only the title is a visible caption.
                    image_markup_end = span.end;
                    photos.push(photo);
                }
            }
            Event::InlineHtml(ref tag)
                if tag.as_ref() == "</font>"
                    || tag
                        .strip_prefix("<font color=\"#")
                        .and_then(|s| s.strip_suffix("\">"))
                        .is_some_and(|s| {
                            s.len() == 6 && s.bytes().all(|c| c.is_ascii_hexdigit())
                        }) => {}
            Event::InlineHtml(_) | Event::Html(_) => return cell,
            Event::Start(Tag::Link {
                link_type: LinkType::WikiLink { .. },
                dest_url,
                ..
            }) => {
                let body = &raw[span.start + 2..span.end - 2];
                let label = body
                    .split_once('|')
                    .map(|(_, v)| v)
                    .filter(|v| !v.is_empty())
                    .unwrap_or(&dest_url);
                // Encode the destination, including spaces and parentheses, for CommonMark.
                let dest = dest_url
                    .replace('%', "%25")
                    .replace(' ', "%20")
                    .replace('(', "%28")
                    .replace(')', "%29");
                md.push_str(&raw[last..span.start]);
                md.push_str(&format!("[{label}]({dest})"));
                last = span.end;
            }
            _ => {}
        }
    }
    if !photos.is_empty() {
        cell.link_source = Default::default();
        plain.insert_str(0, list_prefix);
        cell.photos = ModelRc::new(VecModel::from(photos));
        cell.value = plain.into();
        return cell;
    }
    md.push_str(&raw[last..]);
    if !cell.link_source.is_empty() && !list_prefix.is_empty() {
        plain.insert_str(0, list_prefix);
    }
    if bold {
        md = format!("**{md}**");
    }
    if md.contains('#') {
        md = super::desk::index::paint(&md);
    }
    if let Ok(style) = slint::StyledText::from_markdown(&md) {
        cell.styled_dark = dark_style(&md).unwrap_or_else(|| style.clone());
        cell.styled = style;
        cell.rich = true;
        if !plain.is_empty() {
            cell.value = plain.into();
        }
    }
    cell
}

pub(super) fn table_prefix(line: &str) -> usize {
    let mut body = line.trim_start();
    while let Some(rest) = body.strip_prefix('>') {
        body = rest.trim_start();
    }
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = body.strip_prefix(marker) {
            body = rest.trim_start();
            break;
        }
    }
    line.len() - body.len()
}

pub(super) fn columns(line: &str) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    let prefix = table_prefix(line);
    let line = &line[prefix..];
    let mut escaped = false;
    let mut start = 0;
    for (i, c) in line.char_indices() {
        if c == '|' && !escaped {
            if start > 0 || !line[..i].trim().is_empty() {
                out.push(start..i)
            }
            start = i + 1;
        }
        escaped = c == '\\' && !escaped;
    }
    if !line[start..].trim().is_empty() || start == 0 {
        out.push(start..line.len())
    }
    if prefix > 0 {
        for range in &mut out {
            range.start += prefix;
            range.end += prefix;
        }
    }
    out
}

fn table_row(block: &mut NoteBlock, align: &[Alignment], header: bool) {
    let raw = block.raw.as_str();
    let ranges = columns(raw);
    let mut cells = Vec::new();
    for (idx, range) in ranges.into_iter().enumerate() {
        let text = &raw[range.clone()];
        let left = text.strip_prefix(' ').unwrap_or(text);
        let body = left.strip_suffix(' ').unwrap_or(left);
        let start = range.start + text.len() - left.len();
        let unescaped = body.replace("\\|", "|");
        let mut cell = inline(&unescaped, header);
        if unescaped.contains('$')
            && Parser::new_ext(&unescaped, Options::ENABLE_MATH)
                .any(|event| matches!(event, Event::InlineMath(_) | Event::DisplayMath(_)))
        {
            cell.formula = unescaped.into();
        }
        cell.raw = body.into();
        super::media::bind_photos(&mut cell);
        cell.bytes = cell.raw.len() as i32;
        cell.display_bytes = cell.value.len() as i32;
        cell.start = start as i32;
        cell.align = match align.get(idx) {
            Some(Alignment::Center) => 1,
            Some(Alignment::Right) => 2,
            _ => 0,
        };
        cells.push(cell);
    }
    let mut prefix = if raw.trim_end().ends_with('|') {
        String::new()
    } else {
        " |".into()
    };
    for align in align.iter().skip(cells.len()) {
        prefix.push(' ');
        cells.push(NoteCell {
            start: raw.len() as i32,
            prefix: prefix.as_str().into(),
            align: match align {
                Alignment::Center => 1,
                Alignment::Right => 2,
                _ => 0,
            },
            ..Default::default()
        });
        prefix.push_str(" |");
    }
    block.header = header;
    block.table = !cells.is_empty();
    block.cells = ModelRc::new(VecModel::from(cells));
}

pub(super) fn line_content(block: &NoteBlock) -> String {
    let mut raw = block.raw.as_str();
    if block.callout > 0 {
        if block.head
            && let Some(title) = callout::title(raw)
        {
            return title;
        }
        raw = callout::strip_quotes(raw, block.quotes);
    }
    if block.code || block.covered || !block.science.is_empty() {
        return raw.into();
    }
    if block.muted && block.callout == 0 {
        raw = raw.trim_start().trim_start_matches('>').trim_start()
    }
    if block.level > 0 {
        let start = raw.trim_start();
        let hashes = start.len() - start.trim_start_matches('#').len();
        if hashes == block.level as usize {
            raw = start[hashes..].trim_start();
            if raw.trim_end_matches('#').ends_with(' ') {
                raw = raw.trim_end_matches('#').trim_end()
            }
        }
    }
    let body = raw.trim_start();
    for prefix in ["- ", "* ", "+ "] {
        if let Some(tail) = body.strip_prefix(prefix) {
            let indent = &raw[..raw.len() - body.len()];
            let (bullet, rest) = match tail.as_bytes() {
                [b'[', b'x' | b'X', b']', b' ', ..] => ("☑", &tail[4..]),
                [b'[', b' ', b']', b' ', ..] => ("☐", &tail[4..]),
                _ => ("•", tail),
            };
            return format!("{indent}{bullet} {rest}");
        }
    }
    raw.into()
}

pub(super) fn blocks(source: &str) -> Vec<NoteBlock> {
    let (_, mut rows) = structure(source);
    callout::apply(&mut rows, &Default::default());
    for row in &mut rows {
        if !row.table {
            refresh(row);
        }
    }
    rows
}

// Resolve document-wide context before styling. Live changes can reuse the
// existing cell models of lines whose text and semantic flags did not change.
pub(super) fn structure(source: &str) -> (Vec<usize>, Vec<NoteBlock>) {
    let mut starts = Vec::new();
    let mut offset = 0;
    let mut rows: Vec<_> = source
        .split('\n')
        .map(|raw| {
            starts.push(offset);
            offset += raw.len() + 1;
            NoteBlock {
                raw: raw.into(),
                ..Default::default()
            }
        })
        .collect();
    let offset = front_matter(source, &mut rows, &starts);
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_WIKILINKS
        | Options::ENABLE_MATH;
    for (ev, span) in Parser::new_ext(&source[offset..], options).into_offset_iter() {
        let span = span.start + offset..span.end + offset;
        if !matches!(
            ev,
            Event::Start(_) | Event::Rule | Event::InlineMath(_) | Event::DisplayMath(_)
        ) {
            continue;
        }
        let first = starts
            .partition_point(|&v| v <= span.start)
            .saturating_sub(1);
        let end = starts.partition_point(|&v| v < span.end).max(first + 1);
        let lines = &mut rows[first..end];
        match ev {
            Event::Start(Tag::Item) => lines[0].list_item = true,
            Event::Start(Tag::Heading { level, .. }) => {
                lines[0].level = level as i32;
                if lines.len() > 1 {
                    lines.last_mut().unwrap().divider = true
                }
            }
            Event::InlineMath(_) | Event::DisplayMath(_) if !lines[0].table => {
                let whole = source[starts[first]..span.start].trim().is_empty()
                    && source[span.end..]
                        .split('\n')
                        .next()
                        .unwrap_or_default()
                        .trim()
                        .is_empty();
                if whole && let Event::DisplayMath(formula) = ev {
                    attach(lines, "math", &formula);
                    if lines.len() > 1 {
                        for line in lines {
                            line.math_first = first as i32 + 1;
                            line.math_last = end as i32;
                        }
                    }
                } else if lines.len() == 1 {
                    lines[0].science = "inline".into();
                    lines[0].body = if lines[0].callout == 0 {
                        lines[0].raw.clone()
                    } else if lines[0].head
                        && let Some(title) = callout::title(&lines[0].raw)
                    {
                        title.into()
                    } else {
                        callout::strip_quotes(&lines[0].raw, lines[0].quotes).into()
                    };
                }
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                for line in lines.iter_mut() {
                    line.code = true;
                }
                if let pulldown_cmark::CodeBlockKind::Fenced(info) = kind {
                    lines[0].fence = true;
                    // Closing markers must be at least as long as the opening
                    // fence. A shorter marker is literal code inside the block.
                    let opener = &source[span.start..];
                    let mark = opener.chars().next().unwrap_or('`');
                    let count = opener.chars().take_while(|c| *c == mark).count();
                    let last = lines.last().unwrap();
                    let tail = callout::strip_quotes(&last.raw, last.quotes).trim();
                    let closed = lines.len() > 1
                        && tail.len() >= count.max(3)
                        && tail.trim_matches(mark).is_empty();
                    if closed {
                        lines.last_mut().unwrap().fence = true;
                        if let Some(language @ ("math" | "latex" | "plot" | "mermaid")) =
                            info.split_whitespace().next()
                        {
                            let body = lines[1..lines.len() - 1]
                                .iter()
                                .map(|l| {
                                    if l.callout > 0 {
                                        callout::strip_quotes(&l.raw, l.quotes)
                                    } else {
                                        l.raw.as_str()
                                    }
                                })
                                .collect::<Vec<_>>()
                                .join("\n");
                            attach(lines, language, &body);
                            continue;
                        }
                    }
                    syntax::prepare(lines, &info, closed);
                }
            }
            Event::Start(Tag::BlockQuote(_)) => {
                // Blank lines after a quote are not part of its box.
                let mut len = lines.len();
                while len > 1 && lines[len - 1].raw.trim().is_empty() {
                    len -= 1;
                }
                let lines = &mut lines[..len];
                for line in lines.iter_mut() {
                    line.muted = true;
                    line.quotes += 1;
                }
                let first_line = source[span.start..].split('\n').next().unwrap_or_default();
                if let Some(head) = callout::parse(first_line) {
                    lines[0].head = true;
                    lines[0].fold = head.fold;
                    for line in lines {
                        line.callout += 1;
                        line.tone = head.tone;
                        if line.callout == 1 {
                            line.outer = head.tone;
                        }
                    }
                }
            }
            Event::Start(Tag::Table(align)) => {
                for (i, row) in lines.iter_mut().enumerate() {
                    if i == 1 {
                        row.divider = true;
                    } else {
                        table_row(row, &align, i == 0);
                    }
                }
            }
            Event::Rule => lines[0].rule = true,
            _ => {}
        }
    }
    super::sections::measure(&mut rows);
    (starts, rows)
}

// Decode only the display of simple keys. Preserve a row for each physical
// line and parse the remainder independently, including ordinary --- rules.
fn front_matter(source: &str, rows: &mut [NoteBlock], starts: &[usize]) -> usize {
    if !source.starts_with("---") || rows[0].raw.trim_end() != "---" {
        return 0;
    }
    let Some((Event::Start(Tag::MetadataBlock(_)), span)) =
        Parser::new_ext(source, Options::ENABLE_YAML_STYLE_METADATA_BLOCKS)
            .into_offset_iter()
            .next()
    else {
        return 0;
    };
    let end = starts.partition_point(|&v| v < span.end).saturating_sub(1);
    if end < 2
        || !matches!(rows[end].raw.trim_end(), "---" | "...")
        || !rows[1..end].iter().any(|r| {
            r.raw
                .split_once(':')
                .is_some_and(|(k, _)| !k.trim().is_empty())
        })
    {
        return 0;
    }
    rows[0].meta = 1;
    rows[end].meta = 3;
    let mut list_key = "";
    for row in &mut rows[1..end] {
        row.meta = 2;
        let line = row.raw.as_str();
        let (key, value) = if let Some(item) = line.trim_start().strip_prefix("- ")
            && !list_key.is_empty()
        {
            (list_key, item.trim())
        } else {
            list_key = "";
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            if key.is_empty() || key.trim() != key || key.starts_with('#') {
                continue;
            }
            if value.trim().is_empty() {
                list_key = key;
            }
            (key, value.trim())
        };
        row.meta_key = key.into();
        row.meta_value = unquote(value).into();
        if matches!(
            key,
            "authors" | "materials" | "models" | "methods" | "regime"
        ) && let Ok(items) = serde_json::from_str::<Vec<String>>(value)
        {
            row.meta_value = if items.is_empty() {
                "—".into()
            } else {
                items.join(", ").into()
            };
            if items.len() <= 10 {
                row.meta_tags = ModelRc::new(VecModel::from(
                    items.into_iter().map(Into::into).collect::<Vec<_>>(),
                ));
            }
        } else if matches!(key, "tags" | "теги") && !value.is_empty() {
            let raw = value
                .strip_prefix('[')
                .and_then(|v| v.strip_suffix(']'))
                .unwrap_or(value);
            let tags: Vec<slint::SharedString> =
                raw.split(',').map(|s| unquote(s.trim()).into()).collect();
            if tags.len() <= 10
                && tags
                    .iter()
                    .all(|s| !s.is_empty() && !s.contains(['"', '\'', '[', ']']))
            {
                row.meta_tags = ModelRc::new(VecModel::from(tags));
            }
        }
    }
    starts.get(end + 1).copied().unwrap_or(source.len())
}

fn unquote(s: &str) -> &str {
    for q in ['"', '\''] {
        if let Some(v) = s.strip_prefix(q).and_then(|v| v.strip_suffix(q)) {
            return v;
        }
    }
    s
}

fn attach(lines: &mut [NoteBlock], kind: &str, body: &str) {
    let (last, rest) = lines.split_last_mut().unwrap();
    // One row per source line keeps cursor positions and undo independent of previews.
    for row in rest {
        row.covered = true;
    }
    last.science = kind.into();
    last.body = body.into();
}

pub(super) fn refresh(row: &mut NoteBlock) {
    let task = lists::task_body(row);
    let content = task.clone().unwrap_or_else(|| line_content(row));
    // TeX already has its own escapes. Markdown would collapse matrix row breaks.
    let mut cell = if row.meta > 0
        || row.code
        || row.rule
        || row.divider
        || row.covered
        || !row.science.is_empty()
    {
        NoteCell {
            value: content.into(),
            ..Default::default()
        }
    } else {
        inline(&content, false)
    };
    if row.science == "inline" || (row.science == "math" && !row.code && row.math_first == 0) {
        cell.formula = if let Some(body) = task {
            cell.formula_offset = row.task_offset;
            body.into()
        } else if row.science == "inline" {
            // Callout headers and quote prefixes are hidden in the rendered line.
            cell.formula_offset = row.raw.rfind(row.body.as_str()).unwrap_or(0) as i32;
            row.body.clone()
        } else {
            row.raw.clone()
        };
    }
    cell.raw = row.raw.clone();
    super::media::bind_photos(&mut cell);
    cell.bytes = cell.raw.len() as i32;
    cell.display_bytes = cell.value.len() as i32;
    row.value = cell.value.clone();
    row.rich = cell.rich;
    row.cells = ModelRc::new(VecModel::from(vec![cell]));
}
