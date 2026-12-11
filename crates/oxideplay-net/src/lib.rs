//! P2P QUIC transport layer for OxidePlay powered by `iroh`.

pub mod ticket;
pub mod transport;

pub use ticket::{
    constant_time_eq_pin, decode_ticket, encode_ticket, format_pin, generate_pin, inspect_ticket,
    parse_pin, TicketNetInfo,
};
pub use transport::{
    ApprovalCallback, ApprovalPolicy, ClientEndpoint, ClientSession, HostEndpoint, HostSession,
    IncomingDatagram, NetConfig, NetRelayMode, PeerTransport,
};

use oxideplay_proto::ProtoError;
use thiserror::Error;

/// Errors returned by P2P networking, tickets, or PIN authentication.
#[derive(Debug, Error)]
pub enum NetError {
    #[error("ticket error: {0}")]
    Ticket(String),
    #[error("PIN must be exactly 6 ASCII digits")]
    InvalidPinFormat,
    #[error("authentication rejected: {0}")]
    AuthRejected(String),
    #[error("relay configuration error: {0}")]
    Relay(String),
    #[error("transport error: {0}")]
    Transport(String),
    #[error("control stream error: {0}")]
    ControlStream(String),
    #[error("timed out waiting to {0}")]
    Timeout(&'static str),
    #[error("protocol error: {0}")]
    Proto(#[from] ProtoError),
}
