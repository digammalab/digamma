//! PDF edit policy and revision sessions. The viewer stays read-only until its
//! worker/UI explicitly integrates this crate; no Python runtime dependency.
#![deny(unsafe_code)]

pub mod annotation;
pub mod audit;
mod cmap;
mod font;
pub mod formatting;
pub mod freetext;
mod geometry;
mod integrity;
mod native;
pub mod page_ops;
pub mod paint;
pub mod paragraph;
mod pdf;
mod position;
pub mod replies;
// Win32 publication boundary for no-clobber copies and checked library updates.
#[cfg(windows)]
#[allow(unsafe_code)]
mod publish_windows;
mod save;
pub mod session;
mod system_fonts;
pub use system_fonts::{PrintGlyph, embed_print_font};
mod targeted;
mod type1;

use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, Ordering};

/// Keep room for PDFium, parsed objects, history and validation copies.
/// Stable over a session so a transient load spike cannot invalidate a revision.
pub fn snapshot_budget() -> usize {
    static BUDGET: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *BUDGET.get_or_init(|| {
        let ram = memory().map_or(1024 * 1024 * 1024, |(total, _)| total);
        (ram / 2).min((isize::MAX / 4) as u64) as usize
    })
}

pub fn pdf_buffer_budget() -> usize {
    snapshot_budget() / 2
}

/// Admission check only. While converting a Vec to an Arc or preparing a
/// replacement we may need two full buffers concurrently. A later pressure
/// spike must not lower the size limit for exporting an existing revision.
pub fn snapshot_fits_available_memory(bytes: usize) -> bool {
    bytes <= pdf_buffer_budget()
        && memory().is_none_or(|(_, available)| bytes as u64 <= available / 2)
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn memory() -> Option<(u64, u64)> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut info = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: the initialized structure is writable for the entire synchronous call.
    (unsafe { GlobalMemoryStatusEx(&mut info) } != 0).then_some((
        info.ullTotalPhys,
        info.ullAvailPhys
            .min(info.ullAvailPageFile)
            .min(info.ullAvailVirtual),
    ))
}

#[cfg(not(windows))]
fn memory() -> Option<(u64, u64)> {
    let data = std::fs::read_to_string("/proc/meminfo").ok()?;
    let read = |key: &str| {
        data.lines()
            .find_map(|line| line.strip_prefix(key))?
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()?
            .checked_mul(1024)
    };
    Some((read("MemTotal:")?, read("MemAvailable:")?))
}
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub code: &'static str,
    pub detail: String,
    pub conflict: Option<Box<paragraph::Conflict>>,
}
impl Error {
    pub fn new(code: &'static str) -> Self {
        Self {
            code,
            detail: String::new(),
            conflict: None,
        }
    }
    pub fn detail(code: &'static str, detail: impl ToString) -> Self {
        Self {
            code,
            detail: detail.to_string(),
            conflict: None,
        }
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}
impl std::error::Error for Error {}

pub fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}
pub(crate) fn require(condition: bool, code: &'static str) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(Error::new(code))
    }
}
pub(crate) fn checkpoint(cancelled: &AtomicBool) -> Result<()> {
    require(!cancelled.load(Ordering::Acquire), "cancelled")
}
/// Input admission only. Each font must still prove its encoding, glyphs
/// and metrics before any text can be written to a PDF.
pub fn supported_text(text: &str) -> bool {
    !text.trim().is_empty() && text.len() <= 1024 && unsupported_symbol(text).is_none()
}

/// Single precomposed characters only. No shaping, invisible controls or
/// combining marks are introduced into an existing one-glyph-per-code run.
pub fn unsupported_symbol(text: &str) -> Option<char> {
    text.chars().find(|&c| {
        !(matches!(c, ' '..='~' | '\u{a0}' | '‘'..='„'
            | '–' | '—' | '…' | '«' | '»' | '№' | '°' | '±' | '×' | '÷' | 'µ'
            | '·' | '−' | '≤' | '≥' | '≈' | '≠' | '∞' | '∑' | '√' | '∂' | '∫'
            | '‰' | '¹' | '²' | '³' | '⁰' | '⁴'..='⁾' | '₀'..='₎'
            | '←'..='↔' | '⇒' | '⇔' | '∈' | '∉' | '∏' | '∝' | '∠' | '∇')
            || (matches!(c, 'À'..='ɏ' | 'Ά'..='Ͽ' | 'Ѐ'..='ҁ' | 'Ҋ'..='ӿ') && c.is_alphabetic()))
    })
}
