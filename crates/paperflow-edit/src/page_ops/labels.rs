//! PageLabels keys are zero-based page positions, not page object IDs.
use super::{BTreeMap, Dictionary, Document, Object, Result, bad, dictionary, pdf, require};
use lopdf::StringFormat;

struct Range {
    prefix: Option<Vec<u8>>,
    style: Option<u8>,
    first: i64,
}

type Label<'a> = (Option<&'a [u8]>, Option<u8>, i64);

#[derive(Default)]
pub(super) struct Ranges {
    starts: BTreeMap<usize, Range>,
    nodes: usize,
    prefix_bytes: usize,
}

// Bound amplification when many ranges share one indirect string, or a
// permutation splits a range with a long prefix into single-page runs.
const MAX_PREFIX_BYTES: usize = 8 * 1024 * 1024;

fn integer(doc: &Document, obj: &Object) -> Result<i64> {
    pdf::resolve(doc, obj)?.as_i64().map_err(|_| bad())
}

impl Ranges {
    fn read(doc: &Document, pages: usize) -> Result<Self> {
        let catalog = doc.catalog().map_err(|_| bad())?;
        let tree = pdf::get(doc, catalog, b"PageLabels")?;
        let mut ranges = Self::default();
        ranges.visit(doc, tree, pages, 0)?;
        require(ranges.starts.contains_key(&0), "page_structure")?;
        Ok(ranges)
    }

    fn visit(&mut self, doc: &Document, obj: &Object, pages: usize, depth: usize) -> Result<()> {
        self.nodes += 1;
        require(depth < 32 && self.nodes <= 200_000, "page_structure")?;
        let node = pdf::dict(doc, obj)?;
        require(
            node.iter()
                .all(|(k, _)| matches!(k.as_slice(), b"Limits" | b"Nums" | b"Kids")),
            "page_structure",
        )?;
        let low = self.starts.last_key_value().map_or(0, |(&i, _)| i + 1);
        match (pdf::opt(doc, node, b"Nums")?, pdf::opt(doc, node, b"Kids")?) {
            (Some(nums), None) => {
                let nums = pdf::array(nums)?;
                require(
                    !nums.is_empty() && nums.len().is_multiple_of(2),
                    "page_structure",
                )?;
                for pair in nums.as_chunks::<2>().0 {
                    let index = usize::try_from(integer(doc, &pair[0])?).map_err(|_| bad())?;
                    require(
                        index < pages
                            && self
                                .starts
                                .last_key_value()
                                .is_none_or(|(&last, _)| index > last),
                        "page_structure",
                    )?;
                    let label = pdf::dict(doc, &pair[1])?;
                    require(
                        label
                            .iter()
                            .all(|(k, _)| matches!(k.as_slice(), b"Type" | b"P" | b"S" | b"St")),
                        "page_structure",
                    )?;
                    if let Some(kind) = pdf::opt(doc, label, b"Type")? {
                        require(pdf::is_name(Some(kind), b"PageLabel"), "page_structure")?;
                    }
                    let prefix = pdf::opt(doc, label, b"P")?.map(pdf::string).transpose()?;
                    self.prefix_bytes += prefix.map_or(0, <[u8]>::len);
                    require(self.prefix_bytes <= MAX_PREFIX_BYTES, "page_structure")?;
                    let style = match pdf::opt(doc, label, b"S")? {
                        None => None,
                        Some(value) => {
                            let name = value.as_name().map_err(|_| bad())?;
                            require(
                                matches!(name, b"D" | b"R" | b"r" | b"A" | b"a"),
                                "page_structure",
                            )?;
                            Some(name[0])
                        }
                    };
                    let first = pdf::opt(doc, label, b"St")?
                        .map(|v| integer(doc, v))
                        .transpose()?
                        .unwrap_or(1);
                    require((1..=i64::from(i32::MAX)).contains(&first), "page_structure")?;
                    self.starts.insert(
                        index,
                        Range {
                            prefix: prefix.map(Vec::from),
                            style,
                            first,
                        },
                    );
                }
            }
            (None, Some(kids)) => {
                let kids = pdf::array(kids)?;
                require(!kids.is_empty(), "page_structure")?;
                for kid in kids {
                    self.visit(doc, kid, pages, depth + 1)?;
                }
            }
            _ => return Err(bad()),
        }
        if let Some(limits) = pdf::opt(doc, node, b"Limits")? {
            let [lo, hi] = pdf::array(limits)? else {
                return Err(bad());
            };
            let mut keys = self.starts.range(low..);
            let (&first, _) = keys.next().ok_or_else(bad)?;
            let (&last, _) = self.starts.last_key_value().ok_or_else(bad)?;
            require(
                integer(doc, lo)? == first as i64 && integer(doc, hi)? == last as i64,
                "page_structure",
            )?;
        }
        Ok(())
    }

    fn at(&self, index: usize) -> Result<Label<'_>> {
        let (&start, label) = self.starts.range(..=index).next_back().ok_or_else(bad)?;
        // Without /S the label is just a prefix, with no incrementing part.
        let number = label.first
            + if label.style.is_some() {
                (index - start) as i64
            } else {
                0
            };
        require(number <= i64::from(i32::MAX), "page_structure")?;
        Ok((label.prefix.as_deref(), label.style, number))
    }
}

pub(super) fn reorder(doc: &mut Document, order: &[usize]) -> Result<Option<Ranges>> {
    if !doc.catalog().map_err(|_| bad())?.has(b"PageLabels") {
        return Ok(None);
    }
    let source = Ranges::read(doc, order.len())?;
    let mut nums = Vec::<Object>::new();
    let mut kids = Vec::<Object>::new();
    let mut bytes = 0;
    for (new, &old) in order.iter().enumerate() {
        if new > 0 && order[new - 1] + 1 == old && !source.starts.contains_key(&old) {
            continue;
        }
        let (prefix, style, first) = source.at(old)?;
        let mut label = Dictionary::new();
        if let Some(prefix) = prefix {
            bytes += prefix.len();
            require(bytes <= MAX_PREFIX_BYTES, "page_structure")?;
            label.set(
                "P",
                Object::String(prefix.to_vec(), StringFormat::Hexadecimal),
            );
        }
        if let Some(style) = style {
            label.set("S", Object::Name(vec![style]));
        }
        if first != 1 {
            label.set("St", first);
        }
        if nums.len() == 512 {
            kids.push(leaf(doc, std::mem::take(&mut nums)));
        }
        nums.push((new as i64).into());
        nums.push(label.into());
    }
    let tree = if kids.is_empty() {
        dictionary! { "Nums" => nums }
    } else {
        kids.push(leaf(doc, nums));
        dictionary! { "Kids" => kids }
    };
    doc.catalog_mut()
        .map_err(|_| bad())?
        .set("PageLabels", tree);
    Ok(Some(source))
}

fn leaf(doc: &mut Document, nums: Vec<Object>) -> Object {
    let limits = vec![nums[0].clone(), nums[nums.len() - 2].clone()];
    doc.add_object(dictionary! { "Limits" => limits, "Nums" => nums })
        .into()
}

pub(super) fn verify(doc: &Document, source: &Ranges, order: &[usize]) -> Result<()> {
    let result = Ranges::read(doc, order.len())?;
    for (new, &old) in order.iter().enumerate() {
        require(result.at(new)? == source.at(old)?, "page_validation")?;
    }
    Ok(())
}
