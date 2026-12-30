use super::*;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

pub(in crate::markdown) const COLORS: [&str; 6] = [
    "#218C76", "#4E83DA", "#C65E46", "#9970D5", "#BE5289", "#A68020",
];

pub(in crate::markdown) fn tint(tag: &str) -> usize {
    let name = tag.to_lowercase();
    library::desk(|d| d.tags.get(&name).copied()).unwrap_or_else(|| {
        name.trim_start_matches('#')
            .split('/')
            .next()
            .unwrap_or("")
            .bytes()
            .fold(0usize, |v, b| v.wrapping_mul(31).wrapping_add(b as usize))
    }) % COLORS.len()
}

pub(in crate::markdown) fn tags(text: &str) -> Vec<Range<usize>> {
    if !text.contains('#') {
        return vec![];
    }
    let mut result = Vec::new();
    let mut skip = 0usize;
    for (event, r) in Parser::new_ext(
        text,
        Options::ENABLE_MATH | Options::ENABLE_TABLES | Options::ENABLE_WIKILINKS,
    )
    .into_offset_iter()
    {
        match event {
            Event::Start(
                Tag::CodeBlock(_) | Tag::Link { .. } | Tag::Image { .. } | Tag::HtmlBlock,
            ) => skip += 1,
            Event::End(TagEnd::CodeBlock | TagEnd::Link | TagEnd::Image | TagEnd::HtmlBlock) => {
                skip = skip.saturating_sub(1)
            }
            Event::Text(_) if skip == 0 => {
                for (offset, _) in text[r.clone()].match_indices('#') {
                    let start = r.start + offset;
                    if text[..start]
                        .chars()
                        .next_back()
                        .is_some_and(|c| !c.is_whitespace() && !"([{>«".contains(c))
                    {
                        continue;
                    }
                    let value = &text[start + 1..r.end];
                    let token = value
                        .split(|c: char| !c.is_alphanumeric() && !"_-/".contains(c))
                        .next()
                        .unwrap_or("")
                        .trim_end_matches('/');
                    if token.len() > 128
                        || !token.chars().any(|c| c.is_alphabetic() || c == '_')
                        || token.starts_with('/')
                        || token.contains("//")
                    {
                        continue;
                    }
                    result.push(start..start + 1 + token.len());
                    if result.len() >= 4096 {
                        return result;
                    }
                }
            }
            _ => {}
        }
    }
    result
}

pub(in crate::markdown) fn paint(md: &str) -> String {
    let mut start = 0;
    let mut out = String::new();
    for r in tags(md) {
        out.push_str(&md[start..r.start]);
        let name = &md[r.clone()];
        out.push_str(&format!(
            "<font color=\"{}\">{name}</font>",
            COLORS[tint(name)]
        ));
        start = r.end;
    }
    out.push_str(&md[start..]);
    out
}

#[derive(Default)]
pub(super) struct Index {
    pub tags: BTreeMap<String, BTreeSet<PathBuf>>,
    pub sources: Vec<(PathBuf, usize, String)>,
    pub incomplete: bool,
    pub scanned: usize,
}

pub(super) fn scan(
    root: Option<PathBuf>,
    drafts: BTreeMap<PathBuf, String>,
    book: Option<PathBuf>,
    registered: String,
    canceled: &std::sync::atomic::AtomicBool,
) -> Index {
    let mut idx = Index::default();
    let mut left = 64 * 1024 * 1024usize;
    let mut remaining = 10000usize;
    let mut inspect = |path: &Path, text: &str| {
        if text.len() > left
            || remaining == 0
            || canceled.load(std::sync::atomic::Ordering::Relaxed)
        {
            return false;
        }
        left -= text.len();
        idx.scanned += 1;
        if let Some(book) = &book {
            let (mut row, mut previous) = (0, 0);
            let mut last_hit = None;
            let options = Options::ENABLE_TABLES
                | Options::ENABLE_WIKILINKS
                | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS;
            for (event, r) in Parser::new_ext(text, options).into_offset_iter() {
                let Event::Start(Tag::Link { dest_url, .. }) = event else {
                    continue;
                };
                let dest = dest_url.split('#').next().unwrap_or("");
                if dest == registered
                    || (dest.to_ascii_lowercase().ends_with(".pdf")
                        || dest.to_ascii_lowercase().ends_with(".djvu")
                        || dest.to_ascii_lowercase().ends_with(".djv"))
                        && links::resolve(Some(path), dest).is_ok_and(|(file, _)| {
                            file.is_some_and(|f| f.canonicalize().ok().as_ref() == Some(book))
                        })
                {
                    row += text[previous..r.start].matches('\n').count();
                    previous = r.start;
                    // A Markdown link and its Obsidian twin open the same source line.
                    if last_hit.replace(row) == Some(row) {
                        continue;
                    }
                    idx.sources
                        .push((path.to_owned(), row, text[r].chars().take(100).collect()));
                    remaining -= 1;
                    if remaining == 0 {
                        return false;
                    }
                }
            }
        } else {
            for r in tags(text) {
                idx.tags
                    .entry(text[r].to_lowercase())
                    .or_default()
                    .insert(path.to_owned());
                remaining -= 1;
                if remaining == 0 {
                    return false;
                }
            }
        }
        true
    };
    for (p, s) in &drafts {
        if !inspect(p, s) {
            idx.incomplete = true;
            return idx;
        }
    }
    if let Some(root) = root {
        let mut skipped = false;
        let done = folder::visit(&root, |path| {
            if canceled.load(std::sync::atomic::Ordering::Relaxed) {
                return false;
            }
            if drafts.contains_key(&path) {
                return true;
            }
            if let Ok((_, s)) = Note::read(path.clone()) {
                inspect(&path, &s)
            } else {
                skipped = true;
                true
            }
        });
        idx.incomplete = !done || skipped;
    }
    idx
}
