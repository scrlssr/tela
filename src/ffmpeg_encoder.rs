//! Linux: H.264 na GPU pelo `ffmpeg` do sistema (NVENC na NVIDIA, VA-API na Intel/AMD).
//!
//! O app manda os frames crus (YUV) pela entrada do ffmpeg e lê o H.264 da saída.
//! Nada é ligado ao executável: se não houver ffmpeg (ou ele não tiver encoder de GPU),
//! o app usa o encoder da CPU. Assim ele sempre abre, em qualquer distro.

use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::encoder::{nal_units, Encoded, Yuv};

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    /// NVIDIA.
    Nvenc,
    /// Intel/AMD, com o dispositivo de render (ex.: /dev/dri/renderD128).
    Vaapi(String),
    /// Só para testes: libx264 na CPU, para validar o encanamento sem GPU.
    #[cfg(test)]
    X264,
}

impl Kind {
    fn label(&self) -> &'static str {
        match self {
            Kind::Nvenc => "NVENC via FFmpeg",
            Kind::Vaapi(_) => "VA-API via FFmpeg",
            #[cfg(test)]
            Kind::X264 => "libx264 via FFmpeg",
        }
    }

    /// Argumentos do ffmpeg para este encoder, entrada YUV 4:2:0 crua pela entrada padrão.
    fn args(&self, w: u32, h: u32, fps: u32, bitrate: u32) -> Vec<String> {
        let mut a: Vec<String> = ["-hide_banner", "-loglevel", "error", "-fflags", "nobuffer", "-flags", "low_delay"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        if let Kind::Vaapi(device) = self {
            a.extend(["-vaapi_device".into(), device.clone()]);
        }
        let size = format!("{w}x{h}");
        a.extend(["-f", "rawvideo", "-pix_fmt", "yuv420p", "-s", &size, "-r", &fps.to_string(), "-i", "pipe:0"].map(String::from));
        match self {
            Kind::Nvenc => a.extend(
                ["-c:v", "h264_nvenc", "-preset", "p1", "-tune", "ull", "-zerolatency", "1", "-delay", "0", "-rc", "cbr", "-profile:v", "baseline"]
                    .map(String::from),
            ),
            Kind::Vaapi(_) => {
                a.extend(["-vf", "format=nv12,hwupload", "-c:v", "h264_vaapi", "-async_depth", "1", "-rc_mode", "CBR", "-profile:v", "constrained_baseline"].map(String::from))
            }
            #[cfg(test)]
            Kind::X264 => a.extend(["-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency", "-profile:v", "baseline"].map(String::from)),
        }
        let b = bitrate.to_string();
        let buf = (bitrate / 2).to_string(); // ~meio segundo: pouco atraso, pouca variação
        let gop = (fps * 2).to_string(); // keyframe a cada 2 s (quem entra espera no máximo isso)
        a.extend(["-b:v", &b, "-maxrate", &b, "-bufsize", &buf, "-bf", "0", "-g", &gop].map(String::from));
        // SPS/PPS em todo keyframe (quem entra no meio precisa) e um marcador (AUD) por frame,
        // para separar os frames na saída.
        a.extend(["-bsf:v", "dump_extra=freq=keyframe,h264_metadata=aud=insert", "-f", "h264", "-flush_packets", "1", "pipe:1"].map(String::from));
        a
    }
}

/// Testa (uma vez) qual encoder de GPU o ffmpeg do sistema consegue usar.
pub fn detect() -> Option<Kind> {
    static FOUND: OnceLock<Option<Kind>> = OnceLock::new();
    FOUND
        .get_or_init(|| {
            let works = |kind: &Kind| {
                let mut args: Vec<String> = vec!["-hide_banner".into(), "-loglevel".into(), "error".into()];
                if let Kind::Vaapi(device) = kind {
                    args.extend(["-vaapi_device".into(), device.clone()]);
                }
                args.extend(["-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30", "-frames:v", "5"].map(String::from));
                match kind {
                    Kind::Nvenc => args.extend(["-c:v", "h264_nvenc"].map(String::from)),
                    Kind::Vaapi(_) => args.extend(["-vf", "format=nv12,hwupload", "-c:v", "h264_vaapi"].map(String::from)),
                    #[cfg(test)]
                    Kind::X264 => args.extend(["-c:v", "libx264"].map(String::from)),
                }
                args.extend(["-f", "null", "-"].map(String::from));
                Command::new("ffmpeg")
                    .args(&args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success())
            };
            if works(&Kind::Nvenc) {
                return Some(Kind::Nvenc);
            }
            let mut devices: Vec<String> = std::fs::read_dir("/dev/dri")
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path().to_string_lossy().to_string())
                .filter(|p| p.contains("renderD"))
                .collect();
            devices.sort();
            devices.into_iter().map(Kind::Vaapi).find(|k| works(k))
        })
        .clone()
}

