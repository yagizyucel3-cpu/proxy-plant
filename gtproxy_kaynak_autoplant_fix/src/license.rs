//! Licence check: the program only runs with a key that the seller signed.
//!
//! * Keys are checked offline against the public key built into the program
//!   (`license_pub.txt` at build time); nothing is sent anywhere.
//! * A key can expire (absolute date) and can be tied to one computer.
//! * The saved key is `license.key` next to the program.
//! * Going back in time with the PC clock does not help: the date of
//!   Growtopia's own server replies is trusted when it is later than the PC's,
//!   and the last date seen that way is remembered in `license.seen`.

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ring::signature;

use crate::license_codec::{self as codec, Payload};

/// Public key (base64url) written by `gtkeygen init`; "NONE" when not set up.
const PUBLIC_KEY: &str = include_str!(concat!(env!("OUT_DIR"), "/license_pub.txt"));
pub const KEY_FILE: &str = "license.key";
const SEEN_FILE: &str = "license.seen";
/// How far behind the last seen date the PC clock may be.
const CLOCK_SLACK: u64 = 86_400;
/// `license.seen` is only rewritten when the date moved this much.
const SEEN_STEP: u64 = 3_600;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Info {
    /// Unix seconds, `None` for a key that never expires.
    pub expires: Option<u64>,
    pub bound: bool,
    pub issued: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fail {
    NoKey,
    NoPublicKey,
    Bad,
    Expired(u64),
    WrongMachine,
    ClockBack,
    Save(String),
}

impl Fail {
    /// Message for the user.
    pub fn text(&self) -> String {
        match self {
            Fail::NoKey => "Lisans anahtarı girilmemiş. Satın aldığın anahtarı Lisans sayfasına yapıştır.".into(),
            Fail::NoPublicKey => "Bu sürümde lisans ayarı yapılmamış (satıcı: önce key_uret.bat çalıştır, sonra yeniden derle).".into(),
            Fail::Bad => "Anahtar geçersiz. Anahtarı eksiksiz, olduğu gibi yapıştır.".into(),
            Fail::Expired(t) => format!("Anahtarın süresi {} tarihinde doldu. Devam etmek için yeni anahtar al.", format_date(*t)),
            Fail::WrongMachine => "Bu anahtar başka bir bilgisayar için üretilmiş.".into(),
            Fail::ClockBack => "Bilgisayarın saati geri alınmış görünüyor. Tarih ve saati otomatik ayarla, sonra tekrar dene.".into(),
            Fail::Save(e) => format!("Anahtar kaydedilemedi: {e}"),
        }
    }
}

impl Info {
    /// "Süresiz lisans" / "12 gün kaldı (bitiş 05.01.2027)".
    pub fn summary(&self, now: u64) -> String {
        match self.expires {
            None => "Süresiz lisans".into(),
            Some(e) => {
                let left = e.saturating_sub(now);
                if left < 86_400 {
                    format!("{} saat kaldı (bitiş {})", left.div_ceil(3600).max(1), format_date(e))
                } else {
                    format!("{} gün kaldı (bitiş {})", left.div_ceil(86_400), format_date(e))
                }
            }
        }
    }
}

// ── The check ────────────────────────────────────────────────────────────────

/// Pure check of one key; everything it depends on is passed in.
fn verify(text: &str, public_key: &[u8], machine: &[u8; 8], now: u64, last_seen: u64) -> Result<Info, Fail> {
    let (payload_bytes, sig) = codec::decode_key(text).ok_or(Fail::Bad)?;
    signature::UnparsedPublicKey::new(&signature::ED25519, public_key)
        .verify(&codec::signed_message(&payload_bytes), &sig)
        .map_err(|_| Fail::Bad)?;
    let p = Payload::from_bytes(&payload_bytes).ok_or(Fail::Bad)?;
    if p.machine.is_some_and(|m| &m != machine) {
        return Err(Fail::WrongMachine);
    }
    let (expiry, issued) = (u64::from(p.expiry), u64::from(p.issued));
    if now + CLOCK_SLACK < last_seen.max(issued) {
        return Err(Fail::ClockBack);
    }
    if expiry != 0 && now >= expiry {
        return Err(Fail::Expired(expiry));
    }
    Ok(Info { expires: (expiry != 0).then_some(expiry), bound: p.machine.is_some(), issued })
}

fn public_key() -> Option<Vec<u8>> {
    codec::b64_decode(PUBLIC_KEY.trim()).filter(|k| k.len() == 32)
}

/// Checks the saved key. Cheap enough to call every few seconds.
pub fn check() -> Result<Info, Fail> {
    let key = public_key().ok_or(Fail::NoPublicKey)?;
    let text = std::fs::read_to_string(KEY_FILE).map_err(|_| Fail::NoKey)?;
    let info = verify(&text, &key, machine_tag(), now(), read_seen())?;
    remember_seen();
    Ok(info)
}

/// Checks a pasted key and, if it is good, saves it.
pub fn activate(text: &str) -> Result<Info, Fail> {
    let key = public_key().ok_or(Fail::NoPublicKey)?;
    let clean: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let info = verify(&clean, &key, machine_tag(), now(), read_seen())?;
    std::fs::write(KEY_FILE, &clean).map_err(|e| Fail::Save(e.to_string()))?;
    remember_seen();
    Ok(info)
}

// ── Time ─────────────────────────────────────────────────────────────────────

fn system_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The PC clock, or Growtopia's clock when that is later.
pub fn now() -> u64 {
    system_now().max(server_now().unwrap_or(0))
}

/// Date of a server reply and the moment we saw it.
static ANCHOR: Mutex<Option<(u64, Instant)>> = Mutex::new(None);

/// Called with the `Date` header of Growtopia's replies.
pub fn note_server_time(unix: u64) {
    if unix < 1_700_000_000 {
        return;
    }
    if let Ok(mut a) = ANCHOR.lock() {
        *a = Some((unix, Instant::now()));
    }
}

fn server_now() -> Option<u64> {
    let a = ANCHOR.lock().ok()?;
    a.map(|(unix, at)| unix + at.elapsed().as_secs())
}

fn read_seen() -> u64 {
    std::fs::read_to_string(SEEN_FILE).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0)
}

