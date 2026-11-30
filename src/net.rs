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
use iroh::{endpoint::Connection, Endpoint, NodeId};
use tokio::sync::broadcast::{self, error::RecvError};

use crate::audio::{self, AudioSource};
use crate::video::{self, VideoPacket};
use crate::{Event, Notifier};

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

pub fn short_id(id: &NodeId) -> String {
    let s = id.to_string();
    format!("{}…", &s[..10.min(s.len())])
}

// ───────────────────────────── compartilhar ─────────────────────────────

/// Estado compartilhado entre a interface e a transmissão.
#[derive(Default)]
pub struct ShareState {
    allowed: Mutex<HashSet<NodeId>>,
    /// Espectadores conectados: id da sessão (para não confundir reconexões) + conexão.
    viewers: Mutex<HashMap<NodeId, (u64, Connection)>>,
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

    fn viewer_names(&self) -> Vec<String> {
        self.viewers.lock().unwrap().keys().map(short_id).collect()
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
    // Um encoder, vários espectadores: cada pacote é codificado uma vez e distribuído.
    let (video_tx, _) = broadcast::channel::<Arc<VideoPacket>>(32);
    let (audio_tx, _) = broadcast::channel::<Arc<Vec<u8>>>(64);

    let on_error: video::ErrorCallback = {
        let n = n.clone();
        Arc::new(move |e| n.emit(Event::Ended(Some(e))))
    };
    {
        let (running, keyframe, video_tx) = (running.clone(), keyframe.clone(), video_tx.clone());
        tokio::task::spawn_blocking(move || video::start_capture(running, keyframe, video_tx, on_error))
            .await??;
    }

    // Áudio é opcional: se falhar, a transmissão continua só com vídeo.
    let audio_note = {
        let (running, audio_tx) = (running.clone(), audio_tx.clone());
        match tokio::task::spawn_blocking(move || audio::start_capture(source, running, audio_tx)).await? {
            Ok(()) => String::new(),
            Err(e) => format!(" (áudio indisponível: {e:#})"),
        }
    };
    n.status(format!("Transmitindo. Aguardando espectadores...{audio_note}"));

    let mut session_counter = 0u64;
    loop {
        let Some(incoming) = endpoint.accept().await else {
            bail!("rede encerrada");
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
            n.status("Uma conexão de um ID não autorizado foi recusada.");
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
        n.emit(Event::Viewers(state.viewer_names()));

        let (state, n) = (state.clone(), n.clone());
        let (video_rx, audio_rx, keyframe) = (video_tx.subscribe(), audio_tx.subscribe(), keyframe.clone());
        tokio::spawn(async move {
            let _ = serve_viewer(conn, video_rx, audio_rx, keyframe).await;
            {
                let mut viewers = state.viewers.lock().unwrap();
                if viewers.get(&remote).is_some_and(|(s, _)| *s == session) {
                    viewers.remove(&remote);
                }
            }
            n.emit(Event::Viewers(state.viewer_names()));
        });
    }
}

async fn serve_viewer(
    conn: Connection,
    mut video: broadcast::Receiver<Arc<VideoPacket>>,
    mut audio: broadcast::Receiver<Arc<Vec<u8>>>,
    keyframe: Arc<AtomicBool>,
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
    n.status("Conectando...");
    // Conectar pelo NodeId garante que do outro lado está quem tem a chave privada correspondente.
    let conn = endpoint.connect(sharer, ALPN).await.context(
        "não foi possível conectar. A pessoa já iniciou a transmissão e colocou o seu ID na lista?",
    )?;
    n.status("Conectado. Aguardando a transmissão...");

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
            video::decode_loop(packet_rx, |w, h, rgb| frames.emit(Event::Frame { w, h, rgb }))
        });

        let mut len_buf = [0u8; 4];
        loop {
            if recv.read_exact(&mut len_buf).await.is_err() {
                break; // a transmissão terminou
            }
            let len = u32::from_be_bytes(len_buf) as usize;
            if len > MAX_PACKET {
                bail!("pacote de {len} bytes recusado");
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
    }
}
