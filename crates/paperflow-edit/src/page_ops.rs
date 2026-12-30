//! Page operations run independently from the live reader and never update its revision.
mod labels;

use crate::{Error, Result, pdf, require, save};
use lopdf::{Dictionary, Document, Object, ObjectId, dictionary};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

#[derive(Clone, Debug)]
pub struct Part {
    pub path: PathBuf,
    pub range: String,
    /// Relative clockwise quarter turns.
    pub turns: i32,
}
pub struct Export {
    pub output: PathBuf,
    pub pages: usize,
    pub skipped_links: usize,
}
fn bad() -> Error {
    Error::new("page_structure")
}

/// A single range never duplicates a leaf. Repeating a file as a separate
/// part creates a separate namespace for its annotations and internal links.
pub fn selection(text: &str, count: usize) -> Result<Vec<usize>> {
    require(count > 0 && count <= 200_000, "page_count")?;
    if text.trim() == "*" {
        return Ok((0..count).collect());
    }
    require(text.len() <= 16_384, "page_range")?;
    let number = |s: &str| {
        s.trim()
            .parse::<usize>()
            .ok()
            .filter(|n| (1..=count).contains(n))
            .map(|n| n - 1)
            .ok_or_else(|| Error::new("page_range"))
    };
    let mut list = Vec::new();
    let mut seen = BTreeSet::new();
    for span in text.split(',') {
        let (a, b) = span.split_once(['-', '–', '—']).unwrap_or((span, span));
        let (a, b) = (number(a)?, number(b)?);
        for i in 0..=a.abs_diff(b) {
            let n = if a <= b { a + i } else { a - i };
            require(seen.insert(n), "page_duplicate")?;
            list.push(n);
        }
    }
    Ok(list)
}

fn angle(doc: &Document, id: ObjectId, turns: i32) -> Result<i64> {
    let original = pdf::inherited(doc, id, b"Rotate")?
        .map(|v| v.as_i64().map_err(|_| bad()))
        .transpose()?
        .unwrap_or(0);
    require(original % 90 == 0, "page_rotation")?;
    Ok((original.rem_euclid(360) + 90 * i64::from(turns)).rem_euclid(360))
}

fn source(part: &Part, left: &mut usize) -> Result<(Document, save::SourceGuard)> {
    let file = File::open(&part.path).map_err(|e| Error::detail("page_open", e))?;
    require(file.metadata().is_ok_and(|m| m.is_file()), "page_open")?;
    let mut bytes = Vec::new();
    file.take(crate::pdf_buffer_budget() as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| Error::detail("page_open", e))?;
    require(bytes.len() <= crate::pdf_buffer_budget(), "page_input_size")?;
    *left = left
        .checked_sub(bytes.len())
        .ok_or_else(|| Error::new("page_total_size"))?;
    let guard = save::SourceGuard::open(&part.path, &bytes)?;
    require(!guard.changed, "page_changed")?;
    let doc = pdf::load(&bytes)?;
    // Also cover direct signature dictionaries and document-level permissions.
    let cat = doc.catalog().map_err(|_| bad())?;
    require(
        !cat.has(b"Perms") && !bytes.windows(10).any(|s| s == b"/ByteRange"),
        "signature_present",
    )?;
    Ok((doc, guard))
}

type Names = BTreeMap<Vec<u8>, Object>;
fn destinations(doc: &Document, cat: &Dictionary) -> Result<Names> {
    let mut names = Names::new();
    if let Some(old) = pdf::opt(doc, cat, b"Dests")? {
        for (k, v) in pdf::dict(doc, old)?.iter() {
            names.insert(k.clone(), v.clone());
        }
    }
    if let Some(root) = pdf::opt(doc, cat, b"Names")? {
        let root = pdf::dict(doc, root)?;
        require(root.iter().all(|(k, _)| k == b"Dests"), "page_features")?;
        if let Some(node) = pdf::opt(doc, root, b"Dests")? {
            let mut queue = vec![node];
            let mut seen = BTreeSet::new();
            while let Some(node) = queue.pop() {
                let d = pdf::dict(doc, node)?;
                if let Some(v) = pdf::opt(doc, d, b"Kids")? {
                    for kid in pdf::array(v)? {
                        require(
                            seen.insert(kid.as_reference().map_err(|_| bad())?),
                            "page_structure",
                        )?;
                        queue.push(kid);
                    }
                }
                if let Some(v) = pdf::opt(doc, d, b"Names")? {
                    let (pairs, rest) = pdf::array(v)?.as_chunks::<2>();
                    require(rest.is_empty(), "page_structure")?;
                    for [key, value] in pairs {
                        let key = pdf::string(pdf::resolve(doc, key)?)?.to_vec();
                        require(
                            names.len() < 200_000 && names.insert(key, value.clone()).is_none(),
                            "page_structure",
                        )?;
                    }
                }
            }
        }
    }
    Ok(names)
}

