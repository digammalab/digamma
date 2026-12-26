//! Outline (bookmarks) synthesized from recognized OCR text. Works for PDF
//! and DjVu alike: it consumes the final page text, never a native handle.
//! Two sources feed the builder: a printed table of contents recognized in
//! the document (dotted leaders and page numbers), and chapter/section
//! headings found in the page text itself. When both exist, printed entries
//! win and headings only fill missing pages.

use crate::document_reader::{DocumentOutline, MAX_OUTLINE_NODES, OutlineBuilder};

/// Text access used by the composer. `text(page)` returns the recognized or
/// embedded page text; the caller decides the source and bounds the work.
pub trait PageTextSource {
    fn text(&self, page: usize) -> Option<String>;
    fn page_count(&self) -> usize;
}

/// Build an outline from a page-text source. Every page is visited in order
/// because the printed-TOC parser needs the page sequence.
pub fn compose(source: &dyn PageTextSource) -> DocumentOutline {
    let count = source.page_count();
    let mut composer = Composer::new(count);
    for page in 0..count {
        if let Some(text) = source.text(page) {
            composer.feed(page, &text);
        }
    }
    composer.finish()
}

/// Entry point used after OCR: the stored sidecar carries whole page texts.
pub fn compose_from_stored(stored: &crate::ocr_store::Stored, count: usize) -> DocumentOutline {
    struct Source<'a> {
        stored: &'a crate::ocr_store::Stored,
        count: usize,
    }
    impl PageTextSource for Source<'_> {
        fn text(&self, page: usize) -> Option<String> {
            self.stored
                .layouts
                .get(&page)
                .map(|layout| layout.text.clone())
        }
        fn page_count(&self) -> usize {
            self.count
        }
    }
    let source = Source { stored, count };
    compose(&source)
}

pub struct Composer {
    count: usize,
    votes: [usize; 17],
    /// (title, printed page number) rows from a printed table of contents.
    entries: Vec<(String, usize)>,
    /// Scan pages the contents rows were read from.
    toc_pages: Vec<usize>,
    /// Heading rows found in the page text: (page, level, title).
    headings: Vec<(usize, usize, String)>,
    /// The scan index that would continue a multi-page printed TOC.
    next: Option<usize>,
    limited: bool,
}

impl Composer {
    pub fn new(count: usize) -> Self {
        Self {
            count,
            votes: [0; 17],
            entries: Vec::new(),
            toc_pages: Vec::new(),
            headings: Vec::new(),
            next: None,
            limited: false,
        }
    }

    /// Recognized page-number vote: when the text of page `index` mentions a
    /// small printed number, the scan-to-printed offset can be recovered.
    pub fn vote(&mut self, index: usize, text: &str) {
        let lines: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .take(400)
            .collect();
        if lines.is_empty() {
            return;
        }
        for line in lines.iter().take(3).chain(lines.iter().rev().take(2)) {
            if let Ok(page) = line.parse::<usize>()
                && page > 0
                && page.abs_diff(index + 1) <= 8
            {
                self.votes[index + 9 - page] += 1;
                break;
            }
        }
    }

    /// Feed one page of text: harvest printed-TOC rows and headings.
    /// The scan must visit pages in order; a TOC may span several pages.
    pub fn feed(&mut self, index: usize, text: &str) {
        if text.len() > 128 * 1024 || self.limited {
            return;
        }
        self.vote(index, text);
        let lines: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .take(400)
            .collect();
        if lines.is_empty() {
            return;
        }
        let heading = lines.iter().take(3).position(|line| {
            if line.len() > 65 {
                return false;
            }
            let key: String = line
                .chars()
                .filter(|c| c.is_alphabetic())
                .flat_map(char::to_lowercase)
                .collect();
            matches!(
                key.as_str(),
                "оглавление" | "содержание" | "contents" | "tableofcontents"
            )
        });
        self.collect_headings(index, &lines);
        let start = heading
            .map(|n| n + 1)
            .or_else(|| self.next.filter(|n| *n == index).map(|_| 0));
        let Some(start) = start else {
            self.next = None;
            return;
        };
        self.collect_toc(index, &lines[start.min(lines.len())..]);
    }

