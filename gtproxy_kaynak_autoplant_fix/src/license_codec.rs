//! Licence key format, shared by the program and the key generator.
//!
//! A key is `GTP1-` + base64url(payload || signature). The signature is an
//! Ed25519 signature over `b"GTP1" || payload`, made with the seller's secret
//! key; the program only contains the public half, so it can check keys but
//! never make them.
//!
//! Payload (big endian):
//!   0      version (1)
//!   1      flags (bit 0: bound to one machine)
//!   2..6   expiry, unix seconds (0 = never expires)
//!   6..10  issued at, unix seconds
//!   10..14 random key id
//!   14..22 machine tag (only when bound)
#![allow(dead_code)]

use ring::digest;

pub const PREFIX: &str = "GTP1-";
pub const CONTEXT: &[u8] = b"GTP1";
pub const SIG_LEN: usize = 64;
pub const VERSION: u8 = 1;
pub const FLAG_BOUND: u8 = 1;
const BASE_LEN: usize = 14;
const BOUND_LEN: usize = BASE_LEN + 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Payload {
    /// Unix seconds; 0 means the key never expires.
    pub expiry: u32,
    pub issued: u32,
    pub id: [u8; 4],
    pub machine: Option<[u8; 8]>,
}

impl Payload {
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut v = vec![VERSION, if self.machine.is_some() { FLAG_BOUND } else { 0 }];
        v.extend(self.expiry.to_be_bytes());
        v.extend(self.issued.to_be_bytes());
        v.extend(self.id);
        if let Some(m) = self.machine {
            v.extend(m);
        }
        v
    }

    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        if b.len() < BASE_LEN || b[0] != VERSION || b[1] & !FLAG_BOUND != 0 {
            return None;
        }
        let bound = b[1] & FLAG_BOUND != 0;
        if b.len() != if bound { BOUND_LEN } else { BASE_LEN } {
            return None;
        }
        Some(Self {
            expiry: u32::from_be_bytes(b[2..6].try_into().ok()?),
            issued: u32::from_be_bytes(b[6..10].try_into().ok()?),
            id: b[10..14].try_into().ok()?,
            machine: if bound { Some(b[14..22].try_into().ok()?) } else { None },
        })
    }
}

/// What the signature covers.
pub fn signed_message(payload: &[u8]) -> Vec<u8> {
    let mut m = CONTEXT.to_vec();
    m.extend_from_slice(payload);
    m
}

pub fn encode_key(payload: &[u8], signature: &[u8]) -> String {
    let mut raw = payload.to_vec();
    raw.extend_from_slice(signature);
    format!("{PREFIX}{}", b64_encode(&raw))
}

/// Splits a pasted key into (payload, signature). Whitespace anywhere is ignored.
pub fn decode_key(text: &str) -> Option<(Vec<u8>, Vec<u8>)> {
    let clean: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let raw = b64_decode(clean.strip_prefix(PREFIX)?)?;
    if raw.len() < BASE_LEN + SIG_LEN {
        return None;
    }
    let (payload, sig) = raw.split_at(raw.len() - SIG_LEN);
    Some((payload.to_vec(), sig.to_vec()))
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// base64url without padding.
pub fn b64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity((data.len() * 4).div_ceil(3));
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(B64[(n >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(B64[n as usize & 63] as char);
        }
    }
    out
}

pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        acc = acc << 6 | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    // A leftover of 6 bits means an impossible length; leftover bits must be zero.
    if bits >= 6 || acc != 0 { None } else { Some(out) }
}

/// The 8 byte tag of a machine id (Windows' MachineGuid).
pub fn machine_tag(guid: &str) -> [u8; 8] {
    let d = digest::digest(&digest::SHA256, format!("gtproxy-machine-v1:{}", guid.trim().to_lowercase()).as_bytes());
    d.as_ref()[..8].try_into().unwrap()
}

/// `XXXX-XXXX-XXXX-XXXX`
pub fn format_machine(tag: &[u8; 8]) -> String {
    let hex: String = tag.iter().map(|b| format!("{b:02X}")).collect();
    hex.as_bytes().chunks(4).map(|c| std::str::from_utf8(c).unwrap()).collect::<Vec<_>>().join("-")
}

/// Accepts the code with or without dashes / spaces, in any case.
pub fn parse_machine(text: &str) -> Option<[u8; 8]> {
    let hex: String = text.chars().filter(|c| !c.is_whitespace() && *c != '-').collect();
    if hex.len() != 16 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 8];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}