fn target(doc: &Document, v: &Object, names: &Names) -> Result<Object> {
    let mut dest = pdf::resolve(doc, v)?;
    if let Object::String(name, _) | Object::Name(name) = dest {
        dest = pdf::resolve(doc, names.get(name).ok_or_else(|| Error::new("page_link"))?)?;
    }
    if let Object::Dictionary(d) = dest {
        dest = pdf::get(doc, d, b"D")?;
    }
    let values = pdf::array(dest)?;
    require(
        (2..=6).contains(&values.len()) && values[0].as_reference().is_ok(),
        "page_link",
    )?;
    Ok(dest.clone())
}

// Only reachable objects enter the result. A namespace per part prevents
// object-number collisions and cross-file aliasing of named destinations.
struct Import<'a> {
    src: &'a Document,
    out: &'a mut Document,
    ids: BTreeMap<ObjectId, ObjectId>,
    pending: VecDeque<ObjectId>,
    selected: BTreeSet<ObjectId>,
    names: Names,
    skipped: usize,
    allow_loss: bool,
}
impl Import<'_> {
    fn reserve(&mut self, old: ObjectId) -> Result<ObjectId> {
        if let Some(id) = self.ids.get(&old) {
            return Ok(*id);
        }
        require(self.out.max_id < 200_000, "too_many_pdf_objects")?;
        let new = self.out.new_object_id();
        self.ids.insert(old, new);
        self.pending.push_back(old);
        Ok(new)
    }
    fn map(&mut self, obj: &mut Object, depth: usize) -> Result<()> {
        require(depth <= 96, "page_structure")?;
        match obj {
            Object::Reference(id) => *id = self.reserve(*id)?,
            Object::Array(a) => {
                for item in a {
                    self.map(item, depth + 1)?;
                }
            }
            Object::Dictionary(d) => self.map_dict(d, depth)?,
            Object::Stream(s) => self.map_dict(&mut s.dict, depth)?,
            _ => (),
        }
        Ok(())
    }
    fn map_dict(&mut self, d: &mut Dictionary, depth: usize) -> Result<()> {
        if let Ok(t) = d.get(b"Type").and_then(Object::as_name) {
            require(
                !matches!(
                    t,
                    b"Page" | b"Pages" | b"Catalog" | b"ObjStm" | b"XRef" | b"Sig"
                ),
                "page_cross_reference",
            )?;
        }
        require(
            !d.has(b"ByteRange")
                && !d.has(b"StructParent")
                && !d.has(b"StructParents")
                && !d.has(b"OC"),
            "page_features",
        )?;
        for (_, v) in d.iter_mut() {
            self.map(v, depth + 1)?;
        }
        Ok(())
    }
    // Normalize GoTo destinations before dropping the document-level name tree.
    // URI links and ordinary annotation references keep their original objects.
    fn annotations(&mut self, d: &mut Dictionary) -> Result<()> {
        let Some(v) = pdf::opt(self.src, d, b"Annots")? else {
            return Ok(());
        };
        let mut kept = Vec::new();
        for entry in pdf::array(v)? {
            let annot = pdf::dict(self.src, entry)?;
            require(
                !annot.has(b"AA") && !pdf::is_name(annot.get(b"Subtype").ok(), b"Widget"),
                "page_features",
            )?;
            let link = pdf::is_name(annot.get(b"Subtype").ok(), b"Link");
            let mut dest = annot.get(b"Dest").ok();
            if let Some(action) = pdf::opt(self.src, annot, b"A")? {
                let a = pdf::dict(self.src, action)?;
                require(link && !a.has(b"Next") && dest.is_none(), "page_features")?;
                match pdf::get(self.src, a, b"S")?.as_name().map_err(|_| bad())? {
                    b"URI" => (),
                    b"GoTo" => dest = Some(a.get(b"D").map_err(|_| bad())?),
                    _ => return Err(Error::new("page_features")),
                }
            }
            if let Some(v) = dest {
                require(
                    link && !annot.has(b"Popup") && !annot.has(b"StructParent"),
                    "page_features",
                )?;
                let dest = target(self.src, v, &self.names)?;
                let id = pdf::array(&dest)?[0].as_reference().map_err(|_| bad())?;
                if !self.selected.contains(&id) {
                    require(self.allow_loss, "page_link_loss")?;
                    self.skipped += 1;
                    continue;
                }
                let mut copy = annot.clone();
                copy.remove(b"A");
                copy.set("Dest", dest);
                kept.push(Object::Dictionary(copy));
            } else {
                kept.push(entry.clone());
            }
        }
        d.set("Annots", kept);
        Ok(())
    }
    fn page(&mut self, id: ObjectId, turns: i32, parent: ObjectId) -> Result<Object> {
        let mut d = self.src.get_dictionary(id).map_err(|_| bad())?.clone();
        require(
            !d.has(b"AA") && !d.has(b"StructParents") && !d.has(b"B") && !d.has(b"PresSteps"),
            "page_features",
        )?;
        d.remove(b"Parent");
        for key in ["Resources", "MediaBox", "CropBox"] {
            if d.has(key.as_bytes()) {
                continue;
            }
            // Keep indirect resources shared across siblings.
            let mut node = self.src.get_dictionary(id).map_err(|_| bad())?;
            for _ in 0..64 {
                let Some(next) = pdf::opt(self.src, node, b"Parent")? else {
                    break;
                };
                node = pdf::dict(self.src, next)?;
                if let Ok(val) = node.get(key.as_bytes()) {
                    d.set(key, val.clone());
                    break;
                }
            }
        }
        require(d.has(b"MediaBox"), "page_structure")?;
        d.set("Rotate", angle(self.src, id, turns)?);
        self.annotations(&mut d)?;
        for (_, v) in d.iter_mut() {
            self.map(v, 0)?;
        }
        d.set("Parent", parent);
        Ok(Object::Dictionary(d))
    }
    fn append(
        &mut self,
        list: &[ObjectId],
        turns: i32,
        parent: ObjectId,
        kids: &mut Vec<Object>,
    ) -> Result<()> {
        for &id in list {
            kids.push(self.reserve(id)?.into());
        }
        while let Some(old) = self.pending.pop_front() {
            let new = self.ids[&old];
            let value = if self.selected.contains(&old) {
                self.page(old, turns, parent)?
            } else {
                let mut obj = self.src.objects.get(&old).ok_or_else(bad)?.clone();
                self.map(&mut obj, 0)?;
                obj
            };
            self.out.objects.insert(new, value);
        }
        Ok(())
    }
}

