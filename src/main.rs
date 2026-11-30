//! tela — compartilhamento de tela P2P, criptografado e autenticado.
//!
//! Cada execução gera um par de chaves novo; o "ID" é a chave pública.
//! Quem transmite mantém uma lista de IDs autorizados; a conexão só fecha
//! com a chave exata, então não existe senha pra vazar nem código pra conferir.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")] // sem console no Windows (release)

mod audio;
mod config;
#[cfg(windows)]
mod dxgi;
mod encoder;
#[cfg(target_os = "linux")]
mod ffmpeg_encoder;
mod i18n;
#[cfg(windows)]
mod mf;
mod net;
#[cfg(target_os = "linux")]
mod pipewire_capture;
#[cfg(windows)]
mod proc_audio;
#[cfg(target_os = "linux")]
mod pulse_audio;
mod ui;
mod video;
#[cfg(windows)]
mod wgc;
#[cfg(target_os = "linux")]
mod x11_capture;

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, Color32, FontId, RichText, Rounding, Sense, Stroke, Vec2};
use iroh::{Endpoint, NodeId};

use audio::AudioSource;
use net::ShareState;
use ui::theme::*;
use ui::{avatar, card, pill, segmented, side_label, Button, Icon, Size, Variant};
use i18n::{tr, Lang};
use video::ScreenInfo;

fn main() -> eframe::Result<()> {
    i18n::load(); // idioma salvo (inglês na primeira vez)
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("tela")
            .with_inner_size([1180.0, 760.0])
            .with_min_inner_size([860.0, 540.0])
            .with_icon(Arc::new(app_icon())),
        ..Default::default()
    };
    eframe::run_native("tela", options, Box::new(|cc| Ok(Box::new(App::new(cc)))))
}

/// Ícone da janela, desenhado aqui mesmo: quadrado arredondado azul com um "t" branco
/// (o mesmo logo da barra lateral).
fn app_icon() -> egui::IconData {
    const S: usize = 64;
    let mut rgba = vec![0u8; S * S * 4];
    let inside_rounded = |x: f32, y: f32| {
        let r = 15.0;
        let cx = x.clamp(r, S as f32 - r);
        let cy = y.clamp(r, S as f32 - r);
        (x - cx).powi(2) + (y - cy).powi(2) <= r * r
    };
    let in_t = |x: usize, y: usize| {
        (28..37).contains(&x) && (12..50).contains(&y) // haste
            || (19..46).contains(&x) && (22..30).contains(&y) // travessa
            || (28..45).contains(&x) && (44..51).contains(&y) // pé
    };
    for y in 0..S {
        for x in 0..S {
            let i = (y * S + x) * 4;
            if inside_rounded(x as f32 + 0.5, y as f32 + 0.5) {
                let c = if in_t(x, y) { [255, 255, 255] } else { [88, 130, 255] };
                rgba[i..i + 4].copy_from_slice(&[c[0], c[1], c[2], 255]);
            }
        }
    }
    egui::IconData { rgba, width: S as u32, height: S as u32 }
}

// ───────────────────────────── eventos ─────────────────────────────

/// Mensagens da rede para a interface.
pub enum Event {
    Ready(Endpoint),
    Fatal(String),
    Status(String),
    /// IDs completos de quem está assistindo agora.
    Viewers(Vec<String>),
    /// Frame decodificado, já no formato da textura.
    Frame(egui::ColorImage),
    Ended(Option<String>),
    Screens(Result<Vec<ScreenInfo>, String>),
    /// Janelas abertas que dá para compartilhar sozinhas.
    Windows(Result<Vec<video::WindowInfo>, String>),
    /// Programas para o filtro de chat de voz.
    Processes(Vec<ProcRow>),
    /// Wayland: apps tocando som (para o som "só deste app").
    AudioApps(Vec<String>),
    /// Tipo de conexão com quem transmite, e a latência em ms.
    Link(LinkKind, Option<u128>),
    /// Codificador em uso e bitrate atual (quem transmite).
    ShareStats(net::ShareStats),
    /// Estatísticas de quem assiste.
    WatchStats(net::WatchStats),
}

#[derive(Clone, Copy, PartialEq)]
pub enum LinkKind {
    Direct,
    Mixed,
    Relay,
    Unknown,
}

/// Envia eventos para a interface e pede para ela redesenhar.
#[derive(Clone)]
pub struct Notifier {
    tx: Sender<Event>,
    ctx: egui::Context,
}

impl Notifier {
    pub fn emit(&self, event: Event) {
        let _ = self.tx.send(event);
        self.ctx.request_repaint();
    }
    pub fn status(&self, text: impl Into<String>) {
        self.emit(Event::Status(text.into()));
    }
}

/// "abcd1234…wxyz": curto o bastante para reconhecer, sem ocupar a tela toda.
fn short(id: &str) -> String {
    if id.len() <= 14 {
        return id.to_string();
    }
    format!("{}…{}", &id[..8], &id[id.len() - 4..])
}

fn clipboard_text() -> Option<String> {
    arboard::Clipboard::new().ok()?.get_text().ok()
}

// ───────────────────────────── estado ─────────────────────────────

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Share,
    Watch,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Idle,
    Sharing,
    Watching,
}

const THUMB: Vec2 = egui::vec2(208.0, 117.0);

/// Janela de um app, para o modo "compartilhar app".
struct WinTile {
    id: u32,
    pid: u32,
    app: String,
    title: String,
    thumb: Option<egui::TextureHandle>,
}

/// Linha do filtro de chat de voz.
pub struct ProcRow {
    name: String,
    /// Tem sessão de áudio agora.
    audio: bool,
}

struct Screen {
    id: u32,
    width: u32,
    height: u32,
    primary: bool,
    thumb: Option<egui::TextureHandle>,
}

struct App {
    rt: tokio::runtime::Runtime,
    notifier: Notifier,
    events: Receiver<Event>,
    endpoint: Option<Endpoint>,
    my_id: String,
    status: String,
    status_error: bool,
    copied_at: Option<Instant>,
    tab: Tab,
    mode: Mode,
    session: Option<tokio::task::JoinHandle<()>>,

    // transmitir
    allowed: Vec<NodeId>,
    add_input: String,
    add_error: Option<String>,
    audio_source: AudioSource,
    share_state: Arc<ShareState>,
    viewers: HashSet<String>,
    screens: Vec<Screen>,
    screens_loading: bool,
    screens_error: Option<String>,
    selected_screen: Option<u32>,
    /// Compartilhar um app (true) ou a tela inteira (false).
    share_app: bool,
    windows: Vec<WinTile>,
    windows_loading: bool,
    /// Janela escolhida: (id, pid).
    selected_window: Option<(u32, u32)>,
    /// Filtro de chat de voz: janela aberta, programas listados e busca.
    filter_open: bool,
    processes: Vec<ProcRow>,
    processes_loading: bool,
    filter_search: String,
    /// Wayland, modo app: apps tocando som e o escolhido (None = todos, com o filtro).
    audio_apps: Vec<String>,
    audio_app_choice: Option<String>,
    share_stats: Option<net::ShareStats>,
    watch_stats: Option<net::WatchStats>,
    /// Painel de estatísticas aberto (nos dois lados).
    stats_open: bool,
    /// Qualidade escolhida: índice em video::RESOLUTIONS e fps.
    res_choice: u32,
    fps_choice: u32,

    // assistir
    peer_input: String,
    volume: Arc<AtomicU32>,
    volume_ui: f32,
    muted: bool,
    texture: Option<egui::TextureHandle>,
    fullscreen: bool,
    frame_times: VecDeque<Instant>,
    link: Option<(LinkKind, Option<u128>)>,
    /// Espectador: mostrar em tamanho real (1 pixel da transmissão = 1 pixel da tela).
    actual_size: bool,
}

impl App {
    fn new(cc: &eframe::CreationContext) -> Self {
        ui::apply_theme(&cc.egui_ctx);

        let rt = tokio::runtime::Runtime::new().expect("falha ao iniciar o runtime tokio");
        let (tx, events) = mpsc::channel();
        let notifier = Notifier {
            tx,
            ctx: cc.egui_ctx.clone(),
        };

        // Gera a identidade em segundo plano para a janela abrir na hora.
        let n = notifier.clone();
        rt.spawn(async move {
            match net::make_endpoint().await {
                Ok(endpoint) => n.emit(Event::Ready(endpoint)),
                Err(e) => n.emit(Event::Fatal(format!("{}{e:#}", tr("Network error: ", "Erro ao iniciar a rede: ")))),
            }
        });

        let mut app = Self {
            rt,
            notifier,
            events,
            endpoint: None,
            my_id: String::new(),
            status: tr("Connecting to the network...", "Conectando à rede...").into(),
            status_error: false,
            copied_at: None,
            tab: Tab::Share,
            mode: Mode::Idle,
            session: None,
            allowed: Vec::new(),
            add_input: String::new(),
            add_error: None,
            audio_source: AudioSource::default_choice(),
            share_state: Arc::new(ShareState::default()),
            viewers: HashSet::new(),
            screens: Vec::new(),
            screens_loading: false,
            screens_error: None,
            selected_screen: None,
            share_app: false,
            windows: Vec::new(),
            windows_loading: false,
            selected_window: None,
            filter_open: false,
            processes: Vec::new(),
            processes_loading: false,
            filter_search: String::new(),
            audio_apps: Vec::new(),
            audio_app_choice: None,
            share_stats: None,
            watch_stats: None,
            stats_open: false,
            res_choice: 1, // 1080p
            fps_choice: 30,
            peer_input: String::new(),
            volume: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            volume_ui: 1.0,
            muted: false,
            texture: None,
            fullscreen: false,
            frame_times: VecDeque::new(),
            link: None,
            actual_size: false,
        };
        *app.share_state.audio_filter.lock().unwrap() = audio::load_filter();
        // No Wayland a tela é escolhida no diálogo do sistema: não há miniaturas para carregar
        // (e tentar capturar abriria um diálogo para cada uma).
        if video::wayland() {
            app.screens_loading = false;
        }
        app
    }

