//! Idioma da interface: inglês (padrão) ou português.
//!
//! Cada texto fica com as duas versões lado a lado no código: `tr("Share screen", "Transmitir tela")`.
//! A escolha é salva em %APPDATA%\tela\language.txt.

use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lang {
    En,
    Pt,
}

static LANG: AtomicU8 = AtomicU8::new(0); // 0 = inglês

pub fn lang() -> Lang {
    if LANG.load(Ordering::Relaxed) == 1 { Lang::Pt } else { Lang::En }
}

/// Escolhe o texto no idioma atual.
pub fn tr(en: &'static str, pt: &'static str) -> &'static str {
    match lang() {
        Lang::En => en,
        Lang::Pt => pt,
    }
}

/// Troca o idioma e salva a escolha para a próxima vez.
pub fn set_lang(lang: Lang) {
    LANG.store(if lang == Lang::Pt { 1 } else { 0 }, Ordering::Relaxed);
    crate::config::write("language.txt", if lang == Lang::Pt { "pt" } else { "en" });
}

/// Carrega o idioma salvo (inglês se nunca foi escolhido).
pub fn load() {
    let saved = crate::config::read("language.txt");
    let pt = saved.is_some_and(|s| s.trim() == "pt");
    LANG.store(if pt { 1 } else { 0 }, Ordering::Relaxed);
}
