//! Visual do app: tema, ícones e componentes.
//!
//! Todo botão do app passa por [`Button`], e todo ícone por [`Icon`]
//! (SVGs do Lucide, https://lucide.dev, licença ISC em assets/icons/LICENSE-lucide.txt).

use eframe::egui::{self, Align2, Color32, FontId, RichText, Rounding, Sense, Stroke, Vec2};

/// Paleta escura em camadas: quanto mais "fundo", mais escuro.
pub mod theme {
    use eframe::egui::Color32;
    pub const BG_DEEP: Color32 = Color32::from_rgb(17, 19, 24);
    pub const BG_SIDE: Color32 = Color32::from_rgb(23, 25, 31);
    pub const BG_MAIN: Color32 = Color32::from_rgb(30, 32, 40);
    pub const BG_CARD: Color32 = Color32::from_rgb(38, 41, 51);
    pub const BG_INPUT: Color32 = Color32::from_rgb(20, 22, 27);
    pub const BG_HOVER: Color32 = Color32::from_rgb(46, 50, 61);
    pub const BG_ACTIVE: Color32 = Color32::from_rgb(55, 60, 74);
    pub const BORDER: Color32 = Color32::from_rgb(50, 54, 66);
    pub const TEXT: Color32 = Color32::from_rgb(230, 232, 238);
    pub const MUTED: Color32 = Color32::from_rgb(154, 160, 173);
    pub const FAINT: Color32 = Color32::from_rgb(107, 113, 128);
    pub const ACCENT: Color32 = Color32::from_rgb(88, 130, 255);
    pub const ACCENT_HOVER: Color32 = Color32::from_rgb(110, 148, 255);
    pub const GREEN: Color32 = Color32::from_rgb(45, 190, 110);
    pub const RED: Color32 = Color32::from_rgb(235, 72, 82);
    pub const AMBER: Color32 = Color32::from_rgb(240, 175, 60);
    /// Cores dos avatares (escolhida pelo ID, sempre a mesma para a mesma pessoa).
    pub const AVATARS: [Color32; 6] = [
        Color32::from_rgb(88, 130, 255),
        Color32::from_rgb(45, 170, 140),
        Color32::from_rgb(220, 110, 70),
        Color32::from_rgb(170, 100, 230),
        Color32::from_rgb(225, 85, 140),
        Color32::from_rgb(200, 160, 50),
    ];
}
use theme::*;

pub fn apply_theme(ctx: &egui::Context) {
    // Necessário para desenhar os ícones SVG.
    egui_extras::install_image_loaders(ctx);
    ctx.style_mut(|s| {
        use egui::TextStyle;
        s.text_styles.insert(TextStyle::Heading, FontId::proportional(22.0));
        s.text_styles.insert(TextStyle::Body, FontId::proportional(14.5));
        s.text_styles.insert(TextStyle::Button, FontId::proportional(14.5));
        s.text_styles.insert(TextStyle::Monospace, FontId::monospace(13.5));
        s.text_styles.insert(TextStyle::Small, FontId::proportional(12.0));
        s.spacing.item_spacing = egui::vec2(8.0, 8.0);
        s.spacing.button_padding = egui::vec2(12.0, 6.0);
        s.spacing.interact_size.y = 30.0;
        s.spacing.slider_width = 120.0;

        let v = &mut s.visuals;
        *v = egui::Visuals::dark();
        v.panel_fill = BG_MAIN;
        v.window_fill = BG_CARD;
        v.extreme_bg_color = BG_INPUT;
        v.faint_bg_color = BG_CARD;
        v.selection.bg_fill = ACCENT;
        v.selection.stroke = Stroke::new(1.0_f32, Color32::WHITE);
        v.hyperlink_color = ACCENT_HOVER;
        v.window_rounding = Rounding::same(10.0);
        v.window_stroke = Stroke::new(1.0_f32, BORDER);
        let r = Rounding::same(6.0);
        let w = &mut v.widgets;
        w.noninteractive.bg_fill = BG_CARD;
        w.noninteractive.weak_bg_fill = BG_CARD;
        w.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER);
        w.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT);
        w.noninteractive.rounding = r;
        for (state, fill) in [(&mut w.inactive, BG_HOVER), (&mut w.hovered, BG_ACTIVE), (&mut w.active, BG_ACTIVE)] {
            state.bg_fill = fill;
            state.weak_bg_fill = fill;
            state.bg_stroke = Stroke::NONE;
            state.fg_stroke = Stroke::new(1.0_f32, TEXT);
            state.rounding = r;
            state.expansion = 0.0;
        }
        w.hovered.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
        w.open = w.active;
    });
}

