//! Rede: conexões P2P (iroh/QUIC), transmissão para vários espectadores e recepção.
//!
//! Vídeo: stream QUIC confiável, com pacotes prefixados pelo tamanho.
//! Áudio: datagramas QUIC (não confiáveis). Um pacote perdido vira um "clique",
//! mas o áudio nunca atrasa esperando retransmissão.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use iroh::{
    endpoint::{Connection, ConnectionType},
    Endpoint, NodeId,
};
use tokio::sync::broadcast::{self, error::RecvError};

use crate::audio::{self, AudioSource};
use crate::video::{self, VideoPacket};
use crate::i18n::tr;
use crate::{Event, LinkKind, Notifier};

/// Identifica o protocolo. Conexões com outro ALPN são recusadas pelo QUIC.
pub const ALPN: &[u8] = b"tela/screenshare/2";
/// Limite de tamanho por pacote de vídeo: impede que um peer force alocações gigantes.
const MAX_PACKET: usize = 8 * 1024 * 1024;

pub async fn make_endpoint() -> Result<Endpoint> {
    let endpoint = Endpoint::builder()
        .discovery_n0()
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await?;
    Ok(endpoint)
}

// ───────────────────────────── compartilhar ─────────────────────────────

/// Estado compartilhado entre a interface e a transmissão.
#[derive(Default)]
pub struct ShareState {
    allowed: Mutex<HashSet<NodeId>>,
    /// Espectadores conectados: id da sessão (para não confundir reconexões) + conexão.
    viewers: Mutex<HashMap<NodeId, (u64, Connection)>>,
    /// Id da tela transmitida. A interface pode trocar durante a transmissão.
    pub screen: Arc<AtomicU32>,
    /// Janela do app compartilhado (0 = tela inteira) e o PID dele (para o áudio só do app).
    pub window: Arc<AtomicU32>,
    pub window_pid: Arc<AtomicU32>,
    /// Programas cujo som fica de fora no modo tela inteira (filtro de chat de voz).
    pub audio_filter: Arc<Mutex<Vec<String>>>,
    /// Wayland, modo app: o app cujo som vai junto (escolhido pelo nome).
    pub audio_app: Arc<Mutex<Option<String>>>,
    /// Wayland: muda a cada "escolher de novo", para reabrir o diálogo do sistema.
    pub pick: Arc<AtomicU32>,
    /// Qualidade: índice em video::RESOLUTIONS e fps. Também trocáveis ao vivo.
    pub res: Arc<AtomicU32>,
    pub fps: Arc<AtomicU32>,
}

impl ShareState {
    /// Atualiza a lista de autorizados. Quem saiu da lista é desconectado na hora.
    pub fn set_allowed(&self, ids: HashSet<NodeId>) {
        self.viewers.lock().unwrap().retain(|id, (_, conn)| {
            let keep = ids.contains(id);
            if !keep {
                conn.close(2u32.into(), b"removido da lista");
            }
            keep
        });
        *self.allowed.lock().unwrap() = ids;
    }

    fn is_allowed(&self, id: &NodeId) -> bool {
        self.allowed.lock().unwrap().contains(id)
    }

    /// IDs completos de quem está conectado agora.
    fn viewer_ids(&self) -> Vec<String> {
        self.viewers.lock().unwrap().keys().map(|id| id.to_string()).collect()
    }

    fn disconnect_all(&self) {
        for (_, (_, conn)) in self.viewers.lock().unwrap().drain() {
            conn.close(0u32.into(), b"transmissao encerrada");
        }
    }
}

/// Quando a tarefa de transmissão termina (ou é abortada pelo botão Parar),
/// isto para a captura e derruba todos os espectadores.
struct StopOnDrop {
    running: Arc<AtomicBool>,
    state: Arc<ShareState>,
}

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        self.state.disconnect_all();
    }
}

