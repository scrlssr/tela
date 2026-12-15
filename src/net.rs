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
    protocol::{ProtocolHandler, Router},
    Endpoint, NodeId,
};
use iroh_gossip::net::Gossip;
use tokio::sync::broadcast::{self, error::RecvError};

use crate::audio::{self, AudioSource};
use crate::video::{self, VideoPacket};
use crate::i18n::tr;
use crate::{Event, LinkKind, Notifier};

/// Identifica o protocolo. Conexões com outro ALPN são recusadas pelo QUIC.
pub const ALPN: &[u8] = b"tela/screenshare/2";
/// Limite de tamanho por pacote de vídeo: impede que um peer force alocações gigantes.
const MAX_PACKET: usize = 8 * 1024 * 1024;
/// Quanto esperar a conexão com quem transmite antes de desistir com um erro.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Rede do app: o endpoint (a identidade), o gossip das salas e as conexões de quem
/// quer assistir. Um roteador entrega cada conexão ao protocolo certo pelo ALPN.
#[derive(Clone)]
pub struct Network {
    pub endpoint: Endpoint,
    pub gossip: Gossip,
    pub incoming: Incoming,
    _router: Arc<Router>,
}

pub async fn start_network() -> Result<Network> {
    let endpoint = Endpoint::builder().discovery_n0().bind().await?;
    let gossip = Gossip::builder().spawn(endpoint.clone()).await?;
    let incoming = Incoming::default();
    let router = Router::builder(endpoint.clone())
        .accept(iroh_gossip::ALPN, gossip.clone())
        .accept(ALPN, incoming.clone())
        .spawn();
    Ok(Network { endpoint, gossip, incoming, _router: Arc::new(router) })
}

/// Conexões de quem quer assistir. Só são aceitas enquanto há uma transmissão
/// (que registra aqui para onde mandá-las); fora disso são recusadas na hora.
#[derive(Clone, Default, Debug)]
pub struct Incoming {
    tx: Arc<Mutex<Option<tokio::sync::mpsc::Sender<Connection>>>>,
}

impl ProtocolHandler for Incoming {
    fn accept(&self, conn: Connection) -> n0_future::boxed::BoxFuture<Result<()>> {
        let tx = self.tx.lock().unwrap().clone();
        Box::pin(async move {
            match tx {
                Some(tx) => {
                    let _ = tx.send(conn).await;
                }
                None => conn.close(4u32.into(), b"nao esta transmitindo"),
            }
            Ok(())
        })
    }
}

// ───────────────────────────── estatísticas ─────────────────────────────

/// Estatísticas de quem transmite, atualizadas a cada segundo (painel "Stats").
#[derive(Clone, Default)]
pub struct ShareStats {
    pub encoder: String,
    pub gpu: bool,
    pub capture: String,
    pub width: u32,
    pub height: u32,
    pub fps_target: u32,
    pub capture_fps: f32,
    pub encode_fps: f32,
    pub dropped_fps: f32,
    pub capture_ms: f32,
    pub encode_ms: f32,
    pub bitrate_target: u32,
    pub bitrate_actual: u32,
    pub keyframes: u64,
    pub audio: String,
    pub viewers: Vec<ViewerStats>,
}

/// Conexão com um espectador.
#[derive(Clone)]
pub struct ViewerStats {
    pub id: String,
    pub route: LinkKind,
    pub rtt_ms: u32,
    /// Pacotes perdidos no caminho, em % do que foi enviado.
    pub loss_pct: f32,
    /// Upload para este espectador (vídeo + áudio + controle), em bits/s.
    pub upload_bps: u32,
}

/// Estatísticas de quem assiste, a cada segundo.
#[derive(Clone, Default)]
pub struct WatchStats {
    pub bitrate_bps: u32,
    pub decode_fps: f32,
    pub decode_ms: f32,
    pub rtt_ms: u32,
    pub route: Option<LinkKind>,
    pub audio_pps: f32,
}