// ───────────────────────────── ícones ─────────────────────────────

/// Ícones do app (Lucide). Os SVGs ficam em assets/icons, com traço branco,
/// e são tingidos com a cor certa na hora de desenhar.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Icon {
    Monitor,
    Eye,
    Check,
    Paste,
    Refresh,
    UserPlus,
    GoLive,
    StopLive,
    Play,
    Volume,
    Muted,
    ActualSize,
    Maximize,
    Minimize,
    Leave,
    Close,
    Activity,
    Pencil,
    LeaveRoom,
    Users,
    Grid,
}

impl Icon {
    fn source(self) -> (&'static str, &'static [u8]) {
        macro_rules! svg {
            ($name:literal) => {
                (concat!("bytes://icone/", $name, ".svg"), include_bytes!(concat!("../assets/icons/", $name, ".svg")))
            };
        }
        match self {
            Icon::Monitor => svg!("monitor"),
            Icon::Eye => svg!("eye"),
            Icon::Check => svg!("check"),
            Icon::Paste => svg!("clipboard-paste"),
            Icon::Refresh => svg!("refresh-cw"),
            Icon::UserPlus => svg!("user-plus"),
            Icon::GoLive => svg!("screen-share"),
            Icon::StopLive => svg!("screen-share-off"),
            Icon::Play => svg!("play"),
            Icon::Volume => svg!("volume-2"),
            Icon::Muted => svg!("volume-x"),
            Icon::ActualSize => svg!("scan-search"),
            Icon::Maximize => svg!("maximize"),
            Icon::Minimize => svg!("minimize"),
            Icon::Leave => svg!("phone-off"),
            Icon::Close => svg!("x"),
            Icon::Activity => svg!("activity"),
            Icon::Pencil => svg!("pencil"),
            Icon::LeaveRoom => svg!("log-out"),
            Icon::Users => svg!("users"),
            Icon::Grid => svg!("layout-grid"),
        }
    }

    /// Desenha o ícone dentro de `rect`, na cor `color`. O SVG é rasterizado no
    /// tamanho real em pixels (inclusive com a escala do Windows), então fica nítido.
    pub fn paint(self, ui: &egui::Ui, rect: egui::Rect, color: Color32) {
        let (uri, bytes) = self.source();
        egui::Image::from_bytes(uri, bytes).tint(color).fit_to_exact_size(rect.size()).paint_at(ui, rect);
    }
}

// ───────────────────────────── botão ─────────────────────────────

#[derive(Clone, Copy, PartialEq)]
pub enum Variant {
    /// Ação principal (azul).
    Primary,
    /// Ação destrutiva: encerrar, sair (vermelho).
    Danger,
    /// Confirmação: "Copiado" (verde).
    Success,
    /// Ação comum (cinza).
    Secondary,
    /// Sem fundo até passar o mouse (ex.: remover da lista).
    Ghost,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Size {
    Small,
    Medium,
    Large,
}

#[derive(Clone, Copy, PartialEq)]
enum Shape {
    /// Retângulo arredondado, com ícone e/ou texto.
    Pill,
    /// Círculo só com ícone (controles de chamada).
    Round,
}

/// O botão do app. Todo botão passa por aqui, para ter o mesmo visual,
/// os mesmos estados (passar o mouse, pressionado, desativado) e os mesmos ícones.
///
/// ```ignore
/// if Button::new("Adicionar").icon(Icon::UserPlus).primary().show(ui).clicked() { ... }
/// if Button::round(Icon::Leave).danger().tooltip("Sair").show(ui).clicked() { ... }
/// ```
pub struct Button<'a> {
    text: Option<&'a str>,
    icon: Option<Icon>,
    variant: Variant,
    size: Size,
    shape: Shape,
    active: bool,
    enabled: bool,
    min_width: f32,
    full_width: bool,
    tooltip: Option<&'a str>,
}

impl<'a> Button<'a> {
    fn base(text: Option<&'a str>, icon: Option<Icon>, shape: Shape) -> Self {
        Self {
            text,
            icon,
            variant: Variant::Secondary,
            size: Size::Medium,
            shape,
            active: false,
            enabled: true,
            min_width: 0.0,
            full_width: false,
            tooltip: None,
        }
    }

    /// Botão com texto (adicione um ícone com `.icon(...)`).
    pub fn new(text: &'a str) -> Self {
        Self::base(Some(text), None, Shape::Pill)
    }

