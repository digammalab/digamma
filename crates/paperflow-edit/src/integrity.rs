use crate::{Error, Result, checkpoint, digest, pdf, require};
use lopdf::{Dictionary, Document, Object, ObjectId, Stream};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::atomic::AtomicBool,
};

/// Nesting of direct arrays and dictionaries inside one indirect object. A
/// reference starts a new object, so long reference chains do not add to it.
pub(crate) const MAX_DIRECT_DEPTH: usize = 64;
/// Direct values examined by one walk. Each indirect object is expanded once, so
/// this follows the size of the document, not the number of paths through it.
pub(crate) const MAX_VALUES: usize = 4_000_000;
const MAX_UNIQUE_OBJECTS: usize = 200_000;
const MAX_STREAM: usize = 16 * 1024 * 1024;
const MAX_PAGE_CONTENT: usize = 4 * 1024 * 1024;

type Hash = [u8; 32];

pub(crate) fn exceeded(limit: &str, stage: &str) -> Error {
    Error::detail(
        "integrity_structure_exceeds_limit",
        format!("{limit} in {stage}"),
    )
}

/// State shared by every walk over one immutable document.
struct Canon<'a> {
    doc: &'a Document,
    pages: BTreeMap<ObjectId, usize>,
    cancel: &'a AtomicBool,
    visits: usize,
    stage: &'static str,
    /// Stream payloads are hashed (and decompressed) once per object.
    payloads: BTreeMap<ObjectId, (bool, Hash)>,
}

/// Rooted graph in first-discovery order. A reference is written as the number of
/// its target, so sharing and cycles are compared as edges and never expanded.
#[derive(Default)]
struct Graph {
    index: BTreeMap<ObjectId, usize>,
    queue: Vec<ObjectId>,
    nodes: Vec<Hash>,
}

fn put(out: &mut Vec<u8>, tag: u8, bytes: &[u8]) {
    out.push(tag);
    put_len(out, bytes.len());
    out.extend_from_slice(bytes);
}
fn put_len(out: &mut Vec<u8>, len: usize) {
    out.extend_from_slice(&(len as u64).to_le_bytes());
}

impl<'a> Canon<'a> {
    fn new(doc: &'a Document, pages: &[ObjectId], cancel: &'a AtomicBool) -> Self {
        Self {
            doc,
            pages: pages.iter().enumerate().map(|(n, id)| (*id, n)).collect(),
            cancel,
            visits: 0,
            stage: "catalog",
            payloads: BTreeMap::new(),
        }
    }

    /// Encode one direct value, queueing the indirect objects it names.
    fn value(
        &mut self,
        value: &Object,
        graph: &mut Graph,
        depth: usize,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        checkpoint(self.cancel)?;
        self.visits += 1;
        if depth > MAX_DIRECT_DEPTH {
            return Err(exceeded("direct nesting depth", self.stage));
        }
        if self.visits > MAX_VALUES {
            return Err(exceeded("direct value count", self.stage));
        }
        match value {
            Object::Reference(id) => {
                if let Some(&page) = self.pages.get(id) {
                    out.push(b'P');
                    put_len(out, page);
                    return Ok(());
                }
                let next = graph.queue.len();
                let index = *graph.index.entry(*id).or_insert(next);
                if index == next {
                    if next >= MAX_UNIQUE_OBJECTS {
                        return Err(exceeded("unique object count", self.stage));
                    }
                    graph.queue.push(*id);
                }
                out.push(b'R');
                put_len(out, index);
            }
            Object::Null => out.push(b'N'),
            Object::Boolean(v) => out.extend_from_slice(&[b'B', u8::from(*v)]),
            Object::Integer(_) | Object::Real(_) => {
                let n = pdf::number(value)? * 100_000.0;
                require(n.abs() <= i64::MAX as f64, "integrity_number_limit")?;
                out.push(b'I');
                out.extend_from_slice(&(n.round() as i64).to_le_bytes());
            }
            Object::Name(v) => put(out, b'/', v),
            Object::String(v, _) => put(out, b'S', v),
            Object::Array(array) => {
                out.push(b'A');
                put_len(out, array.len());
                for item in array {
                    self.value(item, graph, depth + 1, out)?;
                }
            }
            Object::Dictionary(dict) => self.dictionary(dict, graph, depth, &[], out)?,
            // A stream is always an indirect object in a parsed file; this
            // covers one constructed in memory.
            Object::Stream(stream) => self.stream(None, stream, graph, depth, out)?,
        }
        Ok(())
    }

