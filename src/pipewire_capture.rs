//! Wayland: captura pelo diálogo de compartilhamento do sistema (xdg-desktop-portal)
//! e recebimento do vídeo pelo PipeWire. É o caminho padrão no Wayland (OBS, Discord,
//! navegadores), porque o Wayland não deixa apps capturarem a tela diretamente.
//!
//! A pessoa escolhe o monitor ou a janela no diálogo do sistema (GNOME, KDE, etc.).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use ashpd::desktop::screencast::{CursorMode, Screencast, SourceType};
use ashpd::desktop::PersistMode;
use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use spa::param::video::{VideoFormat, VideoInfoRaw};
use spa::pod::Pod;

use crate::encoder::{to_yuv, Yuv};
use crate::i18n::tr;

/// Um compartilhamento ativo do portal. Os frames chegam já convertidos para YUV.
pub struct PortalStream {
    latest: Mutex<Option<Arc<Yuv>>>,
    /// Conta frames novos: quem lê guarda o último número visto.
    seq: AtomicU64,
    /// Tamanho máximo de saída (largura << 32 | altura), definido pela qualidade.
    max: AtomicU64,
    stop: AtomicBool,
    closed: AtomicBool,
}

impl PortalStream {
    /// Abre o diálogo do sistema e espera a pessoa escolher (ou cancelar).
    /// `window`: compartilhar uma janela (app) em vez de um monitor.
    pub fn open(window: bool, max: (u32, u32)) -> Result<Arc<Self>> {
        let stream = Arc::new(Self {
            latest: Mutex::new(None),
            seq: AtomicU64::new(0),
            max: AtomicU64::new(((max.0 as u64) << 32) | max.1 as u64),
            stop: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        });
        let (tx, rx) = mpsc::channel::<Result<()>>();
        let worker = stream.clone();
        std::thread::spawn(move || {
            if let Err(e) = run(&worker, window, &tx) {
                let _ = tx.send(Err(e));
            }
            worker.closed.store(true, Ordering::Relaxed);
        });
        // A pessoa pode demorar no diálogo: sem limite de tempo curto.
        rx.recv().map_err(|_| anyhow!("o compartilhamento terminou"))??;
        Ok(stream)
    }

    pub fn set_max(&self, max: (u32, u32)) {
        self.max.store(((max.0 as u64) << 32) | max.1 as u64, Ordering::Relaxed);
    }

    fn max(&self) -> (u32, u32) {
        let v = self.max.load(Ordering::Relaxed);
        ((v >> 32) as u32, v as u32)
    }

    /// Frame novo desde `seen`, ou o último (se `force`).
    pub fn frame(&self, seen: &mut u64, force: bool) -> Option<Arc<Yuv>> {
        let seq = self.seq.load(Ordering::Acquire);
        if seq == *seen && !force {
            return None;
        }
        *seen = seq;
        self.latest.lock().unwrap().clone()
    }

    /// A pessoa parou o compartilhamento pelo sistema (ou o app/monitor sumiu).
    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }
}

impl Drop for PortalStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn run(shared: &Arc<PortalStream>, window: bool, ready: &mpsc::Sender<Result<()>>) -> Result<()> {
    // 1) Portal: diálogo do sistema → nó do PipeWire + conexão (fd).
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let (proxy, session, node, fd) = rt.block_on(async {
        let proxy = Screencast::new().await.context(tr(
            "this desktop has no screen sharing portal (install xdg-desktop-portal for your desktop)",
            "esta área de trabalho não tem o portal de compartilhamento (instale o xdg-desktop-portal do seu ambiente)",
        ))?;
        let session = proxy.create_session().await?;
        let kind = if window { SourceType::Window } else { SourceType::Monitor };
        // Cursor desenhado na imagem; se o portal não suportar, sem cursor.
        if proxy
            .select_sources(&session, CursorMode::Embedded, kind.into(), false, None, PersistMode::DoNot)
            .await
            .is_err()
        {
            proxy.select_sources(&session, CursorMode::Hidden, kind.into(), false, None, PersistMode::DoNot).await?;
        }
        let streams = proxy
            .start(&session, None)
            .await?
            .response()
            .map_err(|_| anyhow!("{}", tr("Sharing was cancelled.", "O compartilhamento foi cancelado.")))?;
        let node = streams.streams().first().context("o portal não devolveu nenhum vídeo")?.pipe_wire_node_id();
        let fd = proxy.open_pipe_wire_remote(&session).await?;
        anyhow::Ok((proxy, session, node, fd))
    })?;

