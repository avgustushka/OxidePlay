//! Room ticket serialization and 6-digit PIN generation/verification.

use crate::NetError;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use iroh::EndpointAddr;
use rand::Rng;

const TICKET_PREFIX: &str = "oxideplay1:";
const MAX_TICKET_LEN: usize = 4096;

/// Encodes an [`EndpointAddr`] into a compact shareable room ticket (`oxideplay1:...`).
pub fn encode_ticket(addr: &EndpointAddr) -> Result<String, NetError> {
    let json = serde_json::to_vec(addr).map_err(|e| NetError::Ticket(e.to_string()))?;
    let b64 = URL_SAFE_NO_PAD.encode(json);
    let ticket = format!("{TICKET_PREFIX}{b64}");
    if ticket.len() > MAX_TICKET_LEN {
        return Err(NetError::Ticket("encoded ticket exceeds maximum length".to_string()));
    }
    Ok(ticket)
}

/// Decodes and validates a room ticket back into an [`EndpointAddr`].
pub fn decode_ticket(ticket: &str) -> Result<EndpointAddr, NetError> {
    let cleaned: String = ticket.chars().filter(|c| !c.is_whitespace()).collect();
    if cleaned.len() > MAX_TICKET_LEN {
        return Err(NetError::Ticket("ticket exceeds maximum allowed length".to_string()));
    }
    let b64 = cleaned
        .strip_prefix(TICKET_PREFIX)
        .ok_or_else(|| NetError::Ticket("missing oxideplay1: ticket prefix".to_string()))?;
    if b64.is_empty() {
        return Err(NetError::Ticket("empty ticket payload".to_string()));
    }
    let json = URL_SAFE_NO_PAD
        .decode(b64)
        .map_err(|e| NetError::Ticket(format!("invalid base64: {e}")))?;
    serde_json::from_slice(&json).map_err(|e| NetError::Ticket(format!("invalid endpoint JSON: {e}")))
}

/// Generates a random 6-digit ASCII PIN (e.g., `b"482910"`).
pub fn generate_pin() -> [u8; 6] {
    let mut rng = rand::rng();
    let code: u32 = rng.random_range(0..1_000_000);
    let formatted = format!("{code:06}");
    let mut out = [0u8; 6];
    out.copy_from_slice(formatted.as_bytes());
    out
}

/// Parses an exact 6-digit ASCII PIN string.
pub fn parse_pin(s: &str) -> Result<[u8; 6], NetError> {
    let trimmed = s.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() != 6 || !bytes.iter().all(|b| b.is_ascii_digit()) {
        return Err(NetError::InvalidPinFormat);
    }
    let mut out = [0u8; 6];
    out.copy_from_slice(bytes);
    Ok(out)
}

/// Formats a 6-digit PIN into a UTF-8 string.
pub fn format_pin(pin: &[u8; 6]) -> String {
    String::from_utf8_lossy(pin).into_owned()
}

/// Constant-time comparison for two 6-byte PIN arrays.
pub fn constant_time_eq_pin(a: &[u8; 6], b: &[u8; 6]) -> bool {
    let mut diff = 0u8;
    for i in 0..6 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_generation_parsing_and_eq() {
        let pin = generate_pin();
        let s = format_pin(&pin);
        assert_eq!(s.len(), 6);
        assert!(s.bytes().all(|b| b.is_ascii_digit()));
        assert_eq!(parse_pin(&s).unwrap(), pin);
        assert!(constant_time_eq_pin(&pin, &pin));

        let mut other = pin;
        other[5] = if other[5] == b'0' { b'1' } else { b'0' };
        assert!(!constant_time_eq_pin(&pin, &other));

        assert!(matches!(parse_pin("12345"), Err(NetError::InvalidPinFormat)));
        assert!(matches!(parse_pin("12345a"), Err(NetError::InvalidPinFormat)));
    }

    #[test]
    fn ticket_rejects_oversized_and_bad_prefix() {
        let huge = format!("{TICKET_PREFIX}{}", "A".repeat(MAX_TICKET_LEN + 1));
        assert!(matches!(decode_ticket(&huge), Err(NetError::Ticket(_))));
        assert!(matches!(decode_ticket("bad:abc"), Err(NetError::Ticket(_))));
    }

    #[test]
    fn ticket_ignores_embedded_whitespace_and_newlines() {
        let key = iroh::SecretKey::from_bytes(&[7u8; 32]).public();
        let addr = EndpointAddr::new(key);
        let raw = encode_ticket(&addr).unwrap();
        let midpoint = raw.len() / 2;
        let wrapped = format!("  {}\r\n  {}  \n", &raw[..midpoint], &raw[midpoint..]);
        let decoded = decode_ticket(&wrapped).unwrap();
        assert_eq!(decoded.id, key);
    }
}
