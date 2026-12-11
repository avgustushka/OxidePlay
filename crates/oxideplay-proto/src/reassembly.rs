//! Video frame MTU fragmentation and jitter/loss-aware reassembly with PLI tracking.

use crate::{
    FrameChunkHeader, ProtoError, VideoCodec, FLAG_KEYFRAME, FRAME_CHUNK_HEADER_SIZE,
    MAX_FRAME_BYTES,
};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const MAX_INFLIGHT_FRAMES: usize = 8;
const STALE_PARTIAL_TIMEOUT: Duration = Duration::from_millis(200);
const PLI_COOLDOWN: Duration = Duration::from_millis(400);

/// Splits an encoded video frame into MTU-bounded datagrams prefixed with [`FrameChunkHeader`].
pub fn fragment_frame(
    frame_id: u32,
    pts_us: u64,
    is_keyframe: bool,
    codec: VideoCodec,
    payload: &[u8],
    max_datagram_bytes: usize,
) -> Result<Vec<Vec<u8>>, ProtoError> {
    if payload.is_empty() {
        return Err(ProtoError::EmptyPayload);
    }
    if payload.len() > MAX_FRAME_BYTES {
        return Err(ProtoError::PayloadTooLarge(payload.len()));
    }
    if max_datagram_bytes <= FRAME_CHUNK_HEADER_SIZE {
        return Err(ProtoError::MtuTooSmall(max_datagram_bytes));
    }

    let chunk_payload_cap = max_datagram_bytes - FRAME_CHUNK_HEADER_SIZE;
    let total_chunks = payload.len().div_ceil(chunk_payload_cap);
    let chunk_count = u16::try_from(total_chunks).map_err(|_| ProtoError::TooManyChunks(total_chunks))?;
    let flags = if is_keyframe { FLAG_KEYFRAME } else { 0 };

    let mut datagrams = Vec::with_capacity(total_chunks);
    for (idx, slice) in payload.chunks(chunk_payload_cap).enumerate() {
        let hdr = FrameChunkHeader {
            frame_id,
            chunk_idx: idx as u16,
            chunk_count,
            flags,
            codec,
            pts_us,
        };
        let mut pkt = Vec::with_capacity(FRAME_CHUNK_HEADER_SIZE + slice.len());
        pkt.extend_from_slice(&hdr.to_bytes());
        pkt.extend_from_slice(slice);
        datagrams.push(pkt);
    }

    Ok(datagrams)
}

/// Complete reassembled encoded video frame ready for the decoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReassembledFrame {
    pub frame_id: u32,
    pub pts_us: u64,
    pub is_keyframe: bool,
    pub codec: VideoCodec,
    pub data: Vec<u8>,
}

/// Result of feeding one datagram into [`FrameReassembler::push_datagram`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReassemblyOutcome {
    pub completed: Option<ReassembledFrame>,
    pub request_keyframe: bool,
}

/// Cumulative counters exposed by [`FrameReassembler`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReassemblyStats {
    pub completed_frames: u64,
    pub dropped_frames: u64,
    pub stale_chunks: u64,
    pub duplicate_chunks: u64,
    pub pli_requests: u64,
}

struct PartialFrame {
    pts_us: u64,
    is_keyframe: bool,
    codec: VideoCodec,
    chunk_count: u16,
    chunks: Vec<Option<Vec<u8>>>,
    received_chunks: usize,
    total_bytes: usize,
    first_seen: Instant,
}

/// Bounded in-flight frame reassembler with out-of-order assembly and rate-limited PLI recovery.
pub struct FrameReassembler {
    inflight: BTreeMap<u32, PartialFrame>,
    last_completed_frame_id: Option<u32>,
    awaiting_keyframe: bool,
    last_pli_sent: Option<Instant>,
    stats: ReassemblyStats,
}

impl Default for FrameReassembler {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameReassembler {
    /// Creates a new reassembler initially awaiting an IDR keyframe.
    pub fn new() -> Self {
        Self {
            inflight: BTreeMap::new(),
            last_completed_frame_id: None,
            awaiting_keyframe: true,
            last_pli_sent: None,
            stats: ReassemblyStats::default(),
        }
    }

    /// Returns cumulative reassembly counters.
    pub const fn stats(&self) -> ReassemblyStats {
        self.stats
    }

    /// Returns `true` if the reassembler is waiting for an IDR keyframe after startup or packet loss.
    pub const fn is_awaiting_keyframe(&self) -> bool {
        self.awaiting_keyframe
    }

