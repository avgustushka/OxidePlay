//! Stage 7 live localhost QUIC network stress tests: packet loss, PLI recovery, ABR, audio PLC, and reconnects.

use oxideplay_audio::{AudioJitterBuffer, JitterConfig, JitterPop};
use oxideplay_net::{
    ApprovalPolicy, ClientEndpoint, HostEndpoint, IncomingDatagram, NetConfig, NetRelayMode,
};
use oxideplay_proto::{
    AbrConfig, AbrController, AudioCodec, AudioConfig, AudioPacketHeader, ControlMsg,
    FrameReassembler, ImpairmentConfig, InputPermissions, NetworkSample, VideoConfig,
    AUDIO_PACKET_HEADER_SIZE,
};
use std::time::{Duration, Instant};

#[tokio::test]
async fn stress_video_loss_recovers_and_triggers_abr() {
    let cfg = NetConfig {
        relay_mode: NetRelayMode::Disabled,
    };
    let host = HostEndpoint::bind(cfg.clone()).await.expect("bind host");
    let client = ClientEndpoint::bind(cfg).await.expect("bind client");
    let ticket = host.ticket().expect("ticket");
    let pin = *b"551199";
    let video_cfg = VideoConfig {
        width: 1280,
        height: 720,
        fps: 60,
        bitrate_bps: 8_000_000,
        keyframe_interval_frames: 20,
    };

    let accept_task = tokio::spawn(async move {
        let session = host
            .accept_peer(
                pin,
                video_cfg,
                AudioConfig::disabled(),
                ApprovalPolicy::AutoAllow(InputPermissions::view_only()),
            )
            .await
            .expect("host accept");
        (host, session)
    });
    let client_session = client
        .connect(&ticket, pin, "StressVideoClient".to_string())
        .await
        .expect("client connect");
    let (host, host_session) = accept_task.await.expect("join accept");

    let host_transport = host_session.transport.clone();
    let sender_task = tokio::spawn(async move {
        for frame_id in 1..=90u32 {
            let mut keyframe = frame_id == 1 || frame_id.is_multiple_of(20);
            while let Ok(ControlMsg::KeyframeRequest) =
                tokio::time::timeout(Duration::from_millis(1), host_transport.recv_control())
                    .await
                    .unwrap_or(Err(oxideplay_net::NetError::Timeout("poll")))
            {
                keyframe = true;
            }
            let payload = vec![(frame_id & 0xff) as u8; 4200];
            host_transport
                .send_video_frame(frame_id, u64::from(frame_id) * 16_666, keyframe, &payload)
                .expect("send video");
            tokio::time::sleep(Duration::from_millis(8)).await;
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
        let _ = host_transport
            .send_control(&ControlMsg::Disconnect {
                reason: "stress done".to_string(),
            })
            .await;
    });

    let mut impairment = NetImpairmentState::new(ImpairmentConfig::loss_only(4.5, 0xCAFE_BEEF));
    let mut reassembler = FrameReassembler::new();
    let mut abr = AbrController::new(AbrConfig::for_target(video_cfg.bitrate_bps));
    let mut recovered = 0u32;
    let t0 = Instant::now();
    let mut last_drop = 0u64;
    let mut last_pli = 0u64;
    let mut sim_step = 0u64;

    loop {
        tokio::select! {
            ctrl = client_session.transport.recv_control() => {
                if matches!(ctrl, Ok(ControlMsg::Disconnect { .. }) | Err(_)) {
                    break;
                }
            }
            res = client_session.transport.recv_datagram() => {
                match res {
                    Ok(IncomingDatagram::Video(dgram)) => {
                        if impairment.drop_next() {
                            continue;
                        }
                        let outcome = reassembler
                            .push_datagram(&dgram, Instant::now())
                            .expect("push datagram");
                        if outcome.request_keyframe {
                            let _ = client_session
                                .transport
                                .send_control(&ControlMsg::KeyframeRequest)
                                .await;
                        }
                        if outcome.completed.is_some() {
                            recovered += 1;
                        }

                        let st = reassembler.stats();
                        let d_delta = st.dropped_frames.saturating_sub(last_drop);
                        let p_delta = st.pli_requests.saturating_sub(last_pli);
                        if d_delta > 0 || p_delta > 0 {
                            last_drop = st.dropped_frames;
                            last_pli = st.pli_requests;
                            sim_step += 1;
                            if let Some(new_bps) = abr.observe(NetworkSample {
                                now: t0 + Duration::from_secs(sim_step),
                                rtt_ms: Some(15.0),
                                dropped_frames_delta: d_delta,
                                pli_requests_delta: p_delta,
                                audio_underruns_delta: 0,
                            }) {
                                let _ = client_session
                                    .transport
                                    .send_control(&ControlMsg::BitrateHint(new_bps))
                                    .await;
                            }
                        }
                    }
                    Ok(IncomingDatagram::Audio(_)) => {}
                    Err(_) => break,
                }
            }
        }
    }

    let _ = sender_task.await;
    let stats = reassembler.stats();
    assert!(impairment.dropped() > 0, "expected simulated drops");
    assert!(stats.dropped_frames > 0, "expected incomplete frames dropped");
    assert!(stats.pli_requests > 0, "expected PLI keyframe requests");
    assert!(recovered >= 35, "expected clean IDR/P-frame recovery, got {recovered}");
    assert!(
        abr.stats().decreases > 0 && abr.stats().current_bitrate_bps < video_cfg.bitrate_bps,
        "expected ABR backoff under packet loss, got {:?}",
        abr.stats()
    );

    client.close().await;
    host.close().await;
}

#[tokio::test]
async fn stress_audio_10pct_loss_and_reorder_with_plc() {
    let cfg = NetConfig {
        relay_mode: NetRelayMode::Disabled,
    };
    let host = HostEndpoint::bind(cfg.clone()).await.expect("bind host");
    let client = ClientEndpoint::bind(cfg).await.expect("bind client");
    let ticket = host.ticket().expect("ticket");
    let pin = *b"884422";

    let accept_task = tokio::spawn(async move {
        let session = host
            .accept_peer(
                pin,
                VideoConfig::default(),
                AudioConfig::default(),
                ApprovalPolicy::AutoAllow(InputPermissions::view_only()),
            )
            .await
            .expect("host accept");
        (host, session)
    });
    let client_session = client
        .connect(&ticket, pin, "StressAudioClient".to_string())
        .await
        .expect("client connect");
    let (host, host_session) = accept_task.await.expect("join accept");

    let sender = tokio::spawn(async move {
        for seq in 1..=80u32 {
            let hdr = AudioPacketHeader {
                seq,
                pts_us: u64::from(seq) * 20_000,
                codec: AudioCodec::Opus,
                channels: 2,
                frame_samples: 960,
            };
            let payload = vec![(seq & 0xff) as u8; 220];
            host_session
                .transport
                .send_audio_packet(&hdr, &payload)
                .expect("send audio");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _ = host_session
            .transport
            .send_control(&ControlMsg::Disconnect {
                reason: "audio done".to_string(),
            })
            .await;
    });

    let mut imp = oxideplay_proto::NetImpairment::new(ImpairmentConfig {
        loss_percent: 10.0,
        reorder_percent: 20.0,
        seed: 0xABCD_1234,
    });
    let mut jitter = AudioJitterBuffer::new(JitterConfig::default());
    let mut delayed: Option<(u32, Vec<u8>)> = None;
    let mut play_tick = tokio::time::interval(Duration::from_millis(10));

    loop {
        tokio::select! {
            ctrl = client_session.transport.recv_control() => {
                if matches!(ctrl, Ok(ControlMsg::Disconnect { .. }) | Err(_)) {
                    break;
                }
            }
            _ = play_tick.tick() => {
                let _ = jitter.pop();
            }
            res = client_session.transport.recv_datagram() => {
                if let Ok(IncomingDatagram::Audio(dgram)) = res {
                    if imp.should_drop() {
                        continue;
                    }
                    let hdr = AudioPacketHeader::from_bytes(&dgram).expect("valid audio hdr");
                    let payload = dgram[AUDIO_PACKET_HEADER_SIZE..].to_vec();
                    if delayed.is_none() && imp.should_reorder() {
                        delayed = Some((hdr.seq, payload));
                    } else {
                        jitter.push(hdr.seq, &payload);
                        if let Some((d_seq, d_pay)) = delayed.take() {
                            jitter.push(d_seq, &d_pay);
                        }
                    }
                }
            }
        }
    }
    if let Some((d_seq, d_pay)) = delayed.take() {
        jitter.push(d_seq, &d_pay);
    }

    let _ = sender.await;

    for _ in 0..10 {
        match jitter.pop() {
            JitterPop::Packet(_) | JitterPop::Conceal | JitterPop::Silence => {}
        }
    }

    let jstats = jitter.stats();
    assert!(imp.dropped_count() > 0, "expected audio drops");
    assert!(
        jstats.packets_played >= 45,
        "expected majority of audio frames played smoothly, got {:?}",
        jstats
    );
    assert!(
        jstats.concealed_frames > 0,
        "expected Opus PLC frames triggered on gaps, got {:?}",
        jstats
    );
    assert!(jstats.current_depth <= 6);

    client.close().await;
    host.close().await;
}

#[tokio::test]
async fn stress_repeated_reconnect_cycles() {
    let cfg = NetConfig {
        relay_mode: NetRelayMode::Disabled,
    };
    let host = HostEndpoint::bind(cfg.clone()).await.expect("bind host");
    let ticket = host.ticket().expect("ticket");
    let pin = *b"773311";

    for cycle in 1..=3u32 {
        let client = ClientEndpoint::bind(cfg.clone())
            .await
            .expect("bind client");
        let (h_res, c_res) = tokio::join!(
            host.accept_peer(
                pin,
                VideoConfig::default(),
                AudioConfig::default(),
                ApprovalPolicy::AutoAllow(InputPermissions::all()),
            ),
            client.connect(&ticket, pin, format!("ReconnectClient-{cycle}"))
        );
        let h_sess = h_res.expect("host accept cycle");
        let c_sess = c_res.expect("client connect cycle");

        h_sess
            .transport
            .send_video_frame(cycle, u64::from(cycle) * 16_666, true, &[0xABu8; 512])
            .expect("send video frame");
        match c_sess
            .transport
            .recv_datagram()
            .await
            .expect("recv datagram")
        {
            IncomingDatagram::Video(pkt) => {
                let mut r = FrameReassembler::new();
                let out = r.push_datagram(&pkt, Instant::now()).expect("reassemble");
                assert!(out.completed.is_some());
            }
            IncomingDatagram::Audio(_) => panic!("expected video datagram"),
        }

        c_sess.transport.close("reconnect simulate");
        h_sess.transport.close("cycle end");
        client.close().await;
    }

    host.close().await;
}

struct NetImpairmentState(oxideplay_proto::NetImpairment);

impl NetImpairmentState {
    fn new(cfg: ImpairmentConfig) -> Self {
        Self(oxideplay_proto::NetImpairment::new(cfg))
    }

    fn drop_next(&mut self) -> bool {
        self.0.should_drop()
    }

    fn dropped(&self) -> u64 {
        self.0.dropped_count()
    }
}