    /// Botão quadrado só com ícone.
    pub fn icon_only(icon: Icon) -> Self {
        Self::base(None, Some(icon), Shape::Pill)
    }

    /// Botão redondo só com ícone, no estilo dos controles de chamada.
    pub fn round(icon: Icon) -> Self {
        Self::base(None, Some(icon), Shape::Round).size(Size::Large)
    }

    pub fn icon(mut self, icon: Icon) -> Self {
        self.icon = Some(icon);
        self
    }
    pub fn variant(mut self, variant: Variant) -> Self {
        self.variant = variant;
        self
    }
    pub fn primary(self) -> Self {
        self.variant(Variant::Primary)
    }
    pub fn danger(self) -> Self {
        self.variant(Variant::Danger)
    }
    pub fn ghost(self) -> Self {
        self.variant(Variant::Ghost)
    }
    pub fn size(mut self, size: Size) -> Self {
        self.size = size;
        self
    }
    /// Estado "ligado" de um botão de alternar (fica azul).
    pub fn active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
    pub fn min_width(mut self, width: f32) -> Self {
        self.min_width = width;
        self
    }
    pub fn tooltip(mut self, text: &'a str) -> Self {
        self.tooltip = Some(text);
        self
    }

    pub fn show(self, ui: &mut egui::Ui) -> egui::Response {
        let round = self.shape == Shape::Round;
        let (height, font, icon_size, pad) = match (round, self.size) {
            (true, Size::Small) => (32.0, 0.0, 15.0, 0.0),
            (true, Size::Medium) => (40.0, 0.0, 18.0, 0.0),
            (true, Size::Large) => (46.0, 0.0, 20.0, 0.0),
            (false, Size::Small) => (28.0, 12.5, 14.0, 10.0),
            (false, Size::Medium) => (32.0, 14.0, 16.0, 12.0),
            (false, Size::Large) => (42.0, 15.0, 18.0, 18.0),
        };
        let gap = 8.0;
        let galley = self
            .text
            .map(|t| ui.painter().layout_no_wrap(t.to_string(), FontId::proportional(font), Color32::PLACEHOLDER));

        let content_width = self.icon.map_or(0.0, |_| icon_size)
            + galley.as_ref().map_or(0.0, |g| g.size().x)
            + if self.icon.is_some() && galley.is_some() { gap } else { 0.0 };
        let width = if round || galley.is_none() {
            height
        } else if self.full_width {
            ui.available_width()
        } else {
            (content_width + pad * 2.0).max(self.min_width)
        };

        let sense = if self.enabled { Sense::click() } else { Sense::hover() };
        let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), sense);

        // Cores conforme variante e estado.
        let hovered = self.enabled && response.hovered();
        let pressed = self.enabled && response.is_pointer_button_down_on();
        let (mut fill, mut fg) = match (self.active, self.variant) {
            (true, _) => (ACCENT, Color32::WHITE),
            (false, Variant::Primary) => (ACCENT, Color32::WHITE),
            (false, Variant::Danger) => (RED, Color32::WHITE),
            (false, Variant::Success) => (GREEN, Color32::WHITE),
            (false, Variant::Secondary) => (if round { BG_ACTIVE } else { BG_HOVER }, TEXT),
            (false, Variant::Ghost) => (Color32::TRANSPARENT, MUTED),
        };
        if hovered {
            fill = match (self.active, self.variant) {
                (false, Variant::Ghost) => BG_HOVER,
                (false, Variant::Secondary) => if round { BG_HOVER.gamma_multiply(1.6) } else { BG_ACTIVE },
                (true, _) | (false, Variant::Primary) => ACCENT_HOVER,
                _ => fill.gamma_multiply(1.15),
            };
            if self.variant == Variant::Ghost {
                fg = TEXT;
            }
        }
        if pressed {
            fill = fill.gamma_multiply(0.85);
        }
        if !self.enabled {
            fill = fill.gamma_multiply(0.45);
            fg = fg.gamma_multiply(0.5);
        }

        let painter = ui.painter();
        if round {
            painter.circle_filled(rect.center(), height / 2.0, fill);
        } else {
            painter.rect_filled(rect, Rounding::same(if height >= 40.0 { 8.0 } else { 6.0 }), fill);
        }

        // Conteúdo centralizado: [ícone] [espaço] [texto].
        let mut x = rect.center().x - content_width / 2.0;
        if let Some(icon) = self.icon {
            let icon_rect = egui::Rect::from_center_size(egui::pos2(x + icon_size / 2.0, rect.center().y), Vec2::splat(icon_size));
            icon.paint(ui, icon_rect, fg);
            x += icon_size + gap;
        }
        if let Some(galley) = galley {
            let pos = egui::pos2(x, rect.center().y - galley.size().y / 2.0);
            ui.painter().galley(pos, galley, fg);
        }

        let mut response = response;
        if self.enabled {
            response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
        }
        if let Some(tip) = self.tooltip {
            response = response.on_hover_text(tip);
        }
        response
    }
}

