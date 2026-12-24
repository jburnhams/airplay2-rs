//! Bounded, sequence-aware reordering for realtime UDP audio.
//!
//! Tracks an unwrapped monotonic expected sequence number, so rebasing is never
//! needed and RTP 16-bit sequence wraparound is handled seamlessly.

use std::collections::BTreeMap;

pub(crate) struct RealtimeReorderBuffer<T> {
    next_seq: Option<u64>,
    pending: BTreeMap<u64, T>,
    max_window: usize,
}

impl<T> RealtimeReorderBuffer<T> {
    pub(crate) fn new(max_window: usize) -> Self {
        Self {
            next_seq: None,
            pending: BTreeMap::new(),
            max_window,
        }
    }

    /// Insert an item and return contiguous items in sequence order.
    /// Duplicates or already-played packets are discarded.
    pub(crate) fn push(&mut self, seq: u16, item: T) -> Vec<T> {
        let mut ready = Vec::new();
        let expected = *self.next_seq.get_or_insert_with(|| u64::from(seq));
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_possible_wrap,
            reason = "RFC 3550 wrapping 16-bit sequence delta"
        )]
        let delta = seq.wrapping_sub(expected as u16) as i16;

        if delta < 0 {
            return ready;
        }

        #[allow(clippy::cast_sign_loss, reason = "Guarded by delta >= 0")]
        let abs_seq = expected + delta as u64;
        // Preserve the first copy of a received sequence number.
        self.pending.entry(abs_seq).or_insert(item);

        if self.pending.len() > self.max_window {
            if let Some(&min_seq) = self.pending.keys().next() {
                self.next_seq = Some(min_seq);
            }
        }

        let mut current = self.next_seq.unwrap_or(expected);
        while let Some(item) = self.pending.remove(&current) {
            ready.push(item);
            current += 1;
        }
        self.next_seq = Some(current);
        ready
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub(crate) fn missing_before_next(&self) -> Option<u64> {
        let expected = self.next_seq?;
        let first_pending = self.pending.keys().next()?;
        Some(first_pending.saturating_sub(expected))
    }

    /// Advance past the oldest missing sequence gap and return contiguous items.
    pub(crate) fn drain_next_gap(&mut self) -> Vec<T> {
        let mut ready = Vec::new();
        let Some(&min_seq) = self.pending.keys().next() else {
            return ready;
        };
        let mut current = min_seq;
        while let Some(item) = self.pending.remove(&current) {
            ready.push(item);
            current += 1;
        }
        self.next_seq = Some(current);
        ready
    }

    pub(crate) fn missing_ranges(&self) -> Vec<(u16, u16)> {
        let Some(expected) = self.next_seq else {
            return Vec::new();
        };
        let mut ranges = Vec::new();
        let mut start = expected;
        for sequence in self.pending.keys().copied() {
            if sequence > start {
                let count = (sequence - start).min(u64::from(u16::MAX));
                #[allow(
                    clippy::cast_possible_truncation,
                    reason = "RTP sequence and request count are 16-bit and count is bounded"
                )]
                ranges.push((start as u16, count as u16));
            }
            start = sequence.saturating_add(1);
        }
        ranges
    }

    /// Discard queued input and any expected-sequence history (e.g. PAUSE/FLUSH).
    pub(crate) fn clear(&mut self) {
        self.next_seq = None;
        self.pending.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::RealtimeReorderBuffer;

    #[test]
    fn reports_gap_at_sixteen_during_continuous_zero_based_sound() {
        let mut buffer = RealtimeReorderBuffer::new(32);
        for sequence in 0..16 {
            assert_eq!(buffer.push(sequence, sequence), vec![sequence]);
        }
        assert_eq!(buffer.push(17, 17), Vec::<u16>::new());
        assert!(!buffer.is_empty());
        assert_eq!(buffer.missing_ranges(), vec![(16, 1)]);
    }

    #[test]
    fn reorders_without_duplication_and_handles_nonzero_start() {
        let mut buffer = RealtimeReorderBuffer::new(8);
        assert_eq!(buffer.push(100, 100), vec![100]);
        assert_eq!(buffer.push(102, 102), Vec::<i32>::new());
        assert_eq!(buffer.push(102, 99), Vec::<i32>::new());
        assert_eq!(buffer.push(99, 99), Vec::<i32>::new());
        assert_eq!(buffer.push(101, 101), vec![101, 102]);
        assert_eq!(buffer.push(101, 101), Vec::<i32>::new());
        assert_eq!(buffer.push(100, 100), Vec::<i32>::new());
    }

    #[test]
    fn drains_gap_and_wraps_sequence_numbers() {
        let mut buffer = RealtimeReorderBuffer::new(8);
        assert_eq!(buffer.push(u16::MAX, 1), vec![1]);
        assert_eq!(buffer.push(1, 3), Vec::<i32>::new());
        assert_eq!(buffer.push(0, 2), vec![2, 3]);
        assert_eq!(buffer.push(2, 4), vec![4]);
        assert_eq!(buffer.push(5, 6), Vec::<i32>::new());
        assert_eq!(buffer.missing_before_next(), Some(2));
        assert_eq!(buffer.drain_next_gap(), vec![6]);
        assert!(buffer.is_empty());
    }
}
