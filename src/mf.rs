//! Encoder H.264 na GPU via Media Foundation (Windows).
//!
//! Usa o encoder de hardware da placa de vídeo: NVENC (NVIDIA), Quick Sync (Intel)
//! ou AMF/VCE (AMD), todos pela mesma API. Os encoders de hardware do Media
//! Foundation são assíncronos: avisam por eventos quando querem entrada
//! (NeedInput) e quando têm saída (HaveOutput).

use std::mem::ManuallyDrop;
use std::ptr::null_mut;

use anyhow::{anyhow, Context, Result};
use windows::core::{Interface, PWSTR};
use windows::Win32::Foundation::{LUID, VARIANT_BOOL, VARIANT_TRUE};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};
use windows::Win32::System::LibraryLoader::LoadLibraryW;
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4};

use crate::encoder::{nal_units, Encoded, Yuv};
use crate::i18n::tr;

pub struct MfEncoder {
    /// Quem criou o transform. Um MFT de hardware (NVENC/QSV/AMF) só libera a sessão
    /// da GPU com ShutdownObject; sem isso, cada recriação do encoder (troca de qualidade,
    /// de tela ou de tamanho da janela) deixava uma sessão para trás.
    activate: ManuallyDrop<IMFActivate>,
    transform: ManuallyDrop<IMFTransform>,
    events: Option<IMFMediaEventGenerator>, // None: encoder síncrono
    codec: Option<ICodecAPI>,
    name: String,
    w: u32,
    h: u32,
    fps: u32,
    need_input: u32,
    provides_samples: bool,
    out_size: u32,
    /// SPS + PPS mais recentes, para colocar antes de keyframes que vierem sem eles
    /// (quem entra no meio precisa deles para decodificar).
    param_sets: Vec<u8>,
}

// Usado só pela thread do encoder.
unsafe impl Send for MfEncoder {}

fn variant_u32(v: u32) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_UI4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { ulVal: v },
            }),
        },
    }
}

fn variant_bool(v: bool) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_BOOL,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { boolVal: if v { VARIANT_TRUE } else { VARIANT_BOOL(0) } },
            }),
        },
    }
}

/// Placas de vídeo de verdade (sem o renderizador por software), a com mais memória
/// dedicada primeiro: num notebook híbrido, a RTX/Radeon vem antes da integrada.
unsafe fn adapters() -> Vec<(LUID, String)> {
    let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else { return Vec::new() };
    let mut list = Vec::new();
    let mut i = 0;
    while let Ok(adapter) = factory.EnumAdapters1(i) {
        i += 1;
        let Ok(desc) = adapter.GetDesc1() else { continue };
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        let len = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
        let name = String::from_utf16_lossy(&desc.Description[..len]);
        list.push((desc.DedicatedVideoMemory, desc.AdapterLuid, name));
    }
    list.sort_by(|a, b| b.0.cmp(&a.0));
    list.into_iter().map(|(_, luid, name)| (luid, name)).collect()
}

