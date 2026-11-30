//! Captura e reprodução de áudio (cpal) com compressão Opus.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};
use tokio::sync::broadcast;

use crate::i18n::tr;

/// O Opus trabalha a 48 kHz; o áudio do dispositivo é convertido para essa taxa.
const OPUS_RATE: u32 = 48_000;
/// 20 ms por pacote (por canal).
const OPUS_FRAME: usize = 960;
const OPUS_BITRATE: i32 = 96_000;
/// Buffer máximo na reprodução: limita a latência do áudio.
const MAX_PLAYBACK_BUFFER: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum AudioSource {
    /// Som que está tocando no computador (loopback; só no Windows via cpal).
    System,
    Microphone,
    Off,
}

impl AudioSource {
    pub fn label(self) -> &'static str {
        match self {
            AudioSource::System => tr("Computer sound", "Som do computador"),
            AudioSource::Microphone => tr("Microphone", "Microfone"),
            AudioSource::Off => tr("No audio", "Sem áudio"),
        }
    }

    pub fn available() -> &'static [AudioSource] {
        if cfg!(target_os = "windows") {
            &[AudioSource::System, AudioSource::Microphone, AudioSource::Off]
        } else {
            &[AudioSource::Microphone, AudioSource::Off]
        }
    }

    pub fn default_choice() -> Self {
        Self::available()[0]
    }
}

// ───────────────────────────── alvo e filtro ─────────────────────────────

/// O que o "Som do computador" captura. Lido o tempo todo, então pode mudar ao vivo.
pub struct AudioTarget {
    /// PID do app compartilhado (0 = tela inteira).
    pub app_pid: Arc<AtomicU32>,
    /// No Wayland não dá para saber o app da janela escolhida: a pessoa escolhe
    /// o app do som pelo nome. `None` = usar `app_pid` / tela inteira.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub app_name: Arc<Mutex<Option<String>>>,
    /// Programas filtrados no modo tela inteira (minúsculos).
    pub filter: Arc<Mutex<Vec<String>>>,
}

/// Programas de chat de voz filtrados por padrão (nome do executável, minúsculo).
#[cfg(windows)]
pub const DEFAULT_FILTER: &[&str] = &[
    "discord.exe",
    "discordptb.exe",
    "discordcanary.exe",
    "teamspeak.exe",
    "ts3client_win64.exe",
    "ts3client_win32.exe",
    "mumble.exe",
    "skype.exe",
    "zoom.exe",
    "ms-teams.exe",
    "teams.exe",
    "whatsapp.exe",
    "whatsapp.root.exe",
    "telegram.exe",
    "signal.exe",
    "slack.exe",
];

#[cfg(not(windows))]
pub const DEFAULT_FILTER: &[&str] = &[
    "discord",
    "discordptb",
    "discordcanary",
    "vesktop",
    "webcord",
    "armcord",
    "legcord",
    "teamspeak",
    "teamspeak3",
    "ts3client_linux_amd64",
    "mumble",
    "skypeforlinux",
    "zoom",
    "teams-for-linux",
    "telegram-desktop",
    "signal-desktop",
    "slack",
    "element-desktop",
    "whatsapp-for-linux",
];

/// Filtro salvo; na primeira vez, os apps de chat de voz conhecidos.
pub fn load_filter() -> Vec<String> {
    match crate::config::read("audio_filter.txt") {
        Some(text) => text.lines().map(|l| l.trim().to_lowercase()).filter(|l| !l.is_empty()).collect(),
        None => DEFAULT_FILTER.iter().map(|s| s.to_string()).collect(),
    }
}

pub fn save_filter(names: &[String]) {
    crate::config::write("audio_filter.txt", &names.join("\n"));
}

/// Um programa na lista do filtro.
pub struct ProcessEntry {
    pub name: String,
    /// Está tocando (ou pode tocar) som agora.
    pub audio: bool,
}

