//! Offline OCR. Only owned, display-oriented pixels enter this thread.
#[cfg(windows)]
use crate::document_reader::TextGlyph;
#[cfg(any(windows, test))]
use crate::document_reader::TextRect;
use crate::document_reader::{PageTextLayout, RenderedPage};
use std::sync::atomic::AtomicBool;
#[cfg(windows)]
use std::sync::atomic::Ordering;
pub const EMPTY: &str = "Текст не найден. Попробуйте другой язык.";

/// Language selection for one recognition pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language {
    Russian,
    English,
    /// Both engines run; their word streams are merged per line.
    Mixed,
}

impl Language {
    /// Stable tag persisted in the OCR sidecar.
    pub fn tag(self) -> &'static str {
        match self {
            Self::Russian => "ru",
            Self::English => "en",
            Self::Mixed => "ru+en",
        }
    }
}

#[cfg(windows)]
pub fn recognize(
    page: RenderedPage,
    language: Language,
    cancelled: &AtomicBool,
) -> Result<PageTextLayout, String> {
    use windows::{
        Globalization::Language as WindowsLanguage,
        Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap},
        Media::Ocr::OcrEngine,
        Storage::Streams::DataWriter,
        Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
        core::HSTRING,
    };
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: this guard stays on the newly spawned, initialized OCR thread.
            unsafe { RoUninitialize() };
        }
    }
    // SAFETY: fresh worker, balanced by Apartment even on early return.
    unsafe { RoInitialize(RO_INIT_MULTITHREADED) }
        .map_err(|_| "Не удалось запустить Windows OCR".to_owned())?;
    let _apartment = Apartment;
    let tags: &[(&str, &str)] = match language {
        Language::Russian => &[("ru-RU", "русского")],
        Language::English => &[("en-US", "английского")],
        Language::Mixed => &[("ru-RU", "русского"), ("en-US", "английского")],
    };
    let missing = |name: &str| {
        format!("Установите компонент распознавания для {name} языка в параметрах Windows.")
    };
    let mut engines = Vec::with_capacity(tags.len());
    for (tag, name) in tags {
        let language =
            WindowsLanguage::CreateLanguage(&HSTRING::from(*tag)).map_err(|_| missing(name))?;
        let engine = OcrEngine::TryCreateFromLanguage(&language).map_err(|_| missing(name))?;
        engines.push(engine);
    }
    let error = |e: windows::core::Error| format!("Ошибка Windows OCR ({:08X})", e.code().0);
    let (w, h) = (page.width, page.height);
    if w == 0
        || h == 0
        || w.max(h) > OcrEngine::MaxImageDimension().map_err(error)?
        || page.rgba.len() != w as usize * h as usize * 4
    {
        return Err("Неподходящий размер страницы для OCR".into());
    }
    let gray: Vec<_> = page
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| {
            let luma = (77 * p[0] as u32 + 150 * p[1] as u32 + 29 * p[2] as u32) >> 8;
            (255 - ((255 - luma) * p[3] as u32 / 255)) as u8
        })
        .collect();
    drop(page);
    let read = |gray: &[u8], w: u32, h: u32, rotation: i8| -> Result<_, String> {
        let writer = DataWriter::new().map_err(error)?;
        writer.WriteBytes(gray).map_err(error)?;
        let buffer = writer.DetachBuffer().map_err(error)?;
        let bitmap = SoftwareBitmap::CreateCopyFromBuffer(
            &buffer,
            BitmapPixelFormat::Gray8,
            w as i32,
            h as i32,
        )
        .map_err(error)?;
        if cancelled.load(Ordering::Acquire) {
            return Err("Распознавание отменено".into());
        }
        // Every engine sees the same pixels. Lines are matched between engines
        // by vertical position; each merged line keeps the words of the engine
        // that read more of it, then any extra words of the other one.
        let mut engine_lines = Vec::with_capacity(engines.len());
        for engine in &engines {
            let result = engine
                .RecognizeAsync(&bitmap)
                .map_err(error)?
                .join()
                .map_err(error)?;
            let mut lines: Vec<Line> = Vec::new();
            for line in result.Lines().map_err(error)? {
                if cancelled.load(Ordering::Acquire) {
                    return Err("Распознавание отменено".into());
                }
                let mut words = Vec::new();
                let mut first = true;
                for word in line.Words().map_err(error)? {
                    let value = word.Text().map_err(error)?.to_string();
                    let value = value.trim();
                    let r = word.BoundingRect().map_err(error)?;
                    let Some(mut rect) = TextRect::clipped(
                        r.X / w as f32,
                        r.Y / h as f32,
                        r.Width / w as f32,
                        r.Height / h as f32,
                    ) else {
                        continue;
                    };
                    if value.is_empty() {
                        continue;
                    }
                    // Undo only the OCR trial rotation, in normalized display coordinates.
                    let (x, y, width, height) = (rect.x, rect.y, rect.width, rect.height);
                    match rotation {
                        -1 => {
                            rect.x = (1.0 - y - height).max(0.0);
                            rect.y = x;
                            rect.width = height;
                            rect.height = width;
                        }
                        1 => {
                            rect.x = y;
                            rect.y = (1.0 - x - width).max(0.0);
                            rect.width = height;
                            rect.height = width;
                        }
                        _ => {}
                    }
                    rect.coarse = true;
                    let _ = first;
                    first = false;
                    words.push((value.to_owned(), rect));
                }
                if words.is_empty() {
                    continue;
                }
                let top = words
                    .iter()
                    .map(|(_, r)| r.y as f64)
                    .fold(f64::INFINITY, f64::min);
                let bottom = words
                    .iter()
                    .map(|(_, r)| (r.y + r.height) as f64)
                    .fold(0.0, f64::max);
                lines.push((top, bottom, words));
            }
            engine_lines.push(lines);
        }
        let merged = merge_engines(engine_lines);
        let mut text = String::new();
        let mut glyphs = Vec::new();
        for (top, words) in merged {
            let _ = top;
            let mut first = true;
            for (value, rect) in words {
                if !text.is_empty() {
                    text.push(if first { '\n' } else { ' ' });
                }
                first = false;
                let start = text.len();
                text.push_str(&value);
                glyphs.push(TextGlyph {
                    range: start..text.len(),
                    rect,
                });
            }
        }
        Ok((text, glyphs))
    };
    let (mut text, mut glyphs) = read(&gray, w, h, 0)?;
    // Windows sometimes sees sparse individual letters on a sideways scan.
    // Retry only when the initial pass contains little usable word text.
    let score = |s: &str| {
        s.split_whitespace()
            .map(|word| word.chars().filter(|c| c.is_alphanumeric()).count())
            .filter(|&n| n >= 2)
            .sum::<usize>()
    };
    let mut best = score(&text);
    if best < 18 || best < glyphs.len() {
        let mut rotated = vec![0u8; gray.len()];
        for (i, &pixel) in gray.iter().enumerate() {
            let x = i % w as usize;
            let y = i / w as usize;
            rotated[(w as usize - 1 - x) * h as usize + y] = pixel;
        }
        for rotation in [-1, 1] {
            if cancelled.load(Ordering::Acquire) {
                return Err("Распознавание отменено".into());
            }
            if rotation == 1 {
                rotated.reverse();
            }
            let (candidate, words) = read(&rotated, h, w, rotation)?;
            let value = score(&candidate);
            if value > best + 3 {
                text = candidate;
                glyphs = words;
                best = value;
            }
        }
    }
    if glyphs.is_empty() {
        return Err(EMPTY.into());
    }
    PageTextLayout::new(text, glyphs)
}

