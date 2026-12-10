//! Integration tests for `oxideplay-net` P2P QUIC PIN handshake, approval policy, datagrams, and control/input stream.

use oxideplay_net::{
    ApprovalPolicy, ClientEndpoint, HostEndpoint, IncomingDatagram, NetConfig, NetError,
    NetRelayMode,
};
use oxideplay_proto::{
    gamepad_buttons, AudioCodec, AudioConfig, AudioPacketHeader, ControlMsg, FrameReassembler,
    GamepadState, InputEvent, InputPermissions, MouseButton, VideoConfig,
    AUDIO_PACKET_HEADER_SIZE,
};
use std::time::Instant;

#[tokio::test]
async fn p2p_localhost_pin_auth_and_video_datagrams() {
    let cfg = NetConfig {
        relay_mode: NetRelayMode::Disabled,
    };

    let host = HostEndpoint::bind(cfg.clone())
        .await
        .expect("bind host endpoint");
    let ticket = host.ticket().expect("encode host ticket");
    let expected_pin = *b"654321";
    let video_cfg = VideoConfig {
        width: 1280,
        height: 720,
        fps: 60,
        bitrate_bps: 8_000_000,
        keyframe_interval_frames: 120,
    };

    // First test: wrong PIN must be rejected cleanly.
    let wrong_client = ClientEndpoint::bind(cfg.clone())
        .await
        .expect("bind wrong client");

    let (host_res, client_res) = tokio::join!(
        host.accept_peer(
            expected_pin,
            video_cfg,
            AudioConfig::default(),
            ApprovalPolicy::AutoAllow(InputPermissions::keyboard_mouse()),
        ),
        wrong_client.connect(&ticket, *b"000000", "Intruder".to_string())
    );
    let err = client_res.err().expect("wrong PIN must fail");
    assert!(matches!(err, NetError::AuthRejected(_)), "got {err:?}");
    let host_err = host_res.err().expect("host must report auth rejection");
    assert!(matches!(host_err, NetError::AuthRejected(_)));
    wrong_client.close().await;

    // Second test: valid PIN handshake + 10 multi-chunk video frames over QUIC datagrams.
    let client = ClientEndpoint::bind(cfg).await.expect("bind valid client");
    let accept_task = tokio::spawn(async move {
        let session = host
            .accept_peer(
                expected_pin,
                video_cfg,
                AudioConfig::default(),
                ApprovalPolicy::AutoAllow(InputPermissions::keyboard_mouse()),
            )
            .await
            .expect("host accept valid client");
        (host, session)
    });

    let client_session = client
        .connect(&ticket, expected_pin, "GirlfriendLaptop".to_string())
        .await
        .expect("client connect");
    assert_eq!(client_session.video_config, video_cfg);
    assert_eq!(client_session.audio_config, AudioConfig::default());
    assert_eq!(client_session.permissions, InputPermissions::keyboard_mouse());

    let (host, host_session) = accept_task.await.expect("join accept");
    assert_eq!(host_session.client_name, "GirlfriendLaptop");
    assert_eq!(host_session.permissions, InputPermissions::keyboard_mouse());

    let mut reassembler = FrameReassembler::new();
    for frame_id in 1..=10u32 {
        let is_keyframe = frame_id == 1 || frame_id == 6;
        let payload: Vec<u8> = (0..4500)
            .map(|i| ((i + frame_id as usize) % 251) as u8)
            .collect();
        let chunks_sent = host_session
            .transport
            .send_video_frame(frame_id, u64::from(frame_id) * 16_666, is_keyframe, &payload)
            .expect("send video frame");
        assert!(chunks_sent >= 4);

        let mut completed = None;
        for _ in 0..chunks_sent {
            let IncomingDatagram::Video(dgram) = client_session
                .transport
                .recv_datagram()
                .await
                .expect("recv datagram")
            else {
                panic!("expected video datagram");
            };
            let outcome = reassembler
                .push_datagram(&dgram, Instant::now())
                .expect("reassemble");
            if outcome.completed.is_some() {
                completed = outcome.completed;
            }
        }
        let frame = completed.expect("reassembled frame");
        assert_eq!(frame.frame_id, frame_id);
        assert_eq!(frame.is_keyframe, is_keyframe);
        assert_eq!(frame.data, payload);
    }

    host_session.transport.close("done");
    client.close().await;
    host.close().await;
}