    fn stream(
        &mut self,
        id: Option<ObjectId>,
        stream: &Stream,
        graph: &mut Graph,
        depth: usize,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let cached = id.and_then(|id| self.payloads.get(&id).copied());
        let (opaque, hash) = match cached {
            Some(found) => found,
            None => {
                // Unfiltered streams already contain the canonical bytes. Hash
                // them in place, keeping a bound on actual decompression.
                let found = if stream.dict.has(b"Filter") {
                    match pdf::decoded(stream, MAX_STREAM) {
                        Ok(data) => (false, digest(&data)),
                        // JPEG/JBIG2 and other opaque resources must match byte
                        // for byte, including filters and decode parameters.
                        // Never equate an opaque stream with a decoded stream.
                        Err(_) => (true, digest(&stream.content)),
                    }
                } else {
                    (false, digest(&stream.content))
                };
                if let Some(id) = id {
                    self.payloads.insert(id, found);
                }
                found
            }
        };
        out.push(if opaque { b'E' } else { b'D' });
        out.extend_from_slice(&hash);
        let omit: &[&[u8]] = if opaque {
            &[b"Length"]
        } else {
            &[b"Length", b"Filter", b"DecodeParms"]
        };
        self.dictionary(&stream.dict, graph, depth, omit, out)
    }

    fn dictionary(
        &mut self,
        dict: &Dictionary,
        graph: &mut Graph,
        depth: usize,
        omit: &[&[u8]],
        out: &mut Vec<u8>,
    ) -> Result<()> {
        // Deterministic traversal makes object numbers independent of source IDs.
        let sorted = dict
            .iter()
            .filter(|(k, _)| !omit.contains(&k.as_slice()))
            .collect::<BTreeMap<_, _>>();
        out.push(b'<');
        put_len(out, sorted.len());
        for (key, value) in sorted {
            put(out, b'/', key);
            self.value(value, graph, depth + 1, out)?;
        }
        Ok(())
    }

    /// Expand every queued object, each exactly once, without recursion across
    /// references.
    fn drain(&mut self, graph: &mut Graph) -> Result<()> {
        while let Some(&id) = graph.queue.get(graph.nodes.len()) {
            checkpoint(self.cancel)?;
            let object = self
                .doc
                .objects
                .get(&id)
                .ok_or_else(|| Error::new("invalid_object_reference"))?;
            let mut out = Vec::new();
            match object {
                Object::Stream(stream) => self.stream(Some(id), stream, graph, 0, &mut out)?,
                other => self.value(other, graph, 0, &mut out)?,
            }
            graph.nodes.push(digest(&out));
        }
        Ok(())
    }

    /// Content of a page that the operation must leave alone. It is compared
    /// decoded while that fits the bound. A page too large to decode, or using
    /// an unsupported filter, is compared by its stored bytes, filters and
    /// parameters instead: stricter, and never treated as equal to decoded data.
    fn content(&mut self, parts: &[&Object], graph: &mut Graph) -> Result<Hash> {
        let mut bytes = Vec::new();
        let mut decodable = true;
        for part in parts {
            checkpoint(self.cancel)?;
            match pdf::stream_bytes(self.doc, part, MAX_PAGE_CONTENT - bytes.len()) {
                Ok(data) => bytes.extend(data),
                Err(e) if e.code == "decoded_stream_or_filter_limit" => decodable = false,
                Err(e) => return Err(e),
            }
            bytes.push(b'\n');
            if !decodable || bytes.len() > MAX_PAGE_CONTENT {
                decodable = false;
                break;
            }
        }
        if decodable {
            let mut out = vec![b'D'];
            out.extend_from_slice(&digest(&bytes));
            return Ok(digest(&out));
        }
        let mut out = vec![b'E'];
        put_len(&mut out, parts.len());
        for part in parts {
            checkpoint(self.cancel)?;
            let stream = pdf::resolve(self.doc, part)?
                .as_stream()
                .map_err(|_| Error::new("missing_or_invalid_stream"))?;
            out.extend_from_slice(&digest(&stream.content));
            self.dictionary(&stream.dict, graph, 0, &[b"Length"], &mut out)?;
        }
        Ok(digest(&out))
    }

