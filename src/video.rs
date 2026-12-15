//! Captura, codificação (H.264) e decodificação de vídeo.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;
use tokio::sync::broadcast;

use crate::encoder::{to_yuv, VideoEncoder, Yuv};
use crate::i18n::tr;

/// Resoluções máximas oferecidas (nome, largura, altura). A tela nunca é aumentada.
pub const RESOLUTIONS: [(&str, u32, u32); 2] = [("720p", 1280, 720), ("1080p", 1920, 1080)];
pub const FPS_CHOICES: [u32; 2] = [30, 60];

pub fn resolution(index: u32) -> (u32, u32) {
    let (_, w, h) = RESOLUTIONS[(index as usize).min(RESOLUTIONS.len() - 1)];
    (w, h)
}

fn clamp_fps(fps: u32) -> u32 {
    if fps == 0 { 30 } else { fps.clamp(15, 60) }
}

/// Bitrate para uma resolução e fps: o bastante para texto nítido.
/// (720p30 ≈ 2,8 Mbps; 1080p30 ≈ 6,2; 1440p30 ≈ 9,4; 4K30 ≈ 17,4; 60 fps = 1,5×.)
pub fn bitrate_for(w: u32, h: u32, fps: u32) -> u32 {
    let px = (w * h) as f64;
    let bits_per_pixel = if px <= 1920.0 * 1080.0 { 0.10 } else if px <= 2560.0 * 1440.0 { 0.085 } else { 0.07 };
    let motion = if fps > 30 { 1.5 } else { 1.0 };
    (px * 30.0 * bits_per_pixel * motion) as u32
}
/// Keyframe de segurança. Fora isso, keyframes só quando alguém entra ou se perde
/// (como no WebRTC), porque cada keyframe é um pico de banda.
const KEYFRAME_INTERVAL: Duration = Duration::from_secs(10);
/// Intervalo mínimo entre keyframes pedidos: um espectador com rede ruim
/// não pode encher a transmissão de todos de keyframes.
const KEYFRAME_MIN_GAP: Duration = Duration::from_millis(500);

pub struct VideoPacket {
    pub key: bool,
    pub data: Vec<u8>,
}

/// Frame já reduzido e convertido para YUV. Arc: reenviar o último não copia nada.
type Frame = Arc<Yuv>;

pub type ErrorCallback = Arc<dyn Fn(String) + Send + Sync>;

/// Uma tela disponível para transmitir, com miniatura RGBA para o seletor.
pub struct ScreenInfo {
    pub id: u32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
    pub thumb: Option<(usize, usize, Vec<u8>)>,
}

const THUMB_W: u32 = 320;
const THUMB_H: u32 = 180;

/// Lista as telas da esquerda para a direita (a mesma ordem da mesa), com miniaturas.
pub fn list_screens() -> Result<Vec<ScreenInfo>> {
    // Wayland: a tela é escolhida no diálogo do sistema (capturar aqui abriria um diálogo por miniatura).
    if wayland() {
        return Ok(Vec::new());
    }
    let mut monitors = xcap::Monitor::all()?;
    monitors.sort_by_key(|m| (m.x().unwrap_or(0), m.y().unwrap_or(0)));
    let screens: Vec<ScreenInfo> = monitors
        .iter()
        .filter_map(|m| {
            let thumb = m.capture_image().ok().map(|img| thumbnail(img.as_raw(), img.width(), img.height()));
            Some(ScreenInfo {
                id: m.id().ok()?,
                width: m.width().unwrap_or(0),
                height: m.height().unwrap_or(0),
                primary: m.is_primary().unwrap_or(false),
                thumb,
            })
        })
        .collect();
    if screens.is_empty() {
        anyhow::bail!("{}", tr("no screen found", "nenhuma tela encontrada"));
    }
    Ok(screens)
}

/// Uma janela aberta que pode ser compartilhada sozinha.
pub struct WindowInfo {
    /// Id da janela (no Windows, o HWND).
    pub id: u32,
    pub pid: u32,
    pub app: String,
    pub title: String,
    pub thumb: Option<(usize, usize, Vec<u8>)>,
}

