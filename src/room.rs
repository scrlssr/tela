//! Salas: quem está na sala e quem está ao vivo, sem servidor próprio.
//!
//! Os membros de uma sala trocam mensagens de presença por iroh-gossip, num tópico
//! cujo id (32 bytes aleatórios) só quem tem o convite conhece. Cada mensagem é
//! assinada com a chave do autor: ninguém consegue se passar por outro membro.
//! O vídeo continua indo direto de quem transmite para quem assiste (net.rs);
//! a sala só diz quem está lá, com que nome, e quem está ao vivo.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use iroh::{NodeId, PublicKey, SecretKey};
use iroh_base::Signature;
use iroh_gossip::net::{Event as GossipEvent0, Gossip, GossipEvent};
use iroh_gossip::proto::TopicId;
use n0_future::StreamExt;
use serde::{Deserialize, Serialize};

use crate::i18n::tr;
use crate::{Event, Notifier};

/// Prefixo do código de convite (para reconhecer e recusar texto que não é convite).
const TICKET_PREFIX: &str = "tela-";
/// Presença reenviada a cada tanto (é também como se percebe quem saiu sem avisar).
const HEARTBEAT: Duration = Duration::from_secs(3);
/// Sem notícias por este tempo = saiu da sala (fechou o app, caiu a internet).
const MEMBER_TIMEOUT: Duration = Duration::from_secs(12);
/// Membros incluídos no convite como ponto de entrada (qualquer um online serve).
const TICKET_PEERS: usize = 8;
/// Limite de tamanho do nome de exibição.
pub const MAX_NAME: usize = 32;

/// Código de convite: o nome da sala, o tópico secreto e alguns membros para entrar por eles.
#[derive(Clone, Serialize, Deserialize)]
pub struct Ticket {
    pub name: String,
    pub topic: [u8; 32],
    pub peers: Vec<NodeId>,
}

impl Ticket {
    /// Sala nova, com um tópico aleatório.
    pub fn new_room(name: String) -> Self {
        Self { name, topic: rand::random(), peers: Vec::new() }
    }

    pub fn encode(&self) -> String {
        let bytes = postcard::to_stdvec(self).expect("serializar convite");
        format!("{TICKET_PREFIX}{}", data_encoding::BASE32_NOPAD.encode(&bytes).to_ascii_lowercase())
    }

    pub fn decode(text: &str) -> Result<Self> {
        let text = text.trim();
        let Some(body) = text.strip_prefix(TICKET_PREFIX) else {
            bail!("{}", tr("That isn't a tela invite code.", "Isso não é um código de convite do tela."));
        };
        let bytes = data_encoding::BASE32_NOPAD
            .decode(body.to_ascii_uppercase().as_bytes())
            .context(tr("Invalid invite code. Make sure you copied all of it.", "Código de convite inválido. Confira se copiou ele inteiro."))?;
        postcard::from_bytes(&bytes).context(tr("Invalid invite code. Make sure you copied all of it.", "Código de convite inválido. Confira se copiou ele inteiro."))
    }
}

/// O que cada membro anuncia sobre si.
#[derive(Clone, Default, PartialEq)]
pub struct Presence {
    pub name: String,
    pub sharing: bool,
}

/// Um membro da sala, como a interface o mostra.
#[derive(Clone)]
pub struct Member {
    pub id: NodeId,
    pub name: String,
    pub sharing: bool,
}

#[derive(Serialize, Deserialize)]
enum Message {
    Presence { name: String, sharing: bool },
    Leave,
}

