//! Two reports read from one stream. Fitting an answer to `--max-bytes` is
//! [`muundo_core::bounded`]'s.

use std::io::{BufRead, Read};

/// One JSON document of a stream, and nothing after it: the reader ends where
/// the top-level value closes, so the next reader on the same stream starts
/// at the next document.
///
/// `--before - --after -` reads both reports from standard input, one after
/// the other, and each parse refuses whatever follows its document.
pub(crate) struct OneDocument<'r, R: BufRead> {
    inner: &'r mut R,
    depth: u64,
    in_string: bool,
    escaped: bool,
    done: bool,
}

impl<'r, R: BufRead> OneDocument<'r, R> {
    /// The next document of `inner`.
    pub(crate) fn new(inner: &'r mut R) -> Self {
        Self {
            inner,
            depth: 0,
            in_string: false,
            escaped: false,
            done: false,
        }
    }

    /// Follow one byte; true when it closed the document.
    fn closes(&mut self, byte: u8) -> bool {
        if self.in_string {
            match (self.escaped, byte) {
                (true, _) => self.escaped = false,
                (false, b'\\') => self.escaped = true,
                (false, b'"') => self.in_string = false,
                _ => {}
            }
            return false;
        }
        match byte {
            b'"' => self.in_string = true,
            b'{' | b'[' => self.depth += 1,
            b'}' | b']' => {
                self.depth = self.depth.saturating_sub(1);
                return self.depth == 0;
            }
            _ => {}
        }
        false
    }
}

impl<R: BufRead> Read for OneDocument<'_, R> {
    /// What the stream holds, up to the byte that closes the document.
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.done || out.is_empty() {
            return Ok(0);
        }
        let available = self.inner.fill_buf()?;
        let offered = available.len().min(out.len());
        out[..offered].copy_from_slice(&available[..offered]);
        let mut taken = 0;
        for &byte in &out[..offered] {
            taken += 1;
            if self.closes(byte) {
                self.done = true;
                break;
            }
        }
        self.inner.consume(taken);
        Ok(taken)
    }
}

/// Whether anything but whitespace is left on the stream.
pub(crate) fn more_than_whitespace(rest: &mut impl BufRead) -> std::io::Result<bool> {
    loop {
        let available = rest.fill_buf()?;
        if available.is_empty() {
            return Ok(false);
        }
        if available.iter().any(|b| !b.is_ascii_whitespace()) {
            return Ok(true);
        }
        let n = available.len();
        rest.consume(n);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two documents on one stream are read one after the other, strings
    /// holding braces included, and nothing is left behind.
    #[test]
    fn two_documents_are_read_one_after_the_other() {
        let mut stream = std::io::BufReader::with_capacity(
            3,
            &b"{\"a\": \"}{\\\"\"}\n {\"b\": [1, {}]}  \n"[..],
        );
        let mut first = String::new();
        OneDocument::new(&mut stream)
            .read_to_string(&mut first)
            .unwrap();
        let mut second = String::new();
        OneDocument::new(&mut stream)
            .read_to_string(&mut second)
            .unwrap();
        assert_eq!(first, "{\"a\": \"}{\\\"\"}");
        assert_eq!(second.trim(), "{\"b\": [1, {}]}");
        assert!(!more_than_whitespace(&mut stream).unwrap());
    }
}