#[tokio::test]
async fn p2p_control_ping_pong_and_pli() {
    let cfg = NetConfig {
        relay_mode: NetRelayMode::Disabled,
    };

    let host = HostEndpoint::bind(cfg.clone()).await.expect("bind host");
    let client = ClientEndpoint::bind(cfg).await.expect("bind client");
    let ticket = host.ticket().expect("ticket");
    let pin = *b"112233";
    let video_cfg = VideoConfig::default();

    let accept_task = tokio::spawn(async move {
        let session = host
            .accept_peer(
                pin,
                video_cfg,
                AudioConfig::disabled(),
                ApprovalPolicy::AutoAllow(InputPermissions::view_only()),
            )
            .await
            .expect("accept");
        (host, session)
    });
    let client_session = client
        .connect(&ticket, pin, "Tester".to_string())
        .await
        .expect("connect");
    let (host, host_session) = accept_task.await.expect("join");

    client_session
        .transport
        .send_control(&ControlMsg::KeyframeRequest)
        .await
        .expect("send KeyframeRequest");
    client_session
        .transport
        .send_control(&ControlMsg::Ping(123_456))
        .await
        .expect("send Ping");

    assert_eq!(
        host_session.transport.recv_control().await.expect("recv"),
        ControlMsg::KeyframeRequest
    );
    match host_session.transport.recv_control().await.expect("recv") {
        ControlMsg::Ping(ts) => {
            assert_eq!(ts, 123_456);
            host_session
                .transport
                .send_control(&ControlMsg::Pong(ts))
                .await
                .expect("send Pong");
        }
        other => panic!("unexpected control msg: {other:?}"),
    }

    assert_eq!(
        client_session.transport.recv_control().await.expect("recv"),
        ControlMsg::Pong(123_456)
    );

    client.close().await;
    host.close().await;
}

#[tokio::test]
async fn p2p_host_manual_rejection_and_input_stream() {
    let cfg = NetConfig {
        relay_mode: NetRelayMode::Disabled,
    };

    let host = HostEndpoint::bind(cfg.clone()).await.expect("bind host");
    let ticket = host.ticket().expect("ticket");
    let pin = *b"778899";
    let video_cfg = VideoConfig::default();

    // 1. Valid PIN rejected manually by host ApprovalPolicy::Prompt.
    let rejected_client = ClientEndpoint::bind(cfg.clone()).await.expect("bind client");
    let (h_res, c_res) = tokio::join!(
        host.accept_peer(
            pin,
            video_cfg,
            AudioConfig::default(),
            ApprovalPolicy::Prompt(Box::new(|name| {
                assert_eq!(name, "UnknownGuest");
                None
            })),
        ),
        rejected_client.connect(&ticket, pin, "UnknownGuest".to_string())
    );
    assert!(matches!(h_res.err(), Some(NetError::AuthRejected(_))));
    assert!(matches!(c_res.err(), Some(NetError::AuthRejected(r)) if r == "rejected by host"));
    rejected_client.close().await;

    // 2. Host manually approves KB+Mouse; client sends real InputEvent messages over QUIC.
    let client = ClientEndpoint::bind(cfg).await.expect("bind client");
    let accept_task = tokio::spawn(async move {
        let session = host
            .accept_peer(
                pin,
                video_cfg,
                AudioConfig::default(),
                ApprovalPolicy::Prompt(Box::new(|name| {
                    assert_eq!(name, "GirlfriendPC");
                    Some(InputPermissions::keyboard_mouse())
                })),
            )
            .await
            .expect("host accept");
        (host, session)
    });

    let client_session = client
        .connect(&ticket, pin, "GirlfriendPC".to_string())
        .await
        .expect("connect");
    let (host, host_session) = accept_task.await.expect("join");

    let sent_events = [
        InputEvent::Key {
            scancode: 0x11,
            extended: false,
            pressed: true,
        },
        InputEvent::MouseMoveRelative { dx: 18, dy: -9 },
        InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        },
        InputEvent::ReleaseAll,
    ];
    for ev in sent_events {
        client_session
            .transport
            .send_control(&ControlMsg::Input(ev))
            .await
            .expect("send input event");
    }

    for expected in sent_events {
        let msg = host_session
            .transport
            .recv_control()
            .await
            .expect("recv input event");
        assert_eq!(msg, ControlMsg::Input(expected));
    }

    // Also test Stage 5 gamepad events & ABR BitrateHint over live QUIC.
    let stage5_msgs = [
        ControlMsg::Input(InputEvent::GamepadState(GamepadState {
            pad_index: 0,
            buttons: gamepad_buttons::A | gamepad_buttons::RB,
            left_trigger: 100,
            right_trigger: 255,
            thumb_lx: 15_000,
            thumb_ly: -5_000,
            thumb_rx: 0,
            thumb_ry: 0,
        })),
        ControlMsg::BitrateHint(4_500_000),
        ControlMsg::Input(InputEvent::GamepadDisconnect { pad_index: 0 }),
    ];
    for msg in &stage5_msgs {
        client_session
            .transport
            .send_control(msg)
            .await
            .expect("send stage5 control");
    }
    for expected in &stage5_msgs {
        let got = host_session
            .transport
            .recv_control()
            .await
            .expect("recv stage5 control");
        assert_eq!(&got, expected);
    }

    client.close().await;
    host.close().await;
}