/// Lista os encoders H.264 de hardware de TODAS as placas de vídeo, a dedicada primeiro.
///
/// O MFTEnumEx sozinho só lista os encoders do adaptador padrão (o que liga a tela
/// principal). Num notebook híbrido (Optimus) a tela interna fica na GPU integrada, então
/// o NVENC da placa dedicada nem aparecia e o app ia para a integrada ou para a CPU.
/// Com o MFTEnum2 e o LUID de cada placa, o encoder já vem preso àquela placa.
unsafe fn hardware_encoders() -> Vec<(IMFActivate, String)> {
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
    let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
    let flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
    let take = |list: *mut Option<IMFActivate>, count: u32| -> Vec<IMFActivate> {
        if list.is_null() {
            return Vec::new();
        }
        let v = std::slice::from_raw_parts_mut(list, count as usize).iter_mut().filter_map(Option::take).collect();
        CoTaskMemFree(Some(list as *const _));
        v
    };

    let mut found = Vec::new();
    for (luid, name) in adapters() {
        let mut attrs = None;
        if MFCreateAttributes(&mut attrs, 1).is_err() {
            continue;
        }
        let Some(attrs) = attrs else { continue };
        let bytes = std::slice::from_raw_parts((&luid as *const LUID).cast::<u8>(), std::mem::size_of::<LUID>());
        if attrs.SetBlob(&MFT_ENUM_ADAPTER_LUID, bytes).is_err() {
            continue;
        }
        let (mut list, mut count) = (null_mut(), 0u32);
        if MFTEnum2(MFT_CATEGORY_VIDEO_ENCODER, flags, Some(&input), Some(&output), &attrs, &mut list, &mut count).is_ok() {
            found.extend(take(list, count).into_iter().map(|a| (a, name.clone())));
        }
    }
    // Reserva: se a busca por placa não achou nada, o jeito antigo (adaptador padrão).
    if found.is_empty() {
        let (mut list, mut count) = (null_mut(), 0u32);
        if MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags, Some(&input), Some(&output), &mut list, &mut count).is_ok() {
            found.extend(take(list, count).into_iter().map(|a| (a, tr("default adapter", "adaptador padrão").to_string())));
        }
    }
    found
}