    /// Encode a root value into the shared graph.
    fn root(&mut self, value: &Object, graph: &mut Graph) -> Result<Hash> {
        let mut out = Vec::new();
        self.value(value, graph, 0, &mut out)?;
        Ok(digest(&out))
    }

    fn root_dictionary(
        &mut self,
        dict: &Dictionary,
        graph: &mut Graph,
        omit: &[&[u8]],
    ) -> Result<Hash> {
        let mut out = Vec::new();
        self.dictionary(dict, graph, 0, omit, &mut out)?;
        Ok(digest(&out))
    }

    /// A value identified by its own reachable graph, independent of everything
    /// visited before it. Used for fonts, which are compared as a set.
    fn isolated(&mut self, value: &Object) -> Result<Hash> {
        let mut graph = Graph::default();
        let root = self.root(value, &mut graph)?;
        self.drain(&mut graph)?;
        let mut all = root.to_vec();
        all.extend(graph.nodes.iter().flatten());
        Ok(digest(&all))
    }
}
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Integrity {
    root: Hash,
    info: Hash,
    objects: Vec<Hash>,
    pages: Vec<PageRecord>,
}
#[derive(Debug, PartialEq, Eq)]
struct PageRecord {
    boxes: Hash,
    annotations: Hash,
    fields: Hash,
    fonts: BTreeSet<Hash>,
    content: Option<Hash>,
}
pub(crate) fn snapshot(
    doc: &Document,
    changed_page: u32,
    cancel: &AtomicBool,
) -> Result<Integrity> {
    let pages = pdf::pages(doc)?;
    let mut canon = Canon::new(doc, &pages, cancel);
    let mut graph = Graph::default();
    // Outlines, structure trees, name trees and other cross-linked graphs are
    // all reached from here and expanded by the same queue.
    let root = canon.root_dictionary(
        doc.catalog().map_err(|_| Error::new("missing_catalog"))?,
        &mut graph,
        &[b"Pages"],
    )?;
    canon.stage = "document information";
    let info = match doc.trailer.get(b"Info") {
        Ok(value) => canon.root(value, &mut graph)?,
        Err(_) => canon.root(&Object::Null, &mut graph)?,
    };
    canon.drain(&mut graph)?;
    // A book often shares one font table between hundreds of pages.
    // Canonicalize each indirect font once per immutable document.
    let mut font_cache = BTreeMap::new();
    let mut records = Vec::new();
    for (index, id) in pages.iter().enumerate() {
        checkpoint(cancel)?;
        let page = doc
            .get_dictionary(*id)
            .map_err(|_| Error::new("invalid_page_reference"))?;
        let media = pdf::inherited(doc, *id, b"MediaBox")?
            .ok_or_else(|| Error::new("missing_media_box"))?;
        let crop = pdf::inherited(doc, *id, b"CropBox")?.unwrap_or(media);
        let rotation = pdf::inherited(doc, *id, b"Rotate")?;
        canon.stage = "page boxes";
        let boxes = canon.root(
            &Object::Array(vec![
                media.clone(),
                crop.clone(),
                rotation.cloned().unwrap_or(Object::Integer(0)),
            ]),
            &mut graph,
        )?;
        canon.stage = "page annotations";
        let annotations = match page.get(b"Annots") {
            Ok(value) => canon.root(value, &mut graph)?,
            Err(_) => canon.root(&Object::Array(Vec::new()), &mut graph)?,
        };
        canon.stage = "page dictionary";
        let page_fields = canon.root_dictionary(
            page,
            &mut graph,
            &[
                b"Parent",
                b"MediaBox",
                b"CropBox",
                b"Rotate",
                b"Annots",
                b"Contents",
                b"Resources",
            ],
        )?;
        canon.drain(&mut graph)?;
        canon.stage = "page fonts";
        let resources = pdf::inherited(doc, *id, b"Resources")?
            .map(|v| pdf::dict(doc, v))
            .transpose()?;
        let mut fonts = BTreeSet::new();
        if let Some(resources) = resources
            && let Some(table) = pdf::opt(doc, resources, b"Font")?
        {
            for (_, font) in pdf::dict(doc, table)?.iter() {
                if let Object::Reference(id) = font
                    && let Some(value) = font_cache.get(id)
                {
                    fonts.insert(*value);
                    continue;
                }
                let value = canon.isolated(font)?;
                if let Object::Reference(id) = font {
                    font_cache.insert(*id, value);
                }
                fonts.insert(value);
            }
        }
        // Resource aliases/explicit default ExtGState are allowed to be added by
        // regeneration. Font definitions and actual native objects are checked.
        canon.stage = "page content";
        let content = if index + 1 != (changed_page) as usize {
            let parts: Vec<&Object> = match pdf::opt(doc, page, b"Contents")? {
                Some(Object::Array(parts)) => parts.iter().collect(),
                Some(single) => vec![single],
                None => Vec::new(),
            };
            Some(canon.content(&parts, &mut graph)?)
        } else {
            None
        };
        canon.drain(&mut graph)?;
        records.push(PageRecord {
            boxes,
            annotations,
            fields: page_fields,
            fonts,
            content,
        });
    }
    Ok(Integrity {
        root,
        info,
        objects: graph.nodes,
        pages: records,
    })
}

