//! Adaptive Bitrate (ABR) controller using AIMD over RTT spikes, dropped frames, and PLI telemetry.

use std::time::{Duration, Instant};

/// Minimum allowed video encoding bitrate (1 Mbps).
pub const VIDEO_MIN_BITRATE_BPS: u32 = 1_000_000;

/// Maximum allowed video encoding bitrate (50 Mbps).
pub const VIDEO_MAX_BITRATE_BPS: u32 = 50_000_000;

/// Tuning parameters for [`AbrController`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AbrConfig {
    pub min_bitrate_bps: u32,
    pub max_bitrate_bps: u32,
    pub initial_bitrate_bps: u32,
    pub eval_interval: Duration,
    pub decrease_factor: f32,
    pub increase_step_bps: u32,
    pub rtt_spike_threshold_ms: f32,
    pub stable_intervals_before_increase: u32,
}

impl AbrConfig {
    /// Builds balanced ABR defaults targeting `target_bitrate_bps` while keeping a usable quality floor.
    pub fn for_target(target_bitrate_bps: u32) -> Self {
        let max_bps = target_bitrate_bps.clamp(VIDEO_MIN_BITRATE_BPS, VIDEO_MAX_BITRATE_BPS);
        let min_bps = (max_bps / 5).clamp(2_000_000, 4_000_000).min(max_bps);
        Self {
            min_bitrate_bps: min_bps,
            max_bitrate_bps: max_bps,
            initial_bitrate_bps: max_bps,
            eval_interval: Duration::from_secs(1),
            decrease_factor: 0.85,
            increase_step_bps: (max_bps / 10).max(500_000),
            rtt_spike_threshold_ms: 60.0,
            stable_intervals_before_increase: 2,
        }
    }
}

/// Telemetry interval snapshot fed into [`AbrController::observe`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NetworkSample {
    pub now: Instant,
    pub rtt_ms: Option<f32>,
    pub dropped_frames_delta: u64,
    pub pli_requests_delta: u64,
    pub audio_underruns_delta: u64,
}

/// Read-only snapshot of [`AbrController`] state and adaptation counts.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct AbrStats {
    pub current_bitrate_bps: u32,
    pub baseline_rtt_ms: Option<f32>,
    pub decreases: u32,
    pub increases: u32,
}

/// Pure Additive-Increase / Multiplicative-Decrease bitrate controller.
pub struct AbrController {
    config: AbrConfig,
    current_bitrate_bps: u32,
    baseline_rtt_ms: Option<f32>,
    stable_intervals: u32,
    last_eval: Option<Instant>,
    decreases: u32,
    increases: u32,
}

impl AbrController {
    /// Creates a new [`AbrController`] with clamped configuration bounds.
    pub fn new(mut config: AbrConfig) -> Self {
        config.min_bitrate_bps = config
            .min_bitrate_bps
            .clamp(VIDEO_MIN_BITRATE_BPS, VIDEO_MAX_BITRATE_BPS);
        config.max_bitrate_bps = config
            .max_bitrate_bps
            .clamp(config.min_bitrate_bps, VIDEO_MAX_BITRATE_BPS);
        config.initial_bitrate_bps = config
            .initial_bitrate_bps
            .clamp(config.min_bitrate_bps, config.max_bitrate_bps);
        config.decrease_factor = config.decrease_factor.clamp(0.4, 0.95);
        config.stable_intervals_before_increase = config.stable_intervals_before_increase.max(1);

        Self {
            current_bitrate_bps: config.initial_bitrate_bps,
            config,
            baseline_rtt_ms: None,
            stable_intervals: 0,
            last_eval: None,
            decreases: 0,
            increases: 0,
        }
    }

