//! Adaptive sequence-ordered audio jitter buffer for unreliable QUIC datagrams.

use oxideplay_proto::MAX_AUDIO_PACKET_PAYLOAD_BYTES;
use std::collections::BTreeMap;

/// Configuration for [`AudioJitterBuffer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitterConfig {
    /// Initial pre-buffer depth in 20 ms frames (default 2 = 40 ms).
    pub initial_target_frames: usize,
    /// Upper bound on adaptive target depth after underruns (default 4 = 80 ms).
    pub max_target_frames: usize,
    /// Hard cap on queued frames before dropping oldest packets (default 6 = 120 ms).
    pub max_buffered_frames: usize,
}

impl Default for JitterConfig {
    fn default() -> Self {
        Self {
            initial_target_frames: 2,
            max_target_frames: 4,
            max_buffered_frames: 6,
        }
    }
}

/// Telemetry counters exposed by [`AudioJitterBuffer`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JitterStats {
    pub packets_received: u64,
    pub packets_played: u64,
    pub late_packets: u64,
    pub dropped_overflow: u64,
    pub concealed_frames: u64,
    pub underruns: u64,
    pub current_depth: usize,
    pub target_depth: usize,
}

/// Action returned by [`AudioJitterBuffer::pop`] for the next 20 ms playback slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JitterPop {
    /// Decode the next in-order Opus packet.
    Packet(Vec<u8>),
    /// Missing packet whose successor has already arrived: run Opus PLC.
    Conceal,
    /// Buffer is empty or re-buffering: emit silence.
    Silence,
}

/// Adaptive jitter buffer supporting out-of-order reassembly, hard latency cap,
/// PLC on packet gaps, and adaptive pre-buffering.
pub struct AudioJitterBuffer {
    config: JitterConfig,
    queue: BTreeMap<u32, Vec<u8>>,
    next_seq: Option<u32>,
    buffering: bool,
    target_depth: usize,
    clean_streak: u32,
    stats: JitterStats,
}

impl AudioJitterBuffer {
    /// Creates an empty [`AudioJitterBuffer`] with clamped configuration invariants.
    pub fn new(mut config: JitterConfig) -> Self {
        config.initial_target_frames = config.initial_target_frames.max(1);
        config.max_target_frames = config.max_target_frames.max(config.initial_target_frames);
        config.max_buffered_frames = config.max_buffered_frames.max(config.max_target_frames);

        Self {
            config,
            queue: BTreeMap::new(),
            next_seq: None,
            buffering: true,
            target_depth: config.initial_target_frames,
            clean_streak: 0,
            stats: JitterStats {
                target_depth: config.initial_target_frames,
                ..Default::default()
            },
        }
    }

    /// Enqueues an incoming encoded audio packet (`seq`, `payload`).
    pub fn push(&mut self, seq: u32, payload: &[u8]) {
        if payload.is_empty() || payload.len() > MAX_AUDIO_PACKET_PAYLOAD_BYTES {
            return;
        }
        self.stats.packets_received = self.stats.packets_received.saturating_add(1);

        let expected_seq = match self.next_seq {
            Some(expected) => {
                let delta = seq.wrapping_sub(expected) as i32;
                if delta < 0 {
                    self.stats.late_packets = self.stats.late_packets.saturating_add(1);
                    return;
                }
                if delta > 5000 {
                    // Major sequence jump / sender restart: reset buffer cleanly.
                    self.queue.clear();
                    self.buffering = true;
                    self.next_seq = Some(seq);
                    seq
                } else {
                    expected
                }
            }
            None => {
                self.next_seq = Some(seq);
                seq
            }
        };

        if self.queue.contains_key(&seq) {
            self.stats.late_packets = self.stats.late_packets.saturating_add(1);
            return;
        }
        self.queue.insert(seq, payload.to_vec());

        // Enforce hard buffer cap to keep audio latency strictly bounded.
        while self.queue.len() > self.config.max_buffered_frames {
            let ref_seq = self.next_seq.unwrap_or(expected_seq);
            if let Some(oldest_seq) = self.oldest_key(ref_seq) {
                self.queue.remove(&oldest_seq);
                self.stats.dropped_overflow = self.stats.dropped_overflow.saturating_add(1);
                self.next_seq = Some(oldest_seq.wrapping_add(1));
            } else {
                break;
            }
        }
        if let Some(expected) = self.next_seq {
            // Ensure next_seq does not point arbitrarily far behind remaining packets after overflow drops.
            if !self.queue.is_empty() {
                if let Some(oldest) = self.oldest_key(expected) {
                    if (oldest.wrapping_sub(expected) as i32) > self.config.max_buffered_frames as i32 {
                        self.next_seq = Some(oldest);
                    }
                }
            }
        }
        self.stats.current_depth = self.queue.len();
    }

