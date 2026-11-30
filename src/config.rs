//! Pasta de configuração do app em cada sistema:
//! - Windows: %APPDATA%\tela
//! - Linux: $XDG_CONFIG_HOME/tela (normalmente ~/.config/tela)
//! - macOS: ~/Library/Application Support/tela

use std::path::PathBuf;

pub fn dir() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        PathBuf::from(std::env::var_os("APPDATA")?)
    } else if cfg!(target_os = "macos") {
        PathBuf::from(std::env::var_os("HOME")?).join("Library").join("Application Support")
    } else {
        match std::env::var_os("XDG_CONFIG_HOME") {
            Some(dir) if !dir.is_empty() => PathBuf::from(dir),
            _ => PathBuf::from(std::env::var_os("HOME")?).join(".config"),
        }
    };
    Some(base.join("tela"))
}

/// Caminho de um arquivo de configuração.
pub fn file(name: &str) -> Option<PathBuf> {
    Some(dir()?.join(name))
}

pub fn read(name: &str) -> Option<String> {
    std::fs::read_to_string(file(name)?).ok()
}

pub fn write(name: &str, contents: &str) {
    if let Some(path) = file(name) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, contents);
    }
}