    /// Evaluates network telemetry and optionally returns a new target bitrate (in bps).
    pub fn observe(&mut self, sample: NetworkSample) -> Option<u32> {
        let severe_loss = sample.dropped_frames_delta >= 5 || sample.pli_requests_delta >= 3;
        if let Some(prev_eval) = self.last_eval {
            if !severe_loss
                && sample.now.saturating_duration_since(prev_eval) < self.config.eval_interval
            {
                return None;
            }
        }
        self.last_eval = Some(sample.now);

        let rtt_spike_ms = match sample.rtt_ms {
            Some(rtt) if rtt.is_finite() && rtt >= 0.0 => match self.baseline_rtt_ms {
                Some(base) => {
                    let updated_base = if rtt < base {
                        rtt
                    } else {
                        // Slowly track baseline upward so permanent route shifts don't permanently look like spikes.
                        base + (rtt - base) * 0.03
                    };
                    self.baseline_rtt_ms = Some(updated_base);
                    (rtt - updated_base).max(0.0)
                }
                None => {
                    self.baseline_rtt_ms = Some(rtt);
                    0.0
                }
            },
            _ => 0.0,
        };

        // Audio underruns are explicitly ignored: host silence stops WASAPI loopback packets
        // legitimately and must never throttle video quality.
        let _ = sample.audio_underruns_delta;
        let congestion = sample.dropped_frames_delta >= 2
            || sample.pli_requests_delta >= 2
            || rtt_spike_ms >= self.config.rtt_spike_threshold_ms;

        let prev_bps = self.current_bitrate_bps;

        if congestion {
            self.stable_intervals = 0;
            let factor = if severe_loss {
                (self.config.decrease_factor - 0.10).max(0.5)
            } else {
                self.config.decrease_factor
            };
            let candidate = ((prev_bps as f64) * f64::from(factor)).round() as u32;
            let new_bps = candidate.clamp(self.config.min_bitrate_bps, self.config.max_bitrate_bps);
            let significant =
                prev_bps.abs_diff(new_bps) >= 200_000 || new_bps == self.config.min_bitrate_bps;
            if new_bps < prev_bps && significant {
                self.current_bitrate_bps = new_bps;
                self.decreases = self.decreases.saturating_add(1);
                return Some(new_bps);
            }
            return None;
        }

        let healthy = sample.dropped_frames_delta == 0
            && sample.pli_requests_delta == 0
            && rtt_spike_ms < (self.config.rtt_spike_threshold_ms * 0.5);

        if healthy {
            self.stable_intervals = self.stable_intervals.saturating_add(1);
            if self.stable_intervals >= self.config.stable_intervals_before_increase {
                self.stable_intervals = 0;
                let new_bps = prev_bps
                    .saturating_add(self.config.increase_step_bps)
                    .min(self.config.max_bitrate_bps);
                let significant =
                    new_bps.abs_diff(prev_bps) >= 200_000 || new_bps == self.config.max_bitrate_bps;
                if new_bps > prev_bps && significant {
                    self.current_bitrate_bps = new_bps;
                    self.increases = self.increases.saturating_add(1);
                    return Some(new_bps);
                }
            }
        } else {
            // Mild jitter zone: hold steady without oscillating.
            self.stable_intervals = 0;
        }

        None
    }

