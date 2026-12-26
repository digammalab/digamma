//! Legacy bundled DjVu files may use non-UTF-8 component names. Match INCL
//! and DIRM by raw bytes, using same-length aliases in a private copy only.
use std::collections::{HashMap, HashSet};

fn number(data: &[u8], at: usize) -> Option<usize> {
    Some(u32::from_be_bytes(data.get(at..at.checked_add(4)?)?.try_into().ok()?) as usize)
}

pub fn repair(data: &[u8]) -> Option<Vec<u8>> {
    if data.get(..8)? != b"AT&TFORM"
        || data.get(12..20)? != b"DJVMDIRM"
        || *data.get(24)? != 0x81
        || number(data, 8)? + 12 != data.len()
    {
        return None;
    }
    let n = u16::from_be_bytes(data.get(25..27)?.try_into().ok()?) as usize;
    let end = 24 + number(data, 20)?;
    let next = end + end % 2;
    let table = 27 + n * 4;
    let mut patches = Vec::new();
    let mut offsets = Vec::with_capacity(n);
    let mut previous_end = next;
    for i in 0..n {
        let start = number(data, 27 + 4 * i)?;
        if start < previous_end || data.get(start..start + 4)? != b"FORM" {
            return None;
        }
        let limit = start + 8 + number(data, start + 4)?;
        if limit > data.len() {
            return None;
        }
        previous_end = limit;
        offsets.push(start);
        let mut at = start + 12;
        while at + 8 <= limit {
            let from = at + 8;
            let to = from + number(data, at + 4)?;
            if to > limit {
                return None;
            }
            if &data[at..at + 4] == b"INCL" {
                let name = &data[from..to];
                let len = name.iter().position(|&b| b == 0).unwrap_or(name.len());
                if std::str::from_utf8(&name[..len]).is_err() {
                    patches.push(from..from + len);
                }
            }
            at = to + to % 2;
        }
    }
    if patches.is_empty() {
        return None;
    }
    let mut meta = djvu_rs::bzz::bzz_decode(data.get(table..end)?).ok()?;
    let mut ids = HashSet::new();
    let mut aliases = HashMap::new();
    let mut pos = 4 * n;
    for i in 0..n {
        let flags = *meta.get(3 * n + i)?;
        for field in 0..=(flags & 0xc0).count_ones() {
            let stop = pos + meta.get(pos..)?.iter().position(|&b| b == 0)?;
            if field == 0 {
                let id = &mut meta[pos..stop];
                if std::str::from_utf8(id).is_err() {
                    let old = id.to_vec();
                    let alias = format!("D{i:04x}");
                    id.fill(b'_');
                    id.get_mut(..alias.len())?.copy_from_slice(alias.as_bytes());
                    if aliases.insert(old, id.to_vec()).is_some() {
                        return None;
                    }
                }
                if !ids.insert(id.to_vec()) {
                    return None;
                }
            }
            pos = stop + 1;
        }
    }
    let compressed = djvu_rs::bzz_encode::bzz_encode(&meta);
    let new_end = table + compressed.len();
    let new_next = new_end + new_end % 2;
    let mut copy = data[..table].to_vec();
    copy[20..24].copy_from_slice(&u32::try_from(new_end - 24).ok()?.to_be_bytes());
    copy.extend(compressed);
    copy.resize(new_next, 0);
    copy.extend_from_slice(data.get(next..)?);
    let size = u32::try_from(copy.len() - 12).ok()?;
    copy[8..12].copy_from_slice(&size.to_be_bytes());
    for (i, start) in offsets.into_iter().enumerate() {
        let offset = u32::try_from(start - next + new_next).ok()?;
        copy[27 + i * 4..31 + i * 4].copy_from_slice(&offset.to_be_bytes());
    }
    for range in patches {
        let at = range.start - next + new_next;
        let name = aliases.get(&data[range])?;
        copy[at..at + name.len()].copy_from_slice(name);
    }
    Some(copy)
}
