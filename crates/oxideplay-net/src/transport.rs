//! `iroh` P2P QUIC transport: Host/Client endpoints, PIN handshake, datagrams, and control stream.

use crate::ticket::{
    constant_time_eq_pin, decode_ticket, encode_ticket, inspect_endpoint_addr, TicketNetInfo,
};
use crate::NetError;
use bytes::Bytes;
use iroh::endpoint::{presets, Connection, RecvStream, SendStream};
use iroh::{Endpoint, RelayMap, RelayMode, RelayUrl};
use oxideplay_proto::{
    decode_control_msg_body, encode_control_msg, fragment_frame, AudioConfig, AudioPacketHeader,
    ControlMsg, InputPermissions, ProtoError, VideoCodec, VideoConfig, AUDIO_PACKET_HEADER_SIZE,
    DGRAM_TYPE_AUDIO, DGRAM_TYPE_VIDEO, MAX_AUDIO_PACKET_PAYLOAD_BYTES, MAX_CONTROL_MSG_BYTES,
    OXIDEPLAY_ALPN, PROTOCOL_VERSION,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const APPROVAL_WAIT_TIMEOUT: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const ONLINE_WAIT_TIMEOUT: Duration = Duration::from_secs(6);

/// Relay configuration for `iroh` P2P endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum NetRelayMode {
    /// Use n0 default relay servers alongside direct NAT hole punching.
    #[default]
    Default,
    /// Use a user-specified relay server URL (e.g., closer to region).
    Custom(String),
    /// Disable relays (direct/local LAN IP connections only).
    Disabled,
}

/// Configuration for [`HostEndpoint`] and [`ClientEndpoint`].
#[derive(Debug, Clone, Default)]
pub struct NetConfig {
    pub relay_mode: NetRelayMode,
}

/// Decoded top-level QUIC datagram payload after stripping the 1-byte type tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IncomingDatagram {
    Video(Bytes),
    Audio(Bytes),
}

/// Cloneable active QUIC peer transport splitting unreliable video/audio datagrams from the reliable control stream.
#[derive(Clone)]
pub struct PeerTransport {
    conn: Connection,
    control_tx: Arc<Mutex<SendStream>>,
    control_rx: Arc<Mutex<RecvStream>>,
}

impl PeerTransport {
    /// Returns the safe maximum QUIC datagram payload size clamped to `[512, 1200]`.
    pub fn max_datagram_bytes(&self) -> usize {
        self.conn
            .max_datagram_size()
            .unwrap_or(1200)
            .clamp(512, 1200)
    }

    /// Fragments an encoded video frame and sends each chunk as an unreliable QUIC datagram.
    pub fn send_video_frame(
        &self,
        frame_id: u32,
        pts_us: u64,
        is_keyframe: bool,
        data: &[u8],
    ) -> Result<usize, NetError> {
        let mtu = self.max_datagram_bytes().saturating_sub(1);
        let chunks = fragment_frame(frame_id, pts_us, is_keyframe, VideoCodec::H264, data, mtu)?;
        let count = chunks.len();
        for chunk in chunks {
            let mut dgram = Vec::with_capacity(1 + chunk.len());
            dgram.push(DGRAM_TYPE_VIDEO);
            dgram.extend_from_slice(&chunk);
            self.conn
                .send_datagram(Bytes::from(dgram))
                .map_err(|e| NetError::Transport(e.to_string()))?;
        }
        Ok(count)
    }

    /// Fragments and sends an encoded video frame with micro-pacing on large IDR keyframes
    /// so bursting 100+ UDP datagrams does not overflow VPN/router socket queues.
    pub async fn send_video_frame_paced(
        &self,
        frame_id: u32,
        pts_us: u64,
        is_keyframe: bool,
        data: &[u8],
    ) -> Result<usize, NetError> {
        let mtu = self.max_datagram_bytes().saturating_sub(1);
        let chunks = fragment_frame(frame_id, pts_us, is_keyframe, VideoCodec::H264, data, mtu)?;
        let count = chunks.len();
        let pace_batches = count > 24;
        for (idx, chunk) in chunks.into_iter().enumerate() {
            let mut dgram = Vec::with_capacity(1 + chunk.len());
            dgram.push(DGRAM_TYPE_VIDEO);
            dgram.extend_from_slice(&chunk);
            self.conn
                .send_datagram(Bytes::from(dgram))
                .map_err(|e| NetError::Transport(e.to_string()))?;
            if pace_batches && (idx + 1) % 12 == 0 && (idx + 1) < count {
                tokio::time::sleep(Duration::from_micros(250)).await;
            }
        }
        Ok(count)
    }