    /// Returns a snapshot of current ABR controller statistics.
    pub fn stats(&self) -> AbrStats {
        AbrStats {
            current_bitrate_bps: self.current_bitrate_bps,
            baseline_rtt_ms: self.baseline_rtt_ms,
            decreases: self.decreases,
            increases: self.increases,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loss_drives_multiplicative_decrease_to_floor() {
        let mut cfg = AbrConfig::for_target(8_000_000);
        cfg.min_bitrate_bps = 1_500_000;
        let mut abr = AbrController::new(cfg);
        let t0 = Instant::now();

        let b1 = abr
            .observe(NetworkSample {
                now: t0,
                rtt_ms: Some(12.0),
                dropped_frames_delta: 2,
                pli_requests_delta: 0,
                audio_underruns_delta: 0,
            })
            .expect("first decrease");
        assert_eq!(b1, 6_800_000);

        // Severe loss bypasses eval_interval cooldown and drops faster (0.75x).
        let b2 = abr
            .observe(NetworkSample {
                now: t0 + Duration::from_millis(200),
                rtt_ms: Some(12.0),
                dropped_frames_delta: 5,
                pli_requests_delta: 3,
                audio_underruns_delta: 0,
            })
            .expect("immediate severe decrease");
        assert!(b2 < b1);

        for i in 1..=20u64 {
            let _ = abr.observe(NetworkSample {
                now: t0 + Duration::from_secs(i),
                rtt_ms: Some(12.0),
                dropped_frames_delta: 2,
                pli_requests_delta: 2,
                audio_underruns_delta: 0,
            });
        }
        assert_eq!(abr.stats().current_bitrate_bps, 1_500_000);
    }

    #[test]
    fn rtt_spike_backs_off_and_healthy_intervals_recover() {
        let mut abr = AbrController::new(AbrConfig::for_target(4_000_000));
        let t0 = Instant::now();

        // Establish 10 ms baseline.
        assert_eq!(
            abr.observe(NetworkSample {
                now: t0,
                rtt_ms: Some(10.0),
                dropped_frames_delta: 0,
                pli_requests_delta: 0,
                audio_underruns_delta: 0,
            }),
            None
        );

        // 75 ms RTT (+65 ms spike >= 60 ms threshold) -> decrease to 3.4 Mbps.
        let decreased = abr.observe(NetworkSample {
            now: t0 + Duration::from_secs(1),
            rtt_ms: Some(75.0),
            dropped_frames_delta: 0,
            pli_requests_delta: 0,
            audio_underruns_delta: 0,
        });
        assert_eq!(decreased, Some(3_400_000));

        // 1 healthy interval is not enough yet (requires 2).
        assert_eq!(
            abr.observe(NetworkSample {
                now: t0 + Duration::from_secs(2),
                rtt_ms: Some(11.0),
                dropped_frames_delta: 0,
                pli_requests_delta: 0,
                audio_underruns_delta: 0,
            }),
            None
        );

        // 2nd healthy interval increases by +500 kbps -> 3.9 Mbps.
        let increased = abr.observe(NetworkSample {
            now: t0 + Duration::from_secs(3),
            rtt_ms: Some(11.0),
            dropped_frames_delta: 0,
            pli_requests_delta: 0,
            audio_underruns_delta: 0,
        });
        assert_eq!(increased, Some(3_900_000));
        assert_eq!(abr.stats().decreases, 1);
        assert_eq!(abr.stats().increases, 1);
    }

    #[test]
    fn mild_rtt_jitter_does_not_oscillate() {
        let mut abr = AbrController::new(AbrConfig::for_target(6_000_000));
        let t0 = Instant::now();

        let _ = abr.observe(NetworkSample {
            now: t0,
            rtt_ms: Some(15.0),
            dropped_frames_delta: 0,
            pli_requests_delta: 0,
            audio_underruns_delta: 0,
        });

        // +40 ms spike (< 60 ms backoff, >= 30 ms hold threshold) must hold steady.
        for i in 1..=5u64 {
            assert_eq!(
                abr.observe(NetworkSample {
                    now: t0 + Duration::from_secs(i),
                    rtt_ms: Some(55.0),
                    dropped_frames_delta: 0,
                    pli_requests_delta: 0,
                    audio_underruns_delta: 0,
                }),
                None
            );
        }
        assert_eq!(abr.stats().current_bitrate_bps, 6_000_000);
        assert_eq!(abr.stats().decreases, 0);
        assert_eq!(abr.stats().increases, 0);
    }

    #[test]
    fn audio_underruns_alone_do_not_drop_video_bitrate() {
        let mut abr = AbrController::new(AbrConfig::for_target(25_000_000));
        let t0 = Instant::now();

        for i in 0..=10u64 {
            assert_eq!(
                abr.observe(NetworkSample {
                    now: t0 + Duration::from_secs(i),
                    rtt_ms: Some(25.0),
                    dropped_frames_delta: 0,
                    pli_requests_delta: 0,
                    audio_underruns_delta: 5,
                }),
                None
            );
        }
        assert_eq!(abr.stats().current_bitrate_bps, 25_000_000);
        assert_eq!(abr.stats().decreases, 0);
    }

    #[test]
    fn single_transient_frame_drop_holds_steady_without_slashing_bitrate() {
        let mut abr = AbrController::new(AbrConfig::for_target(25_000_000));
        let t0 = Instant::now();

        assert_eq!(
            abr.observe(NetworkSample {
                now: t0,
                rtt_ms: Some(20.0),
                dropped_frames_delta: 1,
                pli_requests_delta: 1,
                audio_underruns_delta: 0,
            }),
            None
        );
        assert_eq!(abr.stats().current_bitrate_bps, 25_000_000);
        assert_eq!(abr.stats().decreases, 0);
    }
}
