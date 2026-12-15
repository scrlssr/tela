//! tela — compartilhamento de tela P2P, criptografado e autenticado.
//!
//! Salas como uma call do Discord: quem tem o convite entra, vê quem está lá e
//! quem está ao vivo, e assiste a uma ou várias transmissões ao mesmo tempo.
//! Cada execução gera um par de chaves novo; a identidade de cada membro é a chave
//! pública dele, provada no handshake TLS e nas mensagens assinadas da sala.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")] // sem console no Windows (release)

mod audio;
mod config;
mod diag;
#[cfg(windows)]
mod dxgi;
mod encoder;
#[cfg(target_os = "linux")]
mod ffmpeg_encoder;
mod i18n;
#[cfg(windows)]
mod mf;
mod net;
mod room;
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
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, Color32, FontId, RichText, Rounding, Sense, Stroke, Vec2};
use iroh::NodeId;

use audio::AudioSource;
use net::ShareState;
use ui::theme::*;
use ui::{avatar_named, card, pill, segmented, side_label, Button, Icon, Size, Variant};
use i18n::{tr, Lang};
use video::ScreenInfo;

fn main() -> eframe::Result<()> {
    if std::env::args().any(|a| a == "--diag-encoder") {
        diag::run();
        return Ok(());
    }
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
    Ready(net::Network),
    Fatal(String),
    /// Status da sua transmissão.
    Status(String),
    /// IDs completos de quem está assistindo a sua transmissão agora.
    Viewers(Vec<String>),
    /// A sua transmissão terminou sozinha (com o erro, se houve).
    ShareEnded(Option<String>),
    Screens(Result<Vec<ScreenInfo>, String>),
    /// Janelas abertas que dá para compartilhar sozinhas.
    Windows(Result<Vec<video::WindowInfo>, String>),
    /// Programas para o filtro de chat de voz.
    Processes(Vec<ProcRow>),
    /// Wayland: apps tocando som (para o som "só deste app").
    AudioApps(Vec<String>),
    /// Estatísticas da sua transmissão.
    ShareStats(net::ShareStats),
    /// Membros da sala (sem você), quem está ao vivo primeiro. Marcado com o tópico da
    /// sala, para descartar mensagens atrasadas de uma sala de onde você já saiu.
    Members([u8; 32], Vec<room::Member>),
    RoomError([u8; 32], String),
    /// Eventos de uma transmissão que você está assistindo (pelo ID de quem transmite).
    StreamStatus(NodeId, String),
    StreamLink(NodeId, LinkKind, Option<u128>),
    StreamStats(NodeId, net::WatchStats),
    StreamEnded(NodeId, Option<String>),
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

/// Último frame decodificado de uma transmissão, esperando a interface. Só o mais
/// recente importa: um frame novo substitui o que ainda não foi mostrado.
///
/// Os frames NÃO passam pelo canal de eventos: ele não tem limite, e a interface só
/// o lê quando redesenha. Com a janela minimizada ou escondida ela para de redesenhar,
/// e frames de ~8 MB (1080p RGBA) se acumulavam a 60 por segundo, chegando a GBs de RAM.
#[derive(Default)]
pub struct FrameSlot {
    image: Option<egui::ColorImage>,
    /// Horário de chegada dos frames do último segundo (para o FPS). Limitado a 1 s.
    arrivals: VecDeque<Instant>,
}

/// O que uma transmissão assistida usa para falar com a interface.
#[derive(Clone)]
pub struct StreamSink {
    id: NodeId,
    n: Notifier,
    frame: Arc<Mutex<FrameSlot>>,
}

impl StreamSink {
    pub fn status(&self, text: impl Into<String>) {
        self.n.emit(Event::StreamStatus(self.id, text.into()));
    }
    pub fn link(&self, kind: LinkKind, latency: Option<u128>) {
        self.n.emit(Event::StreamLink(self.id, kind, latency));
    }
    pub fn stats(&self, stats: net::WatchStats) {
        self.n.emit(Event::StreamStats(self.id, stats));
    }
    /// Entrega um frame decodificado (substitui o anterior se ele ainda não foi mostrado).
    pub fn frame(&self, image: egui::ColorImage) {
        {
            let mut slot = self.frame.lock().unwrap();
            slot.image = Some(image);
            let now = Instant::now();
            slot.arrivals.push_back(now);
            while slot.arrivals.front().is_some_and(|t| now.duration_since(*t) > Duration::from_secs(1)) {
                slot.arrivals.pop_front();
            }
        }
        self.n.ctx.request_repaint();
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

/// Uma transmissão que você está assistindo.
struct Stream {
    id: NodeId,
    task: tokio::task::JoinHandle<()>,
    frame: Arc<Mutex<FrameSlot>>,
    texture: Option<egui::TextureHandle>,
    frame_times: VecDeque<Instant>,
    status: String,
    link: Option<(LinkKind, Option<u128>)>,
    stats: Option<net::WatchStats>,
    volume: Arc<AtomicU32>,
    volume_ui: f32,
    muted: bool,
}

impl Stream {
    fn apply_volume(&self) {
        let value = if self.muted { 0.0 } else { self.volume_ui };
        self.volume.store(value.to_bits(), Ordering::Relaxed);
    }
}

/// O que fazer com as transmissões depois de desenhá-las (não dá para mudar a lista no meio).
enum StreamAction {
    Focus(NodeId),
    Unfocus,
    Close(NodeId),
    ToggleMute(NodeId),
    SetVolume(NodeId, f32),
    Fullscreen,
}

struct App {
    rt: tokio::runtime::Runtime,
    notifier: Notifier,
    events: Receiver<Event>,
    net: Option<net::Network>,
    my_id: String,
    status: String,
    status_error: bool,
    /// Aviso passageiro no cabeçalho (ex.: "Ana encerrou a transmissão").
    notice: Option<(String, Instant)>,
    copied_at: Option<Instant>,
    tab: Tab,

    // você
    display_name: String,
    /// Nome sendo editado no painel do usuário (e se falta dar foco no campo).
    name_edit: Option<String>,
    name_focus: bool,

    // sala
    room: Option<room::RoomHandle>,
    members: Vec<room::Member>,
    room_name_input: String,
    room_code_input: String,
    room_error: Option<String>,

    // transmitir
    sharing: bool,
    share_session: Option<tokio::task::JoinHandle<()>>,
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
    /// Painel de estatísticas aberto (nos dois lados).
    stats_open: bool,
    /// Qualidade escolhida: índice em video::RESOLUTIONS e fps.
    res_choice: u32,
    fps_choice: u32,
    /// Mostrar o cursor na transmissão (salvo entre aberturas do app).
    show_cursor: bool,

    // assistir
    streams: Vec<Stream>,
    /// Transmissão em destaque (as outras ficam numa faixa embaixo). None = grade.
    focused: Option<NodeId>,
    fullscreen: bool,
    /// Em destaque: mostrar em tamanho real (1 pixel da transmissão = 1 pixel da tela).
    actual_size: bool,
}

/// Nome inicial aleatório (ex.: "Raposa Azul 42"), até a pessoa escolher outro.
/// Não usa o nome do usuário do sistema: ele iria para todos da sala sem a pessoa ter escolhido.
fn default_name() -> String {
    use rand::seq::SliceRandom;
    const ANIMALS: [(&str, &str); 12] = [
        ("Fox", "Raposa"), ("Owl", "Coruja"), ("Panda", "Panda"), ("Otter", "Lontra"),
        ("Tiger", "Tigre"), ("Falcon", "Falcão"), ("Wolf", "Lobo"), ("Koala", "Coala"),
        ("Dolphin", "Golfinho"), ("Lynx", "Lince"), ("Toucan", "Tucano"), ("Jaguar", "Onça"),
    ];
    // Cores que combinam com qualquer animal acima nos dois idiomas (sem concordância de gênero).
    const COLORS: [(&str, &str); 8] = [
        ("Blue", "Azul"), ("Green", "Verde"), ("Gray", "Cinza"), ("Pink", "Rosa"),
        ("Violet", "Violeta"), ("Orange", "Laranja"), ("Silver", "Prata"), ("Teal", "Turquesa"),
    ];
    let mut rng = rand::thread_rng();
    let (animal_en, animal_pt) = *ANIMALS.choose(&mut rng).unwrap();
    let (color_en, color_pt) = *COLORS.choose(&mut rng).unwrap();
    let number: u32 = rand::Rng::gen_range(&mut rng, 10..100);
    match i18n::lang() {
        Lang::En => format!("{color_en} {animal_en} {number}"),
        Lang::Pt => format!("{animal_pt} {color_pt} {number}"),
    }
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
            match net::start_network().await {
                Ok(network) => n.emit(Event::Ready(network)),
                Err(e) => n.emit(Event::Fatal(format!("{}{e:#}", tr("Network error: ", "Erro ao iniciar a rede: ")))),
            }
        });

        let display_name = config::read("name.txt")
            .map(|n| n.trim().chars().take(room::MAX_NAME).collect::<String>())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| {
                // Sorteado uma vez e salvo: a pessoa continua com o mesmo nome nas próximas aberturas.
                let name = default_name();
                config::write("name.txt", &name);
                name
            });
        let mut app = Self {
            rt,
            notifier,
            events,
            net: None,
            my_id: String::new(),
            status: tr("Connecting to the network...", "Conectando à rede...").into(),
            status_error: false,
            notice: None,
            copied_at: None,
            tab: Tab::Share,
            display_name,
            name_edit: None,
            name_focus: false,
            room: None,
            members: Vec::new(),
            room_name_input: String::new(),
            room_code_input: String::new(),
            room_error: None,
            sharing: false,
            share_session: None,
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
            stats_open: false,
            res_choice: 1, // 1080p
            fps_choice: 30,
            // Ligado por padrão; só fica desligado se a pessoa desligou da última vez.
            show_cursor: config::read("show_cursor.txt").map_or(true, |v| v.trim() != "0"),
            streams: Vec::new(),
            focused: None,
            fullscreen: false,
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

    /// Copia o código de convite da sala (com os membros online como pontos de entrada).
    fn copy_invite(&mut self, ctx: &egui::Context) {
        let (Some(room), Ok(me)) = (&self.room, self.my_id.parse::<NodeId>()) else { return };
        ctx.copy_text(room.invite(me, &self.members));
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

    fn presence(&self) -> room::Presence {
        room::Presence { name: self.display_name.clone(), sharing: self.sharing }
    }

    /// Anuncia na sala o seu nome e se está ao vivo.
    fn sync_presence(&self) {
        if let Some(room) = &self.room {
            room.set_presence(self.presence());
        }
    }

    fn default_room_name(&self) -> String {
        match i18n::lang() {
            Lang::En => format!("{}'s room", self.display_name),
            Lang::Pt => format!("Sala de {}", self.display_name),
        }
    }

    fn create_room(&mut self) {
        let typed: String = self.room_name_input.trim().chars().take(40).collect();
        let name = if typed.is_empty() { self.default_room_name() } else { typed };
        self.room_name_input.clear();
        self.enter_room(room::Ticket::new_room(name));
    }

    fn join_room(&mut self) {
        match room::Ticket::decode(&self.room_code_input) {
            Ok(ticket) => {
                self.room_code_input.clear();
                self.enter_room(ticket);
            }
            Err(e) => self.room_error = Some(format!("{e:#}")),
        }
    }

    fn enter_room(&mut self, ticket: room::Ticket) {
        let Some(net) = self.net.clone() else { return };
        self.leave_room();
        self.room_error = None;
        let key = net.endpoint.secret_key().clone();
        self.room = Some(room::RoomHandle::join(&self.rt, net.gossip.clone(), key, ticket, self.presence(), self.notifier.clone()));
        self.tab = Tab::Share;
    }

    /// Sai da sala: encerra a sua transmissão e fecha as que você assistia.
    fn leave_room(&mut self) {
        if self.sharing {
            self.stop_share(tr("Stream ended.", "Transmissão encerrada.").into(), false);
        }
        for id in self.streams.iter().map(|s| s.id).collect::<Vec<_>>() {
            self.close_stream(id);
        }
        if let Some(room) = self.room.take() {
            room.leave(&self.rt);
        }
        self.members.clear();
        self.share_state.set_allowed(HashSet::new());
    }

    /// Nome de um membro da sala (ou o ID curto, se ele já saiu).
    fn member_name(&self, id: &NodeId) -> String {
        match self.members.iter().find(|m| m.id == *id) {
            Some(m) if !m.name.is_empty() => m.name.clone(),
            _ => short(&id.to_string()),
        }
    }

    fn member_name_str(&self, id: &str) -> String {
        match id.parse::<NodeId>() {
            Ok(id) => self.member_name(&id),
            Err(_) => short(id),
        }
    }

    fn show_notice(&mut self, text: String) {
        self.notice = Some((text, Instant::now()));
    }

    fn start_share(&mut self) {
        let Some(net) = self.net.clone() else {
            return;
        };
        if self.room.is_none() {
            return;
        }
        if let Some(id) = self.selected_screen {
            self.share_state.screen.store(id, Ordering::Relaxed);
        }
        self.apply_target();
        self.share_state.res.store(self.res_choice, Ordering::Relaxed);
        self.share_state.fps.store(self.fps_choice, Ordering::Relaxed);
        self.share_state.show_cursor.store(self.show_cursor, Ordering::Relaxed);
        // Quem pode assistir: quem está na sala (atualizado a cada mudança de membros).
        self.share_state.set_allowed(self.members.iter().map(|m| m.id).collect());
        let (state, source, n) = (self.share_state.clone(), self.audio_source, self.notifier.clone());
        self.share_session = Some(self.rt.spawn(async move {
            let result = net::share(net, state, source, n.clone()).await;
            n.emit(Event::ShareEnded(result.err().map(|e| format!("{e:#}"))));
        }));
        self.viewers.clear();
        self.share_stats = None;
        self.sharing = true;
        self.set_status(tr("Starting capture...", "Iniciando captura..."), false);
        self.sync_presence();
    }

    /// Abre a transmissão de um membro da sala (ao lado das que já estão abertas).
    fn open_stream(&mut self, id: NodeId) {
        self.tab = Tab::Watch;
        if self.streams.iter().any(|s| s.id == id) {
            return;
        }
        let Some(net) = &self.net else { return };
        let frame = Arc::new(Mutex::new(FrameSlot::default()));
        let volume = Arc::new(AtomicU32::new(1.0f32.to_bits()));
        let sink = StreamSink { id, n: self.notifier.clone(), frame: frame.clone() };
        let (endpoint, vol, n) = (net.endpoint.clone(), volume.clone(), self.notifier.clone());
        let task = self.rt.spawn(async move {
            let result = net::watch(endpoint, id, vol, sink).await;
            n.emit(Event::StreamEnded(id, result.err().map(|e| format!("{e:#}"))));
        });
        self.streams.push(Stream {
            id,
            task,
            frame,
            texture: None,
            frame_times: VecDeque::new(),
            status: tr("Connecting...", "Conectando...").into(),
            link: None,
            stats: None,
            volume,
            volume_ui: 1.0,
            muted: false,
        });
    }

    /// Fecha uma transmissão (a conexão, o decodificador e o áudio dela param juntos).
    fn close_stream(&mut self, id: NodeId) {
        if let Some(i) = self.streams.iter().position(|s| s.id == id) {
            self.streams.remove(i).task.abort();
        }
        if self.focused == Some(id) {
            self.focused = None;
        }
    }

    fn toggle_stream(&mut self, id: NodeId) {
        if self.streams.iter().any(|s| s.id == id) {
            self.close_stream(id);
        } else {
            self.open_stream(id);
        }
    }

    /// Encerra a sua transmissão (quem assistia é desconectado).
    fn stop_share(&mut self, status: String, error: bool) {
        if let Some(session) = self.share_session.take() {
            session.abort(); // derruba conexões; captura, encoder e áudio param sozinhos
        }
        self.sharing = false;
        self.viewers.clear();
        self.share_stats = None;
        self.set_status(status, error);
        self.sync_presence();
    }

    fn set_fullscreen(&mut self, ctx: &egui::Context, on: bool) {
        self.fullscreen = on;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
    }

    fn handle_events(&mut self, ctx: &egui::Context) {
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::Ready(network) => {
                    self.my_id = network.endpoint.node_id().to_string();
                    self.net = Some(network);
                    self.set_status("Online", false);
                }
                Event::Fatal(e) => self.set_status(e, true),
                Event::Status(s) if self.sharing => self.set_status(s, false),
                Event::Viewers(list) if self.sharing => self.viewers = list.into_iter().collect(),
                Event::ShareEnded(error) if self.sharing => match error {
                    Some(e) => self.stop_share(format!("{}{e}", tr("Error: ", "Erro: ")), true),
                    None => self.stop_share(tr("Stream ended.", "Transmissão encerrada.").into(), false),
                },
                Event::ShareStats(s) if self.sharing => self.share_stats = Some(s),
                Event::Screens(result) => self.on_screens(ctx, result),
                Event::Windows(result) => self.on_windows(ctx, result),
                Event::AudioApps(apps) => self.audio_apps = apps,
                Event::Processes(rows) => {
                    self.processes = rows;
                    self.processes_loading = false;
                }
                Event::Members(topic, list) if self.room.as_ref().is_some_and(|r| r.ticket.topic == topic) => {
                    // Quem saiu da sala perde o acesso à sua transmissão na hora.
                    self.share_state.set_allowed(list.iter().map(|m| m.id).collect());
                    self.members = list;
                }
                Event::RoomError(topic, e) if self.room.as_ref().is_some_and(|r| r.ticket.topic == topic) => {
                    self.set_status(format!("{}{e}", tr("Room: ", "Sala: ")), true);
                }
                Event::StreamStatus(id, text) => {
                    if let Some(s) = self.streams.iter_mut().find(|s| s.id == id) {
                        s.status = text;
                    }
                }
                Event::StreamLink(id, kind, latency) => {
                    if let Some(s) = self.streams.iter_mut().find(|s| s.id == id) {
                        s.link = Some((kind, latency));
                    }
                }
                Event::StreamStats(id, stats) => {
                    if let Some(s) = self.streams.iter_mut().find(|s| s.id == id) {
                        s.stats = Some(stats);
                    }
                }
                Event::StreamEnded(id, error) => {
                    if self.streams.iter().any(|s| s.id == id) {
                        let name = self.member_name(&id);
                        self.close_stream(id);
                        self.show_notice(match error {
                            Some(e) => format!("{name}: {e}"),
                            None => match i18n::lang() {
                                Lang::En => format!("{name} ended the stream."),
                                Lang::Pt => format!("{name} encerrou a transmissão."),
                            },
                        });
                    }
                }
                _ => {} // eventos atrasados de uma sessão que já acabou
            }
        }

        // Só o frame mais recente de cada transmissão importa (os que chegaram entre um
        // desenho e outro foram substituídos).
        // Mipmaps: quando o quadro é menor que a transmissão, a redução fica suave
        // em vez de "picotar" as letras.
        let options = egui::TextureOptions { mipmap_mode: Some(egui::TextureFilter::Linear), ..egui::TextureOptions::LINEAR };
        for s in &mut self.streams {
            let image = {
                let mut slot = s.frame.lock().unwrap();
                s.frame_times.extend(slot.arrivals.drain(..));
                slot.image.take()
            };
            if let Some(image) = image {
                match &mut s.texture {
                    Some(texture) => texture.set(image, options),
                    None => {
                        s.texture = Some(ctx.load_texture(format!("transmissao-{}", s.id), image, options));
                        s.status = tr("Watching", "Assistindo").into();
                    }
                }
            }
            // FPS: frames recebidos no último segundo.
            while s.frame_times.front().is_some_and(|t| t.elapsed() > Duration::from_secs(1)) {
                s.frame_times.pop_front();
            }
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
                if !self.sharing {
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
        // Painel do usuário, fixo embaixo (avatar, nome e status), como no Discord.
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

                if self.room.is_none() {
                    side_label(ui, tr("Room", "Sala"));
                    ui.label(RichText::new(tr("You're not in a room yet. Create one or paste an invite code.", "Você ainda não está numa sala. Crie uma ou cole um código de convite.")).size(12.5).color(FAINT));
                    return;
                }

                side_label(ui, tr("Navigation", "Navegação"));
                let live = self.sharing.then_some((tr("LIVE", "AO VIVO"), RED));
                if self.nav_item(ui, Icon::Monitor, tr("Share screen", "Transmitir tela"), Tab::Share, live) {
                    self.tab = Tab::Share;
                }
                let count = self.streams.len().to_string();
                let watching = (!self.streams.is_empty()).then_some((count.as_str(), ACCENT));
                if self.nav_item(ui, Icon::Grid, tr("Streams", "Transmissões"), Tab::Watch, watching) {
                    self.tab = Tab::Watch;
                }
                ui.add_space(12.0);
                self.room_section(ui);
            });
    }

    /// Item de navegação: ícone + nome, destaque quando selecionado.
    fn nav_item(&self, ui: &mut egui::Ui, icon: Icon, label: &str, tab: Tab, badge: Option<(&str, Color32)>) -> bool {
        let selected = self.tab == tab;
        let enabled = true;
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

    /// A sala, como um canal de voz do Discord: o nome, o convite e quem está lá.
    /// Quem está ao vivo tem o selo vermelho; clicar abre (ou fecha) a transmissão.
    fn room_section(&mut self, ui: &mut egui::Ui) {
        let Some(room) = &self.room else { return };
        let room_name = room.ticket.name.clone();
        let mut leave = false;
        let mut copy = false;
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::hover());
            Icon::Users.paint(ui, rect, MUTED);
            ui.label(RichText::new(ellipsize(&room_name, 16)).size(15.0).strong().color(TEXT)).on_hover_text(&room_name);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if Button::icon_only(Icon::LeaveRoom).ghost().size(Size::Small).tooltip(tr("Leave room", "Sair da sala")).show(ui).clicked() {
                    leave = true;
                }
                let copied = self.just_copied();
                let (icon, tip) = if copied {
                    (Icon::Check, tr("Invite copied! Send it to whoever you want in the room.", "Convite copiado! Envie para quem você quer na sala."))
                } else {
                    (Icon::UserPlus, tr("Copy invite code", "Copiar código de convite"))
                };
                let button = Button::icon_only(icon).size(Size::Small).tooltip(tip);
                let button = if copied { button.variant(Variant::Success) } else { button.ghost() };
                if button.show(ui).clicked() {
                    copy = true;
                }
            });
        });
        if copy {
            self.copy_invite(ui.ctx());
        }
        if leave {
            self.leave_room();
            return;
        }
        ui.add_space(8.0);
        side_label(ui, &format!("{} — {}", tr("In the room", "Na sala"), self.members.len() + 1));

        let mut clicked_me = false;
        let mut toggle = None;
        egui::ScrollArea::vertical().auto_shrink([false, true]).show(ui, |ui| {
            // Você primeiro.
            let me = self.my_id.clone();
            let sub = if self.sharing {
                match i18n::lang() {
                    Lang::En => format!("you · {} watching", self.viewers.len()),
                    Lang::Pt => format!("você · {} assistindo", self.viewers.len()),
                }
            } else {
                tr("you", "você").to_string()
            };
            if self.member_row(ui, &me, &self.display_name.clone(), &sub, self.sharing, false).clicked() {
                clicked_me = true;
            }
            for m in self.members.clone() {
                let watching = self.streams.iter().any(|s| s.id == m.id);
                let sub = match (m.sharing, watching) {
                    (true, true) => tr("watching", "assistindo"),
                    (true, false) => tr("streaming · click to watch", "transmitindo · clique para ver"),
                    (false, _) => tr("in the room", "na sala"),
                };
                let row = self.member_row(ui, &m.id.to_string(), &m.name, sub, m.sharing, watching);
                if m.sharing && row.clicked() {
                    toggle = Some(m.id);
                }
            }
            if self.members.is_empty() {
                ui.add_space(6.0);
                ui.label(RichText::new(tr("Nobody else yet. Copy the invite (the + button above) and send it to your friends.", "Ninguém mais ainda. Copie o convite (o botão + acima) e envie para os seus amigos.")).size(12.0).color(FAINT));
            }
        });
        if clicked_me {
            self.tab = Tab::Share;
        }
        if let Some(id) = toggle {
            self.toggle_stream(id);
        }
    }

    /// Linha de um membro: avatar, nome, situação e o selo AO VIVO.
    fn member_row(&self, ui: &mut egui::Ui, id: &str, name: &str, sub: &str, live: bool, watching: bool) -> egui::Response {
        let (rect, row) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 44.0), Sense::click());
        let hovered = row.hovered();
        let p = ui.painter();
        if watching {
            p.rect_filled(rect, Rounding::same(8.0), BG_ACTIVE);
            let bar = egui::Rect::from_min_size(rect.left_top() + egui::vec2(0.0, 12.0), egui::vec2(3.0, 20.0));
            p.rect_filled(bar, Rounding::same(2.0), ACCENT);
        } else if hovered {
            p.rect_filled(rect, Rounding::same(8.0), BG_HOVER);
        }
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect.shrink2(egui::vec2(8.0, 6.0))).layout(egui::Layout::left_to_right(egui::Align::Center)));
        let ring = if watching { BG_ACTIVE } else if hovered { BG_HOVER } else { BG_SIDE };
        avatar_named(&mut child, id, name, 30.0, Some(GREEN), ring);
        child.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.label(RichText::new(ellipsize(name, 16)).size(13.5).color(TEXT));
            let color = if watching { GREEN } else { FAINT };
            ui.label(RichText::new(sub).size(11.0).color(color));
        });
        if live {
            child.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if watching {
                    let (r, _) = ui.allocate_exact_size(Vec2::splat(15.0), Sense::hover());
                    Icon::Eye.paint(ui, r, ACCENT_HOVER);
                }
                pill(ui, tr("LIVE", "AO VIVO"), RED, Color32::WHITE, false);
            });
        }
        let tip = match (live, watching) {
            (true, true) => tr("Click to stop watching", "Clique para parar de assistir"),
            (true, false) => tr("Click to watch", "Clique para assistir"),
            _ => "",
        };
        if tip.is_empty() { row } else { row.on_hover_text(tip).on_hover_cursor(egui::CursorIcon::PointingHand) }
    }

    fn user_panel(&mut self, ui: &mut egui::Ui) {
        enum NameAction {
            None,
            Start,
            Commit(String),
            Cancel,
        }
        let mut action = NameAction::None;
        ui.horizontal(|ui| {
            if self.my_id.is_empty() {
                ui.spinner();
                ui.label(RichText::new(tr("Connecting...", "Conectando...")).color(MUTED));
                return;
            }
            let status = if self.status_error { RED } else { GREEN };
            avatar_named(ui, &self.my_id, &self.display_name, 36.0, Some(status), BG_DEEP);
            if let Some(text) = &mut self.name_edit {
                let input = ui.add(
                    egui::TextEdit::singleline(text)
                        .desired_width(ui.available_width() - 40.0)
                        .char_limit(room::MAX_NAME)
                        .margin(egui::vec2(8.0, 6.0))
                        .hint_text(tr("Your name", "Seu nome")),
                );
                if self.name_focus {
                    input.request_focus();
                    self.name_focus = false;
                }
                let cancel = ui.input(|i| i.key_pressed(egui::Key::Escape));
                let save = Button::icon_only(Icon::Check).size(Size::Small).tooltip(tr("Save", "Salvar")).show(ui).clicked();
                if cancel {
                    action = NameAction::Cancel;
                } else if save || input.lost_focus() {
                    action = NameAction::Commit(text.clone());
                }
                return;
            }
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.label(RichText::new(ellipsize(&self.display_name, 16)).size(14.0).strong().color(TEXT));
                let sub = match &self.room {
                    Some(room) => ellipsize(&room.ticket.name, 20),
                    None => tr("Online", "Online").to_string(),
                };
                ui.label(RichText::new(sub).size(11.5).color(FAINT));
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if Button::icon_only(Icon::Pencil).ghost().size(Size::Small).tooltip(tr("Change your name", "Mudar seu nome")).show(ui).clicked() {
                    action = NameAction::Start;
                }
            });
        });
        match action {
            NameAction::None => {}
            NameAction::Start => {
                self.name_edit = Some(self.display_name.clone());
                self.name_focus = true;
            }
            NameAction::Cancel => self.name_edit = None,
            NameAction::Commit(text) => {
                let name: String = text.trim().chars().take(room::MAX_NAME).collect();
                if !name.is_empty() {
                    config::write("name.txt", &name);
                    self.display_name = name;
                    self.sync_presence();
                }
                self.name_edit = None;
            }
        }
    }

    // ───────────────────────────── conteúdo ─────────────────────────────

    /// Cabeçalho da área principal: título da página e o status atual.
    fn page_header(&self, ui: &mut egui::Ui) {
        let (title, subtitle) = if self.room.is_none() {
            (tr("Welcome", "Bem-vindo"), tr("Create a room or join one with an invite code.", "Crie uma sala ou entre em uma com um código de convite."))
        } else {
            match (self.tab, self.sharing) {
                (Tab::Share, true) => (tr("Share screen", "Transmitir tela"), tr("You're live. You can switch screen and quality without stopping.", "Você está ao vivo. Dá para trocar tela e qualidade sem parar.")),
                (Tab::Share, false) => (tr("Share screen", "Transmitir tela"), tr("Pick a screen and go live. Everyone in the room can watch.", "Escolha a tela e entre ao vivo. Todos na sala podem assistir.")),
                (Tab::Watch, _) if self.streams.is_empty() => (tr("Streams", "Transmissões"), tr("Click someone who's LIVE in the sidebar to watch.", "Clique em alguém AO VIVO na barra lateral para assistir.")),
                (Tab::Watch, _) => (tr("Streams", "Transmissões"), tr("Double-click a stream to focus it, and again for full screen.", "Clique duas vezes numa transmissão para destacá-la, e de novo para tela cheia.")),
            }
        };
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(RichText::new(title).size(20.0).strong().color(TEXT));
            ui.label(RichText::new(subtitle).size(13.0).color(MUTED));
            // Erros continuam aparecendo (conexão caiu...), só que sem o selo.
            if self.status_error {
                ui.label(RichText::new(&self.status).size(13.0).color(RED));
            }
            if let Some((text, at)) = &self.notice {
                if at.elapsed() < Duration::from_secs(6) {
                    ui.label(RichText::new(text).size(13.0).color(AMBER));
                }
            }
        });
    }

    /// Fora de uma sala: criar uma ou entrar com um convite.
    fn welcome_page(&mut self, ui: &mut egui::Ui) {
        let ready = self.net.is_some();
        let mut create = false;
        let mut join = false;
        let default_name = self.default_room_name();
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space((ui.available_height() * 0.08).min(50.0));
                ui.allocate_ui(egui::vec2(600.0_f32.min(ui.available_width()), 0.0), |ui| {
                    ui.spacing_mut().item_spacing.y = 14.0;
                    card(ui, tr("Create a room", "Criar uma sala"), tr("You'll get an invite code to send to your friends.", "Você recebe um código de convite para mandar aos seus amigos."), |_| {}, |ui| {
                        ui.horizontal(|ui| {
                            let input = ui.add(
                                egui::TextEdit::singleline(&mut self.room_name_input)
                                    .desired_width(ui.available_width() - 130.0)
                                    .char_limit(40)
                                    .margin(egui::vec2(10.0, 8.0))
                                    .hint_text(&default_name),
                            );
                            let enter = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            let button = Button::new(tr("Create", "Criar")).icon(Icon::Users).primary().enabled(ready);
                            create = button.show(ui).clicked() || (enter && ready);
                        });
                    });
                    card(ui, tr("Join a room", "Entrar numa sala"), tr("Paste the invite code someone in the room sent you.", "Cole o código de convite que alguém da sala mandou."), |_| {}, |ui| {
                        ui.horizontal(|ui| {
                            let input = ui.add(
                                egui::TextEdit::singleline(&mut self.room_code_input)
                                    .font(egui::TextStyle::Monospace)
                                    .desired_width(ui.available_width() - 210.0)
                                    .margin(egui::vec2(10.0, 8.0))
                                    .hint_text("tela-..."),
                            );
                            let has_text = !self.room_code_input.trim().is_empty();
                            let enter = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            if Button::new(tr("Paste", "Colar")).icon(Icon::Paste).tooltip(tr("Paste the copied invite", "Cola o convite copiado")).show(ui).clicked() {
                                if let Some(text) = clipboard_text() {
                                    self.room_code_input = text.trim().to_string();
                                    join = ready;
                                }
                            }
                            let button = Button::new(tr("Join", "Entrar")).icon(Icon::Play).primary().enabled(ready && has_text);
                            join |= button.show(ui).clicked() || (enter && ready && has_text);
                        });
                        if let Some(e) = &self.room_error {
                            ui.colored_label(RED, e);
                        }
                    });
                    if !ready {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(RichText::new(tr("Connecting to the network...", "Conectando à rede...")).color(MUTED));
                        });
                    }
                });
            });
        });
        if create {
            self.create_room();
        } else if join {
            self.join_room();
        }
    }

    fn share_page(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 14.0;
            if self.sharing && self.stats_open {
                self.stats_card(ui);
            }
            self.screen_card(ui);
            self.quality_card(ui);
            ui.add_space(4.0);
        });
    }

    fn screen_card(&mut self, ui: &mut egui::Ui) {
        let loading = if self.share_app { self.windows_loading } else { self.screens_loading };
        let mut refresh = false;
        let live = self.sharing;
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

                // Por enquanto o cursor só é desenhado na captura do Windows.
                if cfg!(windows) {
                    ui.label(RichText::new(tr("Cursor", "Cursor")).color(MUTED));
                    let cursor = ui
                        .checkbox(&mut self.show_cursor, tr("Show cursor", "Mostrar cursor"))
                        .on_hover_text(tr("Viewers see your mouse pointer", "Os espectadores veem o ponteiro do seu mouse"));
                    if cursor.changed() {
                        // Vale na hora, inclusive durante a transmissão.
                        self.share_state.show_cursor.store(self.show_cursor, Ordering::Relaxed);
                        config::write("show_cursor.txt", if self.show_cursor { "1" } else { "0" });
                    }
                    ui.end_row();
                }

                ui.label(RichText::new(tr("Audio", "Áudio")).color(MUTED));
                ui.horizontal(|ui| {
                    ui.add_enabled_ui(!self.sharing, |ui| {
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
            let people = self.members.len().max(1); // quem pode assistir: o resto da sala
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
            match self.sharing {
                true => {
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
                false => {
                    let missing = if self.net.is_none() {
                        Some(tr("Please wait, connecting to the network...", "Aguarde, conectando à rede..."))
                    } else if !self.target_ready() {
                        Some(if self.share_app { tr("Pick an app.", "Escolha um app.") } else { tr("Pick a screen.", "Escolha uma tela.") })
                    } else {
                        None
                    };
                    let (text, color) = match missing {
                        Some(m) => (m.to_string(), MUTED),
                        None => match i18n::lang() {
                            Lang::En => (format!("Ready · {} others in the room can watch", self.members.len()), TEXT),
                            Lang::Pt => (format!("Pronto · {} outros na sala podem assistir", self.members.len()), TEXT),
                        },
                    };
                    ui.label(RichText::new(text).color(color));
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| match self.sharing {
                true => {
                    let stop = Button::new(tr("End stream", "Encerrar transmissão")).icon(Icon::StopLive).danger().size(Size::Large).min_width(200.0);
                    if stop.show(ui).clicked() {
                        self.stop_share(tr("Stream ended.", "Transmissão encerrada.").into(), false);
                    }
                }
                false => {
                    let ready = self.net.is_some() && self.target_ready() && self.room.is_some();
                    let go = Button::new(tr("Go live", "Entrar ao vivo")).icon(Icon::GoLive).primary().size(Size::Large).min_width(200.0);
                    if go.enabled(ready).show(ui).clicked() {
                        self.start_share();
                    }
                }
            });
        });
    }

    /// As transmissões abertas: em grade (como numa call do Discord) ou uma em destaque
    /// com as outras numa faixa embaixo.
    fn streams_page(&mut self, ui: &mut egui::Ui) {
        if self.streams.is_empty() {
            self.streams_empty(ui);
            return;
        }
        let area = ui.available_rect_before_wrap();
        ui.allocate_rect(area, Sense::hover());
        let gap = if self.fullscreen { 4.0 } else { 8.0 };
        let mut actions = Vec::new();
        let focused = self.focused.and_then(|id| self.streams.iter().position(|s| s.id == id));
        match focused {
            Some(main) => {
                let others: Vec<usize> = (0..self.streams.len()).filter(|&i| i != main).collect();
                let strip_h = if others.is_empty() { 0.0 } else { (area.height() * 0.2).clamp(90.0, 160.0) };
                let main_rect = egui::Rect::from_min_max(area.min, egui::pos2(area.max.x, area.max.y - strip_h)).shrink(gap);
                self.stream_tile(ui, main, main_rect, true, &mut actions);
                if !others.is_empty() {
                    let h = strip_h - gap * 2.0;
                    let w = h * 16.0 / 9.0;
                    let total = others.len() as f32 * (w + gap) - gap;
                    let mut x = area.center().x - total / 2.0;
                    let y = area.max.y - strip_h + gap;
                    for i in others {
                        let rect = egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(w, h));
                        self.stream_tile(ui, i, rect, false, &mut actions);
                        x += w + gap;
                    }
                }
            }
            None => {
                // Quantas colunas deixam cada quadro (16:9) maior.
                let n = self.streams.len();
                let inner = area.shrink(gap);
                let best = (1..=n)
                    .map(|cols| {
                        let rows = n.div_ceil(cols);
                        let w = (inner.width() - gap * (cols - 1) as f32) / cols as f32;
                        let h = (inner.height() - gap * (rows - 1) as f32) / rows as f32;
                        (cols, rows, w.min(h * 16.0 / 9.0), w, h)
                    })
                    .max_by(|a, b| a.2.total_cmp(&b.2))
                    .unwrap();
                let (cols, rows, _, w, h) = best;
                for i in 0..n {
                    let (col, row) = (i % cols, i / cols);
                    // A última linha incompleta fica centralizada.
                    let in_row = if row == rows - 1 { n - row * cols } else { cols };
                    let offset = (cols - in_row) as f32 * (w + gap) / 2.0;
                    let min = inner.min + egui::vec2(offset + col as f32 * (w + gap), row as f32 * (h + gap));
                    self.stream_tile(ui, i, egui::Rect::from_min_size(min, egui::vec2(w, h)), false, &mut actions);
                }
            }
        }
        for action in actions {
            match action {
                StreamAction::Focus(id) => self.focused = Some(id),
                StreamAction::Unfocus => self.focused = None,
                StreamAction::Close(id) => self.close_stream(id),
                StreamAction::ToggleMute(id) => {
                    if let Some(s) = self.streams.iter_mut().find(|s| s.id == id) {
                        s.muted = !s.muted;
                        s.apply_volume();
                    }
                }
                StreamAction::SetVolume(id, volume) => {
                    if let Some(s) = self.streams.iter_mut().find(|s| s.id == id) {
                        s.volume_ui = volume;
                        s.muted = false;
                        s.apply_volume();
                    }
                }
                StreamAction::Fullscreen => {
                    let on = !self.fullscreen;
                    self.set_fullscreen(ui.ctx(), on);
                }
            }
        }
        if self.stats_open {
            if let Some(i) = self.focused.and_then(|id| self.streams.iter().position(|s| s.id == id)) {
                self.watch_overlay(ui.ctx(), area.min + egui::vec2(14.0, 14.0), i);
            }
        }
    }

    /// Um quadro de transmissão: a imagem, o nome de quem transmite e, ao passar o
    /// mouse, os botões de som, destaque e fechar.
    fn stream_tile(&self, ui: &mut egui::Ui, index: usize, rect: egui::Rect, big: bool, actions: &mut Vec<StreamAction>) {
        let s = &self.streams[index];
        let id = s.id;
        let response = ui.interact(rect, egui::Id::new(("transmissao", id)), Sense::click());
        let hovered = ui.rect_contains_pointer(rect);
        let rounding = if self.fullscreen { 0.0 } else { 10.0 };
        ui.painter().rect_filled(rect, Rounding::same(rounding), Color32::BLACK);

        match &s.texture {
            Some(texture) if big && self.actual_size && !self.fullscreen => {
                // Tamanho real: cada pixel do vídeo ocupa exatamente um pixel do monitor.
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect));
                egui::ScrollArea::both().id_salt(("tamanho_real", id)).auto_shrink(false).show(&mut child, |ui| {
                    let ppp = ui.ctx().pixels_per_point();
                    let native = texture.size_vec2() / ppp;
                    let avail = ui.available_size();
                    let pad = egui::vec2(((avail.x - native.x) / 2.0).max(0.0), ((avail.y - native.y) / 2.0).max(0.0));
                    let (r, _) = ui.allocate_exact_size(native + pad * 2.0, Sense::hover());
                    let min = r.min + pad;
                    let snap = |v: f32| (v * ppp).round() / ppp;
                    egui::Image::from_texture(texture).paint_at(ui, egui::Rect::from_min_size(egui::pos2(snap(min.x), snap(min.y)), native));
                });
            }
            Some(texture) => {
                let ppp = ui.ctx().pixels_per_point();
                // Tamanho em "pontos" que dá 1 pixel de vídeo = 1 pixel físico, mesmo com a
                // escala do Windows em 125%/150% (antes a imagem era ampliada e borrava).
                let native = texture.size_vec2() / ppp;
                let snap = |v: f32| (v * ppp).round() / ppp;
                let mut scale = (rect.width() / native.x).min(rect.height() / native.y);
                // Em janela, a transmissão em destaque não é ampliada além de 100% (borraria).
                if big && !self.fullscreen {
                    scale = scale.min(1.0);
                }
                let size = egui::vec2(snap(native.x * scale), snap(native.y * scale));
                let min = rect.center() - size / 2.0;
                let image_rect = egui::Rect::from_min_size(egui::pos2(snap(min.x), snap(min.y)), size);
                egui::Image::from_texture(texture).rounding(if big { 0.0 } else { rounding }).paint_at(ui, image_rect);
            }
            None => {
                let spinner = egui::Rect::from_center_size(rect.center() - egui::vec2(0.0, 14.0), Vec2::splat(28.0));
                ui.put(spinner, egui::Spinner::new().size(28.0).color(ACCENT));
                ui.painter().text(rect.center() + egui::vec2(0.0, 18.0), Align2::CENTER_CENTER, &s.status, FontId::proportional(13.0), MUTED);
            }
        }

        // Nome de quem transmite, no canto inferior esquerdo.
        let p = ui.painter_at(rect);
        let name = self.member_name(&id);
        let galley = p.layout_no_wrap(ellipsize(&name, 24), FontId::proportional(13.0), Color32::WHITE);
        let muted_space = if s.muted { 20.0 } else { 0.0 };
        let tag = egui::Rect::from_min_size(
            egui::pos2(rect.left() + 10.0, rect.bottom() - 10.0 - galley.size().y - 8.0),
            egui::vec2(galley.size().x + 26.0 + muted_space, galley.size().y + 8.0),
        );
        p.rect_filled(tag, Rounding::same(6.0), Color32::from_black_alpha(170));
        p.circle_filled(egui::pos2(tag.left() + 10.0, tag.center().y), 4.0, RED);
        p.galley(egui::pos2(tag.left() + 20.0, tag.top() + 4.0), galley, Color32::WHITE);
        if s.muted {
            let r = egui::Rect::from_center_size(egui::pos2(tag.right() - 13.0, tag.center().y), Vec2::splat(13.0));
            Icon::Muted.paint(ui, r, RED);
        }

        // Botões ao passar o mouse, no canto superior direito. O volume só aparece se a
        // transmissão tiver largura para ele (as miniaturas da faixa de baixo são estreitas).
        let with_volume = rect.width() >= 260.0;
        let bar_width = if with_volume { 206.0 } else { 110.0 };
        let bar = egui::Rect::from_min_size(egui::pos2(rect.right() - bar_width - 8.0, rect.top() + 8.0), egui::vec2(bar_width, 32.0));
        // Arrastando o volume para fora da transmissão, a barra não pode sumir no meio.
        let dragging_bar = ui.input(|i| i.pointer.primary_down() && i.pointer.press_origin().is_some_and(|p| bar.contains(p)));
        if hovered || dragging_bar {
            ui.painter().rect_stroke(rect, Rounding::same(rounding), Stroke::new(2.0_f32, ACCENT));
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(bar).layout(egui::Layout::right_to_left(egui::Align::Center)));
            child.spacing_mut().item_spacing.x = 4.0;
            if Button::icon_only(Icon::Close).size(Size::Small).tooltip(tr("Stop watching", "Parar de assistir")).show(&mut child).clicked() {
                actions.push(StreamAction::Close(id));
            }
            let (icon, tip, action) = if big {
                (Icon::Grid, tr("Back to the grid", "Voltar para a grade"), StreamAction::Unfocus)
            } else {
                (Icon::Maximize, tr("Focus this stream", "Destacar esta transmissão"), StreamAction::Focus(id))
            };
            if Button::icon_only(icon).size(Size::Small).tooltip(tip).show(&mut child).clicked() {
                actions.push(action);
            }
            let (icon, tip) = if s.muted { (Icon::Muted, tr("Unmute", "Ativar som")) } else { (Icon::Volume, tr("Mute", "Silenciar")) };
            if Button::icon_only(icon).size(Size::Small).active(s.muted).tooltip(tip).show(&mut child).clicked() {
                actions.push(StreamAction::ToggleMute(id));
            }
            if with_volume {
                child.spacing_mut().slider_width = 84.0;
                let mut volume = if s.muted { 0.0 } else { s.volume_ui };
                let slider = child
                    .add(egui::Slider::new(&mut volume, 0.0..=1.5).show_value(false))
                    .on_hover_text(format!("{} {:.0}%", tr("Volume", "Volume"), volume * 100.0));
                if slider.changed() {
                    actions.push(StreamAction::SetVolume(id, volume));
                }
            }
        }

        if response.double_clicked() {
            actions.push(if big { StreamAction::Fullscreen } else { StreamAction::Focus(id) });
        }
    }

    /// Nenhuma transmissão aberta: quem está ao vivo agora, para abrir com um clique.
    fn streams_empty(&mut self, ui: &mut egui::Ui) {
        let live: Vec<room::Member> = self.members.iter().filter(|m| m.sharing).cloned().collect();
        let mut open = None;
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.25);
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(56.0), Sense::hover());
            ui.painter().circle_filled(rect.center(), 28.0, ACCENT.gamma_multiply(0.25));
            Icon::Eye.paint(ui, egui::Rect::from_center_size(rect.center(), Vec2::splat(26.0)), ACCENT_HOVER);
            ui.add_space(6.0);
            if live.is_empty() {
                ui.label(RichText::new(tr("Nobody in the room is live right now.", "Ninguém na sala está ao vivo agora.")).size(17.0).color(TEXT));
                ui.label(RichText::new(tr("When someone goes live, they get a red LIVE badge in the sidebar.", "Quando alguém entra ao vivo, aparece o selo vermelho AO VIVO na barra lateral.")).color(MUTED));
            } else {
                ui.label(RichText::new(tr("Live now", "Ao vivo agora")).size(17.0).color(TEXT));
                ui.add_space(6.0);
                for m in &live {
                    let label = match i18n::lang() {
                        Lang::En => format!("Watch {}", m.name),
                        Lang::Pt => format!("Assistir {}", m.name),
                    };
                    if Button::new(&label).icon(Icon::Play).primary().show(ui).clicked() {
                        open = Some(m.id);
                    }
                }
            }
        });
        if let Some(id) = open {
            self.open_stream(id);
        }
    }

    /// Painel translúcido por cima do vídeo com as estatísticas de quem assiste.
    fn watch_overlay(&self, ctx: &egui::Context, pos: egui::Pos2, index: usize) {
        let stream = &self.streams[index];
        let [w, h] = stream.texture.as_ref().map_or([0, 0], |t| t.size());
        let s = stream.stats.clone().unwrap_or_default();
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
                            let fps = stream.frame_times.len();
                            stat(ui, tr("Frame rate", "Fluidez"), format!("{fps} fps").into());
                            stat(ui, tr("Decode time", "Decodificação"), format!("{:.1} ms", s.decode_ms).into());
                            stat(ui, tr("Bitrate", "Bitrate"), format!("{:.2} Mbps", s.bitrate_bps as f64 / 1e6).into());
                            stat(ui, tr("Latency", "Latência"), latency_text(s.rtt_ms));
                            let route = match s.route.or(stream.link.map(|l| l.0)) {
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
                            ui.label(RichText::new(self.member_name_str(&v.id)).size(12.5).color(TEXT)).on_hover_text(&v.id);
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

    /// Controles embaixo das transmissões. Com uma em destaque, os controles dela
    /// (como numa chamada); na grade, um resumo (cada quadro tem os próprios botões).
    fn watch_controls(&mut self, ui: &mut egui::Ui) {
        let focused = self.focused.and_then(|id| self.streams.iter().position(|s| s.id == id));
        let Some(i) = focused else {
            ui.horizontal(|ui| {
                let text = match i18n::lang() {
                    Lang::En => format!("Watching {} streams · hover one for its buttons, double-click to focus", self.streams.len()),
                    Lang::Pt => format!("Assistindo {} transmissões · passe o mouse para ver os botões, clique duas vezes para destacar", self.streams.len()),
                };
                ui.label(RichText::new(text).color(MUTED));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;
                    if Button::round(Icon::Leave).danger().tooltip(tr("Stop watching all", "Parar de assistir todas")).show(ui).clicked() {
                        for id in self.streams.iter().map(|s| s.id).collect::<Vec<_>>() {
                            self.close_stream(id);
                        }
                    }
                    let full = Button::round(if self.fullscreen { Icon::Minimize } else { Icon::Maximize }).tooltip(tr("Full screen (Esc to exit)", "Tela cheia (Esc para sair)"));
                    if full.show(ui).clicked() {
                        let on = !self.fullscreen;
                        self.set_fullscreen(ui.ctx(), on);
                    }
                });
            });
            return;
        };
        let id = self.streams[i].id;
        let name = self.member_name(&id);
        ui.horizontal(|ui| {
            // Quem e como, à esquerda.
            ui.label(RichText::new(ellipsize(&name, 18)).strong().color(TEXT));
            let s = &self.streams[i];
            if let Some(texture) = &s.texture {
                let [w, h] = texture.size();
                pill(ui, &format!("{w}×{h}"), BG_ACTIVE, TEXT, false);
                pill(ui, &format!("{} FPS", s.frame_times.len()), BG_ACTIVE, TEXT, false);
            }
            if let Some((kind, latency)) = s.link {
                let (text, color) = link_label(kind);
                let ms = latency.map(|l| format!(" · {l} ms")).unwrap_or_default();
                pill(ui, &format!("{text}{ms}"), color.gamma_multiply(0.25), color, false);
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                if Button::round(Icon::Leave).danger().tooltip(tr("Stop watching", "Parar de assistir")).show(ui).clicked() {
                    self.close_stream(id);
                    return;
                }
                if self.streams.len() > 1 && Button::round(Icon::Grid).tooltip(tr("Back to the grid", "Voltar para a grade")).show(ui).clicked() {
                    self.focused = None;
                }
                let full = Button::round(if self.fullscreen { Icon::Minimize } else { Icon::Maximize }).tooltip(tr("Full screen (Esc to exit)", "Tela cheia (Esc para sair)"));
                if full.show(ui).clicked() {
                    let on = !self.fullscreen;
                    self.set_fullscreen(ui.ctx(), on);
                }
                let stats = Button::round(Icon::Activity)
                    .active(self.stats_open)
                    .tooltip(tr("Stream stats (codec, frame rate, bitrate, latency)", "Estatísticas (codec, fps, bitrate, latência)"));
                if stats.show(ui).clicked() {
                    self.stats_open = !self.stats_open;
                }
                let actual = Button::round(Icon::ActualSize)
                    .active(self.actual_size)
                    .tooltip(tr("Actual size: every pixel of the stream, no downscaling (sharpest text)", "Tamanho real: cada pixel da transmissão sem reduzir (texto mais nítido)"));
                if actual.show(ui).clicked() {
                    self.actual_size = !self.actual_size;
                }
                let s = &mut self.streams[i];
                if ui.add(egui::Slider::new(&mut s.volume_ui, 0.0..=1.5).show_value(false)).changed() {
                    s.muted = false;
                    s.apply_volume();
                }
                let silent = s.muted || s.volume_ui == 0.0;
                let mute = Button::round(if silent { Icon::Muted } else { Icon::Volume })
                    .active(silent)
                    .tooltip(if silent { tr("Unmute", "Ativar som") } else { tr("Mute", "Silenciar") });
                if mute.show(ui).clicked() {
                    s.muted = !s.muted;
                    s.apply_volume();
                }
            });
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
        if !self.streams.is_empty() {
            // mantém o contador de FPS atualizado mesmo com a imagem parada
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        if self.notice.as_ref().is_some_and(|(_, at)| at.elapsed() < Duration::from_secs(7)) {
            ctx.request_repaint_after(Duration::from_secs(1)); // para o aviso sumir sozinho
        }

        if self.fullscreen && (self.streams.is_empty() || ctx.input(|i| i.key_pressed(egui::Key::Escape))) {
            self.set_fullscreen(ctx, false);
        }

        // Tela cheia: só as transmissões, em fundo preto.
        if self.fullscreen {
            egui::CentralPanel::default()
                .frame(egui::Frame::none().fill(Color32::BLACK))
                .show(ctx, |ui| self.streams_page(ui));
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

            if self.room.is_none() {
                egui::CentralPanel::default()
                    .frame(egui::Frame::none().fill(BG_MAIN).inner_margin(egui::Margin::same(24.0)))
                    .show_inside(ui, |ui| self.welcome_page(ui));
                return;
            }

            let watching_video = self.tab == Tab::Watch && !self.streams.is_empty();
            if self.tab == Tab::Share || watching_video {
                egui::TopBottomPanel::bottom("acoes")
                    .frame(egui::Frame::none().fill(BG_SIDE).inner_margin(egui::Margin::symmetric(24.0, 12.0)))
                    .show_separator_line(false)
                    .show_inside(ui, |ui| match self.tab {
                        Tab::Share => self.share_action_bar(ui),
                        Tab::Watch => self.watch_controls(ui),
                    });
            }

            let content_fill = if watching_video { BG_DEEP } else { BG_MAIN };
            let margin = if watching_video { 0.0 } else { 24.0 };
            egui::CentralPanel::default()
                .frame(egui::Frame::none().fill(content_fill).inner_margin(egui::Margin::same(margin)))
                .show_inside(ui, |ui| match self.tab {
                    Tab::Share => self.share_page(ui),
                    Tab::Watch => self.streams_page(ui),
                });
        });

        if self.filter_open {
            self.filter_window(ctx);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn nome_inicial_e_aleatorio_e_nao_vem_do_sistema() {
        let names: Vec<String> = (0..20).map(|_| super::default_name()).collect();
        println!("{names:?}");
        let user = std::env::var("USERNAME").or_else(|_| std::env::var("USER")).unwrap_or_default();
        for name in &names {
            assert!(!name.is_empty() && name.chars().count() <= super::room::MAX_NAME);
            assert!(user.is_empty() || !name.contains(&user), "usou o nome do usuário do sistema");
        }
        let distinct: std::collections::HashSet<_> = names.iter().collect();
        assert!(distinct.len() > 1, "o nome não variou");
    }
}
