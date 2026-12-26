//! Read-only, revision-local links. All indices are raw /Annots slots.
use crate::pdf;
use lopdf::{Document, Object, ObjectId};
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Relation {
    #[default]
    Plain,
    Linked,
    Reply(usize),
}

pub struct Index(Vec<Vec<Relation>>);

impl Index {
    pub fn read(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > crate::pdf_buffer_budget() {
            return None;
        }
        let doc = pdf::load(bytes).ok()?;
        Self::from_document(&doc)
    }
    pub(crate) fn from_document(doc: &Document) -> Option<Self> {
        let mut remaining = 8192usize;
        let mut pages = Vec::new();
        for page in pdf::pages(doc).ok()? {
            let entries = doc
                .get_dictionary(page)
                .ok()
                .and_then(|d| pdf::get(doc, d, b"Annots").ok())
                .and_then(|a| pdf::array(a).ok())
                .unwrap_or_default();
            if entries.len() > 4096 || entries.len() > remaining {
                pages.push(Vec::new());
                continue;
            }
            remaining -= entries.len();
            pages.push(page_links(doc, page, entries));
        }
        Some(Self(pages))
    }

    pub fn relation(&self, page: usize, count: usize, slot: usize) -> Relation {
        self.0
            .get(page)
            .filter(|v| v.len() == count)
            .and_then(|v| v.get(slot))
            .copied()
            .unwrap_or_default()
    }
}

fn page_links(doc: &Document, page: ObjectId, entries: &[Object]) -> Vec<Relation> {
    let mut slots = HashMap::new();
    for (i, entry) in entries.iter().enumerate() {
        if let Ok(id) = entry.as_reference() {
            slots.entry(id).and_modify(|v| *v = None).or_insert(Some(i));
        }
    }
    let mut result = vec![Relation::Plain; entries.len()];
    let mut roots = vec![false; entries.len()];
    let mut parents = vec![None; entries.len()];
    for (i, entry) in entries.iter().enumerate() {
        let Ok(d) = pdf::dict(doc, entry) else {
            continue;
        };
        if d.has(b"IRT") || d.has(b"Popup") || d.has(b"Parent") || d.has(b"RT") {
            result[i] = Relation::Linked;
        }
        let parent = d
            .get(b"IRT")
            .ok()
            .and_then(|o| o.as_reference().ok())
            .and_then(|id| slots.get(&id).copied().flatten());
        if let Some(p) = parent {
            result[p] = Relation::Linked;
        }
        // Never guess from array order, contents, a direct dictionary or an alias.
        let Ok(id) = entry.as_reference() else {
            continue;
        };
        if slots[&id] != Some(i)
            || !matches!(doc.objects.get(&id), Some(Object::Dictionary(_)))
            || d.get(b"P")
                .is_ok_and(|v| v.as_reference().ok() != Some(page))
            || d.has(b"Parent")
            || !matches!(
                d.get(b"Subtype").ok().and_then(|v| v.as_name().ok()),
                Some(
                    b"Text"
                        | b"FreeText"
                        | b"Highlight"
                        | b"Underline"
                        | b"Squiggly"
                        | b"StrikeOut"
                        | b"Line"
                        | b"Square"
                        | b"Circle"
                        | b"Polygon"
                        | b"PolyLine"
                        | b"Ink"
                        | b"Stamp"
                        | b"Caret"
                        | b"FileAttachment"
                        | b"Redact"
                )
            )
        {
            continue;
        }
        if !d.has(b"IRT") && !d.has(b"RT") {
            roots[i] = true;
        } else if !d.has(b"RT") || pdf::is_name(d.get(b"RT").ok(), b"R") {
            parents[i] = parent;
        }
    }
    // Require a terminating, unambiguous chain. This also rejects links
    // entering a cycle or a group, without recursion on untrusted input.
    for (i, &parent) in parents.iter().enumerate() {
        let Some(p) = parent else { continue };
        let mut cursor = p;
        for _ in 0..64 {
            if roots[cursor] {
                result[i] = Relation::Reply(p);
                break;
            }
            let Some(next) = parents[cursor] else { break };
            cursor = next;
        }
    }
    result
}