    /// Parse the dotted-leader rows of one printed contents page.
    fn collect_toc(&mut self, index: usize, lines: &[&str]) {
        let mut group: Vec<(String, usize)> = Vec::new();
        let mut prefix = String::new();
        let mut last = 0usize;
        for line in lines {
            let raw = line.trim_end_matches(['.', ' ', '·', ',', '\t']);
            let label = raw.trim_end_matches(|c: char| c.is_ascii_digit());
            let number = raw[label.len()..].parse::<usize>().ok();
            let title = label.trim_end_matches([' ', '.', '·', '…', '-', '_', '\t']);
            if number.is_none()
                || title.is_empty()
                || (raw.starts_with("Глава ") && raw.split_whitespace().count() == 2)
            {
                if prefix.len() < 180 && raw.chars().any(char::is_alphabetic) {
                    if !prefix.is_empty() {
                        prefix.push(' ');
                    }
                    prefix.push_str(raw);
                }
                continue;
            }
            let n = number.unwrap();
            if n == 0 || n > self.count + 8 || n < last || title.ends_with([',', '(', '/']) {
                prefix.clear();
                continue;
            }
            let name = if prefix.is_empty() {
                title.to_string()
            } else {
                format!("{prefix} {title}")
            };
            prefix.clear();
            if name.chars().filter(|c| c.is_alphabetic()).take(3).count() < 3 || name.len() > 480 {
                continue;
            }
            group.push((name, n));
            last = n;
        }
        if group.len() >= 3 && group.first().is_some_and(|g| g.1 < last) {
            if self.entries.len() + group.len() > MAX_OUTLINE_NODES {
                self.limited = true;
            } else {
                self.entries.extend(group);
                self.toc_pages.push(index);
            }
            // The printed TOC continues on the next page of the book.
            self.next = Some(index + 1);
        } else {
            self.next = None;
        }
    }

    /// Headings living in the body text: "Глава I." and "§ 12." style lines.
    fn collect_headings(&mut self, index: usize, lines: &[&str]) {
        let count = self.count;
        let mut window = lines.iter().take(8).peekable();
        while let Some(line) = window.next() {
            if line.chars().count() > 90 {
                continue;
            }
            let (level, head) = if let Some(title) = chapter_title(line) {
                (0, title)
            } else if let Some(rest) = section_prefix(line) {
                (1, rest.to_owned())
            } else {
                continue;
            };
            // A chapter title may continue on the next 1-2 short lines.
            let mut title = head.trim().trim_end_matches(['.', ' ']).to_owned();
            for extra in 0..2 {
                if let Some(next) = window.peek()
                    && next.chars().count() <= 72
                    && next.chars().any(char::is_alphabetic)
                    && next.chars().filter(|c| *c == '.').count() <= 3
                    && (extra == 0 || title.chars().count() < 24)
                {
                    title.push(' ');
                    title.push_str(next.trim());
                    window.next();
                } else {
                    break;
                }
            }
            if title.chars().filter(|c| c.is_alphabetic()).take(3).count() < 3
                || title.chars().count() > 240
                || index >= count
                || self.headings.len() >= MAX_OUTLINE_NODES
            {
                if self.headings.len() >= MAX_OUTLINE_NODES {
                    self.limited = true;
                }
                continue;
            }
            let same = self
                .headings
                .iter()
                .any(|(page, _, t)| *page == index && t == &title);
            if !same {
                self.headings.push((index, level, title));
            }
        }
    }