pub struct FfmpegEncoder {
    kind: Kind,
    child: Child,
    stdin: ChildStdin,
    packets: mpsc::Receiver<Encoded>,
    w: u32,
    h: u32,
    fps: u32,
    /// Bitrate com que o ffmpeg está rodando; o desejado pode mudar (a rede ajusta).
    running_bitrate: u32,
    wanted_bitrate: u32,
    frame: Vec<u8>,
}

impl FfmpegEncoder {
    pub fn new(w: u32, h: u32, fps: u32, bitrate: u32) -> Result<Self> {
        let kind = detect().context("sem encoder de GPU no ffmpeg")?;
        Self::with_kind(kind, w, h, fps, bitrate)
    }

    pub fn with_kind(kind: Kind, w: u32, h: u32, fps: u32, bitrate: u32) -> Result<Self> {
        let mut child = Command::new("ffmpeg")
            .args(kind.args(w, h, fps, bitrate))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("não foi possível iniciar o ffmpeg")?;
        let stdin = child.stdin.take().context("sem entrada do ffmpeg")?;
        let mut stdout = child.stdout.take().context("sem saída do ffmpeg")?;
        let (tx, packets) = mpsc::sync_channel::<Encoded>(16);

        // Lê o H.264 e separa em frames pelos marcadores AUD (NAL tipo 9).
        std::thread::spawn(move || {
            let mut pending: Vec<u8> = Vec::new();
            let mut buf = vec![0u8; 256 * 1024];
            while let Ok(n) = stdout.read(&mut buf) {
                if n == 0 {
                    break;
                }
                pending.extend_from_slice(&buf[..n]);
                // Cada AUD começa um frame novo: envia tudo antes do último AUD encontrado.
                let auds: Vec<usize> = aud_positions(&pending);
                if auds.len() >= 2 {
                    let last = *auds.last().unwrap();
                    for pair in auds.windows(2) {
                        let au = &pending[pair[0]..pair[1]];
                        let key = nal_units(au).iter().any(|n| n.0 == 5);
                        if tx.send(Encoded { key, data: au.to_vec() }).is_err() {
                            return;
                        }
                    }
                    pending.drain(..last);
                }
            }
        });

        Ok(Self {
            kind,
            child,
            stdin,
            packets,
            w,
            h,
            fps,
            running_bitrate: bitrate,
            wanted_bitrate: bitrate,
            frame: Vec::with_capacity((w * h * 3 / 2) as usize),
        })
    }

    pub fn name(&self) -> &'static str {
        self.kind.label()
    }

    /// O ffmpeg não muda o bitrate com o processo rodando: reinicia só quando a
    /// diferença é grande (a rede pedindo bem menos ou bem mais).
    pub fn set_bitrate(&mut self, bps: u32) {
        self.wanted_bitrate = bps;
    }

    /// Manda um frame. O keyframe sob demanda não existe no ffmpeg por linha de comando:
    /// os keyframes saem a cada 2 s (e a cada reinício).
    pub fn encode(&mut self, f: &Yuv, _ts_ms: u64, _key: bool) -> Result<Option<Encoded>> {
        if f.w != self.w || f.h != self.h {
            bail!("tamanho mudou");
        }
        let ratio = self.wanted_bitrate as f64 / self.running_bitrate.max(1) as f64;
        if !(0.7..=1.4).contains(&ratio) {
            *self = Self::with_kind(self.kind.clone(), self.w, self.h, self.fps, self.wanted_bitrate)?;
        }
        self.frame.clear();
        self.frame.extend_from_slice(&f.y);
        self.frame.extend_from_slice(&f.u);
        self.frame.extend_from_slice(&f.v);
        self.stdin.write_all(&self.frame).context("o ffmpeg parou")?;
        if let Ok(Some(_)) = self.child.try_wait() {
            bail!("o ffmpeg parou");
        }
        // Junta o que já saiu (normalmente 1 frame; o encoder fica ~1 frame atrás).
        let mut out: Option<Encoded> = None;
        while let Ok(p) = self.packets.try_recv() {
            out = Some(match out {
                Some(mut prev) => {
                    prev.key |= p.key;
                    prev.data.extend_from_slice(&p.data);
                    prev
                }
                None => p,
            });
        }
        Ok(out)
    }
}

/// Início de cada NAL de AUD (tipo 9), contando o start code.
fn aud_positions(data: &[u8]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 4 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 && data[i + 3] & 0x1f == 9 {
            // Start code de 4 bytes (00 00 00 01): o frame começa um byte antes.
            out.push(if i > 0 && data[i - 1] == 0 { i - 1 } else { i });
            i += 4;
        } else {
            i += 1;
        }
    }
    out
}

impl Drop for FfmpegEncoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait_timeout_ms(500);
    }
}

trait WaitTimeout {
    fn wait_timeout_ms(&mut self, ms: u64) -> bool;
}

impl WaitTimeout for Child {
    /// Espera o processo terminar por até `ms` (não trava o app se o ffmpeg demorar).
    fn wait_timeout_ms(&mut self, ms: u64) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_millis(ms);
        while std::time::Instant::now() < deadline {
            if let Ok(Some(_)) = self.try_wait() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }
}