    fn load_windows(&mut self) {
        self.windows_loading = true;
        let n = self.notifier.clone();
        self.rt.spawn_blocking(move || {
            n.emit(Event::Windows(video::list_windows().map_err(|e| format!("{e:#}"))));
        });
    }

    /// Lista os programas para o filtro de chat de voz (os que têm som ou janela).
    fn load_processes(&mut self) {
        self.processes_loading = true;
        let n = self.notifier.clone();
        self.rt.spawn_blocking(move || {
            // Janelas abertas (no Wayland não dá para listar: fica só quem toca som).
            let window_pids: HashSet<u32> = if video::wayland() {
                HashSet::new()
            } else {
                xcap::Window::all().unwrap_or_default().iter().filter_map(|w| w.pid().ok()).collect()
            };
            #[cfg(windows)]
            let entries = proc_audio::list_processes(&window_pids);
            #[cfg(target_os = "linux")]
            let entries = pulse_audio::list_processes(&window_pids);
            #[cfg(not(any(windows, target_os = "linux")))]
            let entries: Vec<audio::ProcessEntry> = { let _ = window_pids; Vec::new() };
            let rows = entries.into_iter().map(|p| ProcRow { name: p.name, audio: p.audio }).collect();
            n.emit(Event::Processes(rows));
        });
    }

    /// Liga/desliga um programa no filtro de chat de voz e salva (vale na hora, ao vivo também).
    fn toggle_filter(&mut self, name: &str) {
        let mut filter = self.share_state.audio_filter.lock().unwrap();
        if let Some(i) = filter.iter().position(|n| n == name) {
            filter.remove(i);
        } else {
            filter.push(name.to_string());
        }
        audio::save_filter(&filter);
    }

    /// Atualiza o que está sendo transmitido (tela inteira ou o app escolhido).
    fn apply_target(&self) {
        let (window, pid) = match (self.share_app, self.selected_window) {
            // Wayland: a janela é escolhida no diálogo do sistema; qualquer valor ≠ 0 = modo app.
            (true, _) if video::wayland() => (1, 0),
            (true, Some((id, pid))) => (id, pid),
            _ => (0, 0),
        };
        self.share_state.window.store(window, Ordering::Relaxed);
        self.share_state.window_pid.store(pid, Ordering::Relaxed);
        // O som "só deste app" escolhido pelo nome vale só no modo app do Wayland.
        let app_sound = if self.share_app && video::wayland() { self.audio_app_choice.clone() } else { None };
        *self.share_state.audio_app.lock().unwrap() = app_sound;
    }

    fn set_share_app(&mut self, app: bool) {
        self.share_app = app;
        if video::wayland() {
            if app {
                self.load_audio_apps();
            }
        } else if app && self.windows.is_empty() && !self.windows_loading {
            self.load_windows();
        }
        self.apply_target();
    }

    /// Wayland: apps tocando som agora, para escolher qual vai junto no modo app.
    fn load_audio_apps(&mut self) {
        let n = self.notifier.clone();
        self.rt.spawn_blocking(move || {
            #[cfg(target_os = "linux")]
            let apps = pulse_audio::audio_apps();
            #[cfg(not(target_os = "linux"))]
            let apps = Vec::new();
            n.emit(Event::AudioApps(apps));
        });
    }

    fn select_window(&mut self, id: u32, pid: u32) {
        self.selected_window = Some((id, pid));
        self.apply_target();
    }

    /// Pronto para transmitir: tela escolhida, ou app escolhido no modo app.
    fn target_ready(&self) -> bool {
        if video::wayland() {
            return true; // a escolha é feita no diálogo do sistema, ao entrar ao vivo
        }
        if self.share_app { self.selected_window.is_some() } else { self.selected_screen.is_some() }
    }

    fn set_status(&mut self, text: impl Into<String>, error: bool) {
        self.status = text.into();
        self.status_error = error;
    }

    fn copy_my_id(&mut self, ctx: &egui::Context) {
        ctx.copy_text(self.my_id.clone());
        self.copied_at = Some(Instant::now());
        ctx.request_repaint_after(Duration::from_secs(2));
    }

    fn just_copied(&self) -> bool {
        self.copied_at.is_some_and(|t| t.elapsed() < Duration::from_secs(2))
    }

    fn load_screens(&mut self) {
        self.screens_loading = true;
        let n = self.notifier.clone();
        self.rt.spawn_blocking(move || {
            n.emit(Event::Screens(video::list_screens().map_err(|e| format!("{e:#}"))));
        });
    }

    fn select_screen(&mut self, id: u32) {
        self.selected_screen = Some(id);
        // Durante a transmissão a troca vale na hora.
        self.share_state.screen.store(id, Ordering::Relaxed);
    }

    /// Adiciona os IDs digitados/colados (aceita vários de uma vez).
    fn add_viewers(&mut self) {
        self.add_error = None;
        let mut invalid = 0;
        for token in self.add_input.split(|c: char| c.is_whitespace() || c == ',' || c == ';') {
            if token.is_empty() {
                continue;
            }
            if token == self.my_id {
                self.add_error = Some(tr("That's your own ID. Paste the ID of the person who will watch.", "Esse é o seu próprio ID. Cole o ID da pessoa que vai assistir.").into());
                continue;
            }
            match token.parse::<NodeId>() {
                Ok(id) if !self.allowed.contains(&id) => self.allowed.push(id),
                Ok(_) => {}
                Err(_) => invalid += 1,
            }
        }
        if invalid > 0 {
            self.add_error = Some(tr("Invalid ID. Make sure you copied the whole ID.", "ID inválido. Confira se copiou o ID inteiro.").into());
        } else if self.add_error.is_none() {
            self.add_input.clear();
        }
        self.sync_allowed();
    }

    fn sync_allowed(&self) {
        if self.mode == Mode::Sharing {
            // Quem foi removido cai na hora.
            self.share_state.set_allowed(self.allowed.iter().copied().collect());
        }
    }

    fn start_share(&mut self) {
        let Some(endpoint) = self.endpoint.clone() else {
            return;
        };
        if let Some(id) = self.selected_screen {
            self.share_state.screen.store(id, Ordering::Relaxed);
        }
        self.apply_target();
        self.share_state.res.store(self.res_choice, Ordering::Relaxed);
        self.share_state.fps.store(self.fps_choice, Ordering::Relaxed);
        self.share_state.set_allowed(self.allowed.iter().copied().collect());
        let (state, source, n) = (self.share_state.clone(), self.audio_source, self.notifier.clone());
        self.session = Some(self.rt.spawn(async move {
            let result = net::share(endpoint, state, source, n.clone()).await;
            n.emit(Event::Ended(result.err().map(|e| format!("{e:#}"))));
        }));
        self.viewers.clear();
        self.share_stats = None;
        self.mode = Mode::Sharing;
        self.set_status(tr("Starting capture...", "Iniciando captura..."), false);
    }

    fn start_watch(&mut self) {
        let input = self.peer_input.trim().to_string();
        if input == self.my_id {
            return self.set_status(tr("That's your own ID. Paste the ID of the person sharing.", "Esse é o seu próprio ID. Cole o ID de quem vai transmitir."), true);
        }
        let Ok(sharer) = input.parse::<NodeId>() else {
            return self.set_status(tr("Invalid ID. Make sure you copied the whole ID.", "ID inválido. Confira se copiou o ID inteiro."), true);
        };
        let Some(endpoint) = self.endpoint.clone() else {
            return;
        };
        let (volume, n) = (self.volume.clone(), self.notifier.clone());
        self.session = Some(self.rt.spawn(async move {
            let result = net::watch(endpoint, sharer, volume, n.clone()).await;
            n.emit(Event::Ended(result.err().map(|e| format!("{e:#}"))));
        }));
        self.frame_times.clear();
        self.link = None;
        self.watch_stats = None;
        self.mode = Mode::Watching;
    }

    fn stop(&mut self) {
        self.end_session(tr("Session ended.", "Sessão encerrada.").into(), false);
    }

    fn end_session(&mut self, status: String, error: bool) {
        if let Some(session) = self.session.take() {
            session.abort(); // derruba conexões; captura, encoder e áudio param sozinhos
        }
        self.mode = Mode::Idle;
        self.texture = None;
        self.viewers.clear();
        self.link = None;
        self.fullscreen = false;
        self.set_status(status, error);
    }

    fn apply_volume(&self) {
        let value = if self.muted { 0.0 } else { self.volume_ui };
        self.volume.store(value.to_bits(), Ordering::Relaxed);
    }

    fn set_fullscreen(&mut self, ctx: &egui::Context, on: bool) {
        self.fullscreen = on;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
    }