fn rotate(doc: &mut Document, part: &Part) -> Result<()> {
    let ids = pdf::pages(doc)?;
    for index in selection(&part.range, ids.len())? {
        let id = ids[index];
        let value = angle(doc, id, part.turns)?;
        doc.get_dictionary_mut(id)
            .map_err(|_| bad())?
            .set("Rotate", value);
    }
    doc.trailer.remove(b"Prev");
    doc.trailer.remove(b"XRefStm");
    Ok(())
}

fn signature(doc: &Document) -> Result<Vec<(ObjectId, i64, usize)>> {
    pdf::pages(doc)?
        .into_iter()
        .map(|id| {
            let p = doc.get_dictionary(id).map_err(|_| bad())?;
            let annots = pdf::opt(doc, p, b"Annots")?
                .map(pdf::array)
                .transpose()?
                .unwrap_or_default();
            for entry in annots {
                pdf::dict(doc, entry)?;
            }
            Ok((id, angle(doc, id, 0)?, annots.len()))
        })
        .collect()
}

/// Save an owner-restricted PDF. Empty user password allows opening for reading.
pub fn protect(path: &Path, output: &Path, password: &str) -> Result<Export> {
    use lopdf::encryption::crypt_filters::{Aes256CryptFilter, CryptFilter};
    use lopdf::{EncryptionState, EncryptionVersion, Permissions};
    use std::sync::Arc;
    require(
        password.trim().chars().count() >= 8
            && password.len() <= 127
            && !password.contains(char::is_control),
        "owner_password",
    )?;
    let part = Part {
        path: path.into(),
        range: "*".into(),
        turns: 0,
    };
    let mut left = crate::pdf_buffer_budget();
    let (mut doc, _guard) = source(&part, &mut left)?;
    let expected = signature(&doc)?;
    let mut key = [0u8; 32];
    getrandom::fill(&mut key).map_err(|_| Error::new("protection_failed"))?;
    let filter: Arc<dyn CryptFilter> = Arc::new(Aes256CryptFilter);
    let allowed = Permissions::PRINTABLE
        | Permissions::PRINTABLE_IN_HIGH_QUALITY
        | Permissions::COPYABLE
        | Permissions::COPYABLE_FOR_ACCESSIBILITY;
    let state = EncryptionState::try_from(EncryptionVersion::V5 {
        encrypt_metadata: true,
        crypt_filters: BTreeMap::from([(b"StdCF".to_vec(), filter)]),
        file_encryption_key: &key,
        stream_filter: b"StdCF".to_vec(),
        string_filter: b"StdCF".to_vec(),
        owner_password: password,
        user_password: "",
        permissions: allowed,
    })
    .map_err(|_| Error::new("protection_failed"))?;
    if !doc.trailer.has(b"ID") {
        let mut id = [0; 16];
        getrandom::fill(&mut id).map_err(|_| Error::new("protection_failed"))?;
        let ident = Object::String(id.to_vec(), lopdf::StringFormat::Hexadecimal);
        doc.trailer.set("ID", vec![ident.clone(), ident]);
    }
    doc.version = "2.0".into();
    doc.encrypt(&state)
        .map_err(|_| Error::new("protection_failed"))?;
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes)
        .map_err(|_| Error::new("page_encode"))?;
    let published = save::copy(path, output, &bytes, &AtomicBool::new(false), |written| {
        let verified = Document::load_mem_with_options(
            written,
            lopdf::LoadOptions {
                strict: true,
                max_decompressed_size: Some(8 * 1024 * 1024),
                ..Default::default()
            },
        )
        .map_err(|_| Error::new("protection_failed"))?;
        let restrictions = Permissions::MODIFIABLE
            | Permissions::ANNOTABLE
            | Permissions::FILLABLE
            | Permissions::ASSEMBLABLE;
        require(
            verified
                .encryption_state
                .as_ref()
                .is_some_and(|s| !s.permissions().intersects(restrictions))
                && !verified.is_encrypted()
                && signature(&verified)? == expected,
            "protection_failed",
        )
    })?;
    Ok(Export {
        output: published.output,
        pages: expected.len(),
        skipped_links: 0,
    })
}

