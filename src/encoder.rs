//! Codificação H.264: GPU primeiro (NVENC / Quick Sync / AMF via Media Foundation),
//! CPU como reserva (OpenH264 em várias fatias, uma por núcleo, como faz o WebRTC).

use std::os::raw::{c_int, c_void};
use std::ptr::null_mut;

use anyhow::{bail, Result};
use openh264_sys2 as sys;

use crate::i18n::tr;

/// Imagem I420 (Y em resolução cheia, U e V em metade da largura e da altura).
pub struct Yuv {
    pub w: u32,
    pub h: u32,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

/// Tamanho de saída: cabe em max_w x max_h, mantém a proporção, nunca aumenta,
/// e tem largura e altura pares (exigência do H.264).
pub fn fit_size(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let factor = (max_w as f32 / w as f32).min(max_h as f32 / h as f32).min(1.0);
    let nw = (((w as f32 * factor).round() as u32) & !1).max(2);
    let nh = (((h as f32 * factor).round() as u32) & !1).max(2);
    (nw, nh)
}

/// Faixas da origem que cada pixel de saída cobre (início, fim), sem buracos.
fn spans(src: usize, dst: usize) -> Vec<(usize, usize)> {
    (0..dst)
        .map(|i| {
            let a = i * src / dst;
            let b = ((i + 1) * src / dst).max(a + 1).min(src);
            (a, b)
        })
        .collect()
}

/// Reduz para caber em max_w x max_h e converte para I420 (BT.601, faixa limitada,
/// a mesma que o decoder usa), numa passada só, dividindo as linhas entre vários núcleos.
///
/// A redução faz a média de todos os pixels da origem que caem em cada pixel de
/// saída (filtro de área). Pegar só um pixel de cada bloco, como antes, apagava
/// partes dos traços finos das letras e deixava o texto ilegível.
/// `pitch`: bytes por linha da origem. `bgra`: origem em BGRA (GPU) em vez de RGBA.
pub fn to_yuv(src: &[u8], w: u32, h: u32, pitch: usize, bgra: bool, max_w: u32, max_h: u32) -> Yuv {
    let (nw, nh) = fit_size(w, h, max_w, max_h);
    let (nw, nh) = (nw as usize, nh as usize);
    let cols = spans(w as usize, nw);
    let rows_of = spans(h as usize, nh);
    let (ri, bi) = if bgra { (2, 0) } else { (0, 2) };
    // Média (r, g, b) do bloco da origem que vira o pixel de saída (x, linha `ys`).
    let avg = |ys: (usize, usize), xs: (usize, usize)| -> (i32, i32, i32) {
        let (mut r, mut g, mut b, mut n) = (0u32, 0u32, 0u32, 0u32);
        for sy in ys.0..ys.1 {
            let row = &src[sy * pitch..];
            for sx in xs.0..xs.1 {
                let p = &row[sx * 4..sx * 4 + 4];
                r += p[ri] as u32;
                g += p[1] as u32;
                b += p[bi] as u32;
            }
            n += (xs.1 - xs.0) as u32;
        }
        ((r / n) as i32, (g / n) as i32, (b / n) as i32)
    };

    let mut y = vec![0u8; nw * nh];
    let mut u = vec![0u8; nw / 2 * nh / 2];
    let mut v = vec![0u8; nw / 2 * nh / 2];

    // Cada tarefa cuida de uma faixa de pares de linhas.
    let pairs = nh / 2;
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(1, 8);
    let per = pairs.div_ceil(threads);
    std::thread::scope(|scope| {
        let mut y_rest = y.as_mut_slice();
        let mut u_rest = u.as_mut_slice();
        let mut v_rest = v.as_mut_slice();
        let mut first = 0;
        while first < pairs {
            let count = per.min(pairs - first);
            let (yc, yr) = y_rest.split_at_mut(count * 2 * nw);
            let (uc, ur) = u_rest.split_at_mut(count * nw / 2);
            let (vc, vr) = v_rest.split_at_mut(count * nw / 2);
            (y_rest, u_rest, v_rest) = (yr, ur, vr);
            let (cols, rows_of, avg) = (&cols, &rows_of, &avg);
            scope.spawn(move || {
                let mut rgb = [vec![(0, 0, 0); nw], vec![(0, 0, 0); nw]];
                for p in 0..count {
                    let pair = first + p;
                    for k in 0..2 {
                        let ys = rows_of[pair * 2 + k];
                        let out = &mut yc[(p * 2 + k) * nw..][..nw];
                        for (x, &xs) in cols.iter().enumerate() {
                            let (r, g, b) = avg(ys, xs);
                            rgb[k][x] = (r, g, b);
                            out[x] = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16) as u8;
                        }
                    }
                    // Cor: média do bloco 2x2 de saída.
                    for x in 0..nw / 2 {
                        let (mut r, mut g, mut b) = (0, 0, 0);
                        for row in &rgb {
                            for &(pr, pg, pb) in &row[x * 2..x * 2 + 2] {
                                (r, g, b) = (r + pr, g + pg, b + pb);
                            }
                        }
                        let (r, g, b) = (r / 4, g / 4, b / 4);
                        uc[p * nw / 2 + x] = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128) as u8;
                        vc[p * nw / 2 + x] = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128) as u8;
                    }
                }
            });
            first += count;
        }
    });
    Yuv { w: nw as u32, h: nh as u32, y, u, v }
}

