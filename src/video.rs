//! Captura, codificação (H.264) e decodificação de vídeo.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use openh264::decoder::Decoder;
use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, FrameType, RateControlMode, UsageType};
use openh264::formats::{RgbaSliceU8, YUVBuffer, YUVSource};
use openh264::OpenH264API;
use tokio::sync::broadcast;

pub const MAX_W: u32 = 1280;
pub const MAX_H: u32 = 720;
pub const FPS: u32 = 30;
/// ~2,5 Mbps por espectador: bom para texto nítido em 720p.
pub const BITRATE_BPS: u32 = 2_500_000;
/// Keyframe periódico de segurança (além dos pedidos quando alguém entra ou atrasa).
const KEYFRAME_INTERVAL: Duration = Duration::from_secs(4);

pub struct VideoPacket {
    pub key: bool,
    pub data: Vec<u8>,
}

struct Frame {
    rgba: Vec<u8>,
    w: u32,
    h: u32,
}

pub type ErrorCallback = Arc<dyn Fn(String) + Send + Sync>;

/// Inicia as threads de captura e de codificação (separadas, para trabalharem em paralelo).
/// Elas param quando `running` vira false. Bloqueia só até a captura inicializar.
pub fn start_capture(
    running: Arc<AtomicBool>,
    keyframe: Arc<AtomicBool>,
    tx: broadcast::Sender<Arc<VideoPacket>>,
    on_error: ErrorCallback,
) -> Result<()> {
    let (frame_tx, frame_rx) = mpsc::sync_channel::<Frame>(1);
    let (init_tx, init_rx) = mpsc::channel::<Result<()>>();

    let capture_tx = tx.clone();
    let capture_err = on_error.clone();
    std::thread::spawn(move || capture_loop(running, capture_tx, frame_tx, init_tx, capture_err));
    std::thread::spawn(move || encode_loop(frame_rx, keyframe, tx, on_error));

    init_rx
        .recv()
        .context("a thread de captura terminou inesperadamente")?
}

fn capture_loop(
    running: Arc<AtomicBool>,
    video_tx: broadcast::Sender<Arc<VideoPacket>>,
    frame_tx: mpsc::SyncSender<Frame>,
    init: mpsc::Sender<Result<()>>,
    on_error: ErrorCallback,
) {
    let monitor = match xcap::Monitor::all()
        .map_err(anyhow::Error::from)
        .and_then(|all| all.into_iter().next().context("nenhum monitor encontrado"))
    {
        Ok(monitor) => {
            let _ = init.send(Ok(()));
            monitor
        }
        Err(e) => {
            let _ = init.send(Err(e));
            return;
        }
    };

    let frame_time = Duration::from_secs(1) / FPS;
    while running.load(Ordering::Relaxed) {
        let start = Instant::now();
        // Sem espectadores, não gasta CPU capturando.
        if video_tx.receiver_count() > 0 {
            match monitor.capture_image() {
                Ok(image) => {
                    let (rgba, w, h) = scale_to_fit(image.as_raw(), image.width(), image.height());
                    // Se o encoder ainda está ocupado, descarta o frame (mantém a latência baixa).
                    let _ = frame_tx.try_send(Frame { rgba, w, h });
                }
                Err(e) => {
                    on_error(format!("falha ao capturar a tela: {e}"));
                    return;
                }
            }
        }
        if let Some(rest) = frame_time.checked_sub(start.elapsed()) {
            std::thread::sleep(rest);
        }
    }
    // frame_tx é dropado aqui, o que encerra a thread do encoder.
}

fn encode_loop(
    frames: mpsc::Receiver<Frame>,
    keyframe: Arc<AtomicBool>,
    tx: broadcast::Sender<Arc<VideoPacket>>,
    on_error: ErrorCallback,
) {
    let config = EncoderConfig::new()
        .bitrate(BitRate::from_bps(BITRATE_BPS))
        .max_frame_rate(FrameRate::from_hz(FPS as f32))
        .usage_type(UsageType::ScreenContentRealTime)
        .rate_control_mode(RateControlMode::Bitrate);
    let mut encoder = match Encoder::with_api_config(OpenH264API::from_source(), config) {
        Ok(encoder) => encoder,
        Err(e) => return on_error(format!("falha ao iniciar o encoder H.264: {e}")),
    };

    let mut last_key = Instant::now();
    while let Ok(frame) = frames.recv() {
        if keyframe.swap(false, Ordering::AcqRel) || last_key.elapsed() >= KEYFRAME_INTERVAL {
            encoder.force_intra_frame();
        }
        let yuv = YUVBuffer::from_rgb_source(RgbaSliceU8::new(
            &frame.rgba,
            (frame.w as usize, frame.h as usize),
        ));
        let bitstream = match encoder.encode(&yuv) {
            Ok(bitstream) => bitstream,
            Err(e) => return on_error(format!("falha ao codificar o vídeo: {e}")),
        };
        let key = matches!(bitstream.frame_type(), FrameType::IDR | FrameType::I);
        let data = bitstream.to_vec();
        if key {
            last_key = Instant::now();
        }
        if !data.is_empty() {
            let _ = tx.send(Arc::new(VideoPacket { key, data }));
        }
    }
}

/// Reduz (vizinho mais próximo) para caber em 1280x720, mantendo a proporção,
/// com largura e altura pares (exigência do H.264).
fn scale_to_fit(src: &[u8], w: u32, h: u32) -> (Vec<u8>, u32, u32) {
    let scale = (MAX_W as f32 / w as f32).min(MAX_H as f32 / h as f32).min(1.0);
    let nw = ((w as f32 * scale) as u32) & !1;
    let nh = ((h as f32 * scale) as u32) & !1;
    let mut out = Vec::with_capacity((nw * nh * 4) as usize);
    for y in 0..nh {
        let sy = (y as u64 * h as u64 / nh as u64) as usize;
        let row = sy * w as usize;
        for x in 0..nw {
            let sx = (x as u64 * w as u64 / nw as u64) as usize;
            let i = (row + sx) * 4;
            out.extend_from_slice(&src[i..i + 4]);
        }
    }
    (out, nw, nh)
}

/// Decodifica pacotes H.264 até o canal fechar. Roda numa thread própria
/// (o decoder do OpenH264 não pode mudar de thread).
pub fn decode_loop(
    mut packets: tokio::sync::mpsc::Receiver<Vec<u8>>,
    mut on_frame: impl FnMut(usize, usize, Vec<u8>),
) -> Result<()> {
    let mut decoder = Decoder::new()?;
    while let Some(packet) = packets.blocking_recv() {
        // Um pacote corrompido não derruba a sessão: o próximo keyframe corrige a imagem.
        if let Ok(Some(yuv)) = decoder.decode(&packet) {
            let (w, h) = yuv.dimensions();
            let mut rgb = vec![0u8; w * h * 3];
            yuv.write_rgb8(&mut rgb);
            on_frame(w, h, rgb);
        }
    }
    Ok(())
}