/// Mensagem com a hora de envio. Sem isso, duas mensagens iguais (ex.: ficar ao vivo,
/// sair, e ficar ao vivo de novo) teriam bytes idênticos, porque a assinatura ed25519 é
/// determinística, e o gossip descartaria a repetida como duplicada. A hora também
/// deixa ignorar mensagens que chegam fora de ordem.
#[derive(Serialize, Deserialize)]
struct Envelope {
    sent_ms: u64,
    msg: Message,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Mensagem com a assinatura do autor (o gossip só diz quem repassou, não quem escreveu).
#[derive(Serialize, Deserialize)]
struct Signed {
    from: PublicKey,
    data: Vec<u8>,
    signature: Signature,
}

fn sign(key: &SecretKey, msg: Message) -> Result<Bytes> {
    let data = postcard::to_stdvec(&Envelope { sent_ms: now_ms(), msg })?;
    let signature = key.sign(&data);
    Ok(postcard::to_stdvec(&Signed { from: key.public(), data, signature })?.into())
}

fn verify(bytes: &[u8]) -> Result<(NodeId, Envelope)> {
    let signed: Signed = postcard::from_bytes(bytes)?;
    signed.from.verify(&signed.data, &signed.signature)?;
    Ok((signed.from, postcard::from_bytes(&signed.data)?))
}

/// Liga a interface à tarefa da sala: o que anunciar e como sair.
pub struct RoomHandle {
    pub ticket: Ticket,
    presence: Arc<Mutex<Presence>>,
    changed: Arc<tokio::sync::Notify>,
    leave: Arc<tokio::sync::Notify>,
    task: tokio::task::JoinHandle<()>,
}

impl RoomHandle {
    /// Entra na sala do convite (ou cria, se ninguém mais estiver nela) e começa a anunciar `presence`.
    pub fn join(rt: &tokio::runtime::Runtime, gossip: Gossip, key: SecretKey, ticket: Ticket, presence: Presence, n: Notifier) -> Self {
        let presence = Arc::new(Mutex::new(presence));
        let changed = Arc::new(tokio::sync::Notify::new());
        let leave = Arc::new(tokio::sync::Notify::new());
        let task = {
            let (ticket, presence, changed, leave) = (ticket.clone(), presence.clone(), changed.clone(), leave.clone());
            rt.spawn(async move {
                let topic = ticket.topic;
                if let Err(e) = run(gossip, key, ticket, presence, changed, leave, n.clone()).await {
                    n.emit(Event::RoomError(topic, format!("{e:#}")));
                }
            })
        };
        Self { ticket, presence, changed, leave, task }
    }

    /// Muda o que este app anuncia (nome, ao vivo ou não). Vai para a sala na hora.
    pub fn set_presence(&self, presence: Presence) {
        let mut current = self.presence.lock().unwrap();
        if *current != presence {
            *current = presence;
            self.changed.notify_one();
        }
    }

    /// Código de convite com os membros online agora como pontos de entrada.
    pub fn invite(&self, me: NodeId, members: &[Member]) -> String {
        let mut ticket = self.ticket.clone();
        ticket.peers = std::iter::once(me).chain(members.iter().map(|m| m.id)).take(TICKET_PEERS).collect();
        ticket.encode()
    }

    /// Avisa a sala que saiu (para sumir da lista na hora) e encerra.
    pub fn leave(self, rt: &tokio::runtime::Runtime) {
        self.leave.notify_one();
        // Se o aviso não sair em 1 s (sem rede), encerra mesmo assim.
        let task = self.task;
        rt.spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            task.abort();
        });
    }
}