/// Um pacote H.264 (Annex B, com start codes) e se ele é um keyframe.
pub struct Encoded {
    pub key: bool,
    pub data: Vec<u8>,
}

/// O codificador em uso: GPU quando existe, senão CPU.
pub enum VideoEncoder {
    /// Windows: Media Foundation (NVENC / Quick Sync / AMF).
    #[cfg(windows)]
    Gpu(crate::mf::MfEncoder),
    /// Linux: ffmpeg do sistema (NVENC / VA-API).
    #[cfg(target_os = "linux")]
    Ffmpeg(crate::ffmpeg_encoder::FfmpegEncoder),
    Cpu(SoftEncoder),
}

impl VideoEncoder {
    /// Tenta a GPU; se não houver encoder de hardware (ou ele falhar), usa a CPU.
    /// Junto vem o motivo de a GPU ter ficado de fora (para o painel de estatísticas):
    /// antes ele era descartado, e não dava para saber por que caiu na CPU.
    pub fn new(w: u32, h: u32, fps: u32, bitrate: u32, allow_gpu: bool) -> Result<(Self, Option<String>)> {
        let mut gpu_error = None;
        #[cfg(windows)]
        if allow_gpu {
            match crate::mf::MfEncoder::new(w, h, fps, bitrate) {
                Ok(gpu) => return Ok((Self::Gpu(gpu), None)),
                Err(e) => gpu_error = Some(format!("{e:#}")),
            }
        }
        #[cfg(target_os = "linux")]
        if allow_gpu {
            match crate::ffmpeg_encoder::FfmpegEncoder::new(w, h, fps, bitrate) {
                Ok(gpu) => return Ok((Self::Ffmpeg(gpu), None)),
                Err(e) => gpu_error = Some(format!("{e:#}")),
            }
        }
        let _ = allow_gpu;
        Ok((Self::Cpu(SoftEncoder::new(w, h, fps, bitrate)?), gpu_error))
    }

    pub fn is_gpu(&self) -> bool {
        !matches!(self, Self::Cpu(_))
    }

    pub fn name(&self) -> String {
        match self {
            #[cfg(windows)]
            Self::Gpu(e) => format!("GPU ({})", e.name()),
            #[cfg(target_os = "linux")]
            Self::Ffmpeg(e) => format!("GPU ({})", e.name()),
            Self::Cpu(e) => format!("CPU ({} {})", e.threads, tr("cores", "núcleos")),
        }
    }

