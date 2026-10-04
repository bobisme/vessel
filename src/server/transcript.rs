//! Transcript ring buffer.

// Timestamp won't overflow u64 until year 584942417355
#![allow(clippy::cast_possible_truncation)]

use std::collections::VecDeque;
use std::time::{SystemTime, UNIX_EPOCH};

/// A single transcript entry.
#[derive(Debug, Clone)]
pub struct TranscriptEntry {
    /// Unix timestamp in milliseconds.
    pub timestamp: u64,
    /// Output bytes.
    pub data: Vec<u8>,
}

/// Ring buffer for transcript data.
pub struct Transcript {
    /// Maximum size in bytes.
    max_size: usize,
    /// Current total size in bytes.
    current_size: usize,
    /// Entries in the buffer.
    entries: VecDeque<TranscriptEntry>,
}

impl Transcript {
    /// Create a new transcript buffer with the given maximum size.
    #[must_use]
    pub const fn new(max_size: usize) -> Self {
        Self {
            max_size,
            current_size: 0,
            entries: VecDeque::new(),
        }
    }

    /// Get the current Unix timestamp in milliseconds.
    fn now_millis() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }

    /// Append data to the transcript.
    pub fn append(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }

        // A single oversized chunk cannot be retained as a whole. Keep its
        // suffix, matching the byte limit while preserving the newest output.
        if data.len() > self.max_size {
            self.entries.clear();
            self.current_size = 0;
            if self.max_size == 0 {
                return;
            }

            let suffix = &data[data.len() - self.max_size..];
            self.entries.push_back(TranscriptEntry {
                timestamp: Self::now_millis(),
                data: suffix.to_vec(),
            });
            self.current_size = self.max_size;
            return;
        }

        let entry = TranscriptEntry {
            timestamp: Self::now_millis(),
            data: data.to_vec(),
        };

        let entry_size = entry.data.len();

        // Subtraction avoids overflowing when max_size is usize::MAX.
        while self.current_size > self.max_size - entry_size && !self.entries.is_empty() {
            if let Some(old) = self.entries.pop_front() {
                self.current_size -= old.data.len();
            }
        }

        self.current_size += entry_size;
        self.entries.push_back(entry);
    }

    /// Get all entries since a given timestamp.
    #[must_use]
    pub fn since(&self, timestamp: u64) -> Vec<&TranscriptEntry> {
        self.entries
            .iter()
            .filter(|e| e.timestamp >= timestamp)
            .collect()
    }

    /// Get the last N bytes of output.
    #[must_use]
    pub fn tail_bytes(&self, n: usize) -> Vec<u8> {
        let mut result = Vec::new();
        for entry in self.entries.iter().rev() {
            if result.len() >= n {
                break;
            }
            let remaining = n - result.len();
            let take = entry.data.len().min(remaining);
            result.splice(0..0, entry.data[entry.data.len() - take..].iter().copied());
        }
        result
    }

    /// Get the last N lines of output.
    ///
    /// Returns 0 for "all lines" (equivalent to `all_bytes()`).
    /// Lines are split on `\n`. A trailing newline does not count as an extra empty line.
    #[must_use]
    pub fn tail_lines(&self, n: usize) -> Vec<u8> {
        if n == 0 {
            return self.all_bytes();
        }

        // Collect all bytes then take last N lines
        let all = self.all_bytes();
        if all.is_empty() {
            return all;
        }

        // Walk backwards counting newlines
        let bytes = &all[..];
        let mut lines_found = 0;
        let mut pos = bytes.len();

        // Skip trailing newline so it doesn't count as an empty line
        if pos > 0 && bytes[pos - 1] == b'\n' {
            pos -= 1;
        }

        while pos > 0 {
            pos -= 1;
            if bytes[pos] == b'\n' {
                lines_found += 1;
                if lines_found == n {
                    // Start right after this newline
                    return bytes[pos + 1..].to_vec();
                }
            }
        }

        // Fewer than N lines — return everything
        all
    }

    /// Get all entries.
    pub fn all(&self) -> impl Iterator<Item = &TranscriptEntry> {
        self.entries.iter()
    }

    /// Get the total size of data in the buffer.
    #[must_use]
    pub const fn size(&self) -> usize {
        self.current_size
    }

    /// Get all data as a single byte vector.
    #[must_use]
    pub fn all_bytes(&self) -> Vec<u8> {
        let mut result = Vec::with_capacity(self.current_size);
        for entry in &self.entries {
            result.extend_from_slice(&entry.data);
        }
        result
    }

    /// Clear the transcript.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.current_size = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_invariants(t: &Transcript) {
        assert!(t.size() <= t.max_size);
        assert_eq!(
            t.size(),
            t.entries
                .iter()
                .map(|entry| entry.data.len())
                .sum::<usize>()
        );
    }

    #[test]
    fn test_append_and_size() {
        let mut t = Transcript::new(1024);
        t.append(b"hello");
        t.append(b"world");
        assert_eq!(t.size(), 10);
    }

    #[test]
    fn test_ring_buffer_eviction() {
        let mut t = Transcript::new(10);
        t.append(b"hello"); // 5 bytes
        t.append(b"world"); // 5 bytes, total 10
        t.append(b"!"); // 1 byte, should evict "hello"

        let all: Vec<_> = t.all().collect();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].data, b"world");
        assert_eq!(all[1].data, b"!");
    }

    #[test]
    fn test_oversized_append_keeps_suffix_within_limit() {
        let mut t = Transcript::new(5);
        t.append(b"0123456789");

        assert_eq!(t.size(), 5);
        assert_eq!(t.all_bytes(), b"56789");
        assert_eq!(t.all().count(), 1);
        assert_invariants(&t);
    }

    #[test]
    fn test_zero_limit_and_empty_append_retain_nothing() {
        let mut t = Transcript::new(0);
        t.append(b"discard me");
        t.append(b"");

        assert_eq!(t.size(), 0);
        assert!(t.all_bytes().is_empty());
        assert_eq!(t.all().count(), 0);
        assert_invariants(&t);
    }

    #[test]
    fn test_repeated_appends_preserve_size_accounting_and_suffix() {
        let mut t = Transcript::new(7);
        for chunk in [b"ab".as_slice(), b"cde", b"0123456789", b"xy", b"z"] {
            t.append(chunk);
            assert_invariants(&t);
        }

        // The oversized chunk replaces prior entries with its last seven
        // bytes; later appends retain the established whole-entry eviction.
        assert_eq!(t.all_bytes(), b"xyz");
        assert_eq!(t.size(), 3);
    }

    #[test]
    fn test_tail_bytes() {
        let mut t = Transcript::new(1024);
        t.append(b"hello");
        t.append(b"world");

        let tail = t.tail_bytes(5);
        assert_eq!(tail, b"world");

        let tail = t.tail_bytes(7);
        assert_eq!(tail, b"loworld");
    }

    #[test]
    fn test_tail_lines() {
        let mut t = Transcript::new(4096);
        t.append(b"line1\nline2\nline3\nline4\nline5\n");

        // Last 2 lines
        let tail = t.tail_lines(2);
        assert_eq!(tail, b"line4\nline5\n");

        // Last 1 line
        let tail = t.tail_lines(1);
        assert_eq!(tail, b"line5\n");

        // More lines than exist — returns all
        let tail = t.tail_lines(100);
        assert_eq!(tail, b"line1\nline2\nline3\nline4\nline5\n");

        // 0 means all
        let tail = t.tail_lines(0);
        assert_eq!(tail, b"line1\nline2\nline3\nline4\nline5\n");
    }

    #[test]
    fn test_tail_lines_no_trailing_newline() {
        let mut t = Transcript::new(4096);
        t.append(b"line1\nline2\nline3");

        let tail = t.tail_lines(2);
        assert_eq!(tail, b"line2\nline3");

        let tail = t.tail_lines(1);
        assert_eq!(tail, b"line3");
    }

    #[test]
    fn test_tail_lines_across_entries() {
        let mut t = Transcript::new(4096);
        t.append(b"line1\nline2\n");
        t.append(b"line3\nline4\n");

        let tail = t.tail_lines(2);
        assert_eq!(tail, b"line3\nline4\n");
    }

    #[test]
    fn test_tail_lines_empty() {
        let t = Transcript::new(4096);
        let tail = t.tail_lines(10);
        assert!(tail.is_empty());
    }
}
