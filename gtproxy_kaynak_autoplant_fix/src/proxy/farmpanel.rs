//! `/farm`: opens your AutoHotkey farm panel and lists its hotkeys.
//!
//! The path of the panel is set in the window (Auto Farm page) and stored in
//! `config.toml`. Game text uses plain letters: the game's font has no
//! Turkish dots and tails.

use super::commands::{say, warn};
use super::dialog::{Dialog, DialogReturn};
use super::interceptor::Interceptor;
use super::tools;
use crate::farm;

/// Geiger Counter, the icon of the farm panel (used when the item list has no match).
const ICON_FALLBACK: u32 = 2204;

/// `config.toml` is read again, so a path saved in the window works at once.
fn script(ic: &Interceptor) -> String {
    crate::config::Config::load_or_create().map(|c| c.farm.script).unwrap_or_else(|_| ic.cfg.farm.script.clone())
}

pub fn farm(ic: &mut Interceptor, args: &[&str]) {
    match args {
        [] => window(ic),
        ["open"] | ["ac"] => open(ic),
        ["help"] | ["yardim"] | ["keys"] | ["kisayol"] => keys(ic),
        _ => warn(ic, format!("Usage: {0}farm, {0}farm open, {0}farm help", ic.cfg.command.prefix)),
    }
}

fn open(ic: &mut Interceptor) {
    match farm::launch(&script(ic)) {
        Ok(()) => say(ic, "Farm paneli aciliyor. Oyun penceresine gecip F1 ile baslat."),
        Err(e) => warn(ic, farm::ascii(&e.text())),
    }
}

fn keys(ic: &mut Interceptor) {
    say(ic, "Farm paneli kisayollari:");
    for (keys, what) in farm::HOTKEYS {
        say(ic, format!("`w{keys}`` = {}", farm::ascii(what)));
    }
}

fn window(ic: &mut Interceptor) {
    let path = script(ic);
    let info = farm::info(&path);
    let status = if path.trim().is_empty() {
        "yol ayarli degil (pencere > Auto Farm)"
    } else if info.exists {
        "hazir"
    } else {
        "dosya bulunamadi"
    };
    let icon = ic.items.find("Geiger Counter").unwrap_or(ICON_FALLBACK);
    let mut d = Dialog::new("farm").title("Auto Farm", icon).field("Panel", status);
    if !info.records.is_empty() {
        d = d.field("Kayitlar", &farm::ascii(&info.records.join(", ")));
    }
    if !info.active.is_empty() {
        d = d.field("Son kayit", &farm::ascii(&info.active));
    }
    d = d.spacer().button("open", "Farm panelini ac").spacer().heading("Kisayollar (farm panelinde)");
    for (keys, what) in farm::HOTKEYS {
        d = d.small(&format!("`w{keys}`` = {}", farm::ascii(what)));
    }
    tools::show(ic, d, "Kapat", "");
}

pub fn on_dialog(ic: &mut Interceptor, ret: &DialogReturn) -> bool {
    if ret.name != "farm" {
        return false;
    }
    if ret.button == Some("open") {
        open(ic);
    }
    true
}