    /// Sends a single encoded audio packet as an unreliable QUIC datagram.
    pub fn send_audio_packet(
        &self,
        header: &AudioPacketHeader,
        payload: &[u8],
    ) -> Result<(), NetError> {
        if payload.is_empty() {
            return Err(NetError::Proto(ProtoError::EmptyPayload));
        }
        if payload.len() > MAX_AUDIO_PACKET_PAYLOAD_BYTES {
            return Err(NetError::Proto(ProtoError::PayloadTooLarge(payload.len())));
        }
        let total_len = 1 + AUDIO_PACKET_HEADER_SIZE + payload.len();
        if total_len > self.max_datagram_bytes() {
            return Err(NetError::Proto(ProtoError::PayloadTooLarge(total_len)));
        }

        let mut dgram = Vec::with_capacity(total_len);
        dgram.push(DGRAM_TYPE_AUDIO);
        dgram.extend_from_slice(&header.to_bytes());
        dgram.extend_from_slice(payload);
        self.conn
            .send_datagram(Bytes::from(dgram))
            .map_err(|e| NetError::Transport(e.to_string()))
    }

    /// Receives and demultiplexes the next unreliable QUIC datagram (video chunk or audio packet).
    pub async fn recv_datagram(&self) -> Result<IncomingDatagram, NetError> {
        let raw = self
            .conn
            .read_datagram()
            .await
            .map_err(|e| NetError::Transport(e.to_string()))?;
        if raw.is_empty() {
            return Err(NetError::Proto(ProtoError::TruncatedHeader {
                expected: 1,
                actual: 0,
            }));
        }
        match raw[0] {
            DGRAM_TYPE_VIDEO => Ok(IncomingDatagram::Video(raw.slice(1..))),
            DGRAM_TYPE_AUDIO => Ok(IncomingDatagram::Audio(raw.slice(1..))),
            other => Err(NetError::Proto(ProtoError::InvalidTag(other))),
        }
    }

    /// Sends a length-prefixed [`ControlMsg`] over the reliable control stream.
    pub async fn send_control(&self, msg: &ControlMsg) -> Result<(), NetError> {
        let framed = encode_control_msg(msg)?;
        let mut tx = self.control_tx.lock().await;
        tx.write_all(&framed)
            .await
            .map_err(|e| NetError::ControlStream(e.to_string()))?;
        tx.flush()
            .await
            .map_err(|e| NetError::ControlStream(e.to_string()))?;
        Ok(())
    }

    /// Receives and validates the next length-prefixed [`ControlMsg`] from the reliable stream.
    pub async fn recv_control(&self) -> Result<ControlMsg, NetError> {
        let mut rx = self.control_rx.lock().await;
        let mut len_buf = [0u8; 4];
        rx.read_exact(&mut len_buf)
            .await
            .map_err(|e| NetError::ControlStream(e.to_string()))?;
        let len = u32::from_le_bytes(len_buf) as usize;
        if len == 0 || len > MAX_CONTROL_MSG_BYTES {
            return Err(NetError::ControlStream(format!(
                "invalid control message length: {len} (max {MAX_CONTROL_MSG_BYTES})"
            )));
        }
        let mut body = vec![0u8; len];
        rx.read_exact(&mut body)
            .await
            .map_err(|e| NetError::ControlStream(e.to_string()))?;
        Ok(decode_control_msg_body(&body)?)
    }

    /// Gracefully closes the underlying QUIC connection.
    pub fn close(&self, reason: &str) {
        self.conn.close(0u32.into(), reason.as_bytes());
    }
}

/// Blocking callback used by [`ApprovalPolicy::Prompt`] to approve or reject a peer.
pub type ApprovalCallback = Box<dyn FnOnce(&str) -> Option<InputPermissions> + Send>;