    /// Ingests one incoming video datagram and returns a completed frame (if ready) and
    /// whether a keyframe request (PLI) should be sent to the host.
    pub fn push_datagram(
        &mut self,
        datagram: &[u8],
        now: Instant,
    ) -> Result<ReassemblyOutcome, ProtoError> {
        let hdr = FrameChunkHeader::from_bytes(datagram)?;
        let payload = &datagram[FRAME_CHUNK_HEADER_SIZE..];
        if payload.is_empty() {
            return Err(ProtoError::EmptyPayload);
        }

        if let Some(last_id) = self.last_completed_frame_id {
            if is_frame_older_or_equal(hdr.frame_id, last_id) {
                self.stats.stale_chunks = self.stats.stale_chunks.saturating_add(1);
                return Ok(ReassemblyOutcome {
                    completed: None,
                    request_keyframe: false,
                });
            }
        }

        if self.awaiting_keyframe && !hdr.is_keyframe() {
            // Drop orphan P-frame chunks early while waiting for an IDR so they cannot
            // evict an in-flight IDR keyframe or inflate dropped_frames for ABR.
            let request_keyframe = self.maybe_trigger_pli(now);
            return Ok(ReassemblyOutcome {
                completed: None,
                request_keyframe,
            });
        }

        let mut want_pli = false;

        // Bound in-flight map size against jitter/DoS by evicting the oldest non-keyframe first.
        if !self.inflight.contains_key(&hdr.frame_id) {
            while self.inflight.len() >= MAX_INFLIGHT_FRAMES {
                let evict_id = self
                    .inflight
                    .iter()
                    .find(|(_, p)| !p.is_keyframe)
                    .map(|(&id, _)| id)
                    .or_else(|| self.inflight.keys().next().copied());
                if let Some(oldest_id) = evict_id {
                    self.inflight.remove(&oldest_id);
                    self.stats.dropped_frames = self.stats.dropped_frames.saturating_add(1);
                    self.awaiting_keyframe = true;
                    want_pli = true;
                } else {
                    break;
                }
            }

            self.inflight.insert(
                hdr.frame_id,
                PartialFrame {
                    pts_us: hdr.pts_us,
                    is_keyframe: hdr.is_keyframe(),
                    codec: hdr.codec,
                    chunk_count: hdr.chunk_count,
                    chunks: vec![None; hdr.chunk_count as usize],
                    received_chunks: 0,
                    total_bytes: 0,
                    first_seen: now,
                },
            );
        }

        let idx = hdr.chunk_idx as usize;
        let completed_now = {
            let entry = self
                .inflight
                .get_mut(&hdr.frame_id)
                .expect("inserted above");
            if entry.chunk_count != hdr.chunk_count
                || entry.codec != hdr.codec
                || entry.is_keyframe != hdr.is_keyframe()
            {
                return Err(ProtoError::ConflictingChunkMetadata {
                    frame_id: hdr.frame_id,
                });
            }

            if entry.chunks[idx].is_some() {
                self.stats.duplicate_chunks = self.stats.duplicate_chunks.saturating_add(1);
                false
            } else {
                let new_total = entry.total_bytes.saturating_add(payload.len());
                if new_total > MAX_FRAME_BYTES {
                    self.inflight.remove(&hdr.frame_id);
                    self.stats.dropped_frames = self.stats.dropped_frames.saturating_add(1);
                    self.awaiting_keyframe = true;
                    let request_keyframe = self.maybe_trigger_pli(now);
                    return Ok(ReassemblyOutcome {
                        completed: None,
                        request_keyframe,
                    });
                }
                entry.total_bytes = new_total;
                entry.chunks[idx] = Some(payload.to_vec());
                entry.received_chunks += 1;
                entry.received_chunks == (entry.chunk_count as usize)
            }
        };

        if !completed_now {
            let request_keyframe = if want_pli {
                self.maybe_trigger_pli(now)
            } else {
                false
            };
            return Ok(ReassemblyOutcome {
                completed: None,
                request_keyframe,
            });
        }

        let partial = self
            .inflight
            .remove(&hdr.frame_id)
            .expect("completed entry must exist");

        // Never let a newer tiny P-frame evict an older in-flight IDR keyframe.
        if !partial.is_keyframe
            && self
                .inflight
                .iter()
                .any(|(&id, p)| is_frame_older(id, hdr.frame_id) && p.is_keyframe)
        {
            return Ok(ReassemblyOutcome {
                completed: None,
                request_keyframe: false,
            });
        }

        // Evict any older incomplete frames since a newer frame completed.
        let older_ids: Vec<u32> = self
            .inflight
            .keys()
            .copied()
            .filter(|&id| is_frame_older(id, hdr.frame_id))
            .collect();
        if !older_ids.is_empty() {
            for id in older_ids {
                self.inflight.remove(&id);
                self.stats.dropped_frames = self.stats.dropped_frames.saturating_add(1);
            }
            if !partial.is_keyframe {
                self.awaiting_keyframe = true;
                want_pli = true;
            }
        }

        self.last_completed_frame_id = Some(hdr.frame_id);

        if self.awaiting_keyframe && !partial.is_keyframe {
            // Suppress corrupt/orphaned P-frames until an IDR keyframe arrives.
            self.stats.dropped_frames = self.stats.dropped_frames.saturating_add(1);
            let request_keyframe = self.maybe_trigger_pli(now);
            return Ok(ReassemblyOutcome {
                completed: None,
                request_keyframe,
            });
        }

        if partial.is_keyframe {
            self.awaiting_keyframe = false;
        }

        let mut data = Vec::with_capacity(partial.total_bytes);
        for chunk in partial.chunks.into_iter().flatten() {
            data.extend_from_slice(&chunk);
        }
        self.stats.completed_frames = self.stats.completed_frames.saturating_add(1);

        let request_keyframe = if want_pli {
            self.maybe_trigger_pli(now)
        } else {
            false
        };

        Ok(ReassemblyOutcome {
            completed: Some(ReassembledFrame {
                frame_id: hdr.frame_id,
                pts_us: partial.pts_us,
                is_keyframe: partial.is_keyframe,
                codec: partial.codec,
                data,
            }),
            request_keyframe,
        })
    }

