//! Each stack points away from the current revision. A patch borrows byte
//! ranges only from its immediate neighbour, never from an older entry. Thus
//! eviction at the far end and dropping the redo branch need no rebasing.
use super::{HISTORY_BYTES, Session};
use crate::{Error, Result, checkpoint, require};
use std::{
    collections::HashMap,
    mem::size_of,
    sync::{Arc, atomic::AtomicBool},
};

const MIN_SIZE: usize = 256 * 1024;
const BLOCK: usize = 16 * 1024;
const WINDOW: usize = 32;
const MAX_RUNS: usize = 8192;
const MAX_PROBES: usize = 512 * 1024;
const INTEGRITY: &str = "history_integrity";
const MEMORY: &str = "session_memory_or_count_limit";

#[derive(Clone, Copy)]
struct Run {
    from: usize,
    to: usize,
    len: usize,
}

// Cancellation must also interrupt hashing a restored multi-hundred-MiB PDF.
pub(super) fn checked_hash(bytes: &[u8], cancel: &AtomicBool) -> Result<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for block in bytes.chunks(256 * 1024) {
        checkpoint(cancel)?;
        hash.update(block);
    }
    Ok(hash.finalize().into())
}

// Monotonicity and checked bounds make both the forward and inverse slice
// operations safe. Run lengths cannot sum to more than either document.
fn gap_size(runs: &[Run], input: usize, output: usize) -> Result<usize> {
    let (mut from, mut to, mut left) = (0, 0, output);
    for r in runs {
        require(
            r.from >= from
                && r.to >= to
                && r.len > 0
                && r.len <= input.saturating_sub(r.from)
                && r.len <= output.saturating_sub(r.to),
            INTEGRITY,
        )?;
        from = r.from + r.len;
        to = r.to + r.len;
        left -= r.len;
    }
    Ok(left)
}

enum Storage {
    Full(Arc<[u8]>),
    Patch {
        base: [u8; 32],
        len: usize,
        runs: Box<[Run]>,
        gaps: Box<[u8]>,
    },
}

pub(super) struct HistoryEntry {
    storage: Storage,
    pub hash: [u8; 32],
    pub page: u32,
}

// Find common edges using slice comparisons. The middle may contain many
// disjoint changes and later PDF objects may have shifted by arbitrary offsets.
fn common(a: &[u8], b: &[u8], reverse: bool, cancel: &AtomicBool) -> Result<usize> {
    let limit = a.len().min(b.len());
    let mut matched = 0;
    while matched < limit {
        checkpoint(cancel)?;
        let end = limit.min(matched + BLOCK);
        let range = |n: usize| {
            if reverse {
                n - end..n - matched
            } else {
                matched..end
            }
        };
        let (x, y) = (&a[range(a.len())], &b[range(b.len())]);
        if x != y {
            let pairs = x.iter().zip(y);
            matched += if reverse {
                pairs.rev().take_while(|(a, b)| a == b).count()
            } else {
                pairs.take_while(|(a, b)| a == b).count()
            };
            break;
        }
        matched = end;
    }
    Ok(matched)
}

fn matching_runs(base: &[u8], target: &[u8], cancel: &AtomicBool) -> Result<Vec<Run>> {
    let start = common(base, target, false, cancel)?;
    let tail = common(&base[start..], &target[start..], true, cancel)?;
    let (a, b) = (&base[..base.len() - tail], &target[..target.len() - tail]);
    let mut runs = Vec::new();
    if start != 0 {
        runs.push(Run {
            from: 0,
            to: 0,
            len: start,
        });
    }
    // Sample at most 16K windows, then scan the other side. Equality is
    // always verified with the actual slices. Bound unsuccessful probes so a
    // completely rewritten PDF promptly falls back to retaining its Arc.
    let step = 4096.max((a.len() - start).div_ceil(16_384));
    let mut anchors = HashMap::new();
    if b.len() - start >= WINDOW {
        for i in (start..a.len().saturating_sub(WINDOW)).step_by(step) {
            checkpoint(cancel)?;
            anchors.entry(&a[i..i + WINDOW]).or_insert(i);
        }
    }
    let (mut left, mut right, mut at) = (start, start, start);
    let mut misses: usize = 0;
    while at + WINDOW <= b.len()
        && left + WINDOW <= a.len()
        && misses < MAX_PROBES
        && runs.len() < MAX_RUNS
    {
        if misses.is_multiple_of(4096) {
            checkpoint(cancel)?;
        }
        let sample = &b[at..at + WINDOW];
        let aligned = left + (at - right);
        let shifted = a.len().checked_sub(b.len() - at);
        let matched = [Some(aligned), shifted]
            .into_iter()
            .flatten()
            .find(|&i| i >= left && a.get(i..i + WINDOW) == Some(sample))
            .or_else(|| anchors.get(sample).copied().filter(|&i| i >= left));
        let Some(i) = matched else {
            at += 1;
            misses += 1;
            continue;
        };
        let before = common(&a[left..i], &b[right..at], true, cancel)?;
        let after = common(&a[i..], &b[at..], false, cancel)?;
        runs.push(Run {
            from: i - before,
            to: at - before,
            len: before + after,
        });
        left = i + after;
        right = at + after;
        at = right;
    }
    if tail > 0 {
        runs.push(Run {
            from: a.len(),
            to: b.len(),
            len: tail,
        });
    }
    Ok(runs)
}