pub async fn share(
    endpoint: Endpoint,
    state: Arc<ShareState>,
    source: AudioSource,
    n: Notifier,
) -> Result<()> {
    let running = Arc::new(AtomicBool::new(true));
    let _guard = StopOnDrop {
        running: running.clone(),
        state: state.clone(),
    };
    let keyframe = Arc::new(AtomicBool::new(true));
    let bitrate = Arc::new(AtomicU32::new(START_BITRATE));
    let base_bitrate = Arc::new(AtomicU32::new(START_BITRATE));
    let congestion = Arc::new(AtomicU32::new(0));
    let encoder_name = Arc::new(Mutex::new(String::new()));
    // Um encoder, vários espectadores: cada pacote é codificado uma vez e distribuído.
    let (video_tx, _) = broadcast::channel::<Arc<VideoPacket>>(32);
    let (audio_tx, _) = broadcast::channel::<Arc<Vec<u8>>>(64);

    let on_error: video::ErrorCallback = {
        let n = n.clone();
        Arc::new(move |e| n.emit(Event::Ended(Some(e))))
    };
    let on_encoder: video::InfoCallback = {
        let name = encoder_name.clone();
        Arc::new(move |e| *name.lock().unwrap() = e)
    };
    {
        let ctl = video::VideoControl {
            screen: state.screen.clone(),
            window: state.window.clone(),
            pick: state.pick.clone(),
            running: running.clone(),
            keyframe: keyframe.clone(),
            bitrate: bitrate.clone(),
            base_bitrate: base_bitrate.clone(),
            res: state.res.clone(),
            fps: state.fps.clone(),
        };
        let video_tx = video_tx.clone();
        tokio::task::spawn_blocking(move || video::start_capture(ctl, video_tx, on_error, on_encoder)).await??;
    }

    tokio::spawn(rate_control(
        running.clone(),
        bitrate.clone(),
        base_bitrate,
        congestion.clone(),
        encoder_name,
        video_tx.clone(),
        n.clone(),
    ));

    // Áudio é opcional: se falhar, a transmissão continua só com vídeo.
    let audio_note = {
        let (running, audio_tx) = (running.clone(), audio_tx.clone());
        let target = audio::AudioTarget {
            app_pid: state.window_pid.clone(),
            app_name: state.audio_app.clone(),
            filter: state.audio_filter.clone(),
        };
        let started = tokio::task::spawn_blocking(move || audio::start_capture(source, running, audio_tx, target)).await?;
        match started {
            Ok(audio::CaptureKind::WholePc) => format!(
                " ({})",
                tr(
                    "this Windows can't capture audio per app: voice chat may be heard",
                    "este Windows não captura áudio por app: o chat de voz pode ser ouvido"
                )
            ),
            Ok(_) => String::new(),
            Err(e) => format!(" ({}{e:#})", tr("audio unavailable: ", "áudio indisponível: ")),
        }
    };
    n.status(format!("{}{audio_note}", tr("Live. Waiting for viewers...", "Transmitindo. Aguardando espectadores...")));

    let mut session_counter = 0u64;
    loop {
        let Some(incoming) = endpoint.accept().await else {
            bail!("{}", tr("network closed", "rede encerrada"));
        };
        let Ok(connecting) = incoming.accept() else {
            continue;
        };
        let Ok(conn) = connecting.await else { continue };
        let Ok(remote) = conn.remote_node_id() else {
            continue;
        };

        // A identidade foi provada no handshake TLS: só entra quem está na lista.
        if !state.is_allowed(&remote) {
            conn.close(1u32.into(), b"nao autorizado");
            n.status(tr("A connection from an unauthorized ID was refused.", "Uma conexão de um ID não autorizado foi recusada."));
            continue;
        }

        session_counter += 1;
        let session = session_counter;
        if let Some((_, old)) = state
            .viewers
            .lock()
            .unwrap()
            .insert(remote, (session, conn.clone()))
        {
            old.close(3u32.into(), b"substituido por nova conexao");
        }
        n.emit(Event::Viewers(state.viewer_ids()));

        let (state, n) = (state.clone(), n.clone());
        let (video_rx, audio_rx) = (video_tx.subscribe(), audio_tx.subscribe());
        let (keyframe, congestion) = (keyframe.clone(), congestion.clone());
        tokio::spawn(async move {
            let _ = serve_viewer(conn, video_rx, audio_rx, keyframe, congestion).await;
            {
                let mut viewers = state.viewers.lock().unwrap();
                if viewers.get(&remote).is_some_and(|(s, _)| *s == session) {
                    viewers.remove(&remote);
                }
            }
            n.emit(Event::Viewers(state.viewer_ids()));
        });
    }
}