    /// Final assembly. `stored_outline` rows (native bookmarks) always win.
    pub fn finish(self) -> DocumentOutline {
        if self.entries.is_empty() {
            // No printed TOC survived: use the discovered headings directly,
            // anchored to the page where each heading was found.
            let mut builder = OutlineBuilder::default();
            let mut last_level1: Option<usize> = None;
            for (page, level, title) in self.headings {
                if builder.outline.nodes.len() == MAX_OUTLINE_NODES {
                    builder.outline.limited = true;
                    break;
                }
                let parent = match level {
                    0 => None,
                    _ => last_level1,
                };
                let target = page.min(self.count.saturating_sub(1));
                if let Some(index) = builder.push(&title, parent, Some(target), 0)
                    && level == 0
                {
                    last_level1 = Some(index);
                }
            }
            builder.outline.limited |= self.limited;
            return builder.outline;
        }
        // Printed TOC: recover the scan offset from footer votes. A heading
        // found in the body pins the offset exactly when both sources exist.
        let mut ranked: Vec<_> = self.votes.into_iter().enumerate().collect();
        ranked.sort_by_key(|&(_, n)| std::cmp::Reverse(n));
        let offset = if ranked[0].1 >= 2 && ranked[0].1 > ranked[1].1 {
            ranked[0].0 as isize - 8
        } else {
            0
        };
        let rows: Vec<(String, usize)> = self
            .entries
            .iter()
            .map(|(name, page)| (title_key(name), *page))
            .collect();
        // Every matched chapter pins its own offset: scans skip or repeat leaves.
        let mut anchors = std::collections::BTreeMap::<usize, isize>::new();
        for (hpage, _, title) in &self.headings {
            // The contents pages repeat every title; they say nothing about offsets.
            if self.toc_pages.contains(hpage) {
                continue;
            }
            let key: String = title_key(title).chars().take(16).collect();
            if key.chars().count() < 10 {
                continue;
            }
            if let Some((_, printed)) = rows.iter().find(|(row, _)| row.contains(&key)) {
                let head = *hpage as isize - (*printed as isize - 1);
                if head.abs() <= 16 {
                    anchors.entry(*printed).or_insert(head);
                }
            }
        }
        let mut builder = OutlineBuilder::default();
        let mut last_level1: Option<usize> = None;
        for (name, page) in self.entries {
            if builder.outline.nodes.len() == MAX_OUTLINE_NODES {
                builder.outline.limited = true;
                break;
            }
            let offset = anchors
                .range(..=page)
                .next_back()
                .or_else(|| anchors.iter().next())
                .map_or(offset, |(_, head)| *head);
            let Some(target) = (page - 1)
                .checked_add_signed(offset)
                .filter(|p| *p < self.count)
            else {
                continue;
            };
            let level = if name.starts_with("Глава") || name.starts_with("Гл ") {
                0
            } else {
                1
            };
            let parent = if level == 1 { last_level1 } else { None };
            if let Some(index) = builder.push(&name, parent, Some(target), 0)
                && level == 0
            {
                last_level1 = Some(index);
            }
        }
        builder.outline.limited |= self.limited;
        builder.outline
    }
}

/// "Глава 3." / "ГЛАВА I" / OCR-mangled "Главa" with Latin letters.
fn chapter_title(line: &str) -> Option<String> {
    // Latin look-alikes leak into Cyrillic ("Глaвa" with a Latin "a"), so both
    // alphabets are lowercased into one comparable stream.
    let lower: String = line
        .chars()
        .map(|c| {
            let lowered: Vec<char> = c.to_lowercase().collect();
            cyrillic_look_alike(lowered.first().copied().unwrap_or(c))
        })
        .collect();
    let words: Vec<&str> = line.split_whitespace().collect();
    let starts_chapter = lower.starts_with("глава")
        || (words.len() >= 2
            && (words[0].eq_ignore_ascii_case("гл.") || words[0].eq_ignore_ascii_case("гл"))
            && words[1]
                .chars()
                .all(|c| c.is_ascii_digit() || c.is_alphabetic()));
    if !starts_chapter {
        return None;
    }
    // Drop the "Глава" word itself and any numbering right after it.
    let rest = line
        .split_whitespace()
        .skip(1)
        .collect::<Vec<_>>()
        .join(" ");
    Some(
        rest.trim()
            .trim_start_matches(|c: char| c.is_ascii_digit())
            .trim_start()
            .to_owned(),
    )
}

fn cyrillic_look_alike(c: char) -> char {
    match c {
        'a' => 'а',
        'e' => 'е',
        'o' => 'о',
        'p' => 'р',
        'c' => 'с',
        'x' => 'х',
        'y' => 'у',
        other => other,
    }
}

/// Letters of a title, comparable between the contents page and the body.
fn title_key(title: &str) -> String {
    title
        .split_whitespace()
        .skip_while(|word| {
            word.trim_end_matches(['.', ':'])
                .chars()
                .all(|c| matches!(c, 'I' | 'V' | 'X' | 'І' | 'Х') || c.is_ascii_digit())
        })
        .flat_map(str::chars)
        .filter(|c| c.is_alphabetic())
        .flat_map(char::to_lowercase)
        .map(cyrillic_look_alike)
        .collect()
}

/// "§ 12." or OCR-mangled "5 12." at a line start when a digit run follows.
fn section_prefix(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let after = trimmed.strip_prefix('§')?.trim_start();
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    Some(
        after[digits.len()..]
            .trim_start_matches(['.', ' '])
            .trim_start(),
    )
}