// ───────────────────────────── outros componentes ─────────────────────────────

fn avatar_color(id: &str) -> Color32 {
    let n = id.bytes().take(8).fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    AVATARS[n as usize % AVATARS.len()]
}

/// Avatar redondo de um membro: a cor vem do ID (estável), as iniciais do nome e,
/// opcionalmente, o indicador de status no canto (verde = online).
pub fn avatar_named(ui: &mut egui::Ui, id: &str, name: &str, size: f32, status: Option<Color32>, ring: Color32) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let p = ui.painter();
    let c = rect.center();
    p.circle_filled(c, size / 2.0, avatar_color(id));
    let initials = initials(name);
    p.text(c, Align2::CENTER_CENTER, initials, FontId::proportional(size * 0.38), Color32::WHITE);
    if let Some(color) = status {
        let dot = c + Vec2::splat(size * 0.34);
        p.circle_filled(dot, size * 0.17, ring);
        p.circle_filled(dot, size * 0.11, color);
    }
    response
}

/// Iniciais para o avatar: primeira letra das duas primeiras palavras ("Ana Souza" → "AS"),
/// ou as duas primeiras letras se for uma palavra só.
fn initials(name: &str) -> String {
    let words: Vec<&str> = name.split_whitespace().collect();
    let text: String = match words.as_slice() {
        [] => "?".into(),
        [one] => one.chars().take(2).collect(),
        [a, b, ..] => a.chars().take(1).chain(b.chars().take(1)).collect(),
    };
    text.to_uppercase()
}

/// Selo pequeno e arredondado. `dot`: bolinha antes do texto (ex.: "AO VIVO").
pub fn pill(ui: &mut egui::Ui, text: &str, fill: Color32, fg: Color32, dot: bool) {
    let galley = ui.painter().layout_no_wrap(text.to_string(), FontId::proportional(11.0), fg);
    let dot_space = if dot { 12.0 } else { 0.0 };
    let size = galley.size() + egui::vec2(14.0 + dot_space, 8.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, Rounding::same(size.y / 2.0), fill);
    if dot {
        p.circle_filled(egui::pos2(rect.left() + 11.0, rect.center().y), 3.5, fg);
    }
    p.galley(egui::pos2(rect.left() + 7.0 + dot_space, rect.center().y - galley.size().y / 2.0), galley, fg);
}

/// Título de seção da barra lateral, em caixa alta e discreto.
pub fn side_label(ui: &mut egui::Ui, text: &str) {
    ui.add_space(6.0);
    ui.label(RichText::new(text.to_uppercase()).size(11.5).strong().color(FAINT));
}

/// Cartão do conteúdo principal, com título e um espaço à direita para ações.
pub fn card<R>(
    ui: &mut egui::Ui,
    title: &str,
    subtitle: &str,
    actions: impl FnOnce(&mut egui::Ui),
    body: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    egui::Frame::none()
        .fill(BG_CARD)
        .rounding(12.0)
        .inner_margin(egui::Margin::same(18.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new(title).size(16.0).strong().color(TEXT));
                    if !subtitle.is_empty() {
                        ui.label(RichText::new(subtitle).size(13.0).color(MUTED));
                    }
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), actions);
            });
            ui.add_space(6.0);
            body(ui)
        })
        .inner
}

/// Controle segmentado (vários botões colados, um selecionado).
pub fn segmented<T: PartialEq + Copy>(ui: &mut egui::Ui, value: &mut T, options: &[(T, String)]) -> bool {
    let mut changed = false;
    egui::Frame::none().fill(BG_INPUT).rounding(8.0).inner_margin(3.0).show(ui, |ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        ui.horizontal(|ui| {
            for (option, label) in options {
                let selected = *value == *option;
                let text = RichText::new(label).color(if selected { Color32::WHITE } else { MUTED });
                let button = egui::Button::new(text)
                    .fill(if selected { ACCENT } else { Color32::TRANSPARENT })
                    .rounding(6.0)
                    .min_size(egui::vec2(70.0, 28.0));
                if ui.add(button).clicked() && !selected {
                    *value = *option;
                    changed = true;
                }
            }
        });
    });
    changed
}
