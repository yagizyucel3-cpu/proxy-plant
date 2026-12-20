//! Seller tool: makes the signing key pair and the licence keys.
//! Never give this program or `gizli_anahtar.txt` to anyone.
//!
//!   gtkeygen                          questions, one key
//!   gtkeygen init                     make gizli_anahtar.txt + license_pub.txt
//!   gtkeygen new <days|0> [--machine CODE] [--adet N]
//!   gtkeygen check <key>              what is inside a key
#[path = "../license_codec.rs"]
mod license_codec;

use std::io::{self, Write};
use std::time::{SystemTime, UNIX_EPOCH};

use license_codec as codec;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{Ed25519KeyPair, KeyPair};

const SECRET_FILE: &str = "gizli_anahtar.txt";
const PUBLIC_FILE: &str = "license_pub.txt";
const SOLD_FILE: &str = "satilan_keyler.txt";
const MAX_DAYS: u64 = 3650;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        [] => interactive(),
        ["init"] => init(),
        ["new", rest @ ..] => new_from_args(rest),
        ["check", key] => check(key),
        _ => Err("Kullanım: gtkeygen | gtkeygen init | gtkeygen new <gün|0> [--machine KOD] [--adet N] | gtkeygen check <key>".into()),
    };
    if let Err(e) = result {
        eprintln!("\nHATA: {e}");
        std::process::exit(1);
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn init() -> Result<(), String> {
    if std::path::Path::new(SECRET_FILE).exists() {
        return Err(format!("{SECRET_FILE} zaten var. Üzerine yazmıyorum: eski anahtarı kaybedersen satılan tüm key'ler çalışmaz."));
    }
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).map_err(|_| "anahtar üretilemedi")?;
    let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).map_err(|_| "anahtar okunamadı")?;
    std::fs::write(SECRET_FILE, format!("{}\n", codec::b64_encode(pkcs8.as_ref()))).map_err(|e| e.to_string())?;
    std::fs::write(PUBLIC_FILE, format!("{}\n", codec::b64_encode(pair.public_key().as_ref()))).map_err(|e| e.to_string())?;
    println!("İmza anahtarı oluşturuldu:");
    println!("  {SECRET_FILE}  -> GİZLİ. Kimseye verme, yedeğini al (USB / kendine mail). Kaybedersen satılan key'ler geçersiz olur.");
    println!("  {PUBLIC_FILE}  -> programa gömülür. Programı bundan sonra yeniden derle (yayin_hazirla.bat).");
    Ok(())
}

fn load_pair() -> Result<Ed25519KeyPair, String> {
    let text = std::fs::read_to_string(SECRET_FILE).map_err(|_| format!("{SECRET_FILE} bulunamadı. Önce `gtkeygen init`."))?;
    let bytes = codec::b64_decode(text.trim()).ok_or(format!("{SECRET_FILE} bozuk"))?;
    Ed25519KeyPair::from_pkcs8(&bytes).map_err(|_| format!("{SECRET_FILE} bozuk"))
}

fn make_key(pair: &Ed25519KeyPair, days: u64, machine: Option<[u8; 8]>) -> Result<(String, u64), String> {
    if days > MAX_DAYS {
        return Err(format!("En fazla {MAX_DAYS} gün olabilir (süresiz için 0)."));
    }
    let issued = now();
    let expiry = if days == 0 { 0 } else { issued + days * 86_400 };
    let mut id = [0u8; 4];
    SystemRandom::new().fill(&mut id).map_err(|_| "rastgele sayı alınamadı")?;
    let payload = codec::Payload { expiry: expiry as u32, issued: issued as u32, id, machine }.to_bytes();
    let sig = pair.sign(&codec::signed_message(&payload));
    Ok((codec::encode_key(&payload, sig.as_ref()), expiry))
}

fn new_from_args(rest: &[&str]) -> Result<(), String> {
    let days: u64 = rest.first().and_then(|d| d.parse().ok()).ok_or("Gün sayısı yaz (süresiz için 0).")?;
    let (mut machine, mut count) = (None, 1usize);
    let mut it = rest[1..].iter();
    while let Some(flag) = it.next() {
        match *flag {
            "--machine" => machine = Some(parse_machine(it.next().ok_or("--machine için kod yaz")?)?),
            "--adet" => count = it.next().and_then(|n| n.parse().ok()).filter(|n| (1..=500).contains(n)).ok_or("--adet 1-500 arası olmalı")?,
            other => return Err(format!("Bilinmeyen seçenek: {other}")),
        }
    }
    produce(days, machine, count)
}