impl MfEncoder {
    /// Procura um encoder H.264 de hardware e o configura para tempo real.
    pub fn new(w: u32, h: u32, fps: u32, bitrate: u32) -> Result<Self> {
        unsafe {
            // mfplat.dll é carregada só quando usada (/DELAYLOAD no .cargo/config.toml).
            // No Windows "N" sem o Media Feature Pack ela não existe: aí fica a CPU,
            // em vez de o app nem abrir.
            if LoadLibraryW(windows::core::w!("mfplat.dll")).is_err() {
                return Err(anyhow!("Media Foundation não instalado"));
            }
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL)?;

            let activates = hardware_encoders();
            let mut errors = Vec::new();
            for (activate, adapter) in activates {
                match Self::open(&activate, w, h, fps, bitrate) {
                    Ok(encoder) => return Ok(encoder),
                    Err(e) => {
                        // Libera o que o ActivateObject criou antes de tentar o próximo.
                        let _ = activate.ShutdownObject();
                        errors.push(format!("{adapter}: {e:#}"));
                    }
                }
            }
            // Cada MFStartup precisa de um MFShutdown (o Drop faz isso quando dá certo).
            let _ = MFShutdown();
            if errors.is_empty() {
                return Err(anyhow!("{}", tr("no hardware H.264 encoder found", "nenhum encoder H.264 de hardware encontrado")));
            }
            Err(anyhow!("{}", errors.join("; ")))
        }
    }

    unsafe fn open(activate: &IMFActivate, w: u32, h: u32, fps: u32, bitrate: u32) -> Result<Self> {
        let transform: IMFTransform = activate.ActivateObject()?;
        let name = {
            let mut p = PWSTR::null();
            let mut len = 0u32;
            match activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut p, &mut len) {
                Ok(()) => {
                    let s = p.to_string().unwrap_or_default();
                    CoTaskMemFree(Some(p.0 as *const _));
                    s
                }
                Err(_) => tr("hardware encoder", "encoder de hardware").into(),
            }
        };

        let attrs = transform.GetAttributes()?;
        let is_async = attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0;
        if is_async {
            attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
        }
        let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);

        // Tempo real: baixa latência, bitrate constante, keyframes só quando pedidos.
        let codec: Option<ICodecAPI> = transform.cast().ok();
        if let Some(c) = &codec {
            let _ = c.SetValue(&CODECAPI_AVLowLatencyMode, &variant_bool(true));
            let _ = c.SetValue(&CODECAPI_AVEncCommonRateControlMode, &variant_u32(eAVEncCommonRateControlMode_CBR.0 as u32));
            let _ = c.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &variant_u32(bitrate));
            let _ = c.SetValue(&CODECAPI_AVEncMPVGOPSize, &variant_u32(fps * 10));
            // 0 = mais rápido, 100 = melhor qualidade. A GPU sobra (≈2 ms por frame),
            // então vale gastar mais em nitidez, que é o que deixa o texto legível.
            let _ = c.SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &variant_u32(85));
        }

        // Primeiro a saída (H.264), depois a entrada (NV12): é a ordem que os encoders exigem.
        let size = ((w as u64) << 32) | h as u64;
        let rate = ((fps as u64) << 32) | 1;
        let out = MFCreateMediaType()?;
        out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
        out.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
        out.SetUINT64(&MF_MT_FRAME_RATE, rate)?;
        out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        // Baseline: sem B-frames (menos latência) e decodificável pelo OpenH264 do outro lado.
        out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Base.0 as u32)?;
        transform.SetOutputType(0, &out, 0).context("tipo de saída recusado")?;

        let inp = MFCreateMediaType()?;
        inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        inp.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        inp.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
        inp.SetUINT64(&MF_MT_FRAME_RATE, rate)?;
        inp.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        transform.SetInputType(0, &inp, 0).context("tipo de entrada recusado")?;

        let info = transform.GetOutputStreamInfo(0)?;
        let provides_samples = info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
        let events = if is_async { Some(transform.cast::<IMFMediaEventGenerator>()?) } else { None };

        transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

        Ok(Self {
            activate: ManuallyDrop::new(activate.clone()),
            transform: ManuallyDrop::new(transform),
            events,
            codec,
            name,
            w,
            h,
            fps,
            need_input: 0,
            provides_samples,
            out_size: info.cbSize.max(w * h * 3 / 2),
            param_sets: Vec::new(),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn set_bitrate(&mut self, bps: u32) {
        if let Some(c) = &self.codec {
            unsafe {
                let _ = c.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &variant_u32(bps));
            }
        }
    }

    pub fn encode(&mut self, f: &Yuv, ts_ms: u64, key: bool) -> Result<Option<Encoded>> {
        if f.w != self.w || f.h != self.h {
            return Err(anyhow!("tamanho mudou"));
        }
        unsafe {
            if key {
                if let Some(c) = &self.codec {
                    let _ = c.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &variant_u32(1));
                }
            }
            let sample = self.make_sample(f, ts_ms)?;
            let mut out = Vec::new();
            if self.events.is_some() {
                // Espera o encoder pedir entrada, entrega o frame e espera a saída dele
                // (ou um novo pedido de entrada, se o encoder segurar o frame um pouco).
                while self.need_input == 0 {
                    self.pump(true, &mut out)?;
                }
                self.need_input -= 1;
                self.transform.ProcessInput(0, &sample, 0)?;
                while out.is_empty() && self.need_input == 0 {
                    self.pump(true, &mut out)?;
                }
                while self.pump(false, &mut out)? {}
            } else {
                self.transform.ProcessInput(0, &sample, 0)?;
                while self.pull_output(&mut out)? {}
            }
            Ok(self.finish(out))
        }
    }

    /// Trata um evento do encoder. `false`: não havia evento (só com wait = false).
    unsafe fn pump(&mut self, wait: bool, out: &mut Vec<u8>) -> Result<bool> {
        let events = self.events.as_ref().unwrap();
        let flags = if wait { MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0) } else { MF_EVENT_FLAG_NO_WAIT };
        let event = match events.GetEvent(flags) {
            Ok(event) => event,
            Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        match MF_EVENT_TYPE(event.GetType()? as i32) {
            t if t == METransformNeedInput => self.need_input += 1,
            t if t == METransformHaveOutput => {
                self.pull_output(out)?;
            }
            _ => {}
        }
        Ok(true)
    }

    /// Pega uma saída do encoder. `false`: ele precisa de mais entrada.
    unsafe fn pull_output(&mut self, out: &mut Vec<u8>) -> Result<bool> {
        let provided = if self.provides_samples {
            None
        } else {
            let sample = MFCreateSample()?;
            sample.AddBuffer(&MFCreateMemoryBuffer(self.out_size)?)?;
            Some(sample)
        };
        let mut buffer = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(provided),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        };
        let mut status = 0u32;
        let result = self.transform.ProcessOutput(0, std::slice::from_mut(&mut buffer), &mut status);
        let sample = ManuallyDrop::take(&mut buffer.pSample);
        drop(ManuallyDrop::take(&mut buffer.pEvents));
        match result {
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                let t = self.transform.GetOutputAvailableType(0, 0)?;
                self.transform.SetOutputType(0, &t, 0)?;
                return Ok(true);
            }
            Err(e) => return Err(e.into()),
            Ok(()) => {}
        }
        if let Some(sample) = sample {
            let buf = sample.ConvertToContiguousBuffer()?;
            let mut p = null_mut();
            let mut len = 0u32;
            buf.Lock(&mut p, None, Some(&mut len))?;
            out.extend_from_slice(std::slice::from_raw_parts(p, len as usize));
            buf.Unlock()?;
        }
        Ok(true)
    }

    unsafe fn make_sample(&self, f: &Yuv, ts_ms: u64) -> Result<IMFSample> {
        // NV12: plano Y, depois U e V intercalados.
        let (w, h) = (f.w as usize, f.h as usize);
        let size = w * h * 3 / 2;
        let buf = MFCreateMemoryBuffer(size as u32)?;
        let mut p = null_mut();
        buf.Lock(&mut p, None, None)?;
        let dst = std::slice::from_raw_parts_mut(p, size);
        dst[..w * h].copy_from_slice(&f.y);
        for (i, uv) in dst[w * h..].chunks_exact_mut(2).enumerate() {
            uv[0] = f.u[i];
            uv[1] = f.v[i];
        }
        buf.Unlock()?;
        buf.SetCurrentLength(size as u32)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buf)?;
        sample.SetSampleTime(ts_ms as i64 * 10_000)?;
        sample.SetSampleDuration(10_000_000 / self.fps as i64)?;
        Ok(sample)
    }

    /// Marca keyframes e garante SPS/PPS antes de cada um.
    fn finish(&mut self, data: Vec<u8>) -> Option<Encoded> {
        if data.is_empty() {
            return None;
        }
        let nals = nal_units(&data);
        let key = nals.iter().any(|n| n.0 == 5);
        let has_sps = nals.iter().any(|n| n.0 == 7);
        if has_sps {
            let mut sets = Vec::new();
            for &(t, s, e) in &nals {
                if t == 7 || t == 8 {
                    sets.extend_from_slice(&[0, 0, 0, 1]);
                    sets.extend_from_slice(&data[s..e]);
                }
            }
            self.param_sets = sets;
        } else if self.param_sets.is_empty() {
            self.param_sets = self.sequence_header();
        }
        if key && !has_sps && !self.param_sets.is_empty() {
            let mut with = self.param_sets.clone();
            with.extend_from_slice(&data);
            return Some(Encoded { key, data: with });
        }
        Some(Encoded { key, data })
    }

    /// SPS/PPS que alguns encoders só informam no tipo de saída.
    fn sequence_header(&self) -> Vec<u8> {
        unsafe {
            let Ok(t) = self.transform.GetOutputCurrentType(0) else { return Vec::new() };
            let Ok(len) = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) else { return Vec::new() };
            let mut blob = vec![0u8; len as usize];
            if t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None).is_err() {
                return Vec::new();
            }
            blob
        }
    }
}

impl Drop for MfEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
            // Solta todas as referências ao MFT antes de desligá-lo e de encerrar o Media Foundation.
            self.events = None;
            self.codec = None;
            ManuallyDrop::drop(&mut self.transform);
            let _ = self.activate.ShutdownObject();
            ManuallyDrop::drop(&mut self.activate);
            let _ = MFShutdown();
        }
    }
}