    // 2) PipeWire: recebe os frames do nó escolhido.
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_fd_rc(fd, None)?;
    let stream = pw::stream::StreamBox::new(
        &core,
        "tela",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;

    let on_frame = shared.clone();
    let on_state = shared.clone();
    let _listener = stream
        .add_local_listener_with_user_data(VideoInfoRaw::default())
        .state_changed(move |_, _, _, new| {
            if matches!(new, pw::stream::StreamState::Error(_) | pw::stream::StreamState::Unconnected) {
                on_state.closed.store(true, Ordering::Relaxed);
            }
        })
        .param_changed(|_, format, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            let _ = format.parse(param);
        })
        .process(move |stream, format| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let datas = buffer.datas_mut();
            let Some(data) = datas.first_mut() else { return };
            let chunk = data.chunk();
            let (size, stride, offset) = (chunk.size() as usize, chunk.stride(), chunk.offset() as usize);
            let (w, h) = (format.size().width, format.size().height);
            if size == 0 || w < 2 || h < 2 {
                return; // frame vazio (só o cursor mudou, por exemplo)
            }
            let stride = if stride > 0 { stride as usize } else { w as usize * 4 };
            let bgr = matches!(format.format(), VideoFormat::BGRx | VideoFormat::BGRA);
            let Some(bytes) = data.data() else { return };
            if bytes.len() < offset + stride * h as usize {
                return;
            }
            let (max_w, max_h) = on_frame.max();
            let yuv = to_yuv(&bytes[offset..], w, h, stride, bgr, max_w, max_h);
            *on_frame.latest.lock().unwrap() = Some(Arc::new(yuv));
            on_frame.seq.fetch_add(1, Ordering::Release);
        })
        .register()?;

    let format = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(spa::param::format::FormatProperties::MediaType, Id, spa::param::format::MediaType::Video),
        spa::pod::property!(spa::param::format::FormatProperties::MediaSubtype, Id, spa::param::format::MediaSubtype::Raw),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::BGRA,
            VideoFormat::RGBx,
            VideoFormat::RGBA,
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            spa::utils::Rectangle { width: 1920, height: 1080 },
            spa::utils::Rectangle { width: 1, height: 1 },
            spa::utils::Rectangle { width: 8192, height: 8192 }
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            spa::utils::Fraction { num: 60, denom: 1 },
            spa::utils::Fraction { num: 0, denom: 1 },
            spa::utils::Fraction { num: 1000, denom: 1 }
        ),
    );
    let bytes: Vec<u8> = spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &spa::pod::Value::Object(format))
        .map_err(|_| anyhow!("formato de vídeo inválido"))?
        .0
        .into_inner();
    let mut params = [Pod::from_bytes(&bytes).context("formato de vídeo inválido")?];
    stream.connect(
        spa::utils::Direction::Input,
        Some(node),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;

    let _ = ready.send(Ok(()));

    // 3) Roda até pararem a transmissão ou o sistema encerrar o compartilhamento.
    while !shared.stop.load(Ordering::Relaxed) && !shared.closed.load(Ordering::Relaxed) {
        mainloop.loop_().iterate(pw::loop_::Timeout::Finite(Duration::from_millis(50)));
    }
    let _ = stream.disconnect();
    let _ = rt.block_on(session.close());
    drop(proxy);
    Ok(())
}
