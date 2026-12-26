//! Format routing and decoder lifetime ownership on the document worker.
use crate::{
    djvu_engine::DjvuAdapter,
    document_reader::DocumentReader,
    format::{DocumentFormat, detect_format},
    pdf_engine,
};
use pdfium_render::prelude::Pdfium;
use std::{fs::File, io::Read, path::Path};

pub struct DocumentEngine {
    // PDFium failure must not prevent independent DjVu decoding.
    pdfium: Result<Pdfium, String>,
}

/// Call after destroying a reader. DjVu's process registry keeps weak cache
/// entries until a sweep; prune those promptly without clearing live documents.
/// The decoder's normal global budget still governs any live cache eviction.
#[allow(
    dead_code,
    reason = "Used at worker/profile close boundaries, not by every standalone probe"
)]
pub fn release_unused_resources() {
    djvu_rs::render_cache::enforce();
}

impl DocumentEngine {
    pub fn new() -> Self {
        Self {
            pdfium: pdf_engine::initialize(),
        }
    }

    #[allow(
        dead_code,
        reason = "Standalone read-only examples need no edit engine"
    )]
    pub fn pdfium(&self) -> Result<&Pdfium, String> {
        self.pdfium.as_ref().map_err(Clone::clone)
    }

    #[allow(dead_code, reason = "Standalone read-only examples open paths")]
    pub fn open_snapshot(
        &self,
        bytes: std::sync::Arc<[u8]>,
    ) -> Result<Box<dyn DocumentReader + '_>, String> {
        pdf_engine::load_snapshot(self.pdfium()?, bytes)
    }

    pub fn open(&self, path: &Path) -> Result<Box<dyn DocumentReader + '_>, String> {
        let mut file = File::open(path)
            .map_err(|error| format!("Не удалось открыть {}: {error}", path.display()))?;
        let mut header = [0; 1024];
        // A short file is classified from the bytes actually available.
        let mut filled = 0;
        while filled < header.len() {
            let read = file
                .read(&mut header[filled..])
                .map_err(|error| format!("Не удалось прочесть файл: {error}"))?;
            if read == 0 {
                break;
            }
            filled += read;
        }
        match detect_format(&header[..filled]) {
            Some(DocumentFormat::Pdf) => {
                let pdfium = self.pdfium.as_ref().map_err(Clone::clone)?;
                pdf_engine::load_document(pdfium, path)
            }
            Some(DocumentFormat::Djvu) => Ok(Box::new(DjvuAdapter::open(path)?)),
            None => Err("Формат файла не распознан. Поддерживаются PDF и DjVu.".into()),
        }
    }
}