/// Bitrate antes de o encoder anunciar o da qualidade escolhida.
const START_BITRATE: u32 = 2_500_000;
/// Faixa do ajuste automático, relativa ao bitrate ideal da qualidade escolhida.
const MIN_FACTOR: f64 = 0.15;
const MAX_FACTOR: f64 = 1.5;
/// Frames na fila de um espectador que indicam congestionamento (~100 ms de atraso)...
const CONGESTED_BACKLOG: usize = 3;
/// ...e a partir de quantos ele descarta o atraso e pula para o próximo keyframe (~0,5 s).
const DROP_BACKLOG: usize = 15;

/// Ajuste de bitrate no estilo do WebRTC (AIMD): corta rápido quando algum espectador
/// congestiona e sobe devagar enquanto a rede aguenta. Assim a imagem fica um pouco
/// mais leve numa rede ruim, em vez de travar e acumular atraso.
async fn rate_control(
    running: Arc<AtomicBool>,
    bitrate: Arc<AtomicU32>,
    base_bitrate: Arc<AtomicU32>,
    congestion: Arc<AtomicU32>,
    encoder_name: Arc<Mutex<String>>,
    video_tx: broadcast::Sender<Arc<VideoPacket>>,
    n: Notifier,
) {
    let tick = std::time::Duration::from_millis(500);
    let mut last_cut = std::time::Instant::now();
    let mut ticks = 0u32;
    let mut last_base = 0;
    while running.load(Ordering::Relaxed) {
        tokio::time::sleep(tick).await;
        let base = base_bitrate.load(Ordering::Relaxed).max(1);
        let (min, max) = ((base as f64 * MIN_FACTOR) as u32, (base as f64 * MAX_FACTOR) as u32);
        let current = bitrate.load(Ordering::Relaxed);
        let next = if base != last_base {
            // Qualidade nova: recomeça do bitrate ideal dela.
            last_base = base;
            base
        } else if congestion.swap(0, Ordering::Relaxed) > 0 {
            last_cut = std::time::Instant::now();
            (current as f64 * 0.75) as u32
        } else if video_tx.receiver_count() > 0 && last_cut.elapsed() > std::time::Duration::from_secs(3) {
            (current as f64 * 1.05) as u32 + 50_000
        } else {
            current
        };
        bitrate.store(next.clamp(min, max), Ordering::Relaxed);

        ticks += 1;
        if ticks % 2 == 0 {
            let name = encoder_name.lock().unwrap().clone();
            if !name.is_empty() {
                let mbps = bitrate.load(Ordering::Relaxed) as f64 / 1e6;
                n.emit(Event::ShareInfo(format!("{name} · {mbps:.1} Mbps")));
            }
        }
    }
}