/// Reorder complete leaves in one document. Keep object identities so destinations,
/// outlines, form widgets and annotation references still target the same sheet.
pub fn reorder(path: &Path, order: &[usize], output: &Path) -> Result<Export> {
    let part = Part {
        path: path.into(),
        range: "*".into(),
        turns: 0,
    };
    let mut budget = crate::pdf_buffer_budget();
    let (mut doc, _guard) = source(&part, &mut budget)?;
    let original = signature(&doc)?;
    require(
        order.len() == original.len()
            && order
                .iter()
                .copied()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .eq(0..original.len()),
        "page_order",
    )?;
    let original_labels = labels::reorder(&mut doc, order)?;
    let root = doc
        .catalog()
        .and_then(|cat| cat.get(b"Pages"))
        .and_then(Object::as_reference)
        .map_err(|_| bad())?;
    let mut shared = BTreeMap::new();
    let mut kids = Vec::with_capacity(order.len());
    for &index in order {
        let id = original[index].0;
        let mut parent = doc
            .get_dictionary(id)
            .and_then(|d| d.get(b"Parent"))
            .and_then(Object::as_reference)
            .map_err(|_| bad())?;
        // Flatten intermediate branches, sharing any inherited resources. The
        // root's defaults remain in place. Never mutate a shared Kids array.
        for _ in 0..64 {
            if parent == root {
                break;
            }
            let node = doc.get_dictionary(parent).map_err(|_| bad())?;
            require(
                pdf::is_name(node.get(b"Type").ok(), b"Pages"),
                "page_structure",
            )?;
            for key in ["Resources", "MediaBox", "CropBox", "Rotate"] {
                if doc
                    .get_dictionary(id)
                    .map_err(|_| bad())?
                    .has(key.as_bytes())
                {
                    continue;
                }
                let Some(value) = doc
                    .get_dictionary(parent)
                    .ok()
                    .and_then(|p| p.get(key.as_bytes()).ok())
                else {
                    continue;
                };
                let value = match value {
                    Object::Reference(_) | Object::Integer(_) | Object::Real(_) => value.clone(),
                    _ => {
                        let entry = shared.entry((parent, key));
                        let reference = match entry {
                            std::collections::btree_map::Entry::Occupied(e) => *e.get(),
                            std::collections::btree_map::Entry::Vacant(e) => {
                                *e.insert(doc.add_object(value.clone()))
                            }
                        };
                        Object::Reference(reference)
                    }
                };
                doc.get_dictionary_mut(id)
                    .map_err(|_| bad())?
                    .set(key, value);
            }
            parent = doc
                .get_dictionary(parent)
                .and_then(|d| d.get(b"Parent"))
                .and_then(Object::as_reference)
                .map_err(|_| bad())?;
        }
        require(parent == root, "page_structure")?;
        doc.get_dictionary_mut(id)
            .map_err(|_| bad())?
            .set("Parent", root);
        kids.push(Object::Reference(id));
    }
    let tree = doc.get_dictionary_mut(root).map_err(|_| bad())?;
    tree.set("Kids", kids);
    tree.set("Count", order.len() as i64);
    let expected = order.iter().map(|&i| original[i]).collect::<Vec<_>>();
    require(signature(&doc)? == expected, "page_validation")?;
    publish(
        doc,
        path,
        output,
        0,
        original_labels.map(|labels| (labels, order)),
    )
}

