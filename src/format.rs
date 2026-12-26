//! Small, testable file-signature classifier. This is NOT a PDF/DjVu decoder.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentFormat {
    Pdf,
    Djvu,
}

/// Recognizes canonical PDF and DjVu signatures from the beginning of a file.
/// Decoders validate the contents after format routing.
pub fn detect_format(header: &[u8]) -> Option<DocumentFormat> {
    if header.starts_with(b"%PDF-") {
        return Some(DocumentFormat::Pdf);
    }

    // DjVu single/multipage files: AT&T FORM, four-byte length, DJVU/DJVM.
    if header.len() >= 16
        && header.starts_with(b"AT&TFORM")
        && (&header[12..16] == b"DJVU" || &header[12..16] == b"DJVM")
    {
        return Some(DocumentFormat::Djvu);
    }

    // Some web servers prepend warnings to a valid PDF. Keep the original
    // offsets intact and let PDFium validate the entire file.
    if header[..header.len().min(1024)].windows(8).any(|s| {
        s.starts_with(b"%PDF-") && s[5].is_ascii_digit() && s[6] == b'.' && s[7].is_ascii_digit()
    }) {
        return Some(DocumentFormat::Pdf);
    }
    None
}
