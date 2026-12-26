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
// One reviewed Win32 boundary: rename an owned, locked temporary handle without
// replacing an existing entry. All policy/native/session code remains safe Rust.
#[cfg(windows)]
#[allow(unsafe_code)]
mod publish_windows;
mod save;
pub mod session;
mod system_fonts;
mod targeted;
mod type1;

use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, Ordering};

/// Keep room for PDFium, parsed objects, history and validation copies.
/// Stable over a session so a transient load spike cannot invalidate a revision.
pub fn snapshot_budget() -> usize {
    static BUDGET: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *BUDGET.get_or_init(|| {
        let ram = physical_memory().unwrap_or(1024 * 1024 * 1024);
        (ram / 2).min((isize::MAX / 4) as u64) as usize
    })
}

pub fn pdf_buffer_budget() -> usize {
    snapshot_budget() / 2
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn physical_memory() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut info = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: the initialized structure is writable for the entire synchronous call.
    (unsafe { GlobalMemoryStatusEx(&mut info) } != 0).then_some(info.ullTotalPhys)
}

#[cfg(not(windows))]
fn physical_memory() -> Option<u64> {
    std::fs::read_to_string("/proc/meminfo")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?
        .checked_mul(1024)
}
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub code: &'static str,
    pub detail: String,
}
impl Error {
    pub fn new(code: &'static str) -> Self {
        Self {
            code,
            detail: String::new(),
        }
    }
    pub fn detail(code: &'static str, detail: impl ToString) -> Self {
        Self {
            code,
            detail: detail.to_string(),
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
pub fn supported_text(text: &str) -> bool {
    !text.trim().is_empty()
        && text.len() <= 1024
        && text
            .chars()
            .all(|c| matches!(c, ' '..='~' | 'А'..='я' | 'Ё' | 'ё' | '\u{a0}' | '\u{2018}'..='\u{201e}' | '\u{2013}' | '\u{2014}' | '\u{2026}'))
}