    fn handle_events(&mut self, ctx: &egui::Context) {
        let mut latest_frame = None;
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::Ready(endpoint) => {
                    self.my_id = endpoint.node_id().to_string();
                    self.endpoint = Some(endpoint);
                    self.set_status("Online", false);
                }
                Event::Fatal(e) => self.set_status(e, true),
                Event::Status(s) if self.mode != Mode::Idle => self.set_status(s, false),
                Event::Viewers(list) if self.mode == Mode::Sharing => self.viewers = list.into_iter().collect(),
                Event::Frame(image) if self.mode == Mode::Watching => {
                    self.frame_times.push_back(Instant::now());
                    latest_frame = Some(image); // só o frame mais recente importa
                }
                Event::Link(kind, latency) if self.mode == Mode::Watching => self.link = Some((kind, latency)),
                Event::Ended(error) if self.mode != Mode::Idle => {
                    if self.fullscreen {
                        self.set_fullscreen(ctx, false);
                    }
                    match error {
                        Some(e) => self.end_session(format!("{}{e}", tr("Error: ", "Erro: ")), true),
                        None => self.end_session(tr("Session ended.", "Sessão encerrada.").into(), false),
                    }
                }
                Event::ShareStats(s) if self.mode == Mode::Sharing => self.share_stats = Some(s),
                Event::WatchStats(s) if self.mode == Mode::Watching => self.watch_stats = Some(s),
                Event::Screens(result) => self.on_screens(ctx, result),
                Event::Windows(result) => self.on_windows(ctx, result),
                Event::AudioApps(apps) => self.audio_apps = apps,
                Event::Processes(rows) => {
                    self.processes = rows;
                    self.processes_loading = false;
                }
                _ => {} // eventos atrasados de uma sessão que já acabou
            }
        }

        if let Some(image) = latest_frame {
            // Mipmaps: quando a janela é menor que a transmissão, a redução fica suave
            // em vez de "picotar" as letras.
            let options = egui::TextureOptions { mipmap_mode: Some(egui::TextureFilter::Linear), ..egui::TextureOptions::LINEAR };
            match &mut self.texture {
                Some(texture) => texture.set(image, options),
                None => {
                    self.texture = Some(ctx.load_texture("tela", image, options));
                    self.set_status(tr("Watching", "Assistindo"), false);
                }
            }
        }
        // FPS: frames recebidos no último segundo.
        while self.frame_times.front().is_some_and(|t| t.elapsed() > Duration::from_secs(1)) {
            self.frame_times.pop_front();
        }
    }

    fn on_windows(&mut self, ctx: &egui::Context, result: Result<Vec<video::WindowInfo>, String>) {
        self.windows_loading = false;
        match result {
            Ok(list) => {
                self.windows = list
                    .into_iter()
                    .map(|w| WinTile {
                        id: w.id,
                        pid: w.pid,
                        app: w.app,
                        title: w.title,
                        thumb: w.thumb.map(|(tw, th, rgba)| {
                            let image = egui::ColorImage::from_rgba_unmultiplied([tw, th], &rgba);
                            ctx.load_texture(format!("janela-{}", w.id), image, egui::TextureOptions::LINEAR)
                        }),
                    })
                    .collect();
                // A janela escolhida sumiu da lista (foi fechada): desmarca, fora da transmissão.
                if self.mode != Mode::Sharing {
                    if let Some((id, _)) = self.selected_window {
                        if !self.windows.iter().any(|w| w.id == id) {
                            self.selected_window = None;
                            self.apply_target();
                        }
                    }
                }
            }
            Err(e) => self.screens_error = Some(format!("{}{e}", tr("Couldn't list apps: ", "Não foi possível listar os apps: "))),
        }
    }

    fn on_screens(&mut self, ctx: &egui::Context, result: Result<Vec<ScreenInfo>, String>) {
        self.screens_loading = false;
        match result {
            Ok(list) => {
                self.screens_error = None;
                self.screens = list
                    .into_iter()
                    .map(|s| Screen {
                        id: s.id,
                        width: s.width,
                        height: s.height,
                        primary: s.primary,
                        thumb: s.thumb.map(|(w, h, rgba)| {
                            let image = egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba);
                            ctx.load_texture(format!("miniatura-{}", s.id), image, egui::TextureOptions::LINEAR)
                        }),
                    })
                    .collect();
                // Mantém a escolha se a tela ainda existe; senão, a principal.
                let keep = self.selected_screen.filter(|id| self.screens.iter().any(|s| s.id == *id));
                let pick = keep
                    .or_else(|| self.screens.iter().find(|s| s.primary).map(|s| s.id))
                    .or_else(|| self.screens.first().map(|s| s.id));
                if let Some(id) = pick {
                    self.select_screen(id);
                }
            }
            Err(e) => self.screens_error = Some(format!("{}{e}", tr("Couldn't list screens: ", "Não foi possível listar as telas: "))),
        }
    }

    // ───────────────────────────── barra lateral ─────────────────────────────

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        // Painel do usuário, fixo embaixo (seu avatar, ID e botão de copiar).
        egui::TopBottomPanel::bottom("usuario")
            .frame(egui::Frame::none().fill(BG_DEEP).inner_margin(egui::Margin::symmetric(12.0, 10.0)))
            .show_separator_line(false)
            .show_inside(ui, |ui| self.user_panel(ui));

        // Idioma, logo acima do painel do usuário.
        egui::TopBottomPanel::bottom("idioma")
            .frame(egui::Frame::none().inner_margin(egui::Margin::symmetric(12.0, 10.0)))
            .show_separator_line(false)
            .show_inside(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(tr("Language", "Idioma")).size(12.5).color(FAINT));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let mut lang = i18n::lang();
                        let options = [(Lang::Pt, "PT".to_string()), (Lang::En, "EN".to_string())];
                        if segmented(ui, &mut lang, &options) {
                            i18n::set_lang(lang);
                        }
                    });
                });
            });

        egui::CentralPanel::default()
            .frame(egui::Frame::none().inner_margin(egui::Margin::symmetric(12.0, 14.0)))
            .show_inside(ui, |ui| {
                // Marca
                ui.horizontal(|ui| {
                    let (rect, _) = ui.allocate_exact_size(Vec2::splat(34.0), Sense::hover());
                    ui.painter().rect_filled(rect, Rounding::same(10.0), ACCENT);
                    ui.painter().text(rect.center(), Align2::CENTER_CENTER, "t", FontId::proportional(20.0), Color32::WHITE);
                    ui.label(RichText::new("tela").size(17.0).strong().color(TEXT));
                });
                ui.add_space(14.0);

                side_label(ui, tr("Navigation", "Navegação"));
                let live = self.mode == Mode::Sharing;
                let watching = self.mode == Mode::Watching;
                if self.nav_item(ui, Icon::Monitor, tr("Share screen", "Transmitir tela"), Tab::Share, live.then_some((tr("LIVE", "AO VIVO"), RED))) {
                    self.tab = Tab::Share;
                }
                if self.nav_item(ui, Icon::Eye, tr("Watch", "Assistir"), Tab::Watch, watching.then_some((tr("CONNECTED", "CONECTADO"), GREEN))) {
                    self.tab = Tab::Watch;
                }

                ui.add_space(12.0);
                match self.tab {
                    Tab::Share => self.member_list(ui),
                    Tab::Watch => self.connection_info(ui),
                }
            });
    }

    /// Item de navegação: ícone + nome, destaque quando selecionado.
    fn nav_item(&self, ui: &mut egui::Ui, icon: Icon, label: &str, tab: Tab, badge: Option<(&str, Color32)>) -> bool {
        let selected = self.tab == tab;
        // Durante uma sessão não dá para trocar de aba.
        let enabled = self.mode == Mode::Idle || selected;
        let (rect, response) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 38.0), Sense::click());
        let fill = if selected {
            BG_ACTIVE
        } else if response.hovered() && enabled {
            BG_HOVER
        } else {
            Color32::TRANSPARENT
        };
        let p = ui.painter();
        p.rect_filled(rect, Rounding::same(8.0), fill);
        if selected {
            let bar = egui::Rect::from_min_size(rect.left_top() + egui::vec2(0.0, 9.0), egui::vec2(3.0, 20.0));
            p.rect_filled(bar, Rounding::same(2.0), ACCENT);
        }
        let color = if selected { Color32::WHITE } else if enabled { MUTED } else { FAINT };
        p.text(rect.left_center() + egui::vec2(42.0, 0.0), Align2::LEFT_CENTER, label, FontId::proportional(14.5), color);
        icon.paint(ui, egui::Rect::from_center_size(rect.left_center() + egui::vec2(24.0, 0.0), Vec2::splat(17.0)), color);
        if let Some((text, badge_color)) = badge {
            let p = ui.painter();
            let galley = p.layout_no_wrap(text.to_string(), FontId::proportional(10.0), Color32::WHITE);
            let size = galley.size() + egui::vec2(10.0, 5.0);
            let pr = egui::Rect::from_min_size(rect.right_center() - egui::vec2(size.x + 8.0, size.y / 2.0), size);
            p.rect_filled(pr, Rounding::same(size.y / 2.0), badge_color);
            p.galley(pr.center() - galley.size() / 2.0, galley, Color32::WHITE);
        }
        let response = if enabled { response.on_hover_cursor(egui::CursorIcon::PointingHand) } else { response };
        enabled && response.clicked()
    }

    /// Lista de espectadores, no estilo "membros": avatar, ID e status.
    fn member_list(&mut self, ui: &mut egui::Ui) {
        let online = self.allowed.iter().filter(|id| self.viewers.contains(&id.to_string())).count();
        side_label(ui, &format!("{} {online}/{}", tr("Viewers", "Espectadores"), self.allowed.len()));
        if self.allowed.is_empty() {
            return;
        }
        let mut remove = None;
        egui::ScrollArea::vertical().auto_shrink([false, true]).show(ui, |ui| {
            for (i, id) in self.allowed.iter().enumerate() {
                let full = id.to_string();
                let connected = self.viewers.contains(&full);
                let (rect, row) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 44.0), Sense::hover());
                if row.hovered() {
                    ui.painter().rect_filled(rect, Rounding::same(8.0), BG_HOVER);
                }
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect.shrink2(egui::vec2(8.0, 6.0))).layout(egui::Layout::left_to_right(egui::Align::Center)));
                let status = if connected { GREEN } else { FAINT };
                let ring = if row.hovered() { BG_HOVER } else { BG_SIDE };
                avatar(&mut child, &full, 32.0, (self.mode == Mode::Sharing).then_some(status), ring);
                child.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let name = RichText::new(short(&full)).size(13.5).color(if connected { TEXT } else { MUTED });
                    ui.label(name).on_hover_text(&full);
                    let sub = match (self.mode == Mode::Sharing, connected) {
                        (true, true) => RichText::new(tr("watching", "assistindo")).size(11.5).color(GREEN),
                        (true, false) => RichText::new(tr("waiting", "aguardando")).size(11.5).color(FAINT),
                        _ => RichText::new(tr("invited", "convidado")).size(11.5).color(FAINT),
                    };
                    ui.label(sub);
                });
                if row.hovered() || child.ui_contains_pointer() {
                    child.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let tip = if connected { tr("Remove and disconnect now", "Remover e desconectar agora") } else { tr("Remove from list", "Remover da lista") };
                        if Button::icon_only(Icon::Close).ghost().size(Size::Small).tooltip(tip).show(ui).clicked() {
                            remove = Some(i);
                        }
                    });
                }
            }
        });
        if let Some(i) = remove {
            self.allowed.remove(i);
            self.sync_allowed();
        }
    }

    fn connection_info(&self, ui: &mut egui::Ui) {
        side_label(ui, tr("Connection", "Conexão"));
        if self.mode != Mode::Watching {
            ui.label(RichText::new(tr("You're not watching anyone yet.", "Você ainda não está assistindo ninguém.")).size(12.5).color(FAINT));
            return;
        }
        let row = |ui: &mut egui::Ui, k: &str, v: String, color: Color32| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(k).size(12.5).color(FAINT));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new(v).size(12.5).color(color));
                });
            });
        };
        if let Some((kind, latency)) = self.link {
            let (text, color) = link_label(kind);
            row(ui, tr("Route", "Rota"), text.to_string(), color);
            if let Some(ms) = latency {
                row(ui, tr("Latency", "Latência"), format!("{ms} ms"), TEXT);
            }
        }
        if let Some(texture) = &self.texture {
            let [w, h] = texture.size();
            row(ui, tr("Resolution", "Resolução"), format!("{w}×{h}"), TEXT);
            row(ui, tr("Frame rate", "Quadros"), format!("{} FPS", self.frame_times.len()), TEXT);
        }
        if matches!(self.link, Some((LinkKind::Relay, _))) {
            ui.add_space(4.0);
            ui.label(
                RichText::new(tr("No direct connection (firewall or router): data goes through a server, which can lower the FPS.", "Sem conexão direta (firewall ou roteador): os dados passam por um servidor, o que pode baixar o FPS."))
                    .size(11.5)
                    .color(AMBER),
            );
        }
    }

    fn user_panel(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if self.my_id.is_empty() {
                ui.spinner();
                ui.label(RichText::new(tr("Connecting...", "Conectando...")).color(MUTED));
                return;
            }
            let id = self.my_id.clone();
            let status = if self.status_error { RED } else { GREEN };
            avatar(ui, &id, 36.0, Some(status), BG_DEEP);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.label(RichText::new(tr("You", "Você")).size(14.0).strong().color(TEXT));
                ui.label(RichText::new(short(&id)).size(11.5).monospace().color(FAINT)).on_hover_text(&id);
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let copied = self.just_copied();
                let button = if copied {
                    Button::new(tr("Copied", "Copiado")).icon(Icon::Check).variant(Variant::Success)
                } else {
                    Button::new(tr("Copy ID", "Copiar ID")).icon(Icon::Copy)
                };
                let tip = if copied { tr("Copied!", "Copiado!") } else { tr("Copy my ID to send to someone", "Copiar meu ID para enviar a alguém") };
                if button.size(Size::Small).tooltip(tip).show(ui).clicked() {
                    self.copy_my_id(ui.ctx());
                }
            });
        });
    }

    // ───────────────────────────── conteúdo ─────────────────────────────

    /// Cabeçalho da área principal: título da página e o status atual.
    fn page_header(&self, ui: &mut egui::Ui) {
        let (title, subtitle) = match (self.tab, self.mode) {
            (Tab::Share, Mode::Sharing) => (tr("Share screen", "Transmitir tela"), tr("You're live. You can switch screen and quality without stopping.", "Você está ao vivo. Dá para trocar tela e qualidade sem parar.")),
            (Tab::Share, _) => (tr("Share screen", "Transmitir tela"), tr("Pick a screen, invite your viewers and go live.", "Escolha a tela, convide quem vai assistir e entre ao vivo.")),
            (Tab::Watch, Mode::Watching) => (tr("Watching", "Assistindo"), tr("Double-click the image for full screen.", "Clique duas vezes na imagem para tela cheia.")),
            (Tab::Watch, _) => (tr("Watch", "Assistir"), tr("Join someone's stream using their ID.", "Entre na transmissão de alguém com o ID da pessoa.")),
        };
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(RichText::new(title).size(20.0).strong().color(TEXT));
            ui.label(RichText::new(subtitle).size(13.0).color(MUTED));
            // Erros continuam aparecendo (ID inválido, conexão caiu...), só que sem o selo.
            if self.status_error {
                ui.label(RichText::new(&self.status).size(13.0).color(RED));
            }
        });
    }

    fn share_page(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 14.0;
            if self.mode == Mode::Sharing && self.stats_open {
                self.stats_card(ui);
            }
            self.screen_card(ui);
            self.invite_card(ui);
            self.quality_card(ui);
            ui.add_space(4.0);
        });
    }

    fn screen_card(&mut self, ui: &mut egui::Ui) {
        let loading = if self.share_app { self.windows_loading } else { self.screens_loading };
        let mut refresh = false;
        let live = self.mode == Mode::Sharing;
        let subtitle = match (self.share_app, live) {
            (false, true) => tr("Click another screen or switch to an app, without stopping.", "Clique em outra tela ou troque para um app, sem parar."),
            (false, false) => tr("Share a whole monitor, or just one app.", "Compartilhe um monitor inteiro ou só um app."),
            (true, true) => tr("Click another app or switch to full screen, without stopping.", "Clique em outro app ou troque para tela inteira, sem parar."),
            (true, false) => tr("Only this app's window and sound are shared.", "Só a janela e o som deste app são compartilhados."),
        };
        let tip = if self.share_app {
            tr("Look for open apps again", "Procura os apps abertos de novo")
        } else {
            tr("Look for screens again and refresh the previews", "Procura as telas de novo e atualiza as miniaturas")
        };
        let wayland = video::wayland();
        card(
            ui,
            tr("Share", "Compartilhar"),
            subtitle,
            |ui| {
                if wayland {
                    // Wayland: sem lista para atualizar (o sistema mostra as opções).
                } else if loading {
                    ui.spinner();
                } else if Button::new(tr("Refresh", "Atualizar")).icon(Icon::Refresh).size(Size::Small).tooltip(tip).show(ui).clicked() {
                    refresh = true;
                }
            },
            |ui| {
                let mut mode = self.share_app;
                let options = [(false, tr("Full screen", "Tela inteira").to_string()), (true, tr("App", "App").to_string())];
                if segmented(ui, &mut mode, &options) {
                    self.set_share_app(mode);
                }
                ui.add_space(4.0);
                if let Some(e) = &self.screens_error {
                    ui.colored_label(RED, e);
                }

                if wayland {
                    // Wayland não deixa apps verem as telas e janelas dos outros: quem mostra
                    // as opções é o próprio sistema, num diálogo, ao entrar ao vivo.
                    let text = if self.share_app {
                        tr(
                            "When you go live, your system will ask which window to share.",
                            "Ao entrar ao vivo, o sistema vai perguntar qual janela compartilhar.",
                        )
                    } else {
                        tr(
                            "When you go live, your system will ask which screen to share.",
                            "Ao entrar ao vivo, o sistema vai perguntar qual tela compartilhar.",
                        )
                    };
                    ui.horizontal(|ui| {
                        let (rect, _) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::hover());
                        Icon::Monitor.paint(ui, rect, MUTED);
                        ui.label(RichText::new(text).color(MUTED));
                    });
                    if live
                        && Button::new(tr("Choose again", "Escolher de novo"))
                            .icon(Icon::Refresh)
                            .tooltip(tr("Opens the system dialog to pick another screen or window", "Abre o diálogo do sistema para escolher outra tela ou janela"))
                            .show(ui)
                            .clicked()
                    {
                        self.share_state.pick.fetch_add(1, Ordering::Relaxed);
                    }
                } else if self.share_app {
                    if self.windows.is_empty() && !self.windows_loading {
                        ui.label(RichText::new(tr("No open apps found. Open the app and click Refresh.", "Nenhum app aberto encontrado. Abra o app e clique em Atualizar.")).color(FAINT));
                    }
                    let mut clicked = None;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(12.0, 12.0);
                        for w in &self.windows {
                            let selected = self.selected_window.map(|(id, _)| id) == Some(w.id);
                            let app = if w.app.is_empty() { w.title.as_str() } else { w.app.as_str() };
                            if tile(ui, w.thumb.as_ref(), app, &w.title, selected).clicked() {
                                clicked = Some((w.id, w.pid));
                            }
                        }
                    });
                    if let Some((id, pid)) = clicked {
                        self.select_window(id, pid);
                    }
                } else {
                    let mut clicked = None;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(12.0, 12.0);
                        for (i, screen) in self.screens.iter().enumerate() {
                            let name = format!("{} {}", tr("Screen", "Tela"), i + 1);
                            let primary = if screen.primary { tr(" · primary", " · principal") } else { "" };
                            let detail = format!("{} × {}{}", screen.width, screen.height, primary);
                            if tile(ui, screen.thumb.as_ref(), &name, &detail, self.selected_screen == Some(screen.id)).clicked() {
                                clicked = Some(screen.id);
                            }
                        }
                    });
                    if let Some(id) = clicked {
                        self.select_screen(id);
                    }
                }
            },
        );
        if refresh {
            if self.share_app {
                self.load_windows();
            } else {
                self.load_screens();
            }
        }
    }

    /// Janela do filtro de chat de voz: marque os programas cujo som não deve ir na transmissão.
    fn filter_window(&mut self, ctx: &egui::Context) {
        let mut open = self.filter_open;
        let mut toggle = None;
        let mut refresh = false;
        egui::Window::new(tr("Voice chat filter", "Filtro de chat de voz"))
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_size([440.0, 480.0])
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .frame(egui::Frame::window(&ctx.style()).inner_margin(egui::Margin::same(18.0)))
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(tr(
                        "Checked programs are left out of the stream's sound, so viewers don't hear their own voice from Discord, TeamSpeak and similar apps.",
                        "O som dos programas marcados fica fora da transmissão, para quem assiste não ouvir a própria voz pelo Discord, TeamSpeak e parecidos.",
                    ))
                    .color(MUTED),
                );
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.filter_search)
                            .desired_width(ui.available_width() - 120.0)
                            .margin(egui::vec2(10.0, 7.0))
                            .hint_text(tr("Search programs", "Buscar programas")),
                    );
                    if self.processes_loading {
                        ui.spinner();
                    } else if Button::new(tr("Refresh", "Atualizar")).icon(Icon::Refresh).size(Size::Small).show(ui).clicked() {
                        refresh = true;
                    }
                });
                ui.add_space(4.0);

                // Marcados (mesmo que fechados agora) + programas abertos, sem repetir.
                let filter = self.share_state.audio_filter.lock().unwrap().clone();
                let mut rows: Vec<(String, bool, bool)> = Vec::new(); // (nome, marcado, tocando som)
                for p in &self.processes {
                    rows.push((p.name.clone(), filter.contains(&p.name), p.audio));
                }
                for name in &filter {
                    if !rows.iter().any(|r| &r.0 == name) {
                        rows.push((name.clone(), true, false));
                    }
                }
                let search = self.filter_search.trim().to_lowercase();
                rows.retain(|r| search.is_empty() || r.0.contains(&search));
                // Tocando som primeiro, depois marcados, depois o resto.
                rows.sort_by(|a, b| b.2.cmp(&a.2).then(b.1.cmp(&a.1)).then(a.0.cmp(&b.0)));

                egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                    for (name, checked, audio) in &rows {
                        ui.horizontal(|ui| {
                            let mut on = *checked;
                            if ui.checkbox(&mut on, RichText::new(name).color(TEXT)).changed() {
                                toggle = Some(name.clone());
                            }
                            if *audio {
                                pill(ui, tr("playing audio", "tocando som"), GREEN.gamma_multiply(0.25), GREEN, false);
                            }
                        });
                    }
                    if rows.is_empty() && !self.processes_loading {
                        ui.label(RichText::new(tr("No programs found.", "Nenhum programa encontrado.")).color(FAINT));
                    }
                });
            });
        self.filter_open = open;
        if let Some(name) = toggle {
            self.toggle_filter(&name);
        }
        if refresh {
            self.load_processes();
        }
    }

    fn invite_card(&mut self, ui: &mut egui::Ui) {
        card(
            ui,
            tr("Invite", "Convidar"),
            tr("Ask each person for their ID (the \"Copy ID\" button at the bottom-left of their app) and paste it here.", "Peça o ID de cada pessoa (botão \"Copiar ID\", no canto inferior esquerdo do app dela) e cole aqui."),
            |_| {},
            |ui| {
                ui.horizontal(|ui| {
                    let width = (ui.available_width() - 240.0).max(200.0);
                    let input = ui.add(
                        egui::TextEdit::singleline(&mut self.add_input)
                            .font(egui::TextStyle::Monospace)
                            .desired_width(width)
                            .margin(egui::vec2(10.0, 8.0))
                            .hint_text(tr("Viewer's ID", "ID de quem vai assistir")),
                    );
                    let enter = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if Button::new(tr("Paste", "Colar")).icon(Icon::Paste).tooltip(tr("Paste the copied ID", "Cola o ID copiado")).show(ui).clicked() {
                        if let Some(text) = clipboard_text() {
                            self.add_input = text;
                            self.add_viewers();
                        }
                    }
                    let has_text = !self.add_input.trim().is_empty();
                    let add = Button::new(tr("Add", "Adicionar")).icon(Icon::UserPlus).primary().enabled(has_text).show(ui);
                    if add.clicked() || (enter && has_text) {
                        self.add_viewers();
                    }
                });
                if let Some(e) = &self.add_error {
                    ui.colored_label(RED, e);
                }
            },
        );
    }

    fn quality_card(&mut self, ui: &mut egui::Ui) {
        card(ui, tr("Quality and audio", "Qualidade e áudio"), tr("You can change the quality while live.", "Pode trocar a qualidade durante a transmissão."), |_| {}, |ui| {
            let mut changed = false;
            egui::Grid::new("qualidade").num_columns(2).spacing([16.0, 12.0]).show(ui, |ui| {
                ui.label(RichText::new(tr("Resolution", "Resolução")).color(MUTED));
                let options: Vec<(u32, String)> =
                    video::RESOLUTIONS.iter().enumerate().map(|(i, (name, _, _))| (i as u32, name.to_string())).collect();
                changed |= segmented(ui, &mut self.res_choice, &options);
                ui.end_row();

                ui.label(RichText::new(tr("Frame rate", "Fluidez")).color(MUTED));
                let options: Vec<(u32, String)> = video::FPS_CHOICES.iter().map(|f| (*f, format!("{f} fps"))).collect();
                changed |= segmented(ui, &mut self.fps_choice, &options);
                ui.end_row();

                ui.label(RichText::new(tr("Audio", "Áudio")).color(MUTED));
                ui.horizontal(|ui| {
                    ui.add_enabled_ui(self.mode == Mode::Idle, |ui| {
                        let options: Vec<(AudioSource, String)> =
                            AudioSource::available().iter().map(|s| (*s, s.label().to_string())).collect();
                        segmented(ui, &mut self.audio_source, &options);
                    });
                    if self.audio_source == AudioSource::System && cfg!(any(windows, target_os = "linux")) {
                        if self.share_app && video::wayland() {
                            // Wayland não diz de qual app é a janela escolhida: a pessoa escolhe o som.
                            let mut choice = self.audio_app_choice.clone();
                            let all = tr("All apps (with voice chat filter)", "Todos os apps (com o filtro de chat de voz)");
                            egui::ComboBox::from_id_salt("som_do_app")
                                .selected_text(choice.clone().unwrap_or_else(|| all.to_string()))
                                .width(240.0)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut choice, None, all);
                                    for app in &self.audio_apps {
                                        ui.selectable_value(&mut choice, Some(app.clone()), app);
                                    }
                                    if self.audio_apps.is_empty() {
                                        ui.label(RichText::new(tr("No app is playing sound now", "Nenhum app tocando som agora")).color(FAINT));
                                    }
                                })
                                .response
                                .on_hover_text(tr("Which app's sound goes with the stream", "O som de qual app vai junto na transmissão"));
                            if choice != self.audio_app_choice {
                                self.audio_app_choice = choice;
                                self.apply_target();
                            }
                            if Button::icon_only(Icon::Refresh).size(Size::Small).tooltip(tr("Refresh the list", "Atualizar a lista")).show(ui).clicked() {
                                self.load_audio_apps();
                            }
                        } else if self.share_app {
                            ui.label(RichText::new(tr("only this app's sound", "só o som deste app")).size(12.5).color(FAINT));
                        } else {
                            let count = self.share_state.audio_filter.lock().unwrap().len();
                            let label = format!("{} ({count})", tr("Voice chat filter", "Filtro de chat de voz"));
                            let tip = tr(
                                "Choose programs whose sound is left out (Discord, TeamSpeak...)",
                                "Escolha programas cujo som fica de fora (Discord, TeamSpeak...)",
                            );
                            // Pode mexer ao vivo: o filtro vale na hora.
                            if Button::new(&label).icon(Icon::Muted).size(Size::Small).tooltip(tip).show(ui).clicked() {
                                self.filter_open = true;
                                self.load_processes();
                            }
                        }
                    }
                });
                ui.end_row();
            });
            if changed {
                // Durante a transmissão a troca vale na hora.
                self.share_state.res.store(self.res_choice, Ordering::Relaxed);
                self.share_state.fps.store(self.fps_choice, Ordering::Relaxed);
            }

            // O que vai sair de verdade: a tela nunca é aumentada.
            let (max_w, max_h) = video::resolution(self.res_choice);
            let screen = self.screens.iter().find(|s| Some(s.id) == self.selected_screen && !self.share_app);
            let (w, h) = match screen {
                Some(s) if s.width > 0 && s.height > 0 => encoder::fit_size(s.width, s.height, max_w, max_h),
                _ => (max_w, max_h),
            };
            let mbps = video::bitrate_for(w, h, self.fps_choice) as f64 / 1e6;
            let people = self.allowed.len().max(1);
            let mut text = match i18n::lang() {
                Lang::En => format!("{w}×{h} at {} fps · ~{mbps:.1} Mbps upload per viewer", self.fps_choice),
                Lang::Pt => format!("{w}×{h} a {} fps · ~{mbps:.1} Mbps de upload por espectador", self.fps_choice),
            };
            if people > 1 {
                text += &format!(" ({:.1} Mbps {} {people})", mbps * people as f64, tr("for", "para"));
            }
            ui.add_space(2.0);
            ui.label(RichText::new(text).size(12.5).color(FAINT));
            ui.label(RichText::new(tr("1080p makes text sharper; 60 fps is better for games and video.", "1080p deixa o texto mais nítido; 60 fps é melhor para jogos e vídeos.")).size(12.5).color(FAINT));
        });
    }

    /// Barra de ação fixa embaixo da página de transmissão.
    fn share_action_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            match self.mode {
                Mode::Sharing => {
                    pill(ui, tr("LIVE", "AO VIVO"), RED, Color32::WHITE, true);
                    ui.label(RichText::new(format!("{} {}", self.viewers.len(), tr("watching", "assistindo"))).strong().color(TEXT));
                    if let Some(s) = &self.share_stats {
                        if !s.encoder.is_empty() {
                            let (label, color) = if s.gpu { ("GPU", GREEN) } else { ("CPU", AMBER) };
                            pill(ui, label, color.gamma_multiply(0.25), color, false);
                            let summary = format!(
                                "H.264 · {}×{} · {:.0} fps · {:.1} Mbps",
                                s.width,
                                s.height,
                                s.encode_fps,
                                s.bitrate_actual as f64 / 1e6
                            );
                            ui.label(RichText::new(summary).size(12.5).color(MUTED)).on_hover_text(s.encoder.as_str());
                        }
                    }
                    let stats = Button::new(tr("Stats", "Estatísticas"))
                        .icon(Icon::Activity)
                        .size(Size::Small)
                        .active(self.stats_open)
                        .tooltip(tr("Codec, encoder, capture, frame rate, bitrate and each viewer's connection", "Codec, encoder, captura, fps, bitrate e a conexão de cada espectador"));
                    if stats.show(ui).clicked() {
                        self.stats_open = !self.stats_open;
                    }
                }
                _ => {
                    let missing = if self.endpoint.is_none() {
                        Some(tr("Please wait, connecting to the network...", "Aguarde, conectando à rede..."))
                    } else if !self.target_ready() {
                        Some(if self.share_app { tr("Pick an app.", "Escolha um app.") } else { tr("Pick a screen.", "Escolha uma tela.") })
                    } else if self.allowed.is_empty() {
                        Some(tr("Invite at least one person.", "Convide pelo menos uma pessoa."))
                    } else {
                        None
                    };
                    let (text, color) = match missing {
                        Some(m) => (m.to_string(), MUTED),
                        None => (format!("{} · {} {}", tr("Ready", "Pronto"), self.allowed.len(), tr("invited", "convidado(s)")), TEXT),
                    };
                    ui.label(RichText::new(text).color(color));
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| match self.mode {
                Mode::Sharing => {
                    let stop = Button::new(tr("End stream", "Encerrar transmissão")).icon(Icon::StopLive).danger().size(Size::Large).min_width(200.0);
                    if stop.show(ui).clicked() {
                        self.stop();
                    }
                }
                _ => {
                    let ready = self.endpoint.is_some() && self.target_ready() && !self.allowed.is_empty();
                    let go = Button::new(tr("Go live", "Entrar ao vivo")).icon(Icon::GoLive).primary().size(Size::Large).min_width(200.0);
                    if go.enabled(ready).show(ui).clicked() {
                        self.start_share();
                    }
                }
            });
        });
    }

    /// Desenha a transmissão. Por padrão cabe na janela; em "tamanho real", cada
    /// pixel do vídeo ocupa exatamente um pixel do monitor (o mais nítido possível).
    fn draw_stream(&mut self, ui: &mut egui::Ui) {
        let Some(texture) = self.texture.clone() else { return };
        let origin = ui.max_rect().min;
        let ppp = ui.ctx().pixels_per_point();
        // Tamanho em "pontos" que dá 1 pixel de vídeo = 1 pixel físico, mesmo com a
        // escala do Windows em 125%/150% (antes a imagem era ampliada e borrava).
        let native = texture.size_vec2() / ppp;
        let snap = |v: f32| (v * ppp).round() / ppp;

        let response = if self.actual_size && !self.fullscreen {
            egui::ScrollArea::both()
                .auto_shrink(false)
                .show(ui, |ui| {
                    let avail = ui.available_size();
                    let pad = egui::vec2(((avail.x - native.x) / 2.0).max(0.0), ((avail.y - native.y) / 2.0).max(0.0));
                    let (rect, response) = ui.allocate_exact_size(native + pad * 2.0, Sense::click());
                    let min = rect.min + pad;
                    let rect = egui::Rect::from_min_size(egui::pos2(snap(min.x), snap(min.y)), native);
                    egui::Image::from_texture(&texture).paint_at(ui, rect);
                    response
                })
                .inner
        } else {
            let area = ui.available_rect_before_wrap();
            let mut scale = (area.width() / native.x).min(area.height() / native.y);
            // Em janela não amplia além de 100% (ampliar borra); em tela cheia preenche.
            if !self.fullscreen {
                scale = scale.min(1.0);
            }
            let size = egui::vec2(snap(native.x * scale), snap(native.y * scale));
            let min = area.center() - size / 2.0;
            let rect = egui::Rect::from_min_size(egui::pos2(snap(min.x), snap(min.y)), size);
            let response = ui.allocate_rect(area, Sense::click());
            egui::Image::from_texture(&texture).paint_at(ui, rect);
            response
        };
        if response.on_hover_text(tr("Double-click for full screen", "Clique duas vezes para tela cheia")).double_clicked() {
            let on = !self.fullscreen;
            self.set_fullscreen(ui.ctx(), on);
        }
        if self.stats_open {
            self.watch_overlay(ui.ctx(), origin + egui::vec2(14.0, 14.0), texture.size());
        }
    }

    /// Painel translúcido por cima do vídeo com as estatísticas de quem assiste.
    fn watch_overlay(&self, ctx: &egui::Context, pos: egui::Pos2, [w, h]: [usize; 2]) {
        let s = self.watch_stats.clone().unwrap_or_default();
        egui::Area::new(egui::Id::new("estatisticas_video"))
            .fixed_pos(pos)
            .order(egui::Order::Foreground)
            .interactable(false)
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(Color32::from_black_alpha(200))
                    .rounding(10.0)
                    .inner_margin(egui::Margin::same(12.0))
                    .show(ui, |ui| {
                        ui.label(RichText::new(tr("Stream stats", "Estatísticas")).strong().color(TEXT));
                        ui.add_space(2.0);
                        egui::Grid::new("estatisticas_video_grade").num_columns(2).spacing([18.0, 4.0]).show(ui, |ui| {
                            stat(ui, tr("Codec", "Codec"), "H.264".into());
                            stat(ui, tr("Decoder", "Decodificador"), "OpenH264 · CPU".into());
                            stat(ui, tr("Resolution", "Resolução"), format!("{w}×{h}").into());
                            let fps = self.frame_times.len();
                            stat(ui, tr("Frame rate", "Fluidez"), format!("{fps} fps").into());
                            stat(ui, tr("Decode time", "Decodificação"), format!("{:.1} ms", s.decode_ms).into());
                            stat(ui, tr("Bitrate", "Bitrate"), format!("{:.2} Mbps", s.bitrate_bps as f64 / 1e6).into());
                            stat(ui, tr("Latency", "Latência"), latency_text(s.rtt_ms));
                            let route = match s.route.or(self.link.map(|l| l.0)) {
                                Some(kind) => {
                                    let (text, color) = link_label(kind);
                                    RichText::new(text).color(color)
                                }
                                None => RichText::new("—").color(FAINT),
                            };
                            stat(ui, tr("Route", "Rota"), route);
                            stat(ui, tr("Audio", "Áudio"), format!("Opus · {:.0} {}", s.audio_pps, tr("packets/s", "pacotes/s")).into());
                        });
                    });
            });
    }

    /// Card de estatísticas de quem transmite (aberto pelo botão "Estatísticas").
    fn stats_card(&mut self, ui: &mut egui::Ui) {
        let Some(s) = self.share_stats.clone() else {
            ui.spinner();
            return;
        };
        card(ui, tr("Stream stats", "Estatísticas da transmissão"), tr("Updated every second.", "Atualizadas a cada segundo."), |_| {}, |ui| {
            ui.columns(2, |cols| {
                // ── Vídeo ──
                let ui = &mut cols[0];
                ui.label(RichText::new(tr("VIDEO", "VÍDEO")).size(11.5).strong().color(FAINT));
                egui::Grid::new("estatisticas_envio").num_columns(2).spacing([18.0, 6.0]).show(ui, |ui| {
                    stat(ui, tr("Codec", "Codec"), "H.264 · Baseline".into());
                    let (badge, color) = if s.gpu { ("GPU", GREEN) } else { ("CPU", AMBER) };
                    ui.label(RichText::new(tr("Encoder", "Codificador")).color(MUTED));
                    ui.horizontal(|ui| {
                        pill(ui, badge, color.gamma_multiply(0.25), color, false);
                        let name = s.encoder.split(" (").nth(1).map(|n| n.trim_end_matches(')')).unwrap_or(&s.encoder);
                        ui.label(RichText::new(name).color(TEXT));
                    });
                    ui.end_row();
                    let capture_color = if s.capture.starts_with("GPU") || s.capture.contains("MIT-SHM") || s.capture.contains("PipeWire") { GREEN } else { AMBER };
                    stat(ui, tr("Capture", "Captura"), RichText::new(&s.capture).color(capture_color));
                    stat(ui, tr("Output", "Saída"), format!("{}×{}", s.width, s.height).into());
                    let ratio = s.encode_fps / s.fps_target.max(1) as f32;
                    let fps_color = if ratio >= 0.9 { GREEN } else if ratio >= 0.6 { AMBER } else { MUTED };
                    ui.label(RichText::new(tr("Frame rate", "Fluidez")).color(MUTED));
                    ui.label(RichText::new(format!("{:.0} / {} fps", s.encode_fps, s.fps_target)).color(fps_color)).on_hover_text(tr(
                        "Frames sent per second / target. It's normal for it to drop when the screen isn't changing: only changes are sent.",
                        "Frames enviados por segundo / alvo. É normal cair quando a tela está parada: só as mudanças são enviadas.",
                    ));
                    ui.end_row();
                    stat(ui, tr("Captured", "Capturados"), format!("{:.0} fps", s.capture_fps).into());
                    let dropped_color = if s.dropped_fps >= 1.0 { AMBER } else { TEXT };
                    ui.label(RichText::new(tr("Dropped", "Descartados")).color(MUTED));
                    ui.label(RichText::new(format!("{:.0} /s", s.dropped_fps)).color(dropped_color)).on_hover_text(tr(
                        "Frames skipped because the encoder was busy or the bitrate limit was reached.",
                        "Frames pulados porque o codificador estava ocupado ou o limite de bitrate foi atingido.",
                    ));
                    ui.end_row();
                    stat(ui, tr("Capture time", "Tempo de captura"), format!("{:.1} ms", s.capture_ms).into());
                    let budget = 1000.0 / s.fps_target.max(1) as f32;
                    let enc_color = if s.encode_ms <= budget * 0.5 { GREEN } else if s.encode_ms <= budget { AMBER } else { RED };
                    ui.label(RichText::new(tr("Encode time", "Tempo de codificação")).color(MUTED));
                    ui.label(RichText::new(format!("{:.1} ms", s.encode_ms)).color(enc_color))
                        .on_hover_text(format!("{} {:.1} ms", tr("Budget per frame:", "Limite por frame:"), budget));
                    ui.end_row();
                    ui.label(RichText::new("Bitrate").color(MUTED));
                    ui.label(RichText::new(format!("{:.1} / {:.1} Mbps", s.bitrate_actual as f64 / 1e6, s.bitrate_target as f64 / 1e6)).color(TEXT))
                        .on_hover_text(tr("Sent / target. The target adapts to your viewers' network.", "Enviado / alvo. O alvo se ajusta à rede de quem assiste."));
                    ui.end_row();
                    stat(ui, "Keyframes", s.keyframes.to_string().into());
                });

                // ── Áudio e espectadores ──
                let ui = &mut cols[1];
                ui.label(RichText::new(tr("AUDIO", "ÁUDIO")).size(11.5).strong().color(FAINT));
                egui::Grid::new("estatisticas_audio").num_columns(2).spacing([18.0, 6.0]).show(ui, |ui| {
                    stat(ui, tr("Codec", "Codec"), "Opus · 96 kbps · 48 kHz".into());
                    stat(ui, tr("Source", "Fonte"), if s.audio.is_empty() { "—".into() } else { s.audio.clone().into() });
                });
                ui.add_space(10.0);
                ui.label(RichText::new(format!("{} ({})", tr("VIEWERS", "ESPECTADORES"), s.viewers.len())).size(11.5).strong().color(FAINT));
                if s.viewers.is_empty() {
                    ui.label(RichText::new(tr("Nobody is watching yet.", "Ninguém assistindo ainda.")).color(FAINT));
                } else {
                    egui::Grid::new("estatisticas_espectadores").num_columns(5).spacing([14.0, 6.0]).striped(false).show(ui, |ui| {
                        for header in [tr("Viewer", "Espectador"), tr("Route", "Rota"), tr("Latency", "Latência"), tr("Loss", "Perda"), "Upload"] {
                            ui.label(RichText::new(header).size(12.0).color(FAINT));
                        }
                        ui.end_row();
                        for v in &s.viewers {
                            ui.label(RichText::new(short(&v.id)).monospace().size(12.5).color(TEXT)).on_hover_text(&v.id);
                            let (route, color) = link_label(v.route);
                            ui.label(RichText::new(route).size(12.5).color(color));
                            ui.label(latency_text(v.rtt_ms).size(12.5));
                            let loss_color = if v.loss_pct >= 2.0 { RED } else if v.loss_pct >= 0.5 { AMBER } else { TEXT };
                            ui.label(RichText::new(format!("{:.1}%", v.loss_pct)).size(12.5).color(loss_color));
                            ui.label(RichText::new(format!("{:.1} Mbps", v.upload_bps as f64 / 1e6)).size(12.5).color(TEXT));
                            ui.end_row();
                        }
                    });
                }
            });
        });
    }

    fn watch_page(&mut self, ui: &mut egui::Ui) {
        if self.texture.is_some() {
            self.draw_stream(ui);
            return;
        }

        if self.mode == Mode::Watching {
            ui.vertical_centered(|ui| {
                ui.add_space(ui.available_height() * 0.33);
                ui.add(egui::Spinner::new().size(36.0).color(ACCENT));
                ui.add_space(8.0);
                ui.label(RichText::new(&self.status).size(17.0).color(TEXT));
                ui.label(
                    RichText::new(tr("If it takes a while, check that they went live and added your ID.", "Se demorar, confira se a pessoa entrou ao vivo e adicionou o seu ID.")).color(MUTED),
                );
            });
            return;
        }

        // Cartão central para entrar numa transmissão.
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.12).min(70.0));
            ui.allocate_ui(egui::vec2(560.0_f32.min(ui.available_width()), 0.0), |ui| {
                egui::Frame::none().fill(BG_CARD).rounding(14.0).inner_margin(egui::Margin::same(28.0)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.vertical_centered(|ui| {
                        let (rect, _) = ui.allocate_exact_size(Vec2::splat(56.0), Sense::hover());
                        ui.painter().circle_filled(rect.center(), 28.0, ACCENT.gamma_multiply(0.25));
                        Icon::Eye.paint(ui, egui::Rect::from_center_size(rect.center(), Vec2::splat(26.0)), ACCENT_HOVER);
                        ui.add_space(6.0);
                        ui.label(RichText::new(tr("Join a stream", "Entrar em uma transmissão")).size(20.0).strong().color(TEXT));
                        ui.label(RichText::new(tr("The person must have added your ID first.", "A pessoa precisa ter adicionado o seu ID antes.")).color(MUTED));
                    });
                    ui.add_space(16.0);

                    step(ui, "1", tr("Send your ID to the person sharing", "Envie o seu ID para quem vai transmitir"));
                    ui.horizontal(|ui| {
                        ui.add_space(30.0);
                        let copied = self.just_copied();
                        let button = if copied {
                            Button::new(tr("Copied", "Copiado")).icon(Icon::Check).variant(Variant::Success)
                        } else {
                            Button::new(tr("Copy my ID", "Copiar meu ID")).icon(Icon::Copy)
                        };
                        if button.enabled(!self.my_id.is_empty()).show(ui).clicked() {
                            self.copy_my_id(ui.ctx());
                        }
                    });
                    ui.add_space(4.0);
                    step(ui, "2", tr("Wait for them to add you and go live", "Espere a pessoa adicionar você e entrar ao vivo"));
                    ui.add_space(4.0);
                    step(ui, "3", tr("Paste their ID", "Cole o ID dela"));
                    let mut go = false;
                    ui.horizontal(|ui| {
                        ui.add_space(30.0);
                        let input = ui.add(
                            egui::TextEdit::singleline(&mut self.peer_input)
                                .font(egui::TextStyle::Monospace)
                                .desired_width(ui.available_width() - 110.0)
                                .margin(egui::vec2(10.0, 8.0))
                                .hint_text(tr("Sharer's ID", "ID de quem transmite")),
                        );
                        go |= input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if Button::new(tr("Paste", "Colar")).icon(Icon::Paste).tooltip(tr("Paste the copied ID", "Cola o ID copiado")).show(ui).clicked() {
                            if let Some(text) = clipboard_text() {
                                self.peer_input = text.trim().to_string();
                            }
                        }
                    });
                    ui.add_space(14.0);
                    let ready = self.endpoint.is_some() && !self.peer_input.trim().is_empty();
                    let button = Button::new(tr("Watch", "Assistir")).icon(Icon::Play).primary().size(Size::Large).full_width();
                    go |= button.enabled(ready).show(ui).clicked();
                    if go && ready {
                        self.start_watch();
                    }
                });
            });
        });
    }

    /// Controles de quem assiste, no estilo de uma chamada: botões redondos centralizados.
    fn watch_controls(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            // Estatísticas à esquerda.
            if let Some(texture) = &self.texture {
                let [w, h] = texture.size();
                pill(ui, &format!("{w}×{h}"), BG_ACTIVE, TEXT, false);
                pill(ui, &format!("{} FPS", self.frame_times.len()), BG_ACTIVE, TEXT, false);
            }
            if let Some((kind, latency)) = self.link {
                let (text, color) = link_label(kind);
                let ms = latency.map(|l| format!(" · {l} ms")).unwrap_or_default();
                pill(ui, &format!("{text}{ms}"), color.gamma_multiply(0.25), color, false);
            }

            // Controles no centro.
            let controls_width = 46.0 * 5.0 + 12.0 * 5.0 + 120.0;
            let left = (ui.available_width() - controls_width) / 2.0 - 120.0;
            ui.add_space(left.max(8.0));
            ui.spacing_mut().item_spacing.x = 12.0;

            let silent = self.muted || self.volume_ui == 0.0;
            let mute = Button::round(if silent { Icon::Muted } else { Icon::Volume })
                .active(silent)
                .tooltip(if silent { tr("Unmute", "Ativar som") } else { tr("Mute", "Silenciar") });
            if mute.show(ui).clicked() {
                self.muted = !self.muted;
                self.apply_volume();
            }
            if ui.add(egui::Slider::new(&mut self.volume_ui, 0.0..=1.5).show_value(false)).changed() {
                self.muted = false;
                self.apply_volume();
            }
            let actual = Button::round(Icon::ActualSize)
                .active(self.actual_size)
                .tooltip(tr("Actual size: every pixel of the stream, no downscaling (sharpest text)", "Tamanho real: cada pixel da transmissão sem reduzir (texto mais nítido)"));
            if actual.show(ui).clicked() {
                self.actual_size = !self.actual_size;
            }
            let stats = Button::round(Icon::Activity)
                .active(self.stats_open)
                .tooltip(tr("Stream stats (codec, frame rate, bitrate, latency)", "Estatísticas (codec, fps, bitrate, latência)"));
            if stats.show(ui).clicked() {
                self.stats_open = !self.stats_open;
            }
            let full = Button::round(if self.fullscreen { Icon::Minimize } else { Icon::Maximize }).tooltip(tr("Full screen (Esc to exit)", "Tela cheia (Esc para sair)"));
            if full.show(ui).clicked() {
                let on = !self.fullscreen;
                self.set_fullscreen(ui.ctx(), on);
            }
            if Button::round(Icon::Leave).danger().tooltip(tr("Leave stream", "Sair da transmissão")).show(ui).clicked() {
                self.stop();
            }
        });
    }
}