/// Policy controlling whether a PIN-authenticated peer is accepted and with what permissions.
pub enum ApprovalPolicy {
    /// Automatically accept any peer with a valid PIN and grant the specified permissions.
    AutoAllow(InputPermissions),
    /// Run a blocking host approval prompt receiving the client's name; `None` rejects the peer.
    Prompt(ApprovalCallback),
}

/// Active authenticated host session.
pub struct HostSession {
    pub client_name: String,
    pub permissions: InputPermissions,
    pub audio_config: AudioConfig,
    pub transport: PeerTransport,
}

/// Active authenticated client session.
pub struct ClientSession {
    pub video_config: VideoConfig,
    pub permissions: InputPermissions,
    pub audio_config: AudioConfig,
    pub transport: PeerTransport,
}

/// Host-side `iroh` P2P QUIC endpoint.
pub struct HostEndpoint {
    endpoint: Endpoint,
}

impl HostEndpoint {
    /// Binds a host endpoint accepting `OXIDEPLAY_ALPN`.
    pub async fn bind(config: NetConfig) -> Result<Self, NetError> {
        let use_relay = !matches!(config.relay_mode, NetRelayMode::Disabled);
        let endpoint = build_endpoint(config, true).await?;
        if use_relay
            && tokio::time::timeout(ONLINE_WAIT_TIMEOUT, endpoint.online())
                .await
                .is_err()
        {
            warn!("Timed out waiting for relay registration; continuing with local addresses");
        }
        info!(id = %endpoint.id(), "Bound OxidePlay HostEndpoint");
        Ok(Self { endpoint })
    }

    /// Generates a shareable `oxideplay1:...` ticket containing this endpoint's address.
    pub fn ticket(&self) -> Result<String, NetError> {
        encode_ticket(&self.endpoint.addr())
    }

    /// Inspects the addresses/relay registered on this host endpoint.
    pub fn net_info(&self) -> TicketNetInfo {
        inspect_endpoint_addr(&self.endpoint.addr())
    }

    /// Waits for an incoming client connection, verifies the protocol version + 6-digit PIN,
    /// and applies `approval` to determine granted input permissions.
    pub async fn accept_peer(
        &self,
        expected_pin: [u8; 6],
        video_config: VideoConfig,
        audio_config: AudioConfig,
        approval: ApprovalPolicy,
    ) -> Result<HostSession, NetError> {
        let incoming = self
            .endpoint
            .accept()
            .await
            .ok_or_else(|| NetError::Transport("host endpoint closed".to_string()))?;
        let conn = incoming
            .await
            .map_err(|e| NetError::Transport(e.to_string()))?;

        let (mut tx, mut rx) = tokio::time::timeout(HANDSHAKE_TIMEOUT, conn.accept_bi())
            .await
            .map_err(|_| NetError::Timeout("accept control stream"))?
            .map_err(|e| NetError::ControlStream(e.to_string()))?;

        let hello = tokio::time::timeout(HANDSHAKE_TIMEOUT, read_control_from(&mut rx))
            .await
            .map_err(|_| NetError::Timeout("read Hello handshake"))??;

        let (protocol_version, pin, client_name) = match hello {
            ControlMsg::Hello {
                protocol_version,
                pin,
                client_name,
            } => (protocol_version, pin, client_name),
            other => {
                let reason = format!("expected Hello handshake, got {other:?}");
                reject_and_close(&conn, &mut tx, reason.clone(), video_config, 1, b"bad handshake").await;
                return Err(NetError::AuthRejected(reason));
            }
        };

        if protocol_version != PROTOCOL_VERSION {
            let reason = format!(
                "unsupported protocol version {protocol_version} (expected {PROTOCOL_VERSION})"
            );
            reject_and_close(&conn, &mut tx, reason.clone(), video_config, 1, b"version mismatch").await;
            return Err(NetError::AuthRejected(reason));
        }

        if !constant_time_eq_pin(&pin, &expected_pin) {
            let reason = "invalid PIN".to_string();
            reject_and_close(&conn, &mut tx, reason.clone(), video_config, 2, b"invalid pin").await;
            return Err(NetError::AuthRejected(reason));
        }

        let permissions = match approval {
            ApprovalPolicy::AutoAllow(perms) => perms,
            ApprovalPolicy::Prompt(cb) => {
                let name_clone = client_name.clone();
                let decision = tokio::task::spawn_blocking(move || cb(&name_clone))
                    .await
                    .map_err(|e| NetError::Transport(format!("approval prompt panicked: {e}")))?;
                match decision {
                    Some(perms) => perms,
                    None => {
                        let reason = "rejected by host".to_string();
                        reject_and_close(&conn, &mut tx, reason.clone(), video_config, 3, b"host rejected")
                            .await;
                        return Err(NetError::AuthRejected(reason));
                    }
                }
            }
        };

        write_control_to(
            &mut tx,
            &ControlMsg::Welcome {
                accepted: true,
                reject_reason: String::new(),
                video: video_config,
                permissions,
                audio: audio_config,
            },
        )
        .await?;

        info!(
            client = %client_name,
            perms = permissions.short_label(),
            audio_enabled = audio_config.enabled,
            "Accepted authenticated OxidePlay client"
        );
        Ok(HostSession {
            client_name,
            permissions,
            audio_config,
            transport: PeerTransport {
                conn,
                control_tx: Arc::new(Mutex::new(tx)),
                control_rx: Arc::new(Mutex::new(rx)),
            },
        })
    }