/// Janelas que dá para compartilhar: visíveis, não minimizadas, com título,
/// de tamanho razoável e que não sejam o próprio app.
pub fn list_windows() -> Result<Vec<WindowInfo>> {
    // Wayland não deixa listar as janelas de outros apps: a escolha é pelo diálogo do sistema.
    if wayland() {
        return Ok(Vec::new());
    }
    // X11: lista própria (funciona também em i3, dwm e sem gerenciador de janelas).
    #[cfg(target_os = "linux")]
    {
        let own = std::process::id();
        let mut list = Vec::new();
        for w in crate::x11_capture::list_windows()? {
            if w.pid == own || w.title.trim().is_empty() {
                continue;
            }
            // A miniatura também serve de teste: janela minimizada ou minúscula fica de fora.
            let Ok(mut cap) = crate::x11_capture::ShmCapture::window(w.id) else { continue };
            let Ok(img) = cap.capture() else { continue };
            if img.width < 200 || img.height < 120 {
                continue;
            }
            let thumb = thumbnail_bgrx(img.bgrx, img.width, img.height, img.pitch);
            list.push(WindowInfo { id: w.id, pid: w.pid, app: w.app, title: w.title, thumb: Some(thumb) });
        }
        return Ok(list);
    }
    #[allow(unreachable_code)]
    let own = std::process::id();
    let mut list = Vec::new();
    for w in xcap::Window::all()? {
        let (Ok(id), Ok(pid)) = (w.id(), w.pid()) else { continue };
        let title = w.title().unwrap_or_default();
        let big_enough = w.width().unwrap_or(0) >= 200 && w.height().unwrap_or(0) >= 120;
        if pid == own || title.trim().is_empty() || w.is_minimized().unwrap_or(true) || !big_enough {
            continue;
        }
        let thumb = w.capture_image().ok().map(|img| thumbnail(img.as_raw(), img.width(), img.height()));
        list.push(WindowInfo { id, pid, app: w.app_name().unwrap_or_default(), title, thumb });
    }
    Ok(list)
}

/// Acha a tela pelo id; se ela sumiu (monitor desconectado), usa a principal.
fn find_monitor(id: u32) -> Result<xcap::Monitor> {
    let all = xcap::Monitor::all()?;
    if let Some(i) = all.iter().position(|m| m.id().ok() == Some(id)) {
        return Ok(all.into_iter().nth(i).unwrap());
    }
    let i = all.iter().position(|m| m.is_primary().unwrap_or(false)).unwrap_or(0);
    all.into_iter().nth(i).context(tr("no screen found", "nenhuma tela encontrada"))
}

/// Estatísticas da transmissão (painel "Stats"). Contadores acumulados: a interface
/// lê a cada segundo e calcula as taxas pela diferença.
#[derive(Default)]
pub struct VideoStats {
    /// Como a imagem é capturada (ex.: "GPU · DXGI Desktop Duplication").
    pub capture: Mutex<String>,
    /// Encoder em uso (ex.: "GPU (NVIDIA H.264 Encoder MFT)").
    pub encoder: Mutex<String>,
    pub gpu_encoder: AtomicBool,
    pub width: AtomicU32,
    pub height: AtomicU32,
    /// Frames novos vindos da captura.
    pub captured: AtomicU64,
    /// Frames que viraram pacote H.264.
    pub encoded: AtomicU64,
    /// Frames perdidos: encoder ocupado ou descartados pelo controle de bitrate.
    pub dropped: AtomicU64,
    pub keyframes: AtomicU64,
    /// Bytes de vídeo codificados.
    pub bytes: AtomicU64,
    /// Soma dos tempos (µs) de captura+conversão e de codificação.
    pub capture_us: AtomicU64,
    pub encode_us: AtomicU64,
}

/// Controles da transmissão compartilhados entre rede e vídeo.
pub struct VideoControl {
    /// Id da tela escolhida; pode mudar durante a transmissão.
    pub screen: Arc<AtomicU32>,
    /// Janela de um app específico (0 = tela inteira); também pode mudar ao vivo.
    pub window: Arc<AtomicU32>,
    /// Wayland: muda para reabrir o diálogo do sistema ("escolher de novo").
    pub pick: Arc<AtomicU32>,
    pub running: Arc<AtomicBool>,
    /// Alguém precisa de um keyframe (entrou agora ou perdeu pacotes).
    pub keyframe: Arc<AtomicBool>,
    /// Bitrate alvo em bps, ajustado pela rede conforme a banda dos espectadores.
    pub bitrate: Arc<AtomicU32>,
    /// Bitrate ideal da qualidade atual (o encoder publica; a rede ajusta em volta dele).
    pub base_bitrate: Arc<AtomicU32>,
    /// Índice em RESOLUTIONS e fps escolhidos; podem mudar durante a transmissão.
    pub res: Arc<AtomicU32>,
    pub fps: Arc<AtomicU32>,
    pub stats: Arc<VideoStats>,
    /// Desenhar o cursor na transmissão; pode mudar ao vivo.
    pub show_cursor: Arc<AtomicBool>,
}