pub(crate) fn validate_resources(
    doc: &Document,
    pages: &[ObjectId],
    page: ObjectId,
    cancel: &AtomicBool,
) -> Result<()> {
    let mut canon = Canon::new(doc, pages, cancel);
    canon.stage = "page resources";
    let mut graph = Graph::default();
    if let Some(resources) = pdf::inherited(doc, page, b"Resources")? {
        canon.root(resources, &mut graph)?;
    }
    canon.drain(&mut graph)
}

pub(crate) fn resources_unchanged(
    before: &Document,
    after: &Document,
    page: u32,
    cancel: &AtomicBool,
) -> Result<()> {
    let index = page
        .checked_sub(1)
        .ok_or_else(|| Error::new("invalid_page"))? as usize;
    compare_resources(before, after, Some(index), cancel)
}

pub(crate) fn all_resources_unchanged(
    before: &Document,
    after: &Document,
    cancel: &AtomicBool,
) -> Result<()> {
    compare_resources(before, after, None, cancel)
}

/// One walk per document across all requested pages, so resources shared by
/// hundreds of pages are read and decompressed once.
fn compare_resources(
    before: &Document,
    after: &Document,
    only: Option<usize>,
    cancel: &AtomicBool,
) -> Result<()> {
    let a = pdf::pages(before)?;
    let b = pdf::pages(after)?;
    let indexes = match only {
        Some(index) => {
            require(index < a.len() && index < b.len(), "invalid_page")?;
            index..index + 1
        }
        None => {
            require(a.len() == b.len(), "save_page_count_mismatch")?;
            0..a.len()
        }
    };
    let mut left = Canon::new(before, &a, cancel);
    let mut right = Canon::new(after, &b, cancel);
    left.stage = "page resources";
    right.stage = "page resources";
    let (mut l_graph, mut r_graph) = (Graph::default(), Graph::default());
    for index in indexes {
        checkpoint(cancel)?;
        let l = pdf::inherited(before, a[index], b"Resources")?
            .map(|v| left.root(v, &mut l_graph))
            .transpose()?;
        let r = pdf::inherited(after, b[index], b"Resources")?
            .map(|v| right.root(v, &mut r_graph))
            .transpose()?;
        require(l == r, "type1_resources_changed")?;
    }
    left.drain(&mut l_graph)?;
    right.drain(&mut r_graph)?;
    require(l_graph.nodes == r_graph.nodes, "type1_resources_changed")
}
