use std::collections::VecDeque;
use std::ops::Range;

pub(crate) const BUDGET_BYTES: usize = 32 * 1024 * 1024;

#[derive(Default)]
pub struct RasterCache {
    entries: VecDeque<(usize, usize)>,
    bytes: usize,
}

impl RasterCache {
    // Retain only visible, recently used pages inside the shared inactive budget.
    pub fn park(&mut self, visible: &Range<usize>, left: &mut usize) -> Vec<usize> {
        let mut removed = Vec::new();
        self.entries.retain(|&(i, size)| {
            if visible.contains(&i) && size <= *left {
                *left -= size;
                true
            } else {
                self.bytes -= size;
                removed.push(i);
                false
            }
        });
        removed
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn insert(&mut self, index: usize, bytes: usize) {
        if let Some(slot) = self.entries.iter().position(|&(page, _)| page == index) {
            self.bytes -= self.entries.remove(slot).unwrap().1;
        }
        self.entries.push_back((index, bytes));
        self.bytes += bytes;
    }

    pub fn touch(&mut self, index: usize) {
        if let Some(slot) = self.entries.iter().position(|&(page, _)| page == index) {
            let entry = self.entries.remove(slot).unwrap();
            self.entries.push_back(entry);
        }
    }

    pub fn evict(&mut self, visible: &Range<usize>) -> Option<usize> {
        if self.bytes <= BUDGET_BYTES {
            return None;
        }
        // Keep the active viewport intact. Its rasters may temporarily exceed the budget.
        let slot = self
            .entries
            .iter()
            .position(|&(page, _)| !visible.contains(&page))?;
        let (page, bytes) = self.entries.remove(slot).unwrap();
        self.bytes -= bytes;
        Some(page)
    }
}