#[tokio::test]
async fn p2p_audio_datagram_roundtrip() {
    let cfg = NetConfig {
        relay_mode: NetRelayMode::Disabled,
    };

    let host = HostEndpoint::bind(cfg.clone()).await.expect("bind host");
    let client = ClientEndpoint::bind(cfg).await.expect("bind client");
    let ticket = host.ticket().expect("ticket");
    let pin = *b"246810";
    let video_cfg = VideoConfig::default();
    let audio_cfg = AudioConfig::default();

    let accept_task = tokio::spawn(async move {
        let session = host
            .accept_peer(
                pin,
                video_cfg,
                audio_cfg,
                ApprovalPolicy::AutoAllow(InputPermissions::view_only()),
            )
            .await
            .expect("accept");
        (host, session)
    });
    let client_session = client
        .connect(&ticket, pin, "AudioTester".to_string())
        .await
        .expect("connect");
    assert_eq!(client_session.audio_config, audio_cfg);
    let (host, host_session) = accept_task.await.expect("join");

    let mut reassembler = FrameReassembler::new();
    let mut video_frames_ok = 0u32;
    let mut audio_packets_ok = 0u32;

    for seq in 1..=10u32 {
        // Interleave a 1-chunk video frame and an audio packet on the same QUIC connection.
        let video_payload = vec![0xAAu8; 400];
        host_session
            .transport
            .send_video_frame(seq, u64::from(seq) * 16_666, seq == 1, &video_payload)
            .expect("send interleaved video");

        let hdr = AudioPacketHeader {
            seq,
            pts_us: u64::from(seq) * 20_000,
            codec: AudioCodec::Opus,
            channels: 2,
            frame_samples: 960,
        };
        let audio_payload: Vec<u8> = (0..240).map(|i| ((i + seq as usize) & 0xff) as u8).collect();
        host_session
            .transport
            .send_audio_packet(&hdr, &audio_payload)
            .expect("send audio datagram");

        for _ in 0..2 {
            match client_session
                .transport
                .recv_datagram()
                .await
                .expect("recv interleaved datagram")
            {
                IncomingDatagram::Video(dgram) => {
                    let out = reassembler
                        .push_datagram(&dgram, Instant::now())
                        .expect("reassemble video");
                    if let Some(frame) = out.completed {
                        assert_eq!(frame.data, video_payload);
                        video_frames_ok += 1;
                    }
                }
                IncomingDatagram::Audio(dgram) => {
                    let parsed = AudioPacketHeader::from_bytes(&dgram).expect("parse audio hdr");
                    let payload = &dgram[AUDIO_PACKET_HEADER_SIZE..];
                    assert_eq!(parsed.seq, seq);
                    assert_eq!(parsed.pts_us, u64::from(seq) * 20_000);
                    assert_eq!(parsed.codec, AudioCodec::Opus);
                    assert_eq!(parsed.channels, 2);
                    assert_eq!(parsed.frame_samples, 960);
                    assert_eq!(payload, audio_payload.as_slice());
                    audio_packets_ok += 1;
                }
            }
        }
    }

    assert_eq!(video_frames_ok, 10);
    assert_eq!(audio_packets_ok, 10);

    client.close().await;
    host.close().await;
}
