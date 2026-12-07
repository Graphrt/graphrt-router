//! Incremental decoder for server sent events. Chunks can split anywhere, also inside a
//! multi byte character, so the decoder works on bytes and only decodes whole lines.

const MAX_LINE_BYTES: usize = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct LineTooLong;

#[derive(Default)]
pub struct SseDecoder {
    buf: Vec<u8>,
    event: Option<String>,
    data: Vec<String>,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed bytes, get the events that completed.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<SseEvent>, LineTooLong> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        while let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
            let mut line: Vec<u8> = self.buf.drain(..=pos).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            self.line(&line, &mut out);
        }
        if self.buf.len() > MAX_LINE_BYTES {
            return Err(LineTooLong);
        }
        Ok(out)
    }

    fn line(&mut self, line: &[u8], out: &mut Vec<SseEvent>) {
        if line.is_empty() {
            if !self.data.is_empty() || self.event.is_some() {
                out.push(SseEvent {
                    event: self.event.take(),
                    data: self.data.join("\n"),
                });
                self.data.clear();
            }
            return;
        }
        if line.first() == Some(&b':') {
            return;
        }
        let text = String::from_utf8_lossy(line);
        let (field, value) = match text.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (text.as_ref(), ""),
        };
        match field {
            "event" => self.event = Some(value.to_owned()),
            "data" => self.data.push(value.to_owned()),
            _ => {}
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    const STREAM: &str = "event: a\ndata: {\"x\":1}\n\n: ping\n\nevent: b\r\ndata: h\u{e9}llo\r\ndata: second\r\n\r\n";

    fn decode_in_chunks(size: usize) -> Vec<SseEvent> {
        let mut dec = SseDecoder::new();
        let mut all = Vec::new();
        for chunk in STREAM.as_bytes().chunks(size) {
            all.extend(dec.push(chunk).unwrap_or_default());
        }
        all
    }

    #[test]
    fn decodes_events_whatever_the_chunking() {
        let expected = vec![
            SseEvent {
                event: Some("a".into()),
                data: "{\"x\":1}".into(),
            },
            SseEvent {
                event: Some("b".into()),
                data: "h\u{e9}llo\nsecond".into(),
            },
        ];
        for size in 1..=STREAM.len() {
            assert_eq!(decode_in_chunks(size), expected, "chunk size {size}");
        }
    }

    #[test]
    fn rejects_a_line_that_never_ends() {
        let mut dec = SseDecoder::new();
        let big = vec![b'a'; MAX_LINE_BYTES + 1];
        assert_eq!(dec.push(&big), Err(LineTooLong));
    }
}