    pub fn encode(&mut self, frame: &Yuv, ts_ms: u64, key: bool) -> Result<Option<Encoded>> {
        match self {
            #[cfg(windows)]
            Self::Gpu(e) => e.encode(frame, ts_ms, key),
            #[cfg(target_os = "linux")]
            Self::Ffmpeg(e) => e.encode(frame, ts_ms, key),
            Self::Cpu(e) => e.encode(frame, ts_ms, key),
        }
    }

    pub fn set_bitrate(&mut self, bps: u32) {
        match self {
            #[cfg(windows)]
            Self::Gpu(e) => e.set_bitrate(bps),
            #[cfg(target_os = "linux")]
            Self::Ffmpeg(e) => e.set_bitrate(bps),
            Self::Cpu(e) => e.set_bitrate(bps),
        }
    }
}

// ───────────────────────────── CPU (OpenH264) ─────────────────────────────

/// OpenH264 configurado como no WebRTC: várias fatias por frame, codificadas
/// em paralelo, e controle de bitrate com descarte de frames quando estoura.
pub struct SoftEncoder {
    enc: *mut sys::ISVCEncoder,
    info: Box<sys::SFrameBSInfo>,
    pub threads: u16,
}

// O encoder é usado só pela thread do encoder (o ponteiro não é compartilhado).
unsafe impl Send for SoftEncoder {}

macro_rules! call {
    ($enc:expr, $f:ident $(, $arg:expr)*) => {
        ((**$enc).$f.expect(stringify!($f)))($enc $(, $arg)*)
    };
}

impl SoftEncoder {
    pub fn new(w: u32, h: u32, fps: u32, bitrate: u32) -> Result<Self> {
        let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
        // Mais fatias = mais paralelo, mas cada fatia custa um pouco de qualidade.
        let threads = cores.clamp(1, 8) as u16;
        unsafe {
            let mut enc: *mut sys::ISVCEncoder = null_mut();
            if sys::source::APILoader::WelsCreateSVCEncoder(&mut enc) != 0 || enc.is_null() {
                bail!("{}", tr("couldn't create the OpenH264 encoder", "não foi possível criar o encoder OpenH264"));
            }
            let mut this = Self { enc, info: Box::new(std::mem::zeroed()), threads };

            let mut p: sys::SEncParamExt = std::mem::zeroed();
            call!(enc, GetDefaultParams, &mut p);
            p.iUsageType = sys::SCREEN_CONTENT_REAL_TIME;
            p.iPicWidth = w as c_int;
            p.iPicHeight = h as c_int;
            p.iTargetBitrate = bitrate as c_int;
            p.iMaxBitrate = (bitrate * 3 / 2) as c_int;
            p.iRCMode = sys::RC_BITRATE_MODE;
            p.fMaxFrameRate = fps as f32;
            p.bEnableFrameSkip = true;
            p.uiIntraPeriod = 0; // keyframes só quando pedidos
            p.eSpsPpsIdStrategy = sys::CONSTANT_ID;
            p.iMultipleThreadIdc = threads;
            p.bEnableDenoise = false;
            p.bEnableSceneChangeDetect = true;
            p.bEnableBackgroundDetection = false;
            p.bEnableAdaptiveQuant = false;
            p.bEnableLongTermReference = false;
            p.iSpatialLayerNum = 1;
            p.iTemporalLayerNum = 1;
            let layer = &mut p.sSpatialLayers[0];
            layer.iVideoWidth = w as c_int;
            layer.iVideoHeight = h as c_int;
            layer.fFrameRate = fps as f32;
            layer.iSpatialBitrate = bitrate as c_int;
            layer.iMaxSpatialBitrate = (bitrate * 3 / 2) as c_int;
            layer.sSliceArgument.uiSliceMode = sys::SM_FIXEDSLCNUM_SLICE;
            layer.sSliceArgument.uiSliceNum = threads as u32;
            if call!(enc, InitializeExt, &p) != 0 {
                bail!("{}", tr("failed to start the OpenH264 encoder", "falha ao iniciar o encoder OpenH264"));
            }
            let mut format: c_int = sys::videoFormatI420 as c_int;
            call!(enc, SetOption, sys::ENCODER_OPTION_DATAFORMAT, (&mut format as *mut c_int).cast::<c_void>());
            this.set_bitrate(bitrate);
            Ok(this)
        }
    }