impl HistoryEntry {
    pub fn capture(
        session: &Session,
        base: &[u8],
        base_hash: [u8; 32],
        page: u32,
        inverse: Option<&Self>,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        let target = &session.current;
        let full = || Self {
            storage: Storage::Full(Arc::clone(target)),
            hash: session.current_hash,
            page,
        };
        if target.len().min(base.len()) < MIN_SIZE {
            return Ok(full());
        }
        let runs = match inverse.map(|entry| &entry.storage) {
            // Both columns increase monotonically. Invert the match once we
            // know the exact neighbour; no second search or PDF rewrite.
            Some(Storage::Patch { runs, .. }) => runs
                .iter()
                .map(|r| Run {
                    from: r.to,
                    to: r.from,
                    len: r.len,
                })
                .collect(),
            Some(Storage::Full(_)) => return Ok(full()),
            None => matching_runs(base, target, cancel)?,
        };
        let size = gap_size(&runs, base.len(), target.len())?;
        if size + runs.len() * size_of::<Run>() > HISTORY_BYTES.min(target.len() / 2) {
            return Ok(full());
        }
        let mut gaps = Vec::new();
        if gaps.try_reserve_exact(size).is_err() {
            return Ok(full());
        }
        let mut prev = 0;
        for run in &runs {
            checkpoint(cancel)?;
            gaps.extend_from_slice(&target[prev..run.to]);
            prev = run.to + run.len;
        }
        gaps.extend_from_slice(&target[prev..]);
        Ok(Self {
            storage: Storage::Patch {
                base: base_hash,
                len: target.len(),
                runs: runs.into_boxed_slice(),
                gaps: gaps.into_boxed_slice(),
            },
            hash: session.current_hash,
            page,
        })
    }

    pub fn retained<'a>(&'a self, session: &Session, shared: &mut Vec<&'a Arc<[u8]>>) -> usize {
        match &self.storage {
            Storage::Patch { runs, gaps, .. } => std::mem::size_of_val(&**runs) + gaps.len(),
            Storage::Full(bytes) => {
                if Arc::ptr_eq(bytes, &session.original)
                    || Arc::ptr_eq(bytes, &session.current)
                    || session
                        .pending
                        .as_ref()
                        .is_some_and(|p| Arc::ptr_eq(bytes, &p.bytes))
                    || shared.iter().any(|old| Arc::ptr_eq(old, bytes))
                {
                    return 0;
                }
                shared.push(bytes);
                bytes.len()
            }
        }
    }

    pub fn restore(
        &self,
        session: &Session,
        room: usize,
        admit: fn(usize) -> bool,
        cancel: &AtomicBool,
    ) -> Result<Arc<[u8]>> {
        checkpoint(cancel)?;
        let (base, len, runs, gaps) = match &self.storage {
            Storage::Full(bytes) => return Ok(Arc::clone(bytes)),
            Storage::Patch {
                base,
                len,
                runs,
                gaps,
            } => (base, len, runs, gaps),
        };
        require(
            *base == session.current_hash
                && gap_size(runs, session.current.len(), *len)? == gaps.len(),
            INTEGRITY,
        )?;
        if self.hash == session.original_hash && *len == session.original.len() {
            return Ok(Arc::clone(&session.original));
        }
        require(*len <= room && admit(*len), MEMORY)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(*len)
            .map_err(|_| Error::new(MEMORY))?;
        let mut rest = gaps.as_ref();
        for run in runs.iter() {
            let size = run.to - bytes.len();
            let copy = &session.current[run.from..run.from + run.len];
            bytes.extend_from_slice(&rest[..size]);
            rest = &rest[size..];
            for block in copy.chunks(256 * 1024) {
                checkpoint(cancel)?;
                bytes.extend_from_slice(block);
            }
        }
        bytes.extend_from_slice(rest);
        require(checked_hash(&bytes, cancel)? == self.hash, INTEGRITY)?;
        checkpoint(cancel)?;
        Ok(Arc::from(bytes))
    }
}
