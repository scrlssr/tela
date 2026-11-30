//! Captura, codificação (H.264) e decodificação de vídeo.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc};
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
pub type InfoCallback = Arc<dyn Fn(String) + Send + Sync>;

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

/// Controles da transmissão compartilhados entre rede e vídeo.
pub struct VideoControl {
    /// Id da tela escolhida; pode mudar durante a transmissão.
    pub screen: Arc<AtomicU32>,
    /// Janela de um app específico (0 = tela inteira); também pode mudar ao vivo.
    pub window: Arc<AtomicU32>,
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
}

/// Inicia as threads de captura e de codificação (separadas, para trabalharem em paralelo).
/// Elas param quando `running` vira false. Bloqueia só até a captura inicializar.
/// `on_encoder` recebe o nome do codificador em uso (GPU ou CPU).
pub fn start_capture(
    ctl: VideoControl,
    tx: broadcast::Sender<Arc<VideoPacket>>,
    on_error: ErrorCallback,
    on_encoder: InfoCallback,
) -> Result<()> {
    let (frame_tx, frame_rx) = mpsc::sync_channel::<Frame>(1);
    let (init_tx, init_rx) = mpsc::channel::<Result<()>>();

    let capture_tx = tx.clone();
    let capture_err = on_error.clone();
    let capture_ctl = (ctl.screen, ctl.window, ctl.running, ctl.keyframe.clone(), ctl.res, ctl.fps.clone());
    std::thread::spawn(move || capture_loop(capture_ctl, capture_tx, frame_tx, init_tx, capture_err));
    let encode_ctl = (ctl.keyframe, ctl.bitrate, ctl.base_bitrate, ctl.fps);
    std::thread::spawn(move || encode_loop(frame_rx, encode_ctl, tx, on_error, on_encoder));

    init_rx
        .recv()
        .context(tr("the capture thread stopped unexpectedly", "a thread de captura terminou inesperadamente"))?
}

type CaptureCtl = (Arc<AtomicU32>, Arc<AtomicU32>, Arc<AtomicBool>, Arc<AtomicBool>, Arc<AtomicU32>, Arc<AtomicU32>);