// ───────────────────────────── captura ─────────────────────────────

type StereoFrames = Vec<[f32; 2]>;

/// Como o "Som do computador" está sendo capturado.
#[derive(Clone, Copy, PartialEq)]
pub enum CaptureKind {
    /// Por programa: respeita o filtro de chat de voz / só o app compartilhado.
    PerApp,
    /// O PC inteiro (Windows antigo): o chat de voz pode vazar.
    WholePc,
    /// Microfone, ou sem áudio.
    Other,
}

/// Captura áudio, codifica em Opus e publica no canal. Para quando `running` vira false.
/// Bloqueia só até o dispositivo abrir (ou falhar).
/// `target`: o que capturar no modo "Som do computador".
pub fn start_capture(
    source: AudioSource,
    running: Arc<AtomicBool>,
    tx: broadcast::Sender<Arc<Vec<u8>>>,
    target: AudioTarget,
) -> Result<CaptureKind> {
    if source == AudioSource::Off {
        return Ok(CaptureKind::Other);
    }
    let (init_tx, init_rx) = mpsc::channel::<Result<CaptureKind>>();

    // O Stream do cpal não pode mudar de thread: ele vive inteiro aqui dentro.
    std::thread::spawn(move || {
        let (pcm_tx, pcm_rx) = mpsc::sync_channel::<StereoFrames>(32);
        // Som do computador por programa (Windows: WASAPI por processo; Linux: PulseAudio/PipeWire).
        #[cfg(windows)]
        let per_app = source == AudioSource::System && crate::proc_audio::supported();
        #[cfg(target_os = "linux")]
        let per_app = source == AudioSource::System && crate::pulse_audio::supported();
        #[cfg(not(any(windows, target_os = "linux")))]
        let per_app = false;
        let setup = if per_app {
            let running = running.clone();
            #[cfg(windows)]
            std::thread::spawn(move || crate::proc_audio::run(target, running, pcm_tx));
            #[cfg(target_os = "linux")]
            std::thread::spawn(move || crate::pulse_audio::run(target, running, pcm_tx));
            #[cfg(not(any(windows, target_os = "linux")))]
            let _ = (target, running);
            Ok((None, OPUS_RATE, CaptureKind::PerApp))
        } else {
            let kind = if source == AudioSource::System { CaptureKind::WholePc } else { CaptureKind::Other };
            open_capture(source, pcm_tx).map(|(stream, rate)| (Some(stream), rate, kind))
        };
        let setup = setup.and_then(|(stream, rate, kind)| {
            let mut opus = opus::Encoder::new(OPUS_RATE, opus::Channels::Stereo, opus::Application::Audio)?;
            opus.set_bitrate(opus::Bitrate::Bits(OPUS_BITRATE))?;
            Ok((stream, rate, kind, opus))
        });
        let (_stream, rate, mut opus) = match setup {
            Ok((stream, rate, kind, opus)) => {
                let _ = init_tx.send(Ok(kind));
                (stream, rate, opus)
            }
            Err(e) => {
                let _ = init_tx.send(Err(e));
                return;
            }
        };

        let mut resampler = Resampler::new(rate, OPUS_RATE);
        let mut resampled = Vec::new();
        let mut pending: Vec<f32> = Vec::new();
        let mut out = vec![0u8; 1500];

        while running.load(Ordering::Relaxed) {
            let frames = match pcm_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(frames) => frames,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            resampled.clear();
            resampler.process(&frames, &mut resampled);
            pending.extend(resampled.iter().flatten());

            while pending.len() >= OPUS_FRAME * 2 {
                let chunk: Vec<f32> = pending.drain(..OPUS_FRAME * 2).collect();
                if tx.receiver_count() == 0 {
                    continue;
                }
                if let Ok(len) = opus.encode_float(&chunk, &mut out) {
                    let _ = tx.send(Arc::new(out[..len].to_vec()));
                }
            }
        }
    });

    init_rx
        .recv()
        .context(tr("the audio thread stopped unexpectedly", "a thread de áudio terminou inesperadamente"))?
}