    /// Gracefully closes the host endpoint.
    pub async fn close(self) {
        self.endpoint.close().await;
    }
}

/// Client-side `iroh` P2P QUIC endpoint.
pub struct ClientEndpoint {
    endpoint: Endpoint,
}

impl ClientEndpoint {
    /// Binds a client endpoint.
    pub async fn bind(config: NetConfig) -> Result<Self, NetError> {
        let use_relay = !matches!(config.relay_mode, NetRelayMode::Disabled);
        let endpoint = build_endpoint(config, false).await?;
        if use_relay {
            let _ = tokio::time::timeout(ONLINE_WAIT_TIMEOUT, endpoint.online()).await;
        }
        debug!(id = %endpoint.id(), "Bound OxidePlay ClientEndpoint");
        Ok(Self { endpoint })
    }

    /// Binds a client endpoint tuned for the target room ticket: skips waiting on public relays
    /// when `NetRelayMode::Default` is active and the ticket advertises direct IPs without a relay.
    pub async fn bind_for_ticket(config: NetConfig, ticket: &str) -> Result<Self, NetError> {
        let addr = decode_ticket(ticket)?;
        let ticket_info = inspect_endpoint_addr(&addr);
        let effective_cfg = if matches!(config.relay_mode, NetRelayMode::Default)
            && ticket_info.relay_url.is_none()
        {
            info!("Ticket has direct IPs only (no relay); skipping public relay registration wait");
            NetConfig {
                relay_mode: NetRelayMode::Disabled,
            }
        } else {
            config
        };
        Self::bind(effective_cfg).await
    }