/// Build and re-read a separate PDF. The source handles stay locked through publication.
pub fn export(
    parts: &[Part],
    rotate_only: bool,
    allow_loss: bool,
    output: &Path,
) -> Result<Export> {
    require(
        !parts.is_empty() && (!rotate_only || parts.len() == 1),
        "page_sources",
    )?;
    let mut left = crate::pdf_buffer_budget();
    let mut guards = Vec::new();
    let mut skipped = 0;
    let mut result = Document::with_version("1.7");
    if rotate_only {
        let (doc, guard) = source(&parts[0], &mut left)?;
        guards.push(guard);
        result = doc;
        rotate(&mut result, &parts[0])?;
    } else {
        let parent = result.new_object_id();
        let mut kids = Vec::new();
        for (index, part) in parts.iter().enumerate() {
            let imported = (|| -> Result<()> {
                let (doc, guard) = source(part, &mut left)?;
                guards.push(guard);
                let cat = doc.catalog().map_err(|_| bad())?;
                for key in [
                    "AcroForm",
                    "StructTreeRoot",
                    "OCProperties",
                    "Collection",
                    "Threads",
                    "AA",
                    "AF",
                    "OutputIntents",
                    "URI",
                    "Requirements",
                ] {
                    require(!cat.has(key.as_bytes()), "page_features")?;
                }
                require(
                    allow_loss || !(cat.has(b"Outlines") || cat.has(b"PageLabels")),
                    "page_catalog_loss",
                )?;
                let ids = pdf::pages(&doc)?;
                let list = selection(&part.range, ids.len())?
                    .into_iter()
                    .map(|i| ids[i])
                    .collect::<Vec<_>>();
                let mut import = Import {
                    src: &doc,
                    out: &mut result,
                    ids: BTreeMap::new(),
                    pending: VecDeque::new(),
                    selected: list.iter().copied().collect(),
                    names: destinations(&doc, cat)?,
                    skipped: 0,
                    allow_loss,
                };
                import.append(&list, part.turns, parent, &mut kids)?;
                skipped += import.skipped;
                Ok(())
            })();
            imported.map_err(|e| Error::detail(e.code, index + 1))?;
        }
        let count = kids.len() as i64;
        result.objects.insert(
            parent,
            dictionary! {"Type"=>"Pages","Count"=>count,"Kids"=>kids}.into(),
        );
        let root = result.add_object(dictionary! {"Type"=>"Catalog","Pages"=>parent});
        result.trailer.set("Root", root);
    }
    publish(result, &parts[0].path, output, skipped, None)
}

fn publish(
    mut result: Document,
    path: &Path,
    output: &Path,
    skipped: usize,
    labels: Option<(labels::Ranges, &[usize])>,
) -> Result<Export> {
    let expected = signature(&result)?;
    let mut bytes = Vec::new();
    result
        .save_to(&mut bytes)
        .map_err(|e| Error::detail("page_encode", e))?;
    drop(result);
    let published = save::copy(path, output, &bytes, &AtomicBool::new(false), |written| {
        let doc = pdf::load(written)?;
        require(signature(&doc)? == expected, "page_validation")?;
        if let Some((original, order)) = &labels {
            labels::verify(&doc, original, order)?;
        }
        Ok(())
    })?;
    Ok(Export {
        output: published.output,
        pages: expected.len(),
        skipped_links: skipped,
    })
}
