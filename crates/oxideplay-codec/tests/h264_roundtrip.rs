//! Integration tests for hardware/software platform H.264 encode/decode round-trip.

use oxideplay_capture::generate_synthetic_bgra;
use oxideplay_codec::color::bgra_to_nv12;
use oxideplay_codec::{
    CodecError, Nv12Frame, PlatformH264Decoder, PlatformH264Encoder, VideoDecoder, VideoEncoder,
};
use oxideplay_proto::VideoConfig;

#[test]
fn h264_roundtrip_encode_and_decode_animated_frames() {
    let config = VideoConfig {
        width: 1280,
        height: 720,
        fps: 60,
        bitrate_bps: 8_000_000,
        keyframe_interval_frames: 30,
    };

    let mut encoder = PlatformH264Encoder::new(config).expect("init H.264 encoder");
    let mut decoder =
        PlatformH264Decoder::new(config.width, config.height, config.fps).expect("init H.264 decoder");

    let mut nv12_buf = Vec::new();
    let mut encoded_count = 0usize;
    let mut decoded_count = 0usize;
    let mut keyframe_count = 0usize;
    let mut last_luma_mae: Option<f64> = None;

    for idx in 0..30u64 {
        let bgra = generate_synthetic_bgra(config.width, config.height, idx);
        bgra_to_nv12(
            &bgra.bgra,
            bgra.width,
            bgra.height,
            bgra.stride,
            config.width,
            config.height,
            &mut nv12_buf,
        )
        .expect("bgra_to_nv12");

        let src_nv12 = Nv12Frame {
            width: config.width,
            height: config.height,
            data: nv12_buf.clone(),
        };

        let pts_100ns = (idx as i64) * (10_000_000 / i64::from(config.fps));
        if let Some(pkt) = encoder.encode(&src_nv12, pts_100ns).expect("encode frame") {
            encoded_count += 1;
            assert!(
                pkt.data.starts_with(&[0, 0, 0, 1]) || pkt.data.starts_with(&[0, 0, 1]),
                "encoded packet should start with Annex-B start code"
            );
            if pkt.is_keyframe {
                keyframe_count += 1;
            }
            if let Some(decoded) = decoder
                .decode(&pkt.data, pkt.pts_100ns)
                .expect("decode packet")
            {
                decoded_count += 1;
                assert_eq!(decoded.nv12.width, config.width);
                assert_eq!(decoded.nv12.height, config.height);

                let y_len = (config.width * config.height) as usize;
                let src_y = &src_nv12.data[..y_len];
                let dec_y = &decoded.nv12.data[..y_len];
                let sum_err: u64 = src_y
                    .iter()
                    .zip(dec_y.iter())
                    .map(|(&a, &b)| (i32::from(a) - i32::from(b)).unsigned_abs() as u64)
                    .sum();
                last_luma_mae = Some(sum_err as f64 / y_len as f64);
            }
        }
    }

    assert!(encoded_count >= 25, "encoded_count={encoded_count}");
    assert!(keyframe_count >= 1, "expected at least 1 keyframe");
    assert!(decoded_count >= 20, "decoded_count={decoded_count}");
    let mae = last_luma_mae.expect("at least one decoded frame");
    assert!(mae < 15.0, "luma MAE too high: {mae:.2}");

    // Test force_keyframe does not fail.
    encoder.force_keyframe().expect("force_keyframe");
}

#[test]
fn dynamic_bitrate_change_mid_stream() {
    let config = VideoConfig {
        width: 1280,
        height: 720,
        fps: 60,
        bitrate_bps: 8_000_000,
        keyframe_interval_frames: 60,
    };

    let mut encoder = PlatformH264Encoder::new(config).expect("init H.264 encoder");
    let mut decoder =
        PlatformH264Decoder::new(config.width, config.height, config.fps).expect("init H.264 decoder");

    let mut nv12_buf = Vec::new();
    let mut decoded_after_change = 0usize;

    for idx in 0..30u64 {
        if idx == 15 {
            encoder
                .set_bitrate(3_000_000)
                .expect("mid-stream bitrate reduction");
        }
        let bgra = generate_synthetic_bgra(config.width, config.height, idx);
        bgra_to_nv12(
            &bgra.bgra,
            bgra.width,
            bgra.height,
            bgra.stride,
            config.width,
            config.height,
            &mut nv12_buf,
        )
        .expect("bgra_to_nv12");

        let src_nv12 = Nv12Frame {
            width: config.width,
            height: config.height,
            data: nv12_buf.clone(),
        };
        let pts_100ns = (idx as i64) * (10_000_000 / i64::from(config.fps));
        if let Some(pkt) = encoder.encode(&src_nv12, pts_100ns).expect("encode frame") {
            if decoder
                .decode(&pkt.data, pkt.pts_100ns)
                .expect("decode frame")
                .is_some()
                && idx >= 15
            {
                decoded_after_change += 1;
            }
        }
    }

    assert!(
        decoded_after_change >= 10,
        "decoded_after_change={decoded_after_change}"
    );
}

#[test]
fn rejects_odd_dimensions_and_recovers_on_reinit() {
    let bad_cfg = VideoConfig {
        width: 1281,
        height: 720,
        ..Default::default()
    };
    assert!(matches!(
        PlatformH264Encoder::new(bad_cfg),
        Err(CodecError::InvalidDimensions { .. })
    ));
    assert!(matches!(
        PlatformH264Decoder::new(1280, 721, 60),
        Err(CodecError::InvalidDimensions { .. })
    ));

    // Repeated create/drop cycles must cleanly release platform codec state.
    for _ in 0..3 {
        let cfg = VideoConfig {
            width: 640,
            height: 360,
            fps: 60,
            bitrate_bps: 3_000_000,
            keyframe_interval_frames: 60,
        };
        let _enc = PlatformH264Encoder::new(cfg).expect("reinit encoder");
        let _dec = PlatformH264Decoder::new(cfg.width, cfg.height, cfg.fps).expect("reinit decoder");
    }
}