/// Inicia as threads de captura e de codificação (separadas, para trabalharem em paralelo).
/// Elas param quando `running` vira false. Bloqueia só até a captura inicializar.
/// `on_encoder` recebe o nome do codificador em uso (GPU ou CPU).
pub fn start_capture(ctl: VideoControl, tx: broadcast::Sender<Arc<VideoPacket>>, on_error: ErrorCallback) -> Result<()> {
    let (frame_tx, frame_rx) = mpsc::sync_channel::<Frame>(1);
    let (init_tx, init_rx) = mpsc::channel::<Result<()>>();

    let capture_tx = tx.clone();
    let capture_err = on_error.clone();
    let capture_ctl = (ctl.screen, ctl.window, ctl.pick, ctl.running, ctl.keyframe.clone(), ctl.res, ctl.fps.clone(), ctl.stats.clone(), ctl.show_cursor);
    std::thread::spawn(move || capture_loop(capture_ctl, capture_tx, frame_tx, init_tx, capture_err));
    let encode_ctl = (ctl.keyframe, ctl.bitrate, ctl.base_bitrate, ctl.fps, ctl.stats);
    std::thread::spawn(move || encode_loop(frame_rx, encode_ctl, tx, on_error));

    init_rx
        .recv()
        .context(tr("the capture thread stopped unexpectedly", "a thread de captura terminou inesperadamente"))?
}

type CaptureCtl = (
    Arc<AtomicU32>,
    Arc<AtomicU32>,
    Arc<AtomicU32>,
    Arc<AtomicBool>,
    Arc<AtomicBool>,
    Arc<AtomicU32>,
    Arc<AtomicU32>,
    Arc<VideoStats>,
    Arc<AtomicBool>,
);