/// Linha "nome  valor" das tabelas de estatísticas.
fn stat(ui: &mut egui::Ui, key: &str, value: RichText) {
    ui.label(RichText::new(key).color(MUTED));
    ui.label(value);
    ui.end_row();
}

/// Latência colorida: verde até 80 ms, âmbar até 200 ms, vermelho acima.
fn latency_text(ms: u32) -> RichText {
    let color = if ms == 0 {
        FAINT
    } else if ms <= 80 {
        GREEN
    } else if ms <= 200 {
        AMBER
    } else {
        RED
    };
    RichText::new(if ms == 0 { "—".to_string() } else { format!("{ms} ms") }).color(color)
}

fn link_label(kind: LinkKind) -> (&'static str, Color32) {
    match kind {
        LinkKind::Direct => (tr("Direct connection", "Conexão direta"), GREEN),
        LinkKind::Mixed => (tr("Connecting directly...", "Conectando direto..."), AMBER),
        LinkKind::Relay => (tr("Via server", "Via servidor"), AMBER),
        LinkKind::Unknown => (tr("Unknown", "Desconhecida"), FAINT),
    }
}

fn step(ui: &mut egui::Ui, number: &str, text: &str) {
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(22.0), Sense::hover());
        ui.painter().circle_filled(rect.center(), 11.0, BG_ACTIVE);
        ui.painter().text(rect.center(), Align2::CENTER_CENTER, number, FontId::proportional(12.0), TEXT);
        ui.add_space(2.0);
        ui.label(RichText::new(text).size(14.5).color(TEXT));
    });
}

