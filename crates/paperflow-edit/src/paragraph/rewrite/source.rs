//! Preserve the original precision of every operator outside the edit.
//! lopdf validates the operands but doesn't expose their byte offsets.
//! Walk the same stream once, matching each decoded operator in order.
use super::*;
use std::ops::Range;

pub(super) struct Spans<'a> {
    data: &'a [u8],
    at: usize,
}

fn space(c: u8) -> bool {
    matches!(c, 0 | 9 | 10 | 12 | 13 | 32)
}

fn delimiter(c: u8) -> bool {
    space(c) || b"()<>[]{}/%".contains(&c)
}

fn mismatch() -> Error {
    Error::detail("paragraph_mapping", "operator-position")
}

impl<'a> Spans<'a> {
    pub(super) fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0 }
    }

    fn skip(&mut self) {
        while let Some(&c) = self.data.get(self.at) {
            if c == b'%' {
                while self
                    .data
                    .get(self.at)
                    .is_some_and(|c| !matches!(c, b'\r' | b'\n'))
                {
                    self.at += 1;
                }
            } else if space(c) {
                self.at += 1;
            } else {
                break;
            }
        }
    }

    fn operator(&mut self, expected: &[u8]) -> Result<()> {
        loop {
            self.skip();
            let start = self.at;
            let c = *self.data.get(start).ok_or_else(mismatch)?;
            self.at += 1;
            match c {
                b'(' => {
                    let mut depth = 1;
                    while depth > 0 {
                        match self.data.get(self.at).ok_or_else(mismatch)? {
                            b'\\' => self.at += 1,
                            b'(' => depth += 1,
                            b')' => depth -= 1,
                            _ => {}
                        }
                        self.at += 1;
                    }
                }
                b'<' if self.data.get(self.at) == Some(&b'<') => self.at += 1,
                b'<' => {
                    self.at += self.data[self.at..]
                        .iter()
                        .position(|&x| x == b'>')
                        .ok_or_else(mismatch)?
                        + 1;
                }
                b'>' | b'[' | b']' => {}
                b'/' => {
                    while self.data.get(self.at).is_some_and(|&x| !delimiter(x)) {
                        self.at += 1;
                    }
                }
                b'0'..=b'9' | b'.' | b'+' | b'-' => {
                    while self
                        .data
                        .get(self.at)
                        .is_some_and(|&x| x.is_ascii_digit() || x == b'.')
                    {
                        self.at += 1;
                    }
                }
                _ => {
                    while self.data.get(self.at).is_some_and(|&x| !delimiter(x)) {
                        self.at += 1;
                    }
                    let token = &self.data[start..self.at];
                    if token == expected {
                        return Ok(());
                    }
                    if !matches!(token, b"true" | b"false" | b"null") {
                        return Err(mismatch());
                    }
                }
            }
        }
    }

    pub(super) fn next(&mut self, op: &Operation) -> Result<Range<usize>> {
        self.skip();
        let start = self.at;
        self.operator(op.operator.as_bytes())?;
        if op.operator == "BI" {
            // Never scan binary pixels for a text operator or guess the
            // end of an image which the decoder could not delimit.
            let [Value::Stream(image)] = op.operands.as_slice() else {
                return Err(mismatch());
            };
            self.operator(b"ID")?;
            self.at += if self.data[self.at..].starts_with(b"\r\n") {
                2
            } else {
                usize::from(self.data.get(self.at).is_some_and(|&x| space(x)))
            };
            self.at += image.content.len();
            self.skip();
            if self.data.get(self.at..self.at + 2) != Some(b"EI") {
                return Err(mismatch());
            }
            self.at += 2;
        }
        Ok(start..self.at)
    }
}

pub(super) fn splice(data: &[u8], changes: Vec<(Range<usize>, Vec<Operation>)>) -> Result<Vec<u8>> {
    let mut result = Vec::with_capacity(data.len());
    let mut at = 0;
    for (range, ops) in changes {
        result.extend_from_slice(data.get(at..range.start).ok_or_else(mismatch)?);
        result.push(b'\n');
        result.extend(encoded(ops)?);
        result.push(b'\n');
        at = range.end;
    }
    result.extend_from_slice(data.get(at..).ok_or_else(mismatch)?);
    Ok(result)
}