fn open_capture(source: AudioSource, tx: mpsc::SyncSender<StereoFrames>) -> Result<(cpal::Stream, u32)> {
    let host = cpal::default_host();
    let (device, config) = match source {
        // No WASAPI (Windows), abrir um stream de ENTRADA num dispositivo de SAÍDA faz loopback.
        AudioSource::System => {
            let device = host
                .default_output_device()
                .context(tr("no audio output found", "nenhuma saída de áudio encontrada"))?;
            let config = device.default_output_config()?;
            (device, config)
        }
        _ => {
            let device = host
                .default_input_device()
                .context(tr("no microphone found", "nenhum microfone encontrado"))?;
            let config = device.default_input_config()?;
            (device, config)
        }
    };

    let rate = config.sample_rate().0;
    let channels = config.channels() as usize;
    let format = config.sample_format();
    let config: cpal::StreamConfig = config.into();

    let stream = match format {
        SampleFormat::F32 => build_input::<f32>(&device, &config, channels, tx)?,
        SampleFormat::I16 => build_input::<i16>(&device, &config, channels, tx)?,
        SampleFormat::U16 => build_input::<u16>(&device, &config, channels, tx)?,
        other => bail!("{}{other:?}", tr("unsupported audio format: ", "formato de áudio não suportado: ")),
    };
    stream.play()?;
    Ok((stream, rate))
}

fn build_input<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    channels: usize,
    tx: mpsc::SyncSender<StereoFrames>,
) -> Result<cpal::Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let stream = device.build_input_stream(
        config,
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            // Converte para estéreo: usa os 2 primeiros canais, ou duplica se for mono.
            let frames = data
                .chunks_exact(channels)
                .map(|f| {
                    let left = f32::from_sample(f[0]);
                    let right = if channels > 1 {
                        f32::from_sample(f[1])
                    } else {
                        left
                    };
                    [left, right]
                })
                .collect();
            let _ = tx.try_send(frames); // nunca bloqueia a thread de áudio
        },
        |e| eprintln!("erro na captura de áudio: {e}"),
        None,
    )?;
    Ok(stream)
}

// ───────────────────────────── reprodução ─────────────────────────────

/// Abre a saída de áudio padrão. Devolve um canal: mande pacotes Opus por ele.
/// A reprodução para quando o canal é dropado.
/// `volume` guarda um f32 (via to_bits) e pode mudar durante a reprodução.
pub fn start_player(volume: Arc<AtomicU32>) -> Result<mpsc::SyncSender<Vec<u8>>> {
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(64);
    let (init_tx, init_rx) = mpsc::channel::<Result<()>>();

    std::thread::spawn(move || {
        let ring = Arc::new(Mutex::new(VecDeque::<f32>::new()));
        let setup = open_output(ring.clone(), volume).and_then(|(stream, rate, channels)| {
            let decoder = opus::Decoder::new(OPUS_RATE, opus::Channels::Stereo)?;
            Ok((stream, rate, channels, decoder))
        });
        let (_stream, rate, channels, mut decoder) = match setup {
            Ok(ok) => {
                let _ = init_tx.send(Ok(()));
                ok
            }
            Err(e) => {
                let _ = init_tx.send(Err(e));
                return;
            }
        };

        let max_samples = (rate as f64 * MAX_PLAYBACK_BUFFER.as_secs_f64()) as usize * channels;
        let mut resampler = Resampler::new(OPUS_RATE, rate);
        let mut pcm = vec![0f32; 5760 * 2]; // maior pacote Opus possível (120 ms)
        let mut stereo = Vec::new();
        let mut resampled = Vec::new();

        while let Ok(packet) = rx.recv() {
            let Ok(samples) = decoder.decode_float(&packet, &mut pcm, false) else {
                continue;
            };
            stereo.clear();
            stereo.extend(pcm[..samples * 2].chunks_exact(2).map(|c| [c[0], c[1]]));
            resampled.clear();
            resampler.process(&stereo, &mut resampled);

            let mut ring = ring.lock().unwrap();
            for [left, right] in &resampled {
                if channels == 1 {
                    ring.push_back((left + right) / 2.0);
                } else {
                    for ch in 0..channels {
                        ring.push_back(match ch {
                            0 => *left,
                            1 => *right,
                            _ => 0.0,
                        });
                    }
                }
            }
            // Se acumulou demais (rede engasgou), descarta o mais antigo, em frames inteiros.
            if ring.len() > max_samples {
                let excess = (ring.len() - max_samples).div_ceil(channels) * channels;
                let n = excess.min(ring.len());
                ring.drain(..n);
            }
        }
    });

    init_rx
        .recv()
        .context(tr("the audio thread stopped unexpectedly", "a thread de áudio terminou inesperadamente"))??;
    Ok(tx)
}