async fn run(
    gossip: Gossip,
    key: SecretKey,
    ticket: Ticket,
    presence: Arc<Mutex<Presence>>,
    changed: Arc<tokio::sync::Notify>,
    leave: Arc<tokio::sync::Notify>,
    n: Notifier,
) -> Result<()> {
    let me = key.public();
    let peers: Vec<NodeId> = ticket.peers.iter().copied().filter(|p| *p != me).collect();
    // Não espera conectar: quem cria a sala fica sozinho até alguém entrar.
    let topic = gossip.subscribe(TopicId::from(ticket.topic), peers)?;
    let (sender, mut receiver) = topic.split();

    let room = ticket.topic;
    let mut members: HashMap<NodeId, (Member, Instant)> = HashMap::new();
    // Hora da última mensagem de cada membro: as mais antigas (fora de ordem) são ignoradas.
    let mut last_sent: HashMap<NodeId, u64> = HashMap::new();
    let publish = |members: &HashMap<NodeId, (Member, Instant)>| {
        let mut list: Vec<Member> = members.values().map(|(m, _)| m.clone()).collect();
        list.sort_by(|a, b| b.sharing.cmp(&a.sharing).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
        n.emit(Event::Members(room, list));
    };
    let announce = || {
        let p = presence.lock().unwrap().clone();
        sign(&key, Message::Presence { name: p.name, sharing: p.sharing })
    };

    let mut tick = tokio::time::interval(HEARTBEAT);
    loop {
        tokio::select! {
            _ = tick.tick() => {
                let _ = sender.broadcast(announce()?).await;
                let before = members.len();
                members.retain(|_, (_, seen)| seen.elapsed() < MEMBER_TIMEOUT);
                if members.len() != before {
                    publish(&members);
                }
            }
            _ = changed.notified() => {
                let _ = sender.broadcast(announce()?).await;
            }
            _ = leave.notified() => {
                let _ = sender.broadcast(sign(&key, Message::Leave)?).await;
                // Mantém a inscrição viva um instante: ao retornar ela é fechada, e o aviso
                // de saída ainda na fila não chegaria a sair.
                tokio::time::sleep(Duration::from_millis(500)).await;
                return Ok(());
            }
            event = receiver.next() => {
                let Some(event) = event else { bail!("{}", tr("disconnected from the room", "desconectado da sala")) };
                match event? {
                    GossipEvent0::Gossip(GossipEvent::Received(msg)) => {
                        let Ok((from, envelope)) = verify(&msg.content) else { continue };
                        if from == me {
                            continue;
                        }
                        let last = last_sent.entry(from).or_default();
                        if envelope.sent_ms < *last {
                            continue; // chegou atrasada: já temos uma mais nova desse membro
                        }
                        *last = envelope.sent_ms;
                        match envelope.msg {
                            Message::Presence { name, sharing } => {
                                let name: String = name.trim().chars().take(MAX_NAME).collect();
                                let member = Member { id: from, name, sharing };
                                let changed = members.get(&from).is_none_or(|(old, _)| old.name != member.name || old.sharing != member.sharing);
                                let new = !members.contains_key(&from);
                                members.insert(from, (member, Instant::now()));
                                if changed {
                                    publish(&members);
                                }
                                // Alguém novo: responde logo com a própria presença, em vez de
                                // ele esperar até o próximo heartbeat para ver quem está na sala.
                                if new {
                                    let _ = sender.broadcast(announce()?).await;
                                }
                            }
                            Message::Leave => {
                                if members.remove(&from).is_some() {
                                    publish(&members);
                                }
                            }
                        }
                    }
                    // Vizinho novo na rede da sala: anuncia na hora.
                    GossipEvent0::Gossip(GossipEvent::NeighborUp(_)) => {
                        let _ = sender.broadcast(announce()?).await;
                    }
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn convite_ida_e_volta() {
        let mut ticket = Ticket::new_room("Sexta dos jogos".into());
        ticket.peers = vec![SecretKey::generate(rand::rngs::OsRng).public()];
        let code = ticket.encode();
        assert!(code.starts_with(TICKET_PREFIX));
        let back = Ticket::decode(&format!("  {code}\n")).unwrap();
        assert_eq!(back.name, ticket.name);
        assert_eq!(back.topic, ticket.topic);
        assert_eq!(back.peers, ticket.peers);
        assert!(Ticket::decode("tela-isso-nao-e-convite").is_err());
        assert!(Ticket::decode("abc").is_err());
    }

    #[test]
    fn mensagem_assinada_nao_pode_ser_forjada() {
        let key = SecretKey::generate(rand::rngs::OsRng);
        let bytes = sign(&key, Message::Presence { name: "Ana".into(), sharing: true }).unwrap();
        let (from, _) = verify(&bytes).unwrap();
        assert_eq!(from, key.public());
        // Outra pessoa trocando o autor: a assinatura não confere.
        let mut signed: Signed = postcard::from_bytes(&bytes).unwrap();
        signed.from = SecretKey::generate(rand::rngs::OsRng).public();
        assert!(verify(&postcard::to_stdvec(&signed).unwrap()).is_err());
    }

    /// Duas instâncias reais (rede de verdade, pelos servidores do n0): uma cria a sala,
    /// a outra entra pelo convite, cada uma vê a outra, e a saída é percebida.
    #[test]
    #[ignore = "precisa de internet"]
    fn dois_membros_se_encontram_pela_sala() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let ctx = eframe::egui::Context::default();
        let notifier = || {
            let (tx, rx) = std::sync::mpsc::channel();
            (Notifier { tx, ctx: ctx.clone() }, rx)
        };
        let (na, rx_a) = notifier();
        let (nb, rx_b) = notifier();
        let net_a = rt.block_on(crate::net::start_network()).unwrap();
        let net_b = rt.block_on(crate::net::start_network()).unwrap();
        let (id_a, id_b) = (net_a.endpoint.node_id(), net_b.endpoint.node_id());

        let ticket = Ticket::new_room("Teste".into());
        let presence_a = Presence { name: "Ana".into(), sharing: true };
        let room_a = RoomHandle::join(&rt, net_a.gossip.clone(), net_a.endpoint.secret_key().clone(), ticket, presence_a, na);
        // O convite que a Ana copiaria, decodificado pelo Bruno.
        let invite = Ticket::decode(&room_a.invite(id_a, &[])).unwrap();
        let presence_b = Presence { name: "Bruno".into(), sharing: false };
        let room_b = RoomHandle::join(&rt, net_b.gossip.clone(), net_b.endpoint.secret_key().clone(), invite, presence_b, nb);

        let wait_for = |rx: &std::sync::mpsc::Receiver<Event>, ok: &dyn Fn(&[Member]) -> bool, secs: u64| -> Vec<Member> {
            let deadline = Instant::now() + Duration::from_secs(secs);
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                match rx.recv_timeout(left) {
                    Ok(Event::Members(_, list)) => {
                        eprintln!("  membros: {:?}", list.iter().map(|m| (m.name.clone(), m.sharing)).collect::<Vec<_>>());
                        if ok(&list) {
                            return list;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => panic!("tempo esgotado esperando os membros da sala"),
                }
            }
        };
        let seen_by_b = wait_for(&rx_b, &|l| l.iter().any(|m| m.id == id_a), 60);
        let ana = seen_by_b.iter().find(|m| m.id == id_a).unwrap();
        assert_eq!(ana.name, "Ana");
        assert!(ana.sharing);
        let seen_by_a = wait_for(&rx_a, &|l| l.iter().any(|m| m.id == id_b), 60);
        let bruno = seen_by_a.iter().find(|m| m.id == id_b).unwrap();
        assert_eq!(bruno.name, "Bruno");
        assert!(!bruno.sharing);

        // Mudança de nome/estado chega na hora (sem esperar o heartbeat).
        room_b.set_presence(Presence { name: "Bruno S".into(), sharing: true });
        wait_for(&rx_a, &|l| l.iter().any(|m| m.id == id_b && m.name == "Bruno S" && m.sharing), 10);

        // Voltar a um estado anterior (mesmo nome, mesmo "ao vivo") também chega:
        // a mensagem repetida não pode ser descartada como duplicada.
        room_b.set_presence(Presence { name: "Bruno S".into(), sharing: false });
        wait_for(&rx_a, &|l| l.iter().any(|m| m.id == id_b && !m.sharing), 10);
        room_b.set_presence(Presence { name: "Bruno S".into(), sharing: true });
        wait_for(&rx_a, &|l| l.iter().any(|m| m.id == id_b && m.sharing), 10);

        // Bruno sai: some da lista da Ana bem antes do tempo limite de 12 s.
        let left_at = Instant::now();
        room_b.leave(&rt);
        wait_for(&rx_a, &|l| !l.iter().any(|m| m.id == id_b), 6);
        println!("saída percebida em {:?}", left_at.elapsed());
        room_a.leave(&rt);
    }
}