    /// Connects to a host using its room ticket and 6-digit PIN.
    pub async fn connect(
        &self,
        ticket: &str,
        pin: [u8; 6],
        client_name: String,
    ) -> Result<ClientSession, NetError> {
        let addr = decode_ticket(ticket)?;
        let conn = tokio::time::timeout(CONNECT_TIMEOUT, self.endpoint.connect(addr, OXIDEPLAY_ALPN))
            .await
            .map_err(|_| {
                NetError::Timeout(
                    "QUIC connect (15с): хост недоступен — если Relay заблокирован провайдером, используйте общую сеть Radmin VPN / LAN и проверьте Брандмауэр Windows",
                )
            })?
            .map_err(|e| NetError::Transport(e.to_string()))?;

        let (mut tx, mut rx) = tokio::time::timeout(HANDSHAKE_TIMEOUT, conn.open_bi())
            .await
            .map_err(|_| NetError::Timeout("open control stream"))?
            .map_err(|e| NetError::ControlStream(e.to_string()))?;

        write_control_to(
            &mut tx,
            &ControlMsg::Hello {
                protocol_version: PROTOCOL_VERSION,
                pin,
                client_name,
            },
        )
        .await?;

        let welcome = tokio::time::timeout(APPROVAL_WAIT_TIMEOUT, read_control_from(&mut rx))
            .await
            .map_err(|_| NetError::Timeout("waiting for host approval (60s)"))??;

        match welcome {
            ControlMsg::Welcome {
                accepted: true,
                video,
                permissions,
                audio,
                ..
            } => {
                info!(
                    width = video.width,
                    height = video.height,
                    fps = video.fps,
                    perms = permissions.short_label(),
                    audio_enabled = audio.enabled,
                    "Connected to OxidePlay host"
                );
                Ok(ClientSession {
                    video_config: video,
                    permissions,
                    audio_config: audio,
                    transport: PeerTransport {
                        conn,
                        control_tx: Arc::new(Mutex::new(tx)),
                        control_rx: Arc::new(Mutex::new(rx)),
                    },
                })
            }
            ControlMsg::Welcome {
                accepted: false,
                reject_reason,
                ..
            } => {
                conn.close(2u32.into(), b"rejected");
                Err(NetError::AuthRejected(reject_reason))
            }
            other => {
                conn.close(1u32.into(), b"unexpected welcome");
                Err(NetError::AuthRejected(format!(
                    "expected Welcome message, got {other:?}"
                )))
            }
        }
    }

    /// Gracefully closes the client endpoint.
    pub async fn close(self) {
        self.endpoint.close().await;
    }
}

async fn build_endpoint(config: NetConfig, accept_alpn: bool) -> Result<Endpoint, NetError> {
    let relay_mode = match config.relay_mode {
        NetRelayMode::Default => RelayMode::Default,
        NetRelayMode::Disabled => RelayMode::Disabled,
        NetRelayMode::Custom(url) => {
            let parsed: RelayUrl = url
                .parse()
                .map_err(|e| NetError::Relay(format!("invalid relay URL '{url}': {e}")))?;
            RelayMode::Custom(RelayMap::from_iter([parsed]))
        }
    };

    let mut builder = if matches!(relay_mode, RelayMode::Disabled) {
        Endpoint::builder(presets::Minimal)
    } else {
        Endpoint::builder(presets::N0)
    }
    .relay_mode(relay_mode);

    if accept_alpn {
        builder = builder.alpns(vec![OXIDEPLAY_ALPN.to_vec()]);
    }

    builder
        .bind()
        .await
        .map_err(|e| NetError::Transport(e.to_string()))
}

async fn reject_and_close(
    conn: &Connection,
    tx: &mut SendStream,
    reason: String,
    video: VideoConfig,
    code: u32,
    close_reason: &[u8],
) {
    let _ = write_control_to(
        tx,
        &ControlMsg::Welcome {
            accepted: false,
            reject_reason: reason,
            video,
            permissions: InputPermissions::view_only(),
            audio: AudioConfig::disabled(),
        },
    )
    .await;
    let _ = tx.finish();
    // Give the peer a short window to read Welcome before forcing QUIC CONNECTION_CLOSE.
    let _ = tokio::time::timeout(Duration::from_millis(250), conn.closed()).await;
    conn.close(code.into(), close_reason);
}

async fn write_control_to(tx: &mut SendStream, msg: &ControlMsg) -> Result<(), NetError> {
    let framed = encode_control_msg(msg)?;
    tx.write_all(&framed)
        .await
        .map_err(|e| NetError::ControlStream(e.to_string()))?;
    tx.flush()
        .await
        .map_err(|e| NetError::ControlStream(e.to_string()))?;
    Ok(())
}

async fn read_control_from(rx: &mut RecvStream) -> Result<ControlMsg, NetError> {
    let mut len_buf = [0u8; 4];
    rx.read_exact(&mut len_buf)
        .await
        .map_err(|e| NetError::ControlStream(e.to_string()))?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_CONTROL_MSG_BYTES {
        return Err(NetError::ControlStream(format!(
            "invalid control message length: {len} (max {MAX_CONTROL_MSG_BYTES})"
        )));
    }
    let mut body = vec![0u8; len];
    rx.read_exact(&mut body)
        .await
        .map_err(|e| NetError::ControlStream(e.to_string()))?;
    Ok(decode_control_msg_body(&body)?)
}
