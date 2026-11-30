//! tela — compartilhamento de tela P2P, criptografado e autenticado.
//!
//! Cada execução gera um par de chaves novo; o "ID" é a chave pública.
//! Quem transmite mantém uma lista de IDs autorizados; a conexão só fecha
//! com a chave exata, então não existe senha pra vazar nem código pra conferir.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")] // sem console no Windows (release)

mod audio;
mod net;
mod video;

use std::collections::HashSet;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

use eframe::egui;
use iroh::{Endpoint, NodeId};

use audio::AudioSource;
use net::ShareState;

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("tela")
            .with_inner_size([1000.0, 720.0])
            .with_min_inner_size([680.0, 480.0]),
        ..Default::default()
    };
    eframe::run_native("tela", options, Box::new(|cc| Ok(Box::new(App::new(cc)))))
}

// ───────────────────────────── eventos ─────────────────────────────

/// Mensagens da rede para a interface.
pub enum Event {
    Ready(Endpoint),
    Fatal(String),
    Status(String),
    Viewers(Vec<String>),
    Frame { w: usize, h: usize, rgb: Vec<u8> },
    Ended(Option<String>),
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

struct App {
    rt: tokio::runtime::Runtime,
    notifier: Notifier,
    events: Receiver<Event>,
    endpoint: Option<Endpoint>,
    my_id: String,
    status: String,
    tab: Tab,
    mode: Mode,
    session: Option<tokio::task::JoinHandle<()>>,

    // compartilhar
    allowlist_text: String,
    audio_source: AudioSource,
    share_state: Arc<ShareState>,
    viewers: Vec<String>,

    // assistir
    peer_input: String,
    volume: Arc<AtomicU32>,
    volume_ui: f32,
    muted: bool,
    texture: Option<egui::TextureHandle>,
}

/// Lê um ID por linha. Devolve os válidos e quantas linhas não eram IDs.
fn parse_allowlist(text: &str) -> (HashSet<NodeId>, usize) {
    let mut ids = HashSet::new();
    let mut invalid = 0;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        match line.parse::<NodeId>() {
            Ok(id) => {
                ids.insert(id);
            }
            Err(_) => invalid += 1,
        }
    }
    (ids, invalid)
}

