//! Legacy bundled DjVu files may use non-UTF-8 component names. Match INCL
//! and DIRM by raw bytes, using same-length aliases in a private copy only.
use std::{
    collections::{HashMap, HashSet},
    io::{self, ErrorKind},
    ops::Range,
};

struct Repair {
    next: usize,
    offsets: Vec<usize>,
    patches: Vec<Range<usize>>,
    aliases: HashMap<Vec<u8>, Vec<u8>>,
    compressed: Vec<u8>,
}

fn number(data: &[u8], at: usize) -> Option<usize> {
    Some(u32::from_be_bytes(data.get(at..at.checked_add(4)?)?.try_into().ok()?) as usize)
}

fn plan(data: &[u8]) -> Option<Repair> {
    if data.get(..8)? != b"AT&TFORM"
        || data.get(12..20)? != b"DJVMDIRM"
        || *data.get(24)? != 0x81
        || number(data, 8)?.checked_add(12)? != data.len()
    {
        return None;
    }
    let n = u16::from_be_bytes(data.get(25..27)?.try_into().ok()?) as usize;
    let end = number(data, 20)?.checked_add(24)?;
    data.get(..end)?;
    let next = end + end % 2;
    let table = 27 + n * 4;
    data.get(table..end)?;
    let mut patches = Vec::new();
    let mut offsets = Vec::with_capacity(n);
    let mut previous_end = next;
    for i in 0..n {
        let start = number(data, 27 + 4 * i)?;
        if start < previous_end || data.get(start..start.checked_add(4)?)? != b"FORM" {
            return None;
        }
        let limit = start
            .checked_add(8)?
            .checked_add(number(data, start + 4)?)?;
        if limit > data.len() {
            return None;
        }
        previous_end = limit;
        offsets.push(start);
        let mut at = start + 12;
        while at + 8 <= limit {
            let from = at + 8;
            let to = from.checked_add(number(data, at + 4)?)?;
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
    if patches
        .iter()
        .any(|r| !aliases.contains_key(&data[r.clone()]))
    {
        return None;
    }
    Some(Repair {
        next,
        offsets,
        patches,
        aliases,
        compressed: djvu_rs::bzz_encode::bzz_encode(&meta),
    })
}

// Validate every offset and alias before touching the private input buffer.
// The tail may move either way when recompressing DIRM. No second book copy.
pub fn repair(data: &mut Vec<u8>, limit: usize) -> io::Result<()> {
    let Some(Repair {
        next,
        offsets,
        patches,
        aliases,
        compressed,
    }) = plan(data)
    else {
        return Ok(());
    };
    let table = 27 + offsets.len() * 4;
    let end = table
        .checked_add(compressed.len())
        .ok_or(ErrorKind::OutOfMemory)?;
    let new_next = end.checked_add(end % 2).ok_or(ErrorKind::OutOfMemory)?;
    let old_len = data.len();
    let len = new_next
        .checked_add(old_len - next)
        .filter(|&n| n <= limit)
        .ok_or(ErrorKind::OutOfMemory)?;
    let size = u32::try_from(len - 12).map_err(|_| ErrorKind::InvalidData)?;
    let dirm = u32::try_from(end - 24).map_err(|_| ErrorKind::InvalidData)?;
    if len > old_len {
        data.try_reserve_exact(len - old_len)
            .map_err(|_| ErrorKind::OutOfMemory)?;
        data.resize(len, 0);
    }
    data.copy_within(next..old_len, new_next);
    data.truncate(len);
    data[8..12].copy_from_slice(&size.to_be_bytes());
    data[20..24].copy_from_slice(&dirm.to_be_bytes());
    data[table..end].copy_from_slice(&compressed);
    data[end..new_next].fill(0);
    for (i, start) in offsets.into_iter().enumerate() {
        let offset = u32::try_from(start - next + new_next).map_err(|_| ErrorKind::InvalidData)?;
        data[27 + i * 4..31 + i * 4].copy_from_slice(&offset.to_be_bytes());
    }
    for range in patches {
        let at = range.start - next + new_next;
        let name = &aliases[&data[at..at + range.len()]];
        data[at..at + name.len()].copy_from_slice(name);
    }
    Ok(())
}