fn parse_machine(text: &str) -> Result<[u8; 8], String> {
    codec::parse_machine(text).ok_or_else(|| "Makine kodu geçersiz. Örnek: 1A2B-3C4D-5E6F-7A8B".to_string())
}

fn produce(days: u64, machine: Option<[u8; 8]>, count: usize) -> Result<(), String> {
    let pair = load_pair()?;
    let mut all = String::new();
    println!();
    for _ in 0..count {
        let (key, expiry) = make_key(&pair, days, machine)?;
        let until = if expiry == 0 { "süresiz".to_string() } else { format!("bitiş {}", format_date(expiry)) };
        let who = machine.map_or("herkeste çalışır".to_string(), |m| format!("makine {}", codec::format_machine(&m)));
        println!("{key}\n   ({until}, {who})\n");
        let line = format!("{} | {} | {} | {}\n", format_date(now()), if days == 0 { "süresiz".into() } else { format!("{days} gün") }, who, key);
        let _ = std::fs::OpenOptions::new().create(true).append(true).open(SOLD_FILE).and_then(|mut f| f.write_all(line.as_bytes()));
        all.push_str(&key);
        all.push('\n');
    }
    println!("Key'ler {SOLD_FILE} dosyasına da yazıldı.");
    if count == 1 && copy_to_clipboard(all.trim()) {
        println!("Key panoya kopyalandı: müşteriye yapıştırabilirsin.");
    }
    Ok(())
}

fn check(key: &str) -> Result<(), String> {
    let public = std::fs::read_to_string(PUBLIC_FILE).map_err(|_| format!("{PUBLIC_FILE} yok"))?;
    let public = codec::b64_decode(public.trim()).ok_or("license_pub.txt bozuk")?;
    let (payload, sig) = codec::decode_key(key).ok_or("Key okunamadı")?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, &public)
        .verify(&codec::signed_message(&payload), &sig)
        .map_err(|_| "İmza GEÇERSİZ: bu key senin anahtarınla üretilmemiş")?;
    let p = codec::Payload::from_bytes(&payload).ok_or("Key içeriği bozuk")?;
    println!("İmza geçerli.");
    println!("Veriliş: {}", format_date(u64::from(p.issued)));
    println!("Bitiş:   {}", if p.expiry == 0 { "süresiz".to_string() } else { format_date(u64::from(p.expiry)) });
    println!("Makine:  {}", p.machine.map_or("bağlı değil".to_string(), |m| codec::format_machine(&m)));
    Ok(())
}

fn ask(question: &str) -> String {
    print!("{question}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    let _ = io::stdin().read_line(&mut line);
    line.trim().to_string()
}

fn interactive() -> Result<(), String> {
    println!("=== JAGI Proxy key üretici ===\n");
    if !std::path::Path::new(SECRET_FILE).exists() {
        println!("İlk kurulum: imza anahtarı oluşturuluyor...\n");
        init()?;
        println!();
    }
    let days: u64 = ask("Kaç günlük key? (örn. 1 veya 30; SÜRESİZ için 0 yaz): ")
        .parse()
        .map_err(|_| "Sayı yazmalısın (1, 30, 0...)")?;
    let machine = match ask("Müşterinin makine kodu (yoksa boş bırakıp Enter'a bas): ") {
        m if m.is_empty() => None,
        m => Some(parse_machine(&m)?),
    };
    let count: usize = match ask("Kaç adet? (Enter = 1): ") {
        n if n.is_empty() => 1,
        n => n.parse().ok().filter(|n| (1..=500).contains(n)).ok_or("1-500 arası bir sayı yaz")?,
    };
    produce(days, machine, count)
}

fn copy_to_clipboard(text: &str) -> bool {
    #[cfg(windows)]
    {
        use std::process::{Command, Stdio};
        if let Ok(mut child) = Command::new("clip").stdin(Stdio::piped()).spawn() {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            return child.wait().is_ok_and(|s| s.success());
        }
    }
    let _ = text;
    false
}

/// `DD.MM.YYYY`
fn format_date(unix: u64) -> String {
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