impl App {
    fn new(cc: &eframe::CreationContext) -> Self {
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
                Err(e) => n.emit(Event::Fatal(format!("Erro ao iniciar a rede: {e:#}"))),
            }
        });

        Self {
            rt,
            notifier,
            events,
            endpoint: None,
            my_id: String::new(),
            status: "Gerando sua identidade...".into(),
            tab: Tab::Share,
            mode: Mode::Idle,
            session: None,
            allowlist_text: String::new(),
            audio_source: AudioSource::default_choice(),
            share_state: Arc::new(ShareState::default()),
            viewers: Vec::new(),
            peer_input: String::new(),
            volume: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            volume_ui: 1.0,
            muted: false,
            texture: None,
        }
    }

    fn start_share(&mut self, ids: HashSet<NodeId>) {
        let Some(endpoint) = self.endpoint.clone() else {
            return;
        };
        self.share_state.set_allowed(ids);
        let (state, source, n) = (self.share_state.clone(), self.audio_source, self.notifier.clone());
        self.session = Some(self.rt.spawn(async move {
            let result = net::share(endpoint, state, source, n.clone()).await;
            n.emit(Event::Ended(result.err().map(|e| format!("{e:#}"))));
        }));
        self.viewers.clear();
        self.mode = Mode::Sharing;
        self.status = "Iniciando captura...".into();
    }

    fn start_watch(&mut self) {
        let input = self.peer_input.trim();
        if input == self.my_id {
            self.status = "Esse é o seu próprio ID. Cole o ID de quem vai transmitir.".into();
            return;
        }
        let Ok(sharer) = input.parse::<NodeId>() else {
            self.status = "ID inválido. Confira se copiou o ID inteiro.".into();
            return;
        };
        let Some(endpoint) = self.endpoint.clone() else {
            return;
        };
        let (volume, n) = (self.volume.clone(), self.notifier.clone());
        self.session = Some(self.rt.spawn(async move {
            let result = net::watch(endpoint, sharer, volume, n.clone()).await;
            n.emit(Event::Ended(result.err().map(|e| format!("{e:#}"))));
        }));
        self.mode = Mode::Watching;
    }

    fn stop(&mut self) {
        self.end_session("Parado.".into());
    }

    fn end_session(&mut self, status: String) {
        if let Some(session) = self.session.take() {
            session.abort(); // derruba conexões; captura, encoder e áudio param sozinhos
        }
        self.mode = Mode::Idle;
        self.texture = None;
        self.viewers.clear();
        self.status = status;
    }

    fn apply_volume(&self) {
        let value = if self.muted { 0.0 } else { self.volume_ui };
        self.volume.store(value.to_bits(), Ordering::Relaxed);
    }

    fn handle_events(&mut self, ctx: &egui::Context) {
        let mut latest_frame = None;
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::Ready(endpoint) => {
                    self.my_id = endpoint.node_id().to_string();
                    self.endpoint = Some(endpoint);
                    self.status = "Pronto. Troque IDs com quem vai participar.".into();
                }
                Event::Fatal(e) => self.status = e,
                Event::Status(s) if self.mode != Mode::Idle => self.status = s,
                Event::Viewers(list) if self.mode == Mode::Sharing => self.viewers = list,
                // só o frame mais recente importa
                Event::Frame { w, h, rgb } if self.mode == Mode::Watching => latest_frame = Some((w, h, rgb)),
                Event::Ended(error) if self.mode != Mode::Idle => self.end_session(match error {
                    Some(e) => format!("Erro: {e}"),
                    None => "Sessão encerrada.".into(),
                }),
                _ => {} // eventos atrasados de uma sessão que já acabou
            }
        }

        if let Some((w, h, rgb)) = latest_frame {
            let image = egui::ColorImage::from_rgb([w, h], &rgb);
            match &mut self.texture {
                Some(texture) => texture.set(image, egui::TextureOptions::LINEAR),
                None => {
                    self.texture = Some(ctx.load_texture("tela", image, egui::TextureOptions::LINEAR));
                    self.status = "Recebendo a transmissão.".into();
                }
            }
        }
    }

    // ───────────────────────────── telas ─────────────────────────────

    fn id_row(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Seu ID:");
            if self.my_id.is_empty() {
                ui.spinner();
            } else {
                ui.monospace(&self.my_id);
                if ui.button("Copiar").clicked() {
                    ui.ctx().copy_text(self.my_id.clone());
                    self.status = "ID copiado.".into();
                }
            }
        });
    }

    fn share_controls(&mut self, ui: &mut egui::Ui) {
        ui.label("IDs autorizados a assistir (um por linha):");
        let response = ui.add(
            egui::TextEdit::multiline(&mut self.allowlist_text)
                .font(egui::TextStyle::Monospace)
                .desired_rows(3)
                .desired_width(f32::INFINITY)
                .hint_text("cole aqui os IDs dos espectadores"),
        );
        let (ids, invalid) = parse_allowlist(&self.allowlist_text);
        // A lista pode ser editada ao vivo: quem é removido cai na hora.
        if response.changed() && self.mode == Mode::Sharing {
            self.share_state.set_allowed(ids.clone());
        }

        ui.horizontal(|ui| {
            ui.label(format!("{} ID(s) válido(s)", ids.len()));
            if invalid > 0 {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    format!("· {invalid} linha(s) inválida(s)"),
                );
            }
            ui.separator();
            ui.label("Áudio:");
            ui.add_enabled_ui(self.mode == Mode::Idle, |ui| {
                egui::ComboBox::new("fonte_audio", "")
                    .selected_text(self.audio_source.label())
                    .show_ui(ui, |ui| {
                        for source in AudioSource::available() {
                            ui.selectable_value(&mut self.audio_source, *source, source.label());
                        }
                    });
            });
        });

        ui.add_space(4.0);
        ui.horizontal(|ui| match self.mode {
            Mode::Idle => {
                let ready = self.endpoint.is_some() && !ids.is_empty();
                if ui
                    .add_enabled(ready, egui::Button::new("Iniciar transmissão"))
                    .clicked()
                {
                    self.start_share(ids);
                }
            }
            Mode::Sharing => {
                if ui.button("Parar").clicked() {
                    self.stop();
                }
                ui.separator();
                if self.viewers.is_empty() {
                    ui.label("Ninguém assistindo ainda.");
                } else {
                    ui.label(format!(
                        "Assistindo ({}): {}",
                        self.viewers.len(),
                        self.viewers.join(", ")
                    ));
                }
            }
            Mode::Watching => {}
        });
    }

    fn watch_controls(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("ID de quem transmite:");
            ui.add_enabled(
                self.mode == Mode::Idle,
                egui::TextEdit::singleline(&mut self.peer_input)
                    .font(egui::TextStyle::Monospace)
                    .desired_width(480.0)
                    .hint_text("cole aqui o ID recebido"),
            );
        });

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            match self.mode {
                Mode::Idle => {
                    let ready = self.endpoint.is_some() && !self.peer_input.trim().is_empty();
                    if ui.add_enabled(ready, egui::Button::new("Assistir")).clicked() {
                        self.start_watch();
                    }
                }
                Mode::Watching => {
                    if ui.button("Parar").clicked() {
                        self.stop();
                    }
                }
                Mode::Sharing => {}
            }
            ui.separator();
            ui.label("Volume:");
            let slider = ui.add(egui::Slider::new(&mut self.volume_ui, 0.0..=1.5).show_value(false));
            let mute = ui.checkbox(&mut self.muted, "Mudo");
            if slider.changed() || mute.changed() {
                self.apply_volume();
            }
        });
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_events(ctx);

        egui::TopBottomPanel::top("controles").show(ctx, |ui| {
            ui.add_space(10.0);
            self.id_row(ui);
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.add_enabled_ui(self.mode == Mode::Idle, |ui| {
                    ui.selectable_value(&mut self.tab, Tab::Share, "Transmitir minha tela");
                    ui.selectable_value(&mut self.tab, Tab::Watch, "Assistir alguém");
                });
            });
            ui.separator();
            match self.tab {
                Tab::Share => self.share_controls(ui),
                Tab::Watch => self.watch_controls(ui),
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let waiting = match self.mode {
                    Mode::Sharing => self.viewers.is_empty(),
                    Mode::Watching => self.texture.is_none(),
                    Mode::Idle => false,
                };
                if waiting {
                    ui.spinner();
                }
                ui.label(&self.status);
            });
            ui.add_space(10.0);
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.centered_and_justified(|ui| {
                if let Some(texture) = &self.texture {
                    ui.add(egui::Image::from_texture(texture).shrink_to_fit());
                    return;
                }
                let hint = match (self.mode, self.tab) {
                    (Mode::Sharing, _) => format!(
                        "Sua tela está sendo transmitida em 720p a 30 fps.\nApenas os IDs da lista podem assistir.\n\n{} pessoa(s) assistindo agora.",
                        self.viewers.len()
                    ),
                    (Mode::Watching, _) => "Aguardando a transmissão...".to_string(),
                    (Mode::Idle, Tab::Share) => "1. Peça o ID de cada pessoa que vai assistir\n2. Cole os IDs na lista, um por linha\n3. Mande o seu ID para elas e clique em Iniciar transmissão".to_string(),
                    (Mode::Idle, Tab::Watch) => "1. Copie o seu ID e mande para quem vai transmitir\n2. Cole o ID dessa pessoa no campo acima\n3. Clique em Assistir depois que ela iniciar a transmissão".to_string(),
                };
                ui.label(egui::RichText::new(hint).size(16.0).weak());
            });
        });
    }
}