    /// Evicts incomplete frames older than [`STALE_PARTIAL_TIMEOUT`].
    ///
    /// Returns `true` if a PLI keyframe request should be sent.
    pub fn poll_timeout(&mut self, now: Instant) -> bool {
        let stale: Vec<u32> = self
            .inflight
            .iter()
            .filter_map(|(&id, p)| {
                if now.saturating_duration_since(p.first_seen) >= STALE_PARTIAL_TIMEOUT {
                    Some(id)
                } else {
                    None
                }
            })
            .collect();

        if stale.is_empty() {
            return false;
        }

        for id in stale {
            self.inflight.remove(&id);
            self.stats.dropped_frames = self.stats.dropped_frames.saturating_add(1);
        }
        self.awaiting_keyframe = true;
        self.maybe_trigger_pli(now)
    }

    fn maybe_trigger_pli(&mut self, now: Instant) -> bool {
        match self.last_pli_sent {
            Some(prev) if now.saturating_duration_since(prev) < PLI_COOLDOWN => false,
            _ => {
                self.last_pli_sent = Some(now);
                self.stats.pli_requests = self.stats.pli_requests.saturating_add(1);
                true
            }
        }
    }
}

#[inline]
fn is_frame_older(candidate: u32, reference: u32) -> bool {
    (candidate.wrapping_sub(reference) as i32) < 0
}

#[inline]
fn is_frame_older_or_equal(candidate: u32, reference: u32) -> bool {
    (candidate.wrapping_sub(reference) as i32) <= 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragment_and_reassemble_out_of_order() {
        let payload: Vec<u8> = (0..5000).map(|i| (i % 251) as u8).collect();
        let chunks = fragment_frame(1, 16_666, true, VideoCodec::H264, &payload, 1200)
            .expect("fragment frame");
        assert_eq!(chunks.len(), 5);

        let mut reassembler = FrameReassembler::new();
        let now = Instant::now();

        // Feed chunks in scrambled order: 4, 1, 3, 1 (dup), 0, 2.
        for &idx in &[4usize, 1, 3, 1, 0] {
            let res = reassembler
                .push_datagram(&chunks[idx], now)
                .expect("push chunk");
            assert!(res.completed.is_none());
        }
        let final_res = reassembler
            .push_datagram(&chunks[2], now)
            .expect("final chunk");
        let frame = final_res.completed.expect("completed frame");
        assert_eq!(frame.frame_id, 1);
        assert_eq!(frame.pts_us, 16_666);
        assert!(frame.is_keyframe);
        assert_eq!(frame.data, payload);
        assert!(!reassembler.is_awaiting_keyframe());
        assert_eq!(reassembler.stats().duplicate_chunks, 1);
    }

    #[test]
    fn packet_loss_suppresses_pframes_and_recovers_on_idr() {
        let mut reassembler = FrameReassembler::new();
        let t0 = Instant::now();

        // Frame 1: initial keyframe succeeds.
        let kf1 = fragment_frame(1, 1000, true, VideoCodec::H264, &[1u8; 3000], 1200).unwrap();
        for c in &kf1 {
            reassembler.push_datagram(c, t0).unwrap();
        }
        assert!(!reassembler.is_awaiting_keyframe());

        // Frame 2: P-frame loses chunk 0 -> only chunk 1 arrives.
        let pf2 = fragment_frame(2, 2000, false, VideoCodec::H264, &[2u8; 2000], 1200).unwrap();
        reassembler.push_datagram(&pf2[1], t0).unwrap();

        // Frame 3: P-frame arrives completely -> evicts incomplete frame 2, suppresses P-frame, triggers PLI.
        let pf3 = fragment_frame(3, 3000, false, VideoCodec::H264, &[3u8; 1000], 1200).unwrap();
        let out3 = reassembler.push_datagram(&pf3[0], t0).unwrap();
        assert!(out3.completed.is_none());
        assert!(out3.request_keyframe);
        assert!(reassembler.is_awaiting_keyframe());

        // Frame 4: another P-frame within cooldown -> suppressed, no duplicate PLI yet.
        let pf4 = fragment_frame(4, 4000, false, VideoCodec::H264, &[4u8; 1000], 1200).unwrap();
        let out4 = reassembler
            .push_datagram(&pf4[0], t0 + Duration::from_millis(50))
            .unwrap();
        assert!(out4.completed.is_none());
        assert!(!out4.request_keyframe);

        // Frame 5: IDR keyframe arrives -> recovers stream!
        let kf5 = fragment_frame(5, 5000, true, VideoCodec::H264, &[5u8; 1500], 1200).unwrap();
        let mut completed = None;
        for c in &kf5 {
            let o = reassembler
                .push_datagram(c, t0 + Duration::from_millis(60))
                .unwrap();
            if o.completed.is_some() {
                completed = o.completed;
            }
        }
        let f5 = completed.expect("recovered keyframe");
        assert_eq!(f5.frame_id, 5);
        assert!(!reassembler.is_awaiting_keyframe());
    }

    #[test]
    fn stale_timeout_evicts_and_triggers_pli() {
        let mut reassembler = FrameReassembler::new();
        let t0 = Instant::now();
        let kf = fragment_frame(10, 1000, true, VideoCodec::H264, &[9u8; 2500], 1200).unwrap();
        reassembler.push_datagram(&kf[0], t0).unwrap();

        assert!(!reassembler.poll_timeout(t0 + Duration::from_millis(100)));
        assert!(reassembler.poll_timeout(t0 + Duration::from_millis(250)));
        // Second call within 400 ms cooldown should be rate-limited.
        assert!(!reassembler.poll_timeout(t0 + Duration::from_millis(350)));
        assert_eq!(reassembler.stats().dropped_frames, 1);
        assert_eq!(reassembler.stats().pli_requests, 1);
    }

    #[test]
    fn pframe_does_not_evict_inflight_keyframe_while_awaiting_idr() {
        let mut reassembler = FrameReassembler::new();
        let t0 = Instant::now();

        // Large IDR keyframe split across several chunks; deliver first half first.
        let kf = fragment_frame(1, 1000, true, VideoCodec::H264, &[7u8; 5000], 1200).unwrap();
        assert_eq!(kf.len(), 5);
        for c in &kf[..3] {
            let out = reassembler.push_datagram(c, t0).unwrap();
            assert!(out.completed.is_none());
        }

        // Push a burst of subsequent P-frames while still awaiting the IDR.
        for fid in 2..=12u32 {
            let pf = fragment_frame(
                fid,
                u64::from(fid) * 16_666,
                false,
                VideoCodec::H264,
                &[fid as u8; 500],
                1200,
            )
            .unwrap();
            let out = reassembler
                .push_datagram(&pf[0], t0 + Duration::from_millis(u64::from(fid) * 2))
                .unwrap();
            assert!(out.completed.is_none());
        }
        assert_eq!(reassembler.stats().dropped_frames, 0);

        // Remaining chunks of IDR arrive and must assemble cleanly.
        let out4 = reassembler
            .push_datagram(&kf[3], t0 + Duration::from_millis(30))
            .unwrap();
        assert!(out4.completed.is_none());
        let out5 = reassembler
            .push_datagram(&kf[4], t0 + Duration::from_millis(31))
            .unwrap();
        let completed = out5.completed.expect("IDR must survive orphan P-frames");
        assert_eq!(completed.frame_id, 1);
        assert!(completed.is_keyframe);
        assert!(!reassembler.is_awaiting_keyframe());
        assert_eq!(reassembler.stats().dropped_frames, 0);
    }

    #[test]
    fn fragment_rejects_invalid_inputs() {
        assert_eq!(
            fragment_frame(1, 0, true, VideoCodec::H264, &[], 1200),
            Err(ProtoError::EmptyPayload)
        );
        assert_eq!(
            fragment_frame(1, 0, true, VideoCodec::H264, &[1, 2, 3], FRAME_CHUNK_HEADER_SIZE),
            Err(ProtoError::MtuTooSmall(FRAME_CHUNK_HEADER_SIZE))
        );
    }
}