fn capture_loop(
    (screen, window, pick, running, keyframe, res, fps, stats, show_cursor): CaptureCtl,
    video_tx: broadcast::Sender<Arc<VideoPacket>>,
    frame_tx: mpsc::SyncSender<Frame>,
    init: mpsc::Sender<Result<()>>,
    on_error: ErrorCallback,
) {
    let target = || (screen.load(Ordering::Relaxed), window.load(Ordering::Relaxed), pick.load(Ordering::Relaxed));
    let mut max_size = resolution(res.load(Ordering::Relaxed));
    let mut current = target();
    let mut source = match Source::open(current, max_size) {
        Ok(source) => {
            let _ = init.send(Ok(()));
            source
        }
        Err(e) => {
            let _ = init.send(Err(e));
            return;
        }
    };

    // Última imagem enviada: se a tela está parada e alguém entra, ela é reenviada como keyframe.
    let mut last: Option<Frame> = None;
    while running.load(Ordering::Relaxed) {
        let start = Instant::now();
        let frame_time = Duration::from_secs(1) / clamp_fps(fps.load(Ordering::Relaxed));
        // Qualidade trocada durante a transmissão: a próxima imagem já sai no tamanho novo.
        let wanted_size = resolution(res.load(Ordering::Relaxed));
        if wanted_size != max_size {
            max_size = wanted_size;
            last = None;
        }
        // Troca de tela/app no meio da transmissão: os espectadores recomeçam por um keyframe.
        let wanted = target();
        if wanted != current {
            current = wanted;
            if let Ok(s) = Source::open(wanted, max_size) {
                source = s;
                last = None;
                keyframe.store(true, Ordering::Relaxed);
            }
        }
        // Sem espectadores, não gasta CPU capturando.
        if video_tx.receiver_count() == 0 {
            std::thread::sleep(frame_time);
            continue;
        }

        let need_key = keyframe.load(Ordering::Relaxed);
        let method = source.method();
        if *stats.capture.lock().unwrap() != method {
            *stats.capture.lock().unwrap() = method.to_string();
        }
        let captured_at = Instant::now();
        let cursor = show_cursor.load(Ordering::Relaxed);
        let fresh = match source.capture(frame_time, need_key && last.is_none(), max_size, cursor) {
            Ok(fresh) => fresh,
            Err(_) if source.is_app() => {
                // Nunca cai para a tela inteira sozinho: mostraria o que a pessoa não escolheu.
                return on_error(tr("The shared app was closed.", "O app compartilhado foi fechado.").to_string());
            }
            Err(e) => return on_error(format!("{}{e:#}", tr("failed to capture the screen: ", "falha ao capturar a tela: "))),
        };
        if source.take_recovered() {
            keyframe.store(true, Ordering::Relaxed);
        }
        let frame = match fresh {
            Some(frame) => {
                stats.captured.fetch_add(1, Ordering::Relaxed);
                stats.capture_us.fetch_add(captured_at.elapsed().as_micros() as u64, Ordering::Relaxed);
                last = Some(frame.clone());
                Some(frame)
            }
            None if need_key => last.clone(),
            None => None, // nada mudou na tela
        };
        if let Some(frame) = frame {
            // Se o encoder ainda está ocupado, descarta o frame (mantém a latência baixa).
            if frame_tx.try_send(frame).is_err() {
                stats.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
        if let Some(rest) = frame_time.checked_sub(start.elapsed()) {
            std::thread::sleep(rest);
        }
    }
    // frame_tx é dropado aqui, o que encerra a thread do encoder.
}

/// Sessão Wayland? Lá a tela só pode ser capturada pelo diálogo do sistema (portal).
pub fn wayland() -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_default();
    session == "wayland" || (session != "x11" && std::env::var_os("WAYLAND_DISPLAY").is_some_and(|d| !d.is_empty()))
}

/// De onde vêm as imagens: um monitor inteiro, a janela de um app, ou (Wayland)
/// o que a pessoa escolheu no diálogo do sistema.
enum Source {
    Screen(ScreenSource),
    Window(WindowSource),
    #[cfg(target_os = "linux")]
    Portal { stream: Arc<crate::pipewire_capture::PortalStream>, seen: u64, app: bool },
}

impl Source {
    /// `(tela, janela, escolha)`: janela 0 = tela inteira. `escolha` muda para reabrir
    /// o diálogo do sistema no Wayland.
    fn open((screen, window, _pick): (u32, u32, u32), max: (u32, u32)) -> Result<Self> {
        #[cfg(target_os = "linux")]
        if wayland() {
            let app = window != 0;
            let stream = crate::pipewire_capture::PortalStream::open(app, max)?;
            return Ok(Self::Portal { stream, seen: 0, app });
        }
        let _ = max;
        if window != 0 {
            Ok(Self::Window(WindowSource::open(window)?))
        } else {
            Ok(Self::Screen(ScreenSource::open(screen)?))
        }
    }

    /// Como a imagem está sendo capturada agora (para o painel de estatísticas).
    fn method(&self) -> &'static str {
        match self {
            #[cfg(windows)]
            Self::Screen(s) if s.gpu.is_some() => "GPU · DXGI Desktop Duplication",
            #[cfg(windows)]
            Self::Screen(_) => "CPU · GDI",
            #[cfg(target_os = "linux")]
            Self::Screen(s) if s.shm.is_some() => "X11 · MIT-SHM",
            #[cfg(target_os = "linux")]
            Self::Screen(_) => "X11 · GetImage",
            #[cfg(not(any(windows, target_os = "linux")))]
            Self::Screen(_) => "xcap",
            #[cfg(windows)]
            Self::Window(w) if w.gpu.is_some() => "GPU · Windows Graphics Capture",
            #[cfg(windows)]
            Self::Window(_) => "CPU · PrintWindow",
            #[cfg(target_os = "linux")]
            Self::Window(w) if w.shm.is_some() => "X11 · MIT-SHM (window)",
            #[cfg(target_os = "linux")]
            Self::Window(_) => "X11 · GetImage (window)",
            #[cfg(not(any(windows, target_os = "linux")))]
            Self::Window(_) => "xcap (window)",
            #[cfg(target_os = "linux")]
            Self::Portal { .. } => "Wayland · portal + PipeWire",
        }
    }

    /// Compartilhando um app (se ele fechar, a transmissão para em vez de mostrar a tela).
    fn is_app(&self) -> bool {
        match self {
            Self::Window(_) => true,
            Self::Screen(_) => false,
            #[cfg(target_os = "linux")]
            Self::Portal { app, .. } => *app,
        }
    }

    /// A captura voltou depois de uma interrupção (ex.: prompt do UAC)? Lê e zera.
    fn take_recovered(&mut self) -> bool {
        match self {
            #[cfg(windows)]
            Self::Screen(s) => std::mem::take(&mut s.recovered),
            _ => false,
        }
    }

    fn capture(&mut self, wait: Duration, force: bool, max: (u32, u32), cursor: bool) -> Result<Option<Frame>> {
        let _ = cursor; // Linux/X11 e Wayland: ainda sem desenho do cursor
        match self {
            Self::Screen(s) => s.capture(wait, force, max, cursor),
            Self::Window(w) => w.capture(wait, force, max, cursor),
            #[cfg(target_os = "linux")]
            Self::Portal { stream, seen, .. } => {
                stream.set_max(max);
                // Espera um pouco por um frame novo (o PipeWire manda quando a tela muda).
                let deadline = Instant::now() + wait;
                loop {
                    if stream.closed() {
                        anyhow::bail!("{}", tr("Screen sharing was stopped by the system.", "O compartilhamento foi encerrado pelo sistema."));
                    }
                    if let Some(frame) = stream.frame(seen, false) {
                        return Ok(Some(frame));
                    }
                    if Instant::now() >= deadline {
                        return Ok(if force { stream.frame(seen, true) } else { None });
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        }
    }
}

/// Janela de um app. Windows: GPU (Windows Graphics Capture) ou PrintWindow.
/// Linux/X11: memória compartilhada (MIT-SHM) ou o GetImage comum do xcap.
struct WindowSource {
    id: u32,
    #[cfg(windows)]
    gpu: Option<crate::wgc::WindowCapture>,
    #[cfg(target_os = "linux")]
    shm: Option<crate::x11_capture::ShmCapture>,
    fallback: Option<xcap::Window>,
}

impl WindowSource {
    fn open(id: u32) -> Result<Self> {
        #[cfg(windows)]
        if !crate::wgc::window_exists(id) {
            anyhow::bail!("{}", tr("The shared app was closed.", "O app compartilhado foi fechado."));
        }
        let fallback = xcap::Window::all()?.into_iter().find(|w| w.id().ok() == Some(id));
        #[cfg(windows)]
        {
            let gpu = crate::wgc::WindowCapture::new(id).ok();
            if gpu.is_none() && fallback.is_none() {
                anyhow::bail!("{}", tr("The shared app was closed.", "O app compartilhado foi fechado."));
            }
            Ok(Self { id, gpu, fallback })
        }
        #[cfg(target_os = "linux")]
        {
            let shm = crate::x11_capture::ShmCapture::window(id).ok();
            if shm.is_none() && fallback.is_none() {
                anyhow::bail!("{}", tr("The shared app was closed.", "O app compartilhado foi fechado."));
            }
            Ok(Self { id, shm, fallback })
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            let fallback = Some(fallback.context(tr("The shared app was closed.", "O app compartilhado foi fechado."))?);
            Ok(Self { id, fallback })
        }
    }

    fn capture(&mut self, wait: Duration, force: bool, max: (u32, u32), cursor: bool) -> Result<Option<Frame>> {
        let (max_w, max_h) = max;
        let _ = cursor;
        #[cfg(windows)]
        {
            if !crate::wgc::window_exists(self.id) {
                anyhow::bail!("janela fechada");
            }
            if let Some(gpu) = &mut self.gpu {
                let mut fresh = None;
                let got = gpu.next_frame(wait.as_millis() as u32, cursor, |m| {
                    fresh = Some(Arc::new(to_yuv(m.bgra, m.width, m.height, m.pitch, true, max_w, max_h)));
                });
                match got {
                    Ok(_) if fresh.is_some() || !force => return Ok(fresh),
                    Ok(_) => {} // janela parada, mas precisa de imagem agora: usa o PrintWindow
                    Err(_) => self.gpu = None,
                }
            }
        }
        #[cfg(target_os = "linux")]
        if let Some(shm) = &mut self.shm {
            let frame = shm.capture().map(|img| Arc::new(to_yuv(img.bgrx, img.width, img.height, img.pitch, true, max_w, max_h)));
            return match frame {
                Ok(frame) => Ok(Some(frame)),
                // Minimizada ou fora da tela: sem imagem nova (a última é reenviada se preciso).
                Err(_) if shm.window_alive() => Ok(None),
                Err(_) => anyhow::bail!("janela fechada"),
            };
        }
        let _ = (self.id, wait, force);
        let window = self.fallback.as_ref().context("janela fechada")?;
        let image = window.capture_image()?;
        let (w, h) = (image.width(), image.height());
        Ok(Some(Arc::new(to_yuv(image.as_raw(), w, h, w as usize * 4, false, max_w, max_h))))
    }
}

/// Monitor inteiro. Windows: GPU (DXGI) ou GDI. Linux/X11: MIT-SHM ou GetImage.
struct ScreenSource {
    monitor: xcap::Monitor,
    #[cfg(windows)]
    gpu: Option<crate::dxgi::Duplicator>,
    #[cfg(windows)]
    retry_gpu: Instant,
    /// A captura pela GPU voltou depois de cair (o próximo frame deve ser keyframe).
    #[cfg(windows)]
    recovered: bool,
    #[cfg(target_os = "linux")]
    shm: Option<crate::x11_capture::ShmCapture>,
}

impl ScreenSource {
    fn open(id: u32) -> Result<Self> {
        let monitor = find_monitor(id)?;
        #[cfg(windows)]
        {
            let gpu = Self::open_gpu(&monitor);
            Ok(Self { monitor, gpu, retry_gpu: Instant::now() + Duration::from_secs(3), recovered: false })
        }
        #[cfg(target_os = "linux")]
        {
            let shm = (|| {
                let (x, y, w, h) = (monitor.x().ok()?, monitor.y().ok()?, monitor.width().ok()?, monitor.height().ok()?);
                crate::x11_capture::ShmCapture::monitor(x, y, w, h).ok()
            })();
            Ok(Self { monitor, shm })
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        Ok(Self { monitor })
    }

    #[cfg(windows)]
    fn open_gpu(monitor: &xcap::Monitor) -> Option<crate::dxgi::Duplicator> {
        crate::dxgi::Duplicator::new(monitor.x().ok()?, monitor.y().ok()?).ok()
    }

    /// Imagem nova, já reduzida para caber em `max` e em YUV, ou None se a tela não mudou.
    /// `force`: precisa de uma imagem agora, mesmo que nada tenha mudado.
    fn capture(&mut self, wait: Duration, force: bool, max: (u32, u32), cursor: bool) -> Result<Option<Frame>> {
        let (max_w, max_h) = max;
        let _ = (wait, force, cursor);
        #[cfg(windows)]
        {
            if self.gpu.is_none() && Instant::now() >= self.retry_gpu {
                // A GPU falha por um tempo, por exemplo, na tela do UAC: tenta voltar para ela.
                self.gpu = Self::open_gpu(&self.monitor);
                self.retry_gpu = Instant::now() + Duration::from_secs(1);
                if self.gpu.is_some() {
                    // Voltou (ex.: o UAC fechou): recomeça os espectadores por um keyframe limpo.
                    self.recovered = true;
                }
            }
            if let Some(gpu) = &mut self.gpu {
                let mut fresh = None;
                let result = gpu.next_frame(wait.as_millis() as u32, cursor, |m| {
                    fresh = Some(Arc::new(to_yuv(m.bgra, m.width, m.height, m.pitch, true, max_w, max_h)));
                });
                match result {
                    Ok(_) if fresh.is_some() || !force => return Ok(fresh),
                    Ok(_) => {} // nada novo, mas precisa de imagem: pega pela GDI
                    Err(_) => {
                        self.gpu = None;
                        self.retry_gpu = Instant::now() + Duration::from_secs(1);
                    }
                }
            }
        }
        #[cfg(target_os = "linux")]
        if let Some(shm) = &mut self.shm {
            match shm.capture() {
                Ok(img) => return Ok(Some(Arc::new(to_yuv(img.bgrx, img.width, img.height, img.pitch, true, max_w, max_h)))),
                Err(_) => self.shm = None, // volta para o GetImage comum
            }
        }
        let image = match self.monitor.capture_image() {
            Ok(image) => image,
            // Windows: a tela segura (prompt do UAC, Ctrl+Alt+Del, tela de bloqueio) bloqueia
            // tanto o DXGI quanto a GDI. É temporário: fica sem imagem nova (os espectadores
            // continuam com a última) e a GPU é tentada de novo a cada segundo. Antes isso
            // virava um erro fatal que matava a captura, e a transmissão congelava de vez.
            #[cfg(windows)]
            Err(_) => {
                self.retry_gpu = self.retry_gpu.min(Instant::now() + Duration::from_secs(1));
                std::thread::sleep(wait.min(Duration::from_millis(100)));
                return Ok(None);
            }
            #[cfg(not(windows))]
            Err(e) => return Err(e.into()),
        };
        let (w, h) = (image.width(), image.height());
        Ok(Some(Arc::new(to_yuv(image.as_raw(), w, h, w as usize * 4, false, max_w, max_h))))
    }
}

/// Falhas do encoder na GPU durante uma sessão antes de ficar na CPU de vez.
const MAX_GPU_FAILURES: u32 = 3;

type EncodeCtl =(Arc<AtomicBool>, Arc<AtomicU32>, Arc<AtomicU32>, Arc<AtomicU32>, Arc<VideoStats>);

fn encode_loop(
    frames: mpsc::Receiver<Frame>,
    (keyframe, bitrate, base_bitrate, fps_choice, stats): EncodeCtl,
    tx: broadcast::Sender<Arc<VideoPacket>>,
    on_error: ErrorCallback,
) {
    let mut encoder: Option<VideoEncoder> = None;
    let mut size = (0, 0);
    let mut fps = 0;
    let mut allow_gpu = true;
    let mut gpu_failures = 0;
    let mut current_bitrate = 0;
    let mut force_key = true;
    let mut last_key = Instant::now();
    let t0 = Instant::now();

    while let Ok(frame) = frames.recv() {
        // O encoder é criado no tamanho e fps atuais (e recriado se a qualidade ou a tela mudar).
        let wanted_fps = clamp_fps(fps_choice.load(Ordering::Relaxed));
        if encoder.is_none() || size != (frame.w, frame.h) || fps != wanted_fps {
            let bps = bitrate_for(frame.w, frame.h, wanted_fps);
            base_bitrate.store(bps, Ordering::Relaxed);
            bitrate.store(bps, Ordering::Relaxed);
            drop(encoder.take()); // libera o encoder antigo (e a GPU) antes de criar o novo
            match VideoEncoder::new(frame.w, frame.h, wanted_fps, bps, allow_gpu) {
                Ok((e, gpu_error)) => {
                    let mut name = e.name();
                    if let Some(why) = gpu_error {
                        eprintln!("encoder na GPU indisponível: {why}");
                        name = format!("{name} · {}{why}", tr("GPU unavailable: ", "GPU indisponível: "));
                    }
                    *stats.encoder.lock().unwrap() = name;
                    stats.gpu_encoder.store(e.is_gpu(), Ordering::Relaxed);
                    stats.width.store(frame.w, Ordering::Relaxed);
                    stats.height.store(frame.h, Ordering::Relaxed);
                    encoder = Some(e);
                    size = (frame.w, frame.h);
                    fps = wanted_fps;
                    current_bitrate = bps;
                    force_key = true;
                }
                Err(e) => return on_error(format!("{}{e:#}", tr("failed to start the H.264 encoder: ", "falha ao iniciar o encoder H.264: "))),
            }
        }
        let enc = encoder.as_mut().unwrap();

        let bps = bitrate.load(Ordering::Relaxed);
        if bps != current_bitrate {
            enc.set_bitrate(bps);
            current_bitrate = bps;
        }

        let requested = keyframe.load(Ordering::Relaxed) && last_key.elapsed() >= KEYFRAME_MIN_GAP;
        let key = force_key || requested || last_key.elapsed() >= KEYFRAME_INTERVAL;
        if key {
            keyframe.store(false, Ordering::Relaxed);
        }
        // Horário real de cada frame: o controle de bitrate depende dele.
        let ts = t0.elapsed().as_millis() as u64;
        let started = Instant::now();
        let result = enc.encode(&frame, ts, key);
        stats.encode_us.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        match result {
            Ok(Some(packet)) => {
                stats.encoded.fetch_add(1, Ordering::Relaxed);
                stats.bytes.fetch_add(packet.data.len() as u64, Ordering::Relaxed);
                if packet.key {
                    stats.keyframes.fetch_add(1, Ordering::Relaxed);
                    last_key = Instant::now();
                    force_key = false;
                }
                let _ = tx.send(Arc::new(VideoPacket { key: packet.key, data: packet.data }));
            }
            Ok(None) => {
                stats.dropped.fetch_add(1, Ordering::Relaxed);
                if key {
                    force_key = true; // o keyframe pedido ainda não saiu
                }
            }
            Err(e) if enc.is_gpu() => {
                // A GPU falhou no meio do caminho: recria o encoder. Um erro isolado (ex.: troca
                // de driver/placa no notebook) não deve prender a sessão inteira na CPU; só
                // depois de falhar algumas vezes é que desiste da GPU de vez.
                eprintln!("encoder na GPU falhou: {e:#}");
                gpu_failures += 1;
                allow_gpu = gpu_failures < MAX_GPU_FAILURES;
                encoder = None;
                force_key = true;
            }
            Err(e) => return on_error(format!("{}{e:#}", tr("failed to encode video: ", "falha ao codificar o vídeo: "))),
        }
    }
}

/// Miniatura RGBA (vizinho mais próximo) para o seletor de telas.
fn thumbnail(src: &[u8], w: u32, h: u32) -> (usize, usize, Vec<u8>) {
    let factor = (THUMB_W as f32 / w as f32).min(THUMB_H as f32 / h as f32).min(1.0);
    let nw = ((w as f32 * factor) as usize).max(1);
    let nh = ((h as f32 * factor) as usize).max(1);
    let mut rgba = Vec::with_capacity(nw * nh * 4);
    for y in 0..nh {
        let row = (y * h as usize / nh) * w as usize;
        for x in 0..nw {
            let i = (row + x * w as usize / nw) * 4;
            rgba.extend_from_slice(&src[i..i + 4]);
        }
    }
    (nw, nh, rgba)
}

/// Miniatura a partir de BGRX (captura do X11): troca vermelho e azul e põe alfa opaco.
#[cfg(target_os = "linux")]
fn thumbnail_bgrx(src: &[u8], w: u32, h: u32, pitch: usize) -> (usize, usize, Vec<u8>) {
    let factor = (THUMB_W as f32 / w as f32).min(THUMB_H as f32 / h as f32).min(1.0);
    let nw = ((w as f32 * factor) as usize).max(1);
    let nh = ((h as f32 * factor) as usize).max(1);
    let mut rgba = Vec::with_capacity(nw * nh * 4);
    for y in 0..nh {
        let row = (y * h as usize / nh) * pitch;
        for x in 0..nw {
            let i = row + (x * w as usize / nw) * 4;
            rgba.extend_from_slice(&[src[i + 2], src[i + 1], src[i], 255]);
        }
    }
    (nw, nh, rgba)
}

/// Estatísticas de quem assiste: frames decodificados e tempo (µs) gasto.
#[derive(Default)]
pub struct DecodeStats {
    pub decoded: AtomicU64,
    pub decode_us: AtomicU64,
}

/// Decodifica pacotes H.264 até o canal fechar. Roda numa thread própria
/// (o decoder do OpenH264 não pode mudar de thread).
pub fn decode_loop(
    mut packets: tokio::sync::mpsc::Receiver<Vec<u8>>,
    stats: Arc<DecodeStats>,
    mut on_frame: impl FnMut(eframe::egui::ColorImage),
) -> Result<()> {
    use eframe::egui::{Color32, ColorImage};
    let mut decoder = Decoder::new()?;
    while let Some(packet) = packets.blocking_recv() {
        // Um pacote corrompido não derruba a sessão: o próximo keyframe corrige a imagem.
        let started = Instant::now();
        let decoded = decoder.decode(&packet);
        if let Ok(Some(yuv)) = decoded {
            let (w, h) = yuv.dimensions();
            // Converte direto para o formato da textura, aqui nesta thread: a interface
            // só envia para a GPU (importante em 1440p/4K).
            let mut pixels = vec![Color32::BLACK; w * h];
            // Color32 é #[repr(C)] [u8; 4] em RGBA; alfa 255 = já pré-multiplicado.
            let bytes = unsafe { std::slice::from_raw_parts_mut(pixels.as_mut_ptr().cast::<u8>(), w * h * 4) };
            yuv.write_rgba8(bytes);
            stats.decode_us.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
            stats.decoded.fetch_add(1, Ordering::Relaxed);
            on_frame(ColorImage { size: [w, h], pixels });
        }
    }
    Ok(())
}