fn open_output(
    ring: Arc<Mutex<VecDeque<f32>>>,
    volume: Arc<AtomicU32>,
) -> Result<(cpal::Stream, u32, usize)> {
    let device = cpal::default_host()
        .default_output_device()
        .context(tr("no audio output found", "nenhuma saída de áudio encontrada"))?;
    let config = device.default_output_config()?;
    let rate = config.sample_rate().0;
    let channels = config.channels() as usize;
    let format = config.sample_format();
    let config: cpal::StreamConfig = config.into();

    let stream = match format {
        SampleFormat::F32 => build_output::<f32>(&device, &config, ring, volume)?,
        SampleFormat::I16 => build_output::<i16>(&device, &config, ring, volume)?,
        SampleFormat::U16 => build_output::<u16>(&device, &config, ring, volume)?,
        other => bail!("{}{other:?}", tr("unsupported audio format: ", "formato de áudio não suportado: ")),
    };
    stream.play()?;
    Ok((stream, rate, channels))
}

fn build_output<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    ring: Arc<Mutex<VecDeque<f32>>>,
    volume: Arc<AtomicU32>,
) -> Result<cpal::Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let stream = device.build_output_stream(
        config,
        move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
            let gain = f32::from_bits(volume.load(Ordering::Relaxed));
            let mut ring = ring.lock().unwrap();
            for sample in data.iter_mut() {
                // Buffer vazio = silêncio (em vez de travar ou repetir som).
                let value = (ring.pop_front().unwrap_or(0.0) * gain).clamp(-1.0, 1.0);
                *sample = T::from_sample(value);
            }
        },
        |e| eprintln!("erro na reprodução de áudio: {e}"),
        None,
    )?;
    Ok(stream)
}

// ───────────────────────────── conversão de taxa ─────────────────────────────

/// Conversor de taxa de amostragem por interpolação linear (ex.: 44,1 kHz ↔ 48 kHz).
struct Resampler {
    step: f64,
    pos: f64,
    buf: Vec<[f32; 2]>,
}

impl Resampler {
    fn new(from: u32, to: u32) -> Self {
        Self {
            step: from as f64 / to as f64,
            pos: 0.0,
            buf: Vec::new(),
        }
    }

    fn process(&mut self, input: &[[f32; 2]], out: &mut Vec<[f32; 2]>) {
        self.buf.extend_from_slice(input);
        while self.pos + 1.0 < self.buf.len() as f64 {
            let i = self.pos as usize;
            let t = (self.pos - i as f64) as f32;
            let (a, b) = (self.buf[i], self.buf[i + 1]);
            out.push([a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]);
            self.pos += self.step;
        }
        let consumed = (self.pos as usize).min(self.buf.len());
        self.buf.drain(..consumed);
        self.pos -= consumed as f64;
    }
}