    /// Pops the next playback action for the 20 ms audio clock tick.
    pub fn pop(&mut self) -> JitterPop {
        if self.buffering {
            if self.queue.len() < self.target_depth {
                self.stats.current_depth = self.queue.len();
                return JitterPop::Silence;
            }
            self.buffering = false;
        }

        let Some(expected) = self.next_seq else {
            self.buffering = true;
            self.stats.current_depth = 0;
            return JitterPop::Silence;
        };

        if let Some(pkt) = self.queue.remove(&expected) {
            self.next_seq = Some(expected.wrapping_add(1));
            self.stats.packets_played = self.stats.packets_played.saturating_add(1);
            self.clean_streak = self.clean_streak.saturating_add(1);
            if self.clean_streak >= 150 && self.target_depth > self.config.initial_target_frames {
                self.target_depth -= 1;
                self.clean_streak = 0;
                self.stats.target_depth = self.target_depth;
            }
            self.stats.current_depth = self.queue.len();
            return JitterPop::Packet(pkt);
        }

        if !self.queue.is_empty() {
            // Next expected packet is missing, but later packets exist -> trigger Opus PLC.
            self.next_seq = Some(expected.wrapping_add(1));
            self.clean_streak = 0;
            self.stats.concealed_frames = self.stats.concealed_frames.saturating_add(1);
            self.stats.current_depth = self.queue.len();
            return JitterPop::Conceal;
        }

        // Queue drained completely -> enter re-buffering and adapt target depth up slightly.
        self.buffering = true;
        self.clean_streak = 0;
        self.stats.underruns = self.stats.underruns.saturating_add(1);
        self.target_depth = (self.target_depth + 1).min(self.config.max_target_frames);
        self.stats.target_depth = self.target_depth;
        self.stats.current_depth = 0;
        JitterPop::Silence
    }

    /// Returns a snapshot of current jitter buffer statistics.
    pub fn stats(&self) -> JitterStats {
        let mut s = self.stats;
        s.current_depth = self.queue.len();
        s.target_depth = self.target_depth;
        s
    }

    fn oldest_key(&self, reference: u32) -> Option<u32> {
        self.queue
            .keys()
            .copied()
            .min_by_key(|&k| k.wrapping_sub(reference) as i32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prebuffers_reorders_and_conceals_gaps() {
        let mut jb = AudioJitterBuffer::new(JitterConfig {
            initial_target_frames: 2,
            max_target_frames: 4,
            max_buffered_frames: 6,
        });

        // Push seq 1 (still < target 2 -> Silence).
        jb.push(1, &[1]);
        assert_eq!(jb.pop(), JitterPop::Silence);

        // Push seq 3, then out-of-order seq 2 (now >= 2 -> plays 1, 2, 3 cleanly).
        jb.push(3, &[3]);
        jb.push(2, &[2]);
        assert_eq!(jb.pop(), JitterPop::Packet(vec![1]));
        assert_eq!(jb.pop(), JitterPop::Packet(vec![2]));
        assert_eq!(jb.pop(), JitterPop::Packet(vec![3]));

        // Queue empty -> underrun raises target depth from 2 to 3.
        assert_eq!(jb.pop(), JitterPop::Silence);
        assert_eq!(jb.stats().underruns, 1);
        assert_eq!(jb.stats().target_depth, 3);

        // Push seq 5, 6, 7 (skipping seq 4 -> first pop triggers PLC, then 5, 6, 7).
        jb.push(5, &[5]);
        jb.push(6, &[6]);
        jb.push(7, &[7]);
        assert_eq!(jb.pop(), JitterPop::Conceal);
        assert_eq!(jb.pop(), JitterPop::Packet(vec![5]));
        assert_eq!(jb.pop(), JitterPop::Packet(vec![6]));
        assert_eq!(jb.pop(), JitterPop::Packet(vec![7]));
        assert_eq!(jb.stats().concealed_frames, 1);
    }

    #[test]
    fn drops_late_and_overflow_packets_to_cap_latency() {
        let mut jb = AudioJitterBuffer::new(JitterConfig {
            initial_target_frames: 2,
            max_target_frames: 3,
            max_buffered_frames: 4,
        });

        for seq in 1..=6u32 {
            jb.push(seq, &[seq as u8]);
        }
        // Buffer capped at 4 frames -> seq 1 and 2 were dropped on overflow.
        let st = jb.stats();
        assert_eq!(st.current_depth, 4);
        assert_eq!(st.dropped_overflow, 2);

        // Trying to push late packet seq 1 is ignored.
        jb.push(1, &[99]);
        assert_eq!(jb.stats().late_packets, 1);

        assert_eq!(jb.pop(), JitterPop::Packet(vec![3]));
        assert_eq!(jb.pop(), JitterPop::Packet(vec![4]));
        assert_eq!(jb.pop(), JitterPop::Packet(vec![5]));
        assert_eq!(jb.pop(), JitterPop::Packet(vec![6]));
    }

    #[test]
    fn overflow_with_missing_head_advances_next_seq() {
        let mut jb = AudioJitterBuffer::new(JitterConfig {
            initial_target_frames: 2,
            max_target_frames: 3,
            max_buffered_frames: 4,
        });

        // Play seq 1, leaving next_seq == 2, then drain to re-enter buffering.
        jb.push(1, &[1]);
        jb.push(2, &[2]);
        assert_eq!(jb.pop(), JitterPop::Packet(vec![1]));
        assert_eq!(jb.pop(), JitterPop::Packet(vec![2]));
        // Now next_seq == 3. Push 4..=9 (skipping seq 3, overflowing cap 4 by 2).
        for seq in 4..=9u32 {
            jb.push(seq, &[seq as u8]);
        }
        // Oldest kept packet must be 6; next_seq must have advanced past evicted 4 & 5 so no spurious PLC occurs.
        assert_eq!(jb.stats().dropped_overflow, 2);
        assert_eq!(jb.pop(), JitterPop::Packet(vec![6]));
        assert_eq!(jb.pop(), JitterPop::Packet(vec![7]));
        assert_eq!(jb.pop(), JitterPop::Packet(vec![8]));
        assert_eq!(jb.pop(), JitterPop::Packet(vec![9]));
        assert_eq!(jb.stats().concealed_frames, 0);
    }
}
