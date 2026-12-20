//! Your AutoHotkey farm panel: finding it, reading its records and opening it.
//!
//! The panel keeps its settings in `farm_ayar.ini` next to the script. This
//! module only *reads* that file: the panel rewrites it when it closes, so
//! anything changed from here while the panel runs would be lost.

use std::path::{Path, PathBuf};

/// Hotkeys of the farm panel: (keys, what they do).
pub const HOTKEYS: &[(&str, &str)] = &[
    ("F1", "Farm'ı başlat / durdur"),
    ("F2", "Paneli kapat"),
    ("Ctrl+1 ... Ctrl+4", "1. ... 4. bloğun konumunu kaydet (fare bloğun üstündeyken)"),
    ("Ctrl+5", "Yumruk slotunu kaydet"),
    ("Ctrl+6", "Blok slotunu kaydet"),
    ("Ctrl+7", "Kontrol pikselini kaydet (bağlantı kontrolü)"),
    ("Ctrl+8", "Referans noktası ekle (karakter hareket kontrolü)"),
    ("Ctrl+9", "5. ve sonraki bloklar: seçili satırı kaydet, sonrakine geç"),
    ("Ctrl+0", "Test vuruşu"),
    ("F3 / F4", "Zoom yakınlaştır / uzaklaştır (panelden değiştirilebilir)"),
];

/// Turkish letters without the dots and tails: the game's font cannot show them.
pub fn ascii(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            'ş' => 's',
            'Ş' => 'S',
            'ğ' => 'g',
            'Ğ' => 'G',
            'ı' => 'i',
            'İ' => 'I',
            'ö' => 'o',
            'Ö' => 'O',
            'ü' => 'u',
            'Ü' => 'U',
            'ç' => 'c',
            'Ç' => 'C',
            _ => c,
        })
        .collect()
}

/// What can be seen about the panel without starting it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Info {
    /// The script file exists.
    pub exists: bool,
    /// Names of the saved records ("pepper", "chand", ...).
    pub records: Vec<String>,
    /// The record that was active when the panel was closed last.
    pub active: String,
}

#[derive(Debug, PartialEq)]
pub enum LaunchError {
    NotSet,
    Missing(String),
    Failed(String),
}

impl LaunchError {
    pub fn text(&self) -> String {
        match self {
            LaunchError::NotSet => "Farm panelinin yolu ayarlı değil. Ayarlardan Auto Farm sayfasına yaz.".into(),
            LaunchError::Missing(p) => format!("Farm paneli bulunamadı: {p}"),
            LaunchError::Failed(e) => format!("Farm paneli açılamadı: {e}"),
        }
    }
}

/// The path as typed: Windows adds quotes when a path is copied.
fn clean_path(script: &str) -> Option<PathBuf> {
    let s = script.trim().trim_matches('"').trim();
    if s.is_empty() { None } else { Some(PathBuf::from(s)) }
}

pub fn info(script: &str) -> Info {
    let Some(path) = clean_path(script) else { return Info::default() };
    let mut info = Info { exists: path.is_file(), ..Info::default() };
    if let Some(text) = path.parent().and_then(|dir| read_text(&dir.join("farm_ayar.ini"))) {
        if let Some(list) = ini_value(&text, "kayitlar", "Liste") {
            info.records = list.split('|').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect();
        }
        info.active = ini_value(&text, "kayitlar", "Aktif").unwrap_or_default();
    }
    info
}

/// Opens the script with the program Windows has for it (AutoHotkey for `.ahk`).
/// Started from the proxy, which runs as administrator, the panel gets
/// administrator rights too, so Windows does not ask again.
pub fn launch(script: &str) -> Result<(), LaunchError> {
    let path = clean_path(script).ok_or(LaunchError::NotSet)?;
    if !path.is_file() || path.to_string_lossy().contains('"') {
        return Err(LaunchError::Missing(path.display().to_string()));
    }
    let mut cmd = std::process::Command::new("cmd");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // A file name cannot hold a quote, so the quoting below cannot be escaped.
        cmd.raw_arg(format!("/C start \"\" \"{}\"", path.display()));
        cmd.creation_flags(0x0800_0000); // no console window
    }
    #[cfg(not(windows))]
    cmd.args(["/C", "start", ""]).arg(&path);
    if let Some(dir) = path.parent() {
        cmd.current_dir(dir);
    }
    cmd.spawn().map(|_| ()).map_err(|e| LaunchError::Failed(e.to_string()))
}

/// The file as text; the AutoHotkey ini can be ANSI, UTF-8 or UTF-16.
fn read_text(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        return Some(String::from_utf16_lossy(&units));
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn ini_value(text: &str, section: &str, key: &str) -> Option<String> {
    let mut inside = false;
    for line in text.lines() {
        let line = line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with(';') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            inside = name.trim().eq_ignore_ascii_case(section);
            continue;
        }
        if inside {
            if let Some((k, v)) = line.split_once('=') {
                if k.trim().eq_ignore_ascii_case(key) {
                    return Some(v.trim().to_string());
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const INI: &str = "[mod]\nArka=0\n[kayitlar]\nListe=pepper|chand|lgrid\nAktif=chand\n[kayit_chand]\nPunchCount=6\n";

    #[test]
    fn reads_values_from_the_right_section() {
        assert_eq!(ini_value(INI, "kayitlar", "Liste").as_deref(), Some("pepper|chand|lgrid"));
        assert_eq!(ini_value(INI, "KAYITLAR", "aktif").as_deref(), Some("chand"));
        assert_eq!(ini_value(INI, "mod", "Liste"), None);
        assert_eq!(ini_value(INI, "kayit_chand", "PunchCount").as_deref(), Some("6"));
    }

    #[test]
    fn utf16_ini_is_read() {
        let dir = std::env::temp_dir().join(format!("gtproxy_farm_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut bytes = vec![0xFF, 0xFE];
        for u in INI.encode_utf16() {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        std::fs::write(dir.join("farm_ayar.ini"), bytes).unwrap();
        std::fs::write(dir.join("panel.ahk"), "").unwrap();
        let info = info(&format!("\"{}\"", dir.join("panel.ahk").display()));
        assert!(info.exists);
        assert_eq!(info.records, vec!["pepper", "chand", "lgrid"]);
        assert_eq!(info.active, "chand");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn launch_errors_are_clear() {
        assert_eq!(launch("  "), Err(LaunchError::NotSet));
        assert!(matches!(launch("C:\\yok\\farm.ahk"), Err(LaunchError::Missing(_))));
        assert_eq!(info(""), Info::default());
    }

    #[test]
    fn turkish_letters_become_plain() {
        assert_eq!(ascii("Farm'ı başlat / durdur: Çıkış Öğüş İ"), "Farm'i baslat / durdur: Cikis Ogus I");
    }
}