/// Remembers the server's date. The PC clock is never written here, so a wrong
/// clock can not lock the user out later.
fn remember_seen() {
    let Some(server) = server_now() else { return };
    if server > read_seen() + SEEN_STEP {
        let _ = std::fs::write(SEEN_FILE, server.to_string());
    }
}

/// `Sun, 06 Nov 1994 08:49:37 GMT` -> unix seconds.
pub fn parse_http_date(s: &str) -> Option<u64> {
    let rest = s.split_once(',')?.1;
    let mut it = rest.split_whitespace();
    let day: u64 = it.next()?.parse().ok()?;
    let name = it.next()?;
    let month = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"]
        .iter()
        .position(|m| m.eq_ignore_ascii_case(name))? as u64
        + 1;
    let year: u64 = it.next()?.parse().ok()?;
    let mut t = it.next()?.split(':');
    let (h, m, sec): (u64, u64, u64) = (t.next()?.parse().ok()?, t.next()?.parse().ok()?, t.next()?.parse().ok()?);
    if !(1..=31).contains(&day) || h > 23 || m > 59 || sec > 60 || year < 1970 {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + h * 3600 + m * 60 + sec)
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm), for years >= 1970.
fn days_from_civil(y: u64, m: u64, d: u64) -> u64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `DD.MM.YYYY`
pub fn format_date(unix: u64) -> String {
    let z = unix / 86_400 + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + u64::from(m <= 2);
    format!("{d:02}.{m:02}.{y}")
}

// ── This computer ────────────────────────────────────────────────────────────

fn machine_tag() -> &'static [u8; 8] {
    static TAG: OnceLock<[u8; 8]> = OnceLock::new();
    TAG.get_or_init(|| codec::machine_tag(&read_machine_guid()))
}

