//! Shared helper for showing Windows paths to people without the verbatim
//! `\\?\` prefix that `canonicalize` adds.

use std::path::Path;

/// Strips the `\\?\` (or `\\?\UNC\`) prefix so the path reads naturally.
pub fn display_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{unc}");
    }
    text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned()
}