async fn serve_viewer(
    conn: Connection,
    mut video: broadcast::Receiver<Arc<VideoPacket>>,
    mut audio: broadcast::Receiver<Arc<Vec<u8>>>,
    keyframe: Arc<AtomicBool>,
    congestion: Arc<AtomicU32>,
) -> Result<()> {
    keyframe.store(true, Ordering::Relaxed); // quem entra precisa de um keyframe para começar
    let mut send = conn.open_uni().await?;

    let audio_conn = conn.clone();
    let audio_task = async move {
        loop {
            match audio.recv().await {
                Ok(packet) => {
                    if audio_conn.send_datagram(Bytes::copy_from_slice(&packet)).is_err() {
                        break;
                    }
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            }
        }
        // Sem áudio, o vídeo continua: esta tarefa só "termina" junto com o vídeo.
        std::future::pending::<()>().await
    };

    let video_task = async move {
        let mut waiting_key = true;
        loop {
            match video.recv().await {
                Ok(packet) => {
                    // Fila crescendo = a rede deste espectador não está dando conta.
                    let backlog = video.len();
                    if backlog >= CONGESTED_BACKLOG {
                        congestion.fetch_add(1, Ordering::Relaxed);
                    }
                    // Atraso grande: em vez de mostrar imagem velha, descarta e
                    // recomeça do próximo keyframe (tempo real acima de tudo).
                    if backlog >= DROP_BACKLOG && !waiting_key {
                        waiting_key = true;
                        keyframe.store(true, Ordering::Relaxed);
                    }
                    // Depois de entrar ou atrasar, só faz sentido enviar a partir de um keyframe.
                    if waiting_key && !packet.key {
                        continue;
                    }
                    waiting_key = false;
                    send.write_all(&(packet.data.len() as u32).to_be_bytes()).await?;
                    send.write_all(&packet.data).await?;
                }
                // Espectador lento perdeu pacotes: pede keyframe e espera por ele.
                Err(RecvError::Lagged(_)) => {
                    waiting_key = true;
                    keyframe.store(true, Ordering::Relaxed);
                    congestion.fetch_add(1, Ordering::Relaxed);
                }
                Err(RecvError::Closed) => break,
            }
        }
        anyhow::Ok(())
    };

    tokio::select! {
        result = video_task => result,
        _ = audio_task => Ok(()),
    }
}

// ───────────────────────────── assistir ─────────────────────────────

pub async fn watch(endpoint: Endpoint, sharer: NodeId, volume: Arc<AtomicU32>, n: Notifier) -> Result<()> {
    n.status(tr("Connecting...", "Conectando..."));
    // Conectar pelo NodeId garante que do outro lado está quem tem a chave privada correspondente.
    let conn = endpoint.connect(sharer, ALPN).await.context(
        tr("couldn't connect. Has the person gone live and added your ID to their list?", "não foi possível conectar. A pessoa já iniciou a transmissão e colocou o seu ID na lista?"),
    )?;
    n.status(tr("Connected. Waiting for the stream...", "Conectado. Aguardando a transmissão..."));

    // Mostra se a conexão é direta ou passa por um relay (bem mais lento).
    let link_task = {
        let (endpoint, n) = (endpoint.clone(), n.clone());
        async move {
            loop {
                if let Some(info) = endpoint.remote_info(sharer) {
                    let latency = info.latency.map(|l| l.as_millis());
                    n.emit(Event::Link(match info.conn_type {
                        ConnectionType::Direct(_) => LinkKind::Direct,
                        ConnectionType::Mixed(..) => LinkKind::Mixed,
                        ConnectionType::Relay(_) => LinkKind::Relay,
                        ConnectionType::None => LinkKind::Unknown,
                    }, latency));
                }
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        }
    };

    let audio_conn = conn.clone();
    let audio_task = async move {
        let player = match tokio::task::spawn_blocking(move || audio::start_player(volume)).await {
            Ok(Ok(player)) => Some(player),
            _ => None, // sem saída de áudio: segue só com vídeo
        };
        while let Ok(datagram) = audio_conn.read_datagram().await {
            if let Some(player) = &player {
                let _ = player.try_send(datagram.to_vec());
            }
        }
        std::future::pending::<()>().await
    };

    let video_task = async move {
        let mut recv = conn.accept_uni().await?;
        let (packet_tx, packet_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
        let frames = n.clone();
        let decoder = tokio::task::spawn_blocking(move || {
            video::decode_loop(packet_rx, |image| frames.emit(Event::Frame(image)))
        });

        let mut len_buf = [0u8; 4];
        loop {
            if recv.read_exact(&mut len_buf).await.is_err() {
                break; // a transmissão terminou
            }
            let len = u32::from_be_bytes(len_buf) as usize;
            if len > MAX_PACKET {
                bail!("{} ({len} bytes)", tr("packet refused", "pacote recusado"));
            }
            let mut packet = vec![0u8; len];
            recv.read_exact(&mut packet).await?;
            if packet_tx.send(packet).await.is_err() {
                break;
            }
        }
        drop(packet_tx);
        decoder.await??;
        anyhow::Ok(())
    };

    tokio::select! {
        result = video_task => result,
        _ = audio_task => Ok(()),
        _ = link_task => Ok(()),
    }
}