#[cfg(not(windows))]
pub fn recognize(_: RenderedPage, _: Language, _: &AtomicBool) -> Result<PageTextLayout, String> {
    Err("Распознавание пока доступно только в Windows.".into())
}

/// One printed line: top, bottom and its words, in normalized coordinates.
#[cfg(any(windows, test))]
type Line = (f64, f64, Vec<(String, TextRect)>);

/// Merge the line sets of several engines; the first one is the Russian engine.
/// Two readings of the same word never both survive.
#[cfg(any(windows, test))]
fn merge_engines(engine_lines: Vec<Vec<Line>>) -> Vec<(f64, Vec<(String, TextRect)>)> {
    let mut engines = engine_lines.into_iter();
    let Some(mut merged) = engines.next() else {
        return Vec::new();
    };
    for lines in engines {
        for (top, bottom, words) in lines {
            let same_line = |line: &Line| {
                let shared = bottom.min(line.1) - top.max(line.0);
                shared > (bottom - top).min(line.1 - line.0) * 0.5
            };
            let Some(line) = merged.iter_mut().find(|line| same_line(line)) else {
                let at = merged.partition_point(|line| line.0 <= top);
                merged.insert(at, (top, bottom, words));
                continue;
            };
            for (value, rect) in words {
                let same_word = |other: &TextRect| {
                    let shared =
                        (rect.x + rect.width).min(other.x + other.width) - rect.x.max(other.x);
                    shared > rect.width.min(other.width) * 0.5
                };
                match line.2.iter_mut().find(|(_, other)| same_word(other)) {
                    Some(word) if prefer_english(&word.0, &value) => *word = (value, rect),
                    Some(_) => {}
                    None => line.2.push((value, rect)),
                }
            }
            line.2.sort_by(|a, b| a.1.x.total_cmp(&b.1.x));
        }
    }
    merged
        .into_iter()
        .map(|(top, _, words)| (top, words))
        .collect()
}

/// The Russian engine's word stays unless it has no Cyrillic at all or mixes
/// both alphabets, and the English engine read plain Latin there.
#[cfg(any(windows, test))]
fn prefer_english(russian: &str, english: &str) -> bool {
    let cyrillic = |c: char| ('\u{400}'..='\u{4FF}').contains(&c);
    let latin = |c: char| c.is_ascii_alphabetic();
    let plain_latin = english.chars().any(latin) && !english.chars().any(cyrillic);
    let doubtful = !russian.chars().any(cyrillic) || russian.chars().any(latin);
    plain_latin && doubtful
}