/// Rota da conexão com `id` (direta ou por servidor) e a latência, se conhecida.
fn link_kind(endpoint: &Endpoint, id: NodeId) -> (LinkKind, Option<u128>) {
    match endpoint.remote_info(id) {
        Some(info) => (
            match info.conn_type {
                ConnectionType::Direct(_) => LinkKind::Direct,
                ConnectionType::Mixed(..) => LinkKind::Mixed,
                ConnectionType::Relay(_) => LinkKind::Relay,
                ConnectionType::None => LinkKind::Unknown,
            },
            info.latency.map(|l| l.as_millis()),
        ),
        None => (LinkKind::Unknown, None),
    }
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
    /// Mostrar o cursor na transmissão. Também trocável ao vivo.
    pub show_cursor: Arc<AtomicBool>,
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
/// isto para a captura, deixa de aceitar espectadores e derruba os conectados.
struct StopOnDrop {
    running: Arc<AtomicBool>,
    state: Arc<ShareState>,
    incoming: Incoming,
}

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        *self.incoming.tx.lock().unwrap() = None;
        self.state.disconnect_all();
    }
}

/// Quem acabou de entrar na sala pode pedir para assistir antes de a presença dele
/// chegar aqui: espera um pouco por ela antes de recusar.
const MEMBERSHIP_WAIT: std::time::Duration = std::time::Duration::from_secs(8);

