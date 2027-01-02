//! Bounded stderr ring buffer and line scanner preventing OOM on noisy child processes.

use std::collections::VecDeque;

pub const DEFAULT_STDERR_RING_CAP_BYTES: usize = 8 * 1024;
pub const MAX_STDERR_RING_CAP_BYTES: usize = 64 * 1024;
pub const DEFAULT_STDERR_LINE_LIMIT_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone)]
pub struct StderrRingBuffer {
    cap: usize,
    buf: VecDeque<u8>,
    total_received: u64,
    dropped_bytes: u64,
}

impl StderrRingBuffer {
    pub fn new(cap: usize) -> Self {
        let clamped = cap.clamp(1, MAX_STDERR_RING_CAP_BYTES);
        Self {
            cap: clamped,
            buf: VecDeque::with_capacity(clamped.min(4096)),
            total_received: 0,
            dropped_bytes: 0,
        }
    }

    pub fn with_default_cap() -> Self {
        Self::new(DEFAULT_STDERR_RING_CAP_BYTES)
    }

    pub fn capacity(&self) -> usize {
        self.cap
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn total_received(&self) -> u64 {
        self.total_received
    }

    pub fn dropped_bytes(&self) -> u64 {
        self.dropped_bytes
    }

    pub fn truncated(&self) -> bool {
        self.dropped_bytes > 0
    }

    pub fn push(&mut self, chunk: &[u8]) {
        self.total_received = self.total_received.saturating_add(chunk.len() as u64);
        if chunk.len() >= self.cap {
            let skipped = self
                .buf
                .len()
                .saturating_add(chunk.len().saturating_sub(self.cap));
            self.dropped_bytes = self.dropped_bytes.saturating_add(skipped as u64);
            self.buf.clear();
            let tail = &chunk[chunk.len() - self.cap..];
            self.buf.extend(tail.iter().copied());
            return;
        }
        let needed = self.buf.len().saturating_add(chunk.len());
        if needed > self.cap {
            let to_drop = needed - self.cap;
            self.buf.drain(..to_drop);
            self.dropped_bytes = self.dropped_bytes.saturating_add(to_drop as u64);
        }
        self.buf.extend(chunk.iter().copied());
    }

    pub fn as_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.buf.len());
        let (a, b) = self.buf.as_slices();
        out.extend_from_slice(a);
        out.extend_from_slice(b);
        out
    }

    pub fn to_lossy_string(&self) -> String {
        let raw = self.as_bytes();
        // Skip leading UTF-8 continuation bytes if a multibyte char was split on drop.
        let mut start = 0;
        while start < raw.len() && (raw[start] & 0b1100_0000) == 0b1000_0000 {
            start += 1;
        }
        String::from_utf8_lossy(&raw[start..]).into_owned()
    }

    pub fn clear(&mut self) {
        self.buf.clear();
        self.total_received = 0;
        self.dropped_bytes = 0;
    }
}

/// Bounded line-oriented stderr scanner that drops any line exceeding `line_limit`
/// without unbounded heap allocation.
#[derive(Debug)]
pub struct BoundedStderrLineScanner {
    line_limit: usize,
    current: Vec<u8>,
    dropping: bool,
    dropped_lines: u64,
}

impl BoundedStderrLineScanner {
    pub fn new(line_limit: usize) -> Self {
        Self {
            line_limit: line_limit.clamp(64, MAX_STDERR_RING_CAP_BYTES),
            current: Vec::new(),
            dropping: false,
            dropped_lines: 0,
        }
    }

    pub fn with_default_limit() -> Self {
        Self::new(DEFAULT_STDERR_LINE_LIMIT_BYTES)
    }

    pub fn dropped_lines(&self) -> u64 {
        self.dropped_lines
    }

    pub fn push(&mut self, chunk: &[u8], mut on_line: impl FnMut(&str)) {
        let mut start = 0;
        while start < chunk.len() {
            let nl = chunk[start..].iter().position(|&b| b == b'\n');
            let end = match nl {
                Some(rel) => start + rel,
                None => chunk.len(),
            };
            let part = &chunk[start..end];
            if !self.dropping && self.current.len().saturating_add(part.len()) <= self.line_limit {
                self.current.extend_from_slice(part);
            } else if !self.dropping {
                self.current.clear();
                self.dropping = true;
            }
            if nl.is_none() {
                break;
            }
            if self.dropping {
                self.dropped_lines = self.dropped_lines.saturating_add(1);
            } else {
                let mut line = String::from_utf8_lossy(&self.current);
                if let Some(trimmed) = line.strip_suffix('\r') {
                    on_line(trimmed);
                } else {
                    on_line(line.to_mut().as_str());
                }
            }
            self.current.clear();
            self.dropping = false;
            start = end + 1;
        }
    }
}
