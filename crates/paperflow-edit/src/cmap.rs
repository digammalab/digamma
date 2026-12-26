use crate::{Error, Result, checkpoint, pdf, require};
use lopdf::{Object, content::Operation};
use std::{collections::BTreeMap, sync::atomic::AtomicBool};

#[derive(Debug, Clone)]
pub(crate) struct Map {
    pub forward: BTreeMap<u16, char>,
    pub reverse: BTreeMap<char, u16>,
}
fn code(value: &Object) -> Result<u16> {
    let bytes = pdf::string(value)?;
    require(bytes.len() == 2, "cmap_requires_two_byte_codes")?;
    Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
}
fn add(map: &mut Map, cid: u16, bytes: &[u8]) -> Result<()> {
    require(
        !map.forward.contains_key(&cid),
        "duplicate_cid_in_tounicode",
    )?;
    require(bytes.len().is_multiple_of(2), "invalid_tounicode_utf16")?;
    let units = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|s| u16::from_be_bytes([s[0], s[1]]));
    let mut decoded = char::decode_utf16(units);
    let c = decoded
        .next()
        .ok_or_else(|| Error::new("cmap_requires_single_unicode_scalar"))?
        .map_err(|_| Error::new("invalid_tounicode_utf16"))?;
    require(
        c != '\0' && decoded.next().is_none(),
        "cmap_requires_single_unicode_scalar",
    )?;
    require(!map.reverse.contains_key(&c), "ambiguous_unicode_to_cid")?;
    require(map.forward.len() < 8192, "too_many_cmap_mappings")?;
    map.forward.insert(cid, c);
    map.reverse.insert(c, cid);
    Ok(())
}
pub(crate) fn parse(ops: &[Operation], cancel: &AtomicBool) -> Result<Map> {
    let mut map = Map {
        forward: BTreeMap::new(),
        reverse: BTreeMap::new(),
    };
    let (mut began, mut ended, mut space) = (false, false, false);
    let mut pending: Option<(&str, usize)> = None;
    for op in ops {
        checkpoint(cancel)?;
        let args = &op.operands;
        let operator = op.operator.as_str();
        if let Some((kind, count)) = pending.take() {
            require(
                operator.strip_prefix("end") == Some(kind),
                "malformed_cmap_block",
            )?;
            match kind {
                "codespacerange" => {
                    require(
                        !space && count == 1 && args.len() == 2,
                        "unqualified_cmap_codespace",
                    )?;
                    require(
                        code(&args[0])? == 0 && code(&args[1])? == u16::MAX,
                        "unqualified_cmap_codespace",
                    )?;
                    space = true;
                }
                "bfchar" => {
                    require(args.len() == count * 2, "cmap_entry_count_mismatch")?;
                    for pair in args.as_chunks::<2>().0 {
                        add(&mut map, code(&pair[0])?, pdf::string(&pair[1])?)?;
                    }
                }
                _ => {
                    require(args.len() == count * 3, "cmap_entry_count_mismatch")?;
                    for entry in args.as_chunks::<3>().0 {
                        let (first, last) = (code(&entry[0])?, code(&entry[1])?);
                        require(
                            first <= last && usize::from(last - first) < 8192,
                            "invalid_cmap_range",
                        )?;
                        if let Object::Array(array) = &entry[2] {
                            require(
                                array.len() == usize::from(last - first) + 1,
                                "cmap_range_array_count_mismatch",
                            )?;
                            for (i, value) in array.iter().enumerate() {
                                add(&mut map, first + i as u16, pdf::string(value)?)?;
                            }
                        } else {
                            let bytes = pdf::string(&entry[2])?;
                            require(
                                matches!(bytes.len(), 2 | 4),
                                "invalid_cmap_range_destination",
                            )?;
                            let base = bytes.iter().fold(0u64, |v, b| (v << 8) | u64::from(*b));
                            require(
                                base + u64::from(last - first) < (1u64 << (bytes.len() * 8)),
                                "cmap_range_overflow",
                            )?;
                            for offset in 0..=last - first {
                                checkpoint(cancel)?;
                                let value = (base + u64::from(offset)).to_be_bytes();
                                add(&mut map, first + offset, &value[8 - bytes.len()..])?;
                            }
                        }
                    }
                }
            }
            continue;
        }
        match operator {
            "begincmap" => {
                require(
                    !began && !ended && args.is_empty(),
                    "malformed_cmap_program",
                )?;
                began = true;
            }
            "endcmap" => {
                require(began && !ended && args.is_empty(), "malformed_cmap_program")?;
                ended = true;
            }
            "beginbfchar" | "beginbfrange" | "begincodespacerange" => {
                require(began && !ended && args.len() == 1, "malformed_cmap_program")?;
                let count = pdf::integer(&args[0], 100)? as usize;
                require(count > 0, "empty_cmap_block")?;
                pending = Some((&operator[5..], count));
            }
            "usecmap" => return Err(Error::new("external_cmap_requires_audit")),
            "CMapName" => require(ended && args.is_empty(), "malformed_cmap_program")?,
            "findresource" | "begin" | "dict" | "end" | "currentdict" | "defineresource"
            | "pop" => {}
            "def" => {
                if pdf::is_name(args.first(), b"WMode") {
                    require(
                        args.len() == 2 && pdf::integer(&args[1], 65535)? == 0,
                        "vertical_cmap",
                    )?;
                }
                if pdf::is_name(args.first(), b"CMapType") {
                    require(
                        args.len() == 2 && pdf::integer(&args[1], 65535)? == 2,
                        "unqualified_cmap_type",
                    )?;
                }
            }
            _ => return Err(Error::detail("unqualified_cmap_operator", operator)),
        }
    }
    require(
        began && ended && pending.is_none() && space && !map.forward.is_empty(),
        "incomplete_cmap",
    )?;
    Ok(map)
}