pub async fn share(
    net: Network,
    state: Arc<ShareState>,
    source: AudioSource,
    n: Notifier,
) -> Result<()> {
    let endpoint = net.endpoint.clone();
    let running = Arc::new(AtomicBool::new(true));
    let (conn_tx, mut conn_rx) = tokio::sync::mpsc::channel::<Connection>(16);
    *net.incoming.tx.lock().unwrap() = Some(conn_tx);
    let _guard = StopOnDrop {
        running: running.clone(),
        state: state.clone(),
        incoming: net.incoming.clone(),
    };
    let keyframe = Arc::new(AtomicBool::new(true));
    let bitrate = Arc::new(AtomicU32::new(START_BITRATE));
    let base_bitrate = Arc::new(AtomicU32::new(START_BITRATE));
    let congestion = Arc::new(AtomicU32::new(0));
    let stats = Arc::new(video::VideoStats::default());
    let audio_label = Arc::new(Mutex::new(String::new()));
    // Um encoder, vários espectadores: cada pacote é codificado uma vez e distribuído.
    let (video_tx, _) = broadcast::channel::<Arc<VideoPacket>>(32);
    let (audio_tx, _) = broadcast::channel::<Arc<Vec<u8>>>(64);

    // Erro fatal na captura/encoder: encerra esta tarefa (o que derruba os espectadores)
    // por conta própria. Antes isso dependia da interface processar o evento, e com a
    // janela minimizada os espectadores ficavam presos numa imagem congelada.
    let (fatal_tx, mut fatal_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let on_error: video::ErrorCallback = Arc::new(move |e| {
        let _ = fatal_tx.send(e);
    });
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
            stats: stats.clone(),
            show_cursor: state.show_cursor.clone(),
        };
        let video_tx = video_tx.clone();
        tokio::task::spawn_blocking(move || video::start_capture(ctl, video_tx, on_error)).await??;
    }

    tokio::spawn(rate_control(RateControl {
        running: running.clone(),
        bitrate: bitrate.clone(),
        base_bitrate,
        congestion: congestion.clone(),
        stats,
        audio_label: audio_label.clone(),
        state: state.clone(),
        endpoint: endpoint.clone(),
        video_tx: video_tx.clone(),
        n: n.clone(),
    }));

    // Áudio é opcional: se falhar, a transmissão continua só com vídeo.
    let audio_note = {
        let (running, audio_tx) = (running.clone(), audio_tx.clone());
        let target = audio::AudioTarget {
            app_pid: state.window_pid.clone(),
            app_name: state.audio_app.clone(),
            filter: state.audio_filter.clone(),
        };
        let started = tokio::task::spawn_blocking(move || audio::start_capture(source, running, audio_tx, target)).await?;
        *audio_label.lock().unwrap() = match &started {
            Ok(audio::CaptureKind::PerApp) if cfg!(windows) => tr("Computer sound · per app (WASAPI)", "Som do computador · por app (WASAPI)").to_string(),
            Ok(audio::CaptureKind::PerApp) => tr("Computer sound · per app (PulseAudio/PipeWire)", "Som do computador · por app (PulseAudio/PipeWire)").to_string(),
            Ok(audio::CaptureKind::WholePc) => tr("Computer sound · whole PC (loopback)", "Som do computador · PC inteiro (loopback)").to_string(),
            Ok(audio::CaptureKind::Other) => source.label().to_string(),
            Err(_) => tr("Unavailable", "Indisponível").to_string(),
        };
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

    let session_counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
    loop {
        let conn = tokio::select! {
            conn = conn_rx.recv() => conn,
            Some(e) = fatal_rx.recv() => bail!("{e}"),
        };
        let Some(conn) = conn else {
            bail!("{}", tr("network closed", "rede encerrada"));
        };
        let Ok(remote) = conn.remote_node_id() else {
            continue;
        };

        let (state, n) = (state.clone(), n.clone());
        let (video_tx, audio_tx) = (video_tx.clone(), audio_tx.clone());
        let (keyframe, congestion, session_counter) = (keyframe.clone(), congestion.clone(), session_counter.clone());
        tokio::spawn(async move {
            // A identidade foi provada no handshake TLS: só entra quem é membro da sala.
            let deadline = tokio::time::Instant::now() + MEMBERSHIP_WAIT;
            while !state.is_allowed(&remote) {
                if tokio::time::Instant::now() >= deadline {
                    conn.close(1u32.into(), b"nao autorizado");
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }

            let session = session_counter.fetch_add(1, Ordering::Relaxed) + 1;
            if let Some((_, old)) = state.viewers.lock().unwrap().insert(remote, (session, conn.clone())) {
                old.close(3u32.into(), b"substituido por nova conexao");
            }
            n.emit(Event::Viewers(state.viewer_ids()));

            // Só agora entra na distribuição (antes, um não autorizado já faria a captura começar).
            let (video_rx, audio_rx) = (video_tx.subscribe(), audio_tx.subscribe());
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
struct RateControl {
    running: Arc<AtomicBool>,
    bitrate: Arc<AtomicU32>,
    base_bitrate: Arc<AtomicU32>,
    congestion: Arc<AtomicU32>,
    stats: Arc<video::VideoStats>,
    audio_label: Arc<Mutex<String>>,
    state: Arc<ShareState>,
    endpoint: Endpoint,
    video_tx: broadcast::Sender<Arc<VideoPacket>>,
    n: Notifier,
}

async fn rate_control(rc: RateControl) {
    let RateControl { running, bitrate, base_bitrate, congestion, stats, audio_label, state, endpoint, video_tx, n } = rc;
    let mut publisher = StatsPublisher::default();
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
            let fps_target = match state.fps.load(Ordering::Relaxed) {
                0 => 30,
                f => f,
            };
            let snapshot = publisher.snapshot(&stats, &state, &endpoint, bitrate.load(Ordering::Relaxed), fps_target);
            let mut snapshot = snapshot;
            snapshot.audio = audio_label.lock().unwrap().clone();
            n.emit(Event::ShareStats(snapshot));
        }
    }
}

/// Guarda os contadores do segundo anterior para calcular as taxas.
#[derive(Default)]
struct StatsPublisher {
    at: Option<std::time::Instant>,
    captured: u64,
    encoded: u64,
    dropped: u64,
    bytes: u64,
    capture_us: u64,
    encode_us: u64,
    sent: HashMap<NodeId, u64>,
}

impl StatsPublisher {
    fn snapshot(&mut self, s: &video::VideoStats, state: &ShareState, endpoint: &Endpoint, target: u32, fps_target: u32) -> ShareStats {
        let now = std::time::Instant::now();
        let secs = self.at.map_or(1.0, |t| now.duration_since(t).as_secs_f32().max(0.1));
        self.at = Some(now);
        let load = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
        let (captured, encoded, dropped, bytes) = (load(&s.captured), load(&s.encoded), load(&s.dropped), load(&s.bytes));
        let (capture_us, encode_us) = (load(&s.capture_us), load(&s.encode_us));
        let d_captured = captured - self.captured;
        let d_encoded = encoded - self.encoded;
        let per_frame = |us: u64, frames: u64| if frames == 0 { 0.0 } else { us as f32 / frames as f32 / 1000.0 };
        let out = ShareStats {
            encoder: s.encoder.lock().unwrap().clone(),
            gpu: s.gpu_encoder.load(Ordering::Relaxed),
            capture: s.capture.lock().unwrap().clone(),
            width: s.width.load(Ordering::Relaxed),
            height: s.height.load(Ordering::Relaxed),
            fps_target,
            capture_fps: d_captured as f32 / secs,
            encode_fps: d_encoded as f32 / secs,
            dropped_fps: (dropped - self.dropped) as f32 / secs,
            capture_ms: per_frame(capture_us - self.capture_us, d_captured),
            encode_ms: per_frame(encode_us - self.encode_us, (d_encoded + dropped - self.dropped).max(d_encoded)),
            bitrate_target: target,
            bitrate_actual: ((bytes - self.bytes) as f32 * 8.0 / secs) as u32,
            keyframes: load(&s.keyframes),
            audio: String::new(),
            viewers: self.viewers(state, endpoint, secs),
        };
        (self.captured, self.encoded, self.dropped, self.bytes) = (captured, encoded, dropped, bytes);
        (self.capture_us, self.encode_us) = (capture_us, encode_us);
        out
    }

    fn viewers(&mut self, state: &ShareState, endpoint: &Endpoint, secs: f32) -> Vec<ViewerStats> {
        let conns: Vec<(NodeId, Connection)> =
            state.viewers.lock().unwrap().iter().map(|(id, (_, c))| (*id, c.clone())).collect();
        let mut list = Vec::new();
        let mut sent = HashMap::new();
        for (id, conn) in conns {
            let st = conn.stats();
            let tx = st.udp_tx.bytes;
            let prev = self.sent.get(&id).copied().unwrap_or(tx);
            sent.insert(id, tx);
            let loss_pct = if st.path.sent_packets == 0 { 0.0 } else { st.path.lost_packets as f32 * 100.0 / st.path.sent_packets as f32 };
            list.push(ViewerStats {
                id: id.to_string(),
                route: link_kind(endpoint, id).0,
                rtt_ms: conn.rtt().as_millis() as u32,
                loss_pct,
                upload_bps: ((tx.saturating_sub(prev)) as f32 * 8.0 / secs) as u32,
            });
        }
        self.sent = sent;
        list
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

/// Assiste a transmissão de `sharer`. Cada transmissão aberta (dá para ver várias ao mesmo
/// tempo) roda numa chamada própria, com o próprio decodificador, áudio e estatísticas.
pub async fn watch(endpoint: Endpoint, sharer: NodeId, volume: Arc<AtomicU32>, n: crate::StreamSink) -> Result<()> {
    n.status(tr("Connecting...", "Conectando..."));
    // Conectar pelo NodeId garante que do outro lado está quem tem a chave privada correspondente.
    // Sem limite, uma conexão que não acha caminho (firewall, UDP bloqueado) fica
    // "Conectando..." para sempre. Os membros da sala se veem pelo gossip, que pode passar
    // por outra pessoa: ver o selo AO VIVO não garante que dá para conectar direto.
    let conn = match tokio::time::timeout(CONNECT_TIMEOUT, endpoint.connect(sharer, ALPN)).await {
        Ok(result) => result.context(tr("couldn't connect to this person. They may have just ended the stream.", "não foi possível conectar com essa pessoa. Ela pode ter acabado de encerrar a transmissão."))?,
        Err(_) => bail!(
            "{}",
            tr(
                "couldn't reach this person. A firewall or antivirus may be blocking tela on their computer or yours.",
                "não foi possível alcançar essa pessoa. Um firewall ou antivírus pode estar bloqueando o tela no computador dela ou no seu."
            )
        ),
    };
    n.status(tr("Connected. Waiting for the stream...", "Conectado. Aguardando a transmissão..."));

    // Contadores de quem assiste (painel "Stats").
    let video_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let audio_packets = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let decode_stats = Arc::new(video::DecodeStats::default());

    // A cada segundo: rota (direta ou por servidor), latência e as estatísticas.
    let link_task = {
        let (endpoint, n, conn) = (endpoint.clone(), n.clone(), conn.clone());
        let (video_bytes, audio_packets, decode_stats) = (video_bytes.clone(), audio_packets.clone(), decode_stats.clone());
        async move {
            let load = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
            let mut last = (0u64, 0u64, 0u64, 0u64);
            let mut at = std::time::Instant::now();
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                let (route, latency) = link_kind(&endpoint, sharer);
                if route != LinkKind::Unknown {
                    n.link(route, latency);
                }
                let secs = at.elapsed().as_secs_f32().max(0.1);
                at = std::time::Instant::now();
                let now = (load(&video_bytes), load(&audio_packets), load(&decode_stats.decoded), load(&decode_stats.decode_us));
                let frames = now.2 - last.2;
                n.stats(WatchStats {
                    bitrate_bps: ((now.0 - last.0) as f32 * 8.0 / secs) as u32,
                    decode_fps: frames as f32 / secs,
                    decode_ms: if frames == 0 { 0.0 } else { (now.3 - last.3) as f32 / frames as f32 / 1000.0 },
                    rtt_ms: conn.rtt().as_millis() as u32,
                    route: (route != LinkKind::Unknown).then_some(route),
                    audio_pps: (now.1 - last.1) as f32 / secs,
                });
                last = now;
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
            audio_packets.fetch_add(1, Ordering::Relaxed);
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
            video::decode_loop(packet_rx, decode_stats, |image| frames.frame(image))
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
            video_bytes.fetch_add(len as u64 + 4, Ordering::Relaxed);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Transmissão de verdade (captura a tela deste PC) entre instâncias no mesmo processo:
    /// um membro da sala recebe imagem; quem não é membro é recusado.
    #[test]
    #[ignore = "precisa de internet e de uma tela"]
    fn membro_assiste_e_quem_nao_e_da_sala_e_recusado() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let ctx = eframe::egui::Context::default();
        let (tx, _rx) = std::sync::mpsc::channel();
        let n = Notifier { tx, ctx };
        let sink = |id: NodeId| crate::StreamSink { id, n: n.clone(), frame: Default::default() };

        let net_a = rt.block_on(start_network()).unwrap();
        let net_b = rt.block_on(start_network()).unwrap();
        let net_c = rt.block_on(start_network()).unwrap();
        let (id_a, id_b) = (net_a.endpoint.node_id(), net_b.endpoint.node_id());

        // A transmite; só B é membro da sala.
        let state = Arc::new(ShareState::default());
        state.set_allowed(HashSet::from([id_b]));
        let share = rt.spawn(share(net_a.clone(), state.clone(), AudioSource::Off, n.clone()));

        let watch_b = sink(id_a);
        let frame_b = watch_b.frame.clone();
        let vol = Arc::new(AtomicU32::new(0f32.to_bits()));
        let b = rt.spawn(watch(net_b.endpoint.clone(), id_a, vol.clone(), watch_b));
        let watch_c = sink(id_a);
        let frame_c = watch_c.frame.clone();
        let c = rt.spawn(watch(net_c.endpoint.clone(), id_a, vol, watch_c));

        let started = Instant::now();
        let got_frame = loop {
            if let Some(img) = &frame_b.lock().unwrap().image {
                break Some(img.size);
            }
            if started.elapsed() > Duration::from_secs(40) {
                break None;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        let size = got_frame.expect("o membro da sala não recebeu nenhum frame");
        println!("membro recebeu frame {}x{} em {:?}", size[0], size[1], started.elapsed());

        // Quem não é membro: a conexão é fechada depois da espera pela presença (8 s).
        let refused = rt.block_on(async { tokio::time::timeout(Duration::from_secs(20), c).await });
        let result = refused.expect("quem não é membro não foi desconectado").unwrap();
        assert!(result.is_err(), "quem não é membro deveria ter sido recusado");
        assert!(frame_c.lock().unwrap().image.is_none(), "quem não é membro recebeu imagem");
        println!("não membro recusado: {:#}", result.unwrap_err());

        share.abort();
        b.abort();
    }
}

#[cfg(test)]
mod memoria {
    use super::*;
    use std::time::{Duration, Instant};

    fn private_mb() -> f64 {
        let pid = std::process::id();
        let out = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", &format!("(Get-Process -Id {pid}).PrivateMemorySize64")])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().parse::<f64>().unwrap_or(0.0) / 1e6
    }

    /// Transmite com um espectador por TELA_SEGUNDOS (padrão 60) e mostra a memória privada
    /// do processo ao longo do tempo. TELA_AUDIO: system | mic | off.
    #[test]
    #[ignore = "diagnóstico manual: precisa de internet e de uma tela"]
    fn memoria_de_quem_transmite() {
        let secs: u64 = std::env::var("TELA_SEGUNDOS").ok().and_then(|s| s.parse().ok()).unwrap_or(60);
        let audio = match std::env::var("TELA_AUDIO").as_deref() {
            Ok("off") => AudioSource::Off,
            Ok("mic") => AudioSource::Microphone,
            _ => AudioSource::System,
        };
        let rt = tokio::runtime::Runtime::new().unwrap();
        let ctx = eframe::egui::Context::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let n = Notifier { tx, ctx };
        let net_a = rt.block_on(start_network()).unwrap();
        let net_b = rt.block_on(start_network()).unwrap();
        let (id_a, id_b) = (net_a.endpoint.node_id(), net_b.endpoint.node_id());
        let state = Arc::new(ShareState::default());
        state.res.store(1, Ordering::Relaxed); // 1080p
        state.fps.store(60, Ordering::Relaxed);
        state.show_cursor.store(true, Ordering::Relaxed);
        state.set_allowed(HashSet::from([id_b]));
        let _share = rt.spawn(share(net_a.clone(), state.clone(), audio, n.clone()));
        let sink = crate::StreamSink { id: id_a, n: n.clone(), frame: Default::default() };
        let vol = Arc::new(AtomicU32::new(0f32.to_bits()));
        let _watch = rt.spawn(watch(net_b.endpoint.clone(), id_a, vol, sink));

        let start = Instant::now();
        let mut samples = Vec::new();
        while start.elapsed() < Duration::from_secs(secs) {
            std::thread::sleep(Duration::from_secs(5));
            // A interface esvazia o canal de eventos; aqui o teste faz esse papel.
            let mut last_stats = None;
            while let Ok(ev) = rx.try_recv() {
                if let crate::Event::ShareStats(s) = ev {
                    last_stats = Some(s);
                }
            }
            let mb = private_mb();
            let enc = last_stats.map(|s| format!("{} · {:.0} fps · {}", s.encoder, s.encode_fps, s.audio)).unwrap_or_default();
            println!("{:>4}s  {:>8.1} MB  {enc}", start.elapsed().as_secs(), mb);
            samples.push(mb);
        }
        let growth = samples.last().unwrap() - samples[samples.len() / 3];
        println!("crescimento nos últimos 2/3 do teste: {growth:.1} MB");
    }
}