/// Corta um texto para caber numa largura aproximada (com "…").
fn ellipsize(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let cut: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{}…", cut.trim_end())
}

/// Miniatura clicável (tela ou app), com borda de destaque quando escolhida.
fn tile(ui: &mut egui::Ui, thumb: Option<&egui::TextureHandle>, title: &str, detail: &str, selected: bool) -> egui::Response {
    let pad = 8.0;
    let size = egui::vec2(THUMB.x + pad * 2.0, THUMB.y + pad * 2.0 + 40.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let hovered = response.hovered();
    let p = ui.painter();
    p.rect_filled(rect, Rounding::same(10.0), if hovered || selected { BG_HOVER } else { BG_SIDE });
    if selected {
        p.rect_stroke(rect, Rounding::same(10.0), Stroke::new(2.0_f32, ACCENT));
    }
    let image_rect = egui::Rect::from_min_size(rect.min + Vec2::splat(pad), THUMB);
    match thumb {
        Some(texture) => {
            // Mantém a proporção (janelas não são 16:9) e centraliza na área da miniatura.
            let size = texture.size_vec2();
            let scale = (THUMB.x / size.x).min(THUMB.y / size.y);
            let fitted = egui::Rect::from_center_size(image_rect.center(), size * scale);
            p.rect_filled(image_rect, Rounding::same(6.0), BG_INPUT);
            egui::Image::from_texture(texture).rounding(6.0).paint_at(ui, fitted);
        }
        None => {
            p.rect_filled(image_rect, Rounding::same(6.0), BG_INPUT);
            p.text(image_rect.center(), Align2::CENTER_CENTER, tr("no preview", "sem prévia"), FontId::proportional(12.0), FAINT);
        }
    }
    let p = ui.painter();
    let text_y = image_rect.bottom() + 12.0;
    p.text(egui::pos2(rect.left() + pad + 2.0, text_y), Align2::LEFT_TOP, ellipsize(title, 24), FontId::proportional(14.0), TEXT);
    p.text(egui::pos2(rect.left() + pad + 2.0, text_y + 17.0), Align2::LEFT_TOP, ellipsize(detail, 30), FontId::proportional(11.5), FAINT);
    if selected {
        let c = egui::pos2(rect.right() - pad - 10.0, text_y + 12.0);
        p.circle_filled(c, 10.0, ACCENT);
        Icon::Check.paint(ui, egui::Rect::from_center_size(c, Vec2::splat(13.0)), Color32::WHITE);
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_events(ctx);
        if self.mode == Mode::Watching {
            // mantém o contador de FPS atualizado mesmo com a imagem parada
            ctx.request_repaint_after(Duration::from_millis(500));
        }

        if self.fullscreen && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.set_fullscreen(ctx, false);
        }

        // Tela cheia: só a imagem, em fundo preto.
        if self.fullscreen && self.texture.is_some() {
            egui::CentralPanel::default()
                .frame(egui::Frame::none().fill(Color32::BLACK))
                .show(ctx, |ui| self.watch_page(ui));
            return;
        }

        egui::SidePanel::left("lateral")
            .exact_width(260.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(egui::Frame::none().fill(BG_SIDE))
            .show(ctx, |ui| self.sidebar(ui));

        egui::CentralPanel::default().frame(egui::Frame::none().fill(BG_MAIN)).show(ctx, |ui| {
            egui::TopBottomPanel::top("cabecalho")
                .frame(egui::Frame::none().fill(BG_MAIN).inner_margin(egui::Margin { left: 24.0, right: 24.0, top: 18.0, bottom: 14.0 }))
                .show_separator_line(true)
                .show_inside(ui, |ui| self.page_header(ui));

            let watching_video = self.tab == Tab::Watch && self.mode == Mode::Watching;
            if self.tab == Tab::Share || watching_video {
                egui::TopBottomPanel::bottom("acoes")
                    .frame(egui::Frame::none().fill(BG_SIDE).inner_margin(egui::Margin::symmetric(24.0, 12.0)))
                    .show_separator_line(false)
                    .show_inside(ui, |ui| match self.tab {
                        Tab::Share => self.share_action_bar(ui),
                        Tab::Watch => self.watch_controls(ui),
                    });
            }

            let content_fill = if watching_video && self.texture.is_some() { BG_DEEP } else { BG_MAIN };
            let margin = if watching_video { 0.0 } else { 24.0 };
            egui::CentralPanel::default()
                .frame(egui::Frame::none().fill(content_fill).inner_margin(egui::Margin::same(margin)))
                .show_inside(ui, |ui| match self.tab {
                    Tab::Share => self.share_page(ui),
                    Tab::Watch => self.watch_page(ui),
                });
        });

        if self.filter_open {
            self.filter_window(ctx);
        }
    }
}