    pub fn set_bitrate(&mut self, bps: u32) {
        unsafe {
            let mut max = sys::SBitrateInfo { iLayer: sys::SPATIAL_LAYER_ALL, iBitrate: (bps * 3 / 2) as c_int };
            call!(self.enc, SetOption, sys::ENCODER_OPTION_MAX_BITRATE, (&mut max as *mut sys::SBitrateInfo).cast::<c_void>());
            let mut info = sys::SBitrateInfo { iLayer: sys::SPATIAL_LAYER_ALL, iBitrate: bps as c_int };
            call!(self.enc, SetOption, sys::ENCODER_OPTION_BITRATE, (&mut info as *mut sys::SBitrateInfo).cast::<c_void>());
        }
    }

    pub fn encode(&mut self, f: &Yuv, ts_ms: u64, key: bool) -> Result<Option<Encoded>> {
        unsafe {
            if key {
                call!(self.enc, ForceIntraFrame, true);
            }
            let mut pic: sys::SSourcePicture = std::mem::zeroed();
            pic.iColorFormat = sys::videoFormatI420 as c_int;
            pic.iPicWidth = f.w as c_int;
            pic.iPicHeight = f.h as c_int;
            pic.iStride[0] = f.w as c_int;
            pic.iStride[1] = (f.w / 2) as c_int;
            pic.iStride[2] = (f.w / 2) as c_int;
            pic.pData[0] = f.y.as_ptr() as *mut u8;
            pic.pData[1] = f.u.as_ptr() as *mut u8;
            pic.pData[2] = f.v.as_ptr() as *mut u8;
            pic.uiTimeStamp = ts_ms as i64;
            if call!(self.enc, EncodeFrame, &pic, &mut *self.info) != 0 {
                bail!("{}", tr("failed to encode video", "falha ao codificar o vídeo"));
            }
            let info = &*self.info;
            if info.eFrameType == sys::videoFrameTypeSkip {
                return Ok(None); // o controle de bitrate descartou este frame
            }
            let mut data = Vec::with_capacity(info.iFrameSizeInBytes.max(0) as usize);
            for layer in &info.sLayerInfo[..info.iLayerNum as usize] {
                let lens = std::slice::from_raw_parts(layer.pNalLengthInByte, layer.iNalCount as usize);
                let total: usize = lens.iter().map(|&l| l as usize).sum();
                data.extend_from_slice(std::slice::from_raw_parts(layer.pBsBuf, total));
            }
            let key = info.eFrameType == sys::videoFrameTypeIDR || info.eFrameType == sys::videoFrameTypeI;
            Ok((!data.is_empty()).then_some(Encoded { key, data }))
        }
    }
}

impl Drop for SoftEncoder {
    fn drop(&mut self) {
        unsafe {
            call!(self.enc, Uninitialize);
            sys::source::APILoader::WelsDestroySVCEncoder(self.enc);
        }
    }
}

/// Procura NAL units num fluxo Annex B: devolve (tipo, início do payload, fim).
pub fn nal_units(data: &[u8]) -> Vec<(u8, usize, usize)> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    for (k, &s) in starts.iter().enumerate() {
        let mut end = starts.get(k + 1).map_or(data.len(), |&n| n - 3);
        // um start code de 4 bytes (00 00 00 01) deixa um zero sobrando no fim do anterior
        while end > s && data[end - 1] == 0 && k + 1 < starts.len() {
            end -= 1;
        }
        if s < data.len() {
            out.push((data[s] & 0x1f, s, end));
        }
    }
    out
}
