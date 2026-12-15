use crate::error::WireError;
use bytes::BytesMut;

const MAX_SSE_LINE_BYTES: usize = 2 * 1024 * 1024;
const MAX_SSE_FRAME_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    pub event: Option<String>,
    pub data: String,
}

#[derive(Default)]
pub struct SseDecoder {
    buf: BytesMut,
    scan_offset: usize,
    pending_event: Option<String>,
    pending_data: Vec<String>,
    pending_bytes: usize,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseFrame>, WireError> {
        if self.buf.len().saturating_add(chunk.len()) > MAX_SSE_LINE_BYTES {
            return Err(WireError::FrameTooLarge);
        }
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();

        loop {
            let search_slice = &self.buf[self.scan_offset..];
            let Some(rel_nl) = search_slice.iter().position(|&b| b == b'\n') else {
                self.scan_offset = self.buf.len();
                break;
            };
            let nl_pos = self.scan_offset + rel_nl;
            self.scan_offset = 0;

            let mut line_bytes = self.buf.split_to(nl_pos + 1).to_vec();
            if line_bytes.last() == Some(&b'\n') {
                line_bytes.pop();
            }
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }
            let line = std::str::from_utf8(&line_bytes).map_err(|_| WireError::InvalidUtf8)?;
            if line.is_empty() {
                if let Some(frame) = self.flush_frame() {
                    out.push(frame);
                }
                continue;
            }
            if line.starts_with(':') {
                continue;
            }
            if let Some(rest) = line.strip_prefix("event:") {
                self.pending_event = Some(rest.trim_start().to_string());
            } else if let Some(rest) = line.strip_prefix("data:") {
                let val = rest.strip_prefix(' ').unwrap_or(rest);
                self.pending_bytes = self.pending_bytes.saturating_add(val.len());
                if self.pending_bytes > MAX_SSE_FRAME_BYTES {
                    return Err(WireError::FrameTooLarge);
                }
                self.pending_data.push(val.to_string());
            }
        }
        Ok(out)
    }

    pub fn finish(&mut self) -> Result<Vec<SseFrame>, WireError> {
        let mut out = Vec::new();
        if !self.buf.is_empty() {
            let tail_bytes = self.buf.split().to_vec();
            self.scan_offset = 0;
            let tail = std::str::from_utf8(&tail_bytes).map_err(|_| WireError::InvalidUtf8)?;
            let line = tail.trim_end_matches('\r');
            if let Some(rest) = line.strip_prefix("data:") {
                let val = rest.strip_prefix(' ').unwrap_or(rest);
                self.pending_bytes = self.pending_bytes.saturating_add(val.len());
                if self.pending_bytes > MAX_SSE_FRAME_BYTES {
                    return Err(WireError::FrameTooLarge);
                }
                self.pending_data.push(val.to_string());
            } else if let Some(rest) = line.strip_prefix("event:") {
                self.pending_event = Some(rest.trim_start().to_string());
            }
        }
        if let Some(frame) = self.flush_frame() {
            out.push(frame);
        }
        Ok(out)
    }

    fn flush_frame(&mut self) -> Option<SseFrame> {
        if self.pending_data.is_empty() && self.pending_event.is_none() {
            return None;
        }
        let event = self.pending_event.take();
        let data = self.pending_data.join("\n");
        self.pending_data.clear();
        self.pending_bytes = 0;
        if data.is_empty() && event.is_none() {
            return None;
        }
        Some(SseFrame { event, data })
    }
}