fn capture_loop(
    (screen, window, running, keyframe, res, fps): CaptureCtl,
    video_tx: broadcast::Sender<Arc<VideoPacket>>,
    frame_tx: mpsc::SyncSender<Frame>,
    init: mpsc::Sender<Result<()>>,
    on_error: ErrorCallback,
) {
    let target = |s: &AtomicU32, w: &AtomicU32| (s.load(Ordering::Relaxed), w.load(Ordering::Relaxed));
    let mut current = target(&screen, &window);
    let mut source = match Source::open(current) {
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
    let mut max_size = (0, 0);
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
        let wanted = target(&screen, &window);
        if wanted != current {
            current = wanted;
            if let Ok(s) = Source::open(wanted) {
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
        let fresh = match source.capture(frame_time, need_key && last.is_none(), max_size) {
            Ok(fresh) => fresh,
            Err(_) if matches!(source, Source::Window(_)) => {
                // Nunca cai para a tela inteira sozinho: mostraria o que a pessoa não escolheu.
                return on_error(tr("The shared app was closed.", "O app compartilhado foi fechado.").to_string());
            }
            Err(e) => return on_error(format!("{}{e:#}", tr("failed to capture the screen: ", "falha ao capturar a tela: "))),
        };
        let frame = match fresh {
            Some(frame) => {
                last = Some(frame.clone());
                Some(frame)
            }
            None if need_key => last.clone(),
            None => None, // nada mudou na tela
        };
        if let Some(frame) = frame {
            // Se o encoder ainda está ocupado, descarta o frame (mantém a latência baixa).
            let _ = frame_tx.try_send(frame);
        }
        if let Some(rest) = frame_time.checked_sub(start.elapsed()) {
            std::thread::sleep(rest);
        }
    }
    // frame_tx é dropado aqui, o que encerra a thread do encoder.
}

/// De onde vêm as imagens: um monitor inteiro ou a janela de um app.
enum Source {
    Screen(ScreenSource),
    Window(WindowSource),
}

impl Source {
    /// `(tela, janela)`: janela 0 = tela inteira.
    fn open((screen, window): (u32, u32)) -> Result<Self> {
        if window != 0 {
            Ok(Self::Window(WindowSource::open(window)?))
        } else {
            Ok(Self::Screen(ScreenSource::open(screen)?))
        }
    }

    fn capture(&mut self, wait: Duration, force: bool, max: (u32, u32)) -> Result<Option<Frame>> {
        match self {
            Self::Screen(s) => s.capture(wait, force, max),
            Self::Window(w) => w.capture(wait, force, max),
        }
    }
}

/// Janela de um app: GPU (Windows Graphics Capture) ou, se falhar, PrintWindow (xcap).
struct WindowSource {
    id: u32,
    #[cfg(windows)]
    gpu: Option<crate::wgc::WindowCapture>,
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
        #[cfg(not(windows))]
        {
            let fallback = Some(fallback.context(tr("The shared app was closed.", "O app compartilhado foi fechado."))?);
            Ok(Self { id, fallback })
        }
    }

    fn capture(&mut self, wait: Duration, force: bool, max: (u32, u32)) -> Result<Option<Frame>> {
        let (max_w, max_h) = max;
        #[cfg(windows)]
        {
            if !crate::wgc::window_exists(self.id) {
                anyhow::bail!("janela fechada");
            }
            if let Some(gpu) = &mut self.gpu {
                let mut fresh = None;
                let got = gpu.next_frame(wait.as_millis() as u32, |m| {
                    fresh = Some(Arc::new(to_yuv(m.bgra, m.width, m.height, m.pitch, true, max_w, max_h)));
                });
                match got {
                    Ok(_) if fresh.is_some() || !force => return Ok(fresh),
                    Ok(_) => {} // janela parada, mas precisa de imagem agora: usa o PrintWindow
                    Err(_) => self.gpu = None,
                }
            }
        }
        let _ = self.id;
        let window = self.fallback.as_ref().context("janela fechada")?;
        let image = window.capture_image()?;
        let (w, h) = (image.width(), image.height());
        Ok(Some(Arc::new(to_yuv(image.as_raw(), w, h, w as usize * 4, false, max_w, max_h))))
    }
}

/// Monitor inteiro: GPU (DXGI, rápido) ou GDI (funciona sempre, mais lento).
struct ScreenSource {
    monitor: xcap::Monitor,
    #[cfg(windows)]
    gpu: Option<crate::dxgi::Duplicator>,
    #[cfg(windows)]
    retry_gpu: Instant,
}

impl ScreenSource {
    fn open(id: u32) -> Result<Self> {
        let monitor = find_monitor(id)?;
        #[cfg(windows)]
        {
            let gpu = Self::open_gpu(&monitor);
            Ok(Self { monitor, gpu, retry_gpu: Instant::now() + Duration::from_secs(3) })
        }
        #[cfg(not(windows))]
        Ok(Self { monitor })
    }

    #[cfg(windows)]
    fn open_gpu(monitor: &xcap::Monitor) -> Option<crate::dxgi::Duplicator> {
        crate::dxgi::Duplicator::new(monitor.x().ok()?, monitor.y().ok()?).ok()
    }

    /// Imagem nova, já reduzida para caber em `max` e em YUV, ou None se a tela não mudou.
    /// `force`: precisa de uma imagem agora, mesmo que nada tenha mudado.
    fn capture(&mut self, wait: Duration, force: bool, max: (u32, u32)) -> Result<Option<Frame>> {
        let (max_w, max_h) = max;
        #[cfg(windows)]
        {
            if self.gpu.is_none() && Instant::now() >= self.retry_gpu {
                // A GPU falha por um tempo, por exemplo, na tela do UAC: tenta voltar para ela.
                self.gpu = Self::open_gpu(&self.monitor);
                self.retry_gpu = Instant::now() + Duration::from_secs(3);
            }
            if let Some(gpu) = &mut self.gpu {
                let mut fresh = None;
                let result = gpu.next_frame(wait.as_millis() as u32, |m| {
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
        let image = self.monitor.capture_image()?;
        let (w, h) = (image.width(), image.height());
        Ok(Some(Arc::new(to_yuv(image.as_raw(), w, h, w as usize * 4, false, max_w, max_h))))
    }
}

type EncodeCtl = (Arc<AtomicBool>, Arc<AtomicU32>, Arc<AtomicU32>, Arc<AtomicU32>);

fn encode_loop(
    frames: mpsc::Receiver<Frame>,
    (keyframe, bitrate, base_bitrate, fps_choice): EncodeCtl,
    tx: broadcast::Sender<Arc<VideoPacket>>,
    on_error: ErrorCallback,
    on_encoder: InfoCallback,
) {
    let mut encoder: Option<VideoEncoder> = None;
    let mut size = (0, 0);
    let mut fps = 0;
    let mut allow_gpu = true;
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
                Ok(e) => {
                    on_encoder(format!("{} · {}×{} · {} fps", e.name(), frame.w, frame.h, wanted_fps));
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
        match enc.encode(&frame, ts, key) {
            Ok(Some(packet)) => {
                if packet.key {
                    last_key = Instant::now();
                    force_key = false;
                }
                let _ = tx.send(Arc::new(VideoPacket { key: packet.key, data: packet.data }));
            }
            Ok(None) => {
                if key {
                    force_key = true; // o keyframe pedido ainda não saiu
                }
            }
            Err(_) if enc.is_gpu() => {
                // A GPU falhou no meio do caminho: segue na CPU.
                allow_gpu = false;
                encoder = None;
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

/// Decodifica pacotes H.264 até o canal fechar. Roda numa thread própria
/// (o decoder do OpenH264 não pode mudar de thread).
pub fn decode_loop(
    mut packets: tokio::sync::mpsc::Receiver<Vec<u8>>,
    mut on_frame: impl FnMut(eframe::egui::ColorImage),
) -> Result<()> {
    use eframe::egui::{Color32, ColorImage};
    let mut decoder = Decoder::new()?;
    while let Some(packet) = packets.blocking_recv() {
        // Um pacote corrompido não derruba a sessão: o próximo keyframe corrige a imagem.
        if let Ok(Some(yuv)) = decoder.decode(&packet) {
            let (w, h) = yuv.dimensions();
            // Converte direto para o formato da textura, aqui nesta thread: a interface
            // só envia para a GPU (importante em 1440p/4K).
            let mut pixels = vec![Color32::BLACK; w * h];
            // Color32 é #[repr(C)] [u8; 4] em RGBA; alfa 255 = já pré-multiplicado.
            let bytes = unsafe { std::slice::from_raw_parts_mut(pixels.as_mut_ptr().cast::<u8>(), w * h * 4) };
            yuv.write_rgba8(bytes);
            on_frame(ColorImage { size: [w, h], pixels });
        }
    }
    Ok(())
}