/// Code the customer sends to the seller to get a key for this computer only.
pub fn machine_code() -> String {
    codec::format_machine(machine_tag())
}

fn read_machine_guid() -> String {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let out = std::process::Command::new("reg")
            .args(["query", r"HKLM\SOFTWARE\Microsoft\Cryptography", "/v", "MachineGuid"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        if let Some(g) = out.ok().and_then(|o| parse_machine_guid(&String::from_utf8_lossy(&o.stdout))) {
            return g;
        }
    }
    for var in ["COMPUTERNAME", "HOSTNAME"] {
        match std::env::var(var) {
            Ok(v) if !v.trim().is_empty() => return v,
            _ => {}
        }
    }
    "unknown".into()
}

/// Value of the `MachineGuid` line printed by `reg query`.
#[cfg_attr(not(windows), allow(dead_code))]
fn parse_machine_guid(output: &str) -> Option<String> {
    output
        .lines()
        .find(|l| l.contains("MachineGuid"))
        .and_then(|l| l.split_whitespace().last())
        .filter(|g| g.len() >= 8 && *g != "MachineGuid")
        .map(str::to_string)
}

/// For the watchdog: how often the running proxy re-checks the key.
pub const WATCH_EVERY: Duration = Duration::from_secs(20);

#[cfg(test)]
mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    const DAY: u64 = 86_400;
    /// 2026-12-10 19:41:00 UTC
    const NOW: u64 = 1_796_931_660;

    fn keypair() -> Ed25519KeyPair {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap()
    }

    fn payload(expiry: u64, machine: Option<[u8; 8]>) -> Payload {
        Payload { expiry: expiry as u32, issued: (NOW - 10) as u32, id: [1, 2, 3, 4], machine }
    }

    fn sign(kp: &Ed25519KeyPair, p: &Payload) -> String {
        let bytes = p.to_bytes();
        codec::encode_key(&bytes, kp.sign(&codec::signed_message(&bytes)).as_ref())
    }

    const M: [u8; 8] = [9, 8, 7, 6, 5, 4, 3, 2];

    #[test]
    fn good_key_is_accepted() {
        let kp = keypair();
        let key = sign(&kp, &payload(NOW + 30 * DAY, None));
        let info = verify(&key, kp.public_key().as_ref(), &M, NOW, 0).unwrap();
        assert_eq!(info.expires, Some(NOW + 30 * DAY));
        assert!(!info.bound);
        assert!(info.summary(NOW).starts_with("30 gün kaldı"));
    }

    #[test]
    fn lifetime_key_never_expires() {
        let kp = keypair();
        let key = sign(&kp, &payload(0, None));
        for years in [0, 5, 50] {
            let info = verify(&key, kp.public_key().as_ref(), &M, NOW + years * 365 * DAY, 0).unwrap();
            assert_eq!(info.expires, None);
            assert_eq!(info.summary(NOW), "Süresiz lisans");
        }
    }

    #[test]
    fn expired_key_is_refused() {
        let kp = keypair();
        let exp = NOW + DAY;
        let key = sign(&kp, &payload(exp, None));
        assert!(verify(&key, kp.public_key().as_ref(), &M, exp - 1, 0).is_ok());
        assert_eq!(verify(&key, kp.public_key().as_ref(), &M, exp, 0), Err(Fail::Expired(exp)));
        assert_eq!(verify(&key, kp.public_key().as_ref(), &M, exp + 400 * DAY, 0), Err(Fail::Expired(exp)));
    }

    #[test]
    fn tampering_is_detected() {
        let kp = keypair();
        let key = sign(&kp, &payload(NOW + DAY, None));
        let pk = kp.public_key().as_ref().to_vec();
        // Every single character of the key matters.
        for i in codec::PREFIX.len()..key.len() {
            let mut chars: Vec<char> = key.chars().collect();
            chars[i] = if chars[i] == 'A' { 'B' } else { 'A' };
            let bad: String = chars.into_iter().collect();
            assert_eq!(verify(&bad, &pk, &M, NOW, 0), Err(Fail::Bad), "char {i}");
        }
        // A longer expiry with the old signature.
        let (payload_bytes, sig) = codec::decode_key(&key).unwrap();
        let mut p = Payload::from_bytes(&payload_bytes).unwrap();
        p.expiry = 0;
        assert_eq!(verify(&codec::encode_key(&p.to_bytes(), &sig), &pk, &M, NOW, 0), Err(Fail::Bad));
    }

    #[test]
    fn key_from_another_seller_is_refused() {
        let (mine, other) = (keypair(), keypair());
        let key = sign(&other, &payload(NOW + DAY, None));
        assert_eq!(verify(&key, mine.public_key().as_ref(), &M, NOW, 0), Err(Fail::Bad));
    }

    #[test]
    fn machine_binding() {
        let kp = keypair();
        let pk = kp.public_key().as_ref().to_vec();
        let key = sign(&kp, &payload(NOW + DAY, Some(M)));
        let info = verify(&key, &pk, &M, NOW, 0).unwrap();
        assert!(info.bound);
        assert_eq!(verify(&key, &pk, &[0; 8], NOW, 0), Err(Fail::WrongMachine));
        // A key without a machine works everywhere.
        let free = sign(&kp, &payload(NOW + DAY, None));
        assert!(verify(&free, &pk, &[0; 8], NOW, 0).is_ok());
        // The binding can not be removed by editing the flag.
        let (bytes, sig) = codec::decode_key(&key).unwrap();
        let mut edited = bytes.clone();
        edited[1] = 0;
        edited.truncate(14);
        assert_eq!(verify(&codec::encode_key(&edited, &sig), &pk, &[0; 8], NOW, 0), Err(Fail::Bad));
    }

    #[test]
    fn clock_rollback() {
        let kp = keypair();
        let pk = kp.public_key().as_ref().to_vec();
        let key = sign(&kp, &payload(NOW + 30 * DAY, None));
        // Last seen 10 days later than the PC claims: refused.
        assert_eq!(verify(&key, &pk, &M, NOW, NOW + 10 * DAY), Err(Fail::ClockBack));
        // A small difference is fine.
        assert!(verify(&key, &pk, &M, NOW, NOW + DAY / 2).is_ok());
        // Before the key even existed.
        assert_eq!(verify(&key, &pk, &M, NOW - 5 * DAY, 0), Err(Fail::ClockBack));
        assert!(verify(&key, &pk, &M, NOW - 1, 0).is_ok());
    }

    #[test]
    fn garbage_never_panics() {
        let kp = keypair();
        let pk = kp.public_key().as_ref().to_vec();
        for s in ["", " ", "abc", "GTP1-", "GTP1-AAAA", "GTP1-!!!!", "gtp1-xxxx", "\u{1F600}", &"GTP1-".repeat(30), &"A".repeat(300)] {
            assert_eq!(verify(s, &pk, &M, NOW, 0), Err(Fail::Bad), "{s:?}");
        }
        let long = format!("GTP1-{}", "A".repeat(200));
        assert_eq!(verify(&long, &pk, &M, NOW, 0), Err(Fail::Bad));
    }

    #[test]
    fn pasted_key_with_spaces_and_line_breaks() {
        let kp = keypair();
        let key = sign(&kp, &payload(NOW + DAY, None));
        let messy = format!("  {}\r\n{} \n", &key[..40], &key[40..]);
        let clean: String = messy.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(verify(&messy, kp.public_key().as_ref(), &M, NOW, 0).is_ok());
        assert_eq!(clean, key);
    }

    #[test]
    fn key_sizes() {
        let kp = keypair();
        assert_eq!(sign(&kp, &payload(0, None)).len(), 109);
        assert_eq!(sign(&kp, &payload(0, Some(M))).len(), 120);
    }

    #[test]
    fn http_dates() {
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"), Some(784_111_777));
        assert_eq!(parse_http_date("Thu, 10 Dec 2026 19:41:00 GMT"), Some(NOW));
        assert_eq!(parse_http_date("Sat, 29 Feb 2028 00:00:00 GMT"), Some(1_835_395_200));
        for bad in ["", "garbage", "Sun, 06 Foo 1994 08:49:37 GMT", "Sun, 06 Nov 1994 25:49:37 GMT", "Sun, 99 Nov 1994 08:49:37 GMT"] {
            assert_eq!(parse_http_date(bad), None, "{bad}");
        }
    }

    #[test]
    fn dates_are_formatted() {
        assert_eq!(format_date(NOW), "10.12.2026");
        assert_eq!(format_date(0), "01.01.1970");
        assert_eq!(format_date(1_835_395_200), "29.02.2028");
        for t in [0, 86_399, 951_782_400, NOW, 4_102_444_800] {
            let s = format_date(t);
            let (d, m, y): (u64, u64, u64) = (s[..2].parse().unwrap(), s[3..5].parse().unwrap(), s[6..].parse().unwrap());
            assert_eq!(days_from_civil(y, m, d) * 86_400, t / 86_400 * 86_400, "{s}");
        }
    }

    #[test]
    fn machine_guid_is_read_from_reg_output() {
        let out = "\r\nHKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Cryptography\r\n    MachineGuid    REG_SZ    4c4c4544-0042-3510-8056-b4c04f4b3332\r\n\r\n";
        assert_eq!(parse_machine_guid(out).as_deref(), Some("4c4c4544-0042-3510-8056-b4c04f4b3332"));
        assert_eq!(parse_machine_guid("ERROR: The system was unable to find the specified registry key"), None);
        assert_eq!(parse_machine_guid("    MachineGuid"), None);
    }

    #[test]
    fn machine_code_round_trip() {
        let tag = codec::machine_tag("4C4C4544-0042-3510-8056-B4C04F4B3332");
        // Case and surrounding spaces do not matter.
        assert_eq!(tag, codec::machine_tag(" 4c4c4544-0042-3510-8056-b4c04f4b3332 "));
        assert_ne!(tag, codec::machine_tag("4c4c4544-0042-3510-8056-b4c04f4b3333"));
        let text = codec::format_machine(&tag);
        assert_eq!(text.len(), 19);
        assert_eq!(codec::parse_machine(&text), Some(tag));
        assert_eq!(codec::parse_machine(&text.to_lowercase().replace('-', " ")), Some(tag));
        assert_eq!(codec::parse_machine("1234"), None);
        assert_eq!(codec::parse_machine("ZZZZ-ZZZZ-ZZZZ-ZZZZ"), None);
    }

    #[test]
    fn payload_format_is_strict() {
        let p = payload(NOW + DAY, Some(M));
        assert_eq!(Payload::from_bytes(&p.to_bytes()), Some(p.clone()));
        let mut b = p.to_bytes();
        b[0] = 2;
        assert_eq!(Payload::from_bytes(&b), None);
        let mut b = p.to_bytes();
        b[1] = 3;
        assert_eq!(Payload::from_bytes(&b), None);
        assert_eq!(Payload::from_bytes(&p.to_bytes()[..20]), None);
        let mut b = p.to_bytes();
        b.push(0);
        assert_eq!(Payload::from_bytes(&b), None);
    }

    #[test]
    fn base64_round_trip() {
        for len in 0..40usize {
            let data: Vec<u8> = (0..len as u8).map(|i| i.wrapping_mul(37).wrapping_add(11)).collect();
            let text = codec::b64_encode(&data);
            assert_eq!(codec::b64_decode(&text), Some(data), "len {len}");
        }
        assert_eq!(codec::b64_decode("A"), None);
        assert_eq!(codec::b64_decode("AB=="), None);
        assert_eq!(codec::b64_decode("AA"), Some(vec![0]));
        assert_eq!(codec::b64_decode("AB"), None, "non-zero padding bits");
        assert_eq!(codec::b64_decode("AC"), None, "non-zero padding bits");
    }
}
