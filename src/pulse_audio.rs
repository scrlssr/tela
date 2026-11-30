//! Linux: áudio por app pela API do PulseAudio. Funciona tanto no PulseAudio
//! quanto no PipeWire (pela camada pipewire-pulse, padrão nas distros atuais).
//!
//! Cada app que toca som é um "sink input". Para cada um permitido, abrimos uma
//! gravação do monitor da saída restrita só a ele (`set_monitor_stream`, o mesmo
//! recurso que o pavucontrol usa nos medidores por app) e misturamos. Nada muda
//! no roteamento de áudio da pessoa.
//!
//! - Tela inteira: todos os apps, menos os filtrados (Discord, TeamSpeak...).
//! - App: só o app compartilhado (pelo PID no X11, ou pelo nome no Wayland).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use libpulse_binding as pulse;
use pulse::callbacks::ListResult;
use pulse::context::{Context, FlagSet as ContextFlags, State as ContextState};
use pulse::def::BufferAttr;
use pulse::mainloop::standard::{IterateResult, Mainloop};
use pulse::operation::State as OpState;
use pulse::proplist::properties;
use pulse::sample::{Format, Spec};
use pulse::stream::{FlagSet as StreamFlags, PeekResult, State as StreamState, Stream};

use crate::audio::{AudioTarget, ProcessEntry};

const RATE: u32 = 48_000;
/// Quanto áudio cada app acumula antes de entrar na mistura (absorve atrasos).
const PRIME: usize = (RATE as usize) * 30 / 1000;
/// Fila máxima por app: acima disso descarta o mais antigo.
const MAX_QUEUE: usize = (RATE as usize) * 200 / 1000;
const RESCAN: Duration = Duration::from_secs(2);

/// Um app tocando som.
#[derive(Clone)]
struct AppStream {
    /// Índice do sink input.
    index: u32,
    /// Saída (sink) onde ele toca.
    sink: u32,
    /// Executável (minúsculo), ex.: "discord", "firefox".
    binary: String,
    pid: Option<u32>,
}

// A ordem importa: o Rust solta os campos na ordem declarada, e a conexão (context)
// precisa ser solta ANTES do loop (mainloop) que ela usa. Ao contrário, o app fecha
// com falha de segmentação.
struct Pulse {
    context: Rc<RefCell<Context>>,
    mainloop: Rc<RefCell<Mainloop>>,
}

impl Drop for Pulse {
    fn drop(&mut self) {
        self.context.borrow_mut().disconnect();
    }
}

impl Pulse {
    fn connect() -> Result<Self> {
        let mainloop = Rc::new(RefCell::new(Mainloop::new().ok_or_else(|| anyhow!("sem mainloop do PulseAudio"))?));
        let context = Rc::new(RefCell::new(
            Context::new(&*mainloop.borrow(), "tela").ok_or_else(|| anyhow!("sem contexto do PulseAudio"))?,
        ));
        context.borrow_mut().connect(None, ContextFlags::NOAUTOSPAWN, None)?;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let IterateResult::Err(e) = mainloop.borrow_mut().iterate(false) {
                bail!("PulseAudio: {e}");
            }
            match context.borrow().get_state() {
                ContextState::Ready => break,
                ContextState::Failed | ContextState::Terminated => bail!("sem servidor de áudio (PulseAudio/PipeWire)"),
                _ => {}
            }
            if Instant::now() > deadline {
                bail!("o servidor de áudio não respondeu");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(Self { context, mainloop })
    }

    /// Roda o loop até a operação terminar.
    fn wait<T: ?Sized>(&self, op: &pulse::operation::Operation<T>) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while op.get_state() == OpState::Running && Instant::now() < deadline {
            if let IterateResult::Err(_) = self.mainloop.borrow_mut().iterate(false) {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn pump(&self) {
        for _ in 0..8 {
            match self.mainloop.borrow_mut().iterate(false) {
                IterateResult::Success(n) if n > 0 => continue,
                _ => break,
            }
        }
    }

    /// Apps tocando som agora.
    fn app_streams(&self) -> Vec<AppStream> {
        let out = Rc::new(RefCell::new(Vec::new()));
        let sink = out.clone();
        let op = self.context.borrow().introspect().get_sink_input_info_list(move |item| {
            if let ListResult::Item(info) = item {
                let binary = info
                    .proplist
                    .get_str(properties::APPLICATION_PROCESS_BINARY)
                    .or_else(|| info.proplist.get_str(properties::APPLICATION_NAME))
                    .unwrap_or_default()
                    .to_lowercase();
                let pid = info.proplist.get_str(properties::APPLICATION_PROCESS_ID).and_then(|p| p.parse().ok());
                sink.borrow_mut().push(AppStream { index: info.index, sink: info.sink, binary, pid });
            }
        });
        self.wait(&op);
        let list = out.borrow().clone();
        list
    }

    /// Nome do monitor de cada saída (sink → "<sink>.monitor").
    fn monitors(&self) -> HashMap<u32, String> {
        let out = Rc::new(RefCell::new(HashMap::new()));
        let sink = out.clone();
        let op = self.context.borrow().introspect().get_sink_info_list(move |item| {
            if let ListResult::Item(info) = item {
                if let Some(name) = &info.monitor_source_name {
                    sink.borrow_mut().insert(info.index, name.to_string());
                }
            }
        });
        self.wait(&op);
        let map = out.borrow().clone();
        map
    }

    /// Grava só o som de um app (o monitor da saída, restrito àquele sink input).
    fn record_app(&self, app: &AppStream, monitor: &str) -> Result<Stream> {
        let spec = Spec { format: Format::F32le, channels: 2, rate: RATE };
        let mut stream = Stream::new(&mut self.context.borrow_mut(), "tela", &spec, None)
            .ok_or_else(|| anyhow!("não foi possível criar a gravação"))?;
        stream.set_monitor_stream(app.index)?;
        let frag = RATE * 8 * 10 / 1000; // 10 ms (8 bytes por frame estéreo f32)
        let attr = BufferAttr { maxlength: u32::MAX, tlength: u32::MAX, prebuf: u32::MAX, minreq: u32::MAX, fragsize: frag };
        stream.connect_record(Some(monitor), Some(&attr), StreamFlags::ADJUST_LATENCY | StreamFlags::DONT_MOVE)?;
        Ok(stream)
    }
}

// ───────────────────────────── processos (/proc) ─────────────────────────────

/// Nome do processo (o que aparece no `ps`), minúsculo.
fn process_name(pid: u32) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{pid}/comm")).ok().map(|s| s.trim().to_lowercase())
}

fn parent_pid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // O nome vem entre parênteses e pode ter espaços: o PPID é o 2º campo depois do ")".
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// `pid` é `ancestor` ou descende dele?
fn descends_from(mut pid: u32, ancestor: u32) -> bool {
    for _ in 0..64 {
        if pid == ancestor {
            return true;
        }
        match parent_pid(pid) {
            Some(p) if p != 0 && p != pid => pid = p,
            _ => return false,
        }
    }
    false
}

/// Algum processo da linhagem de `pid` está no filtro? (ex.: processo filho do Discord)
fn under_filtered(mut pid: u32, filter: &HashSet<String>) -> bool {
    for _ in 0..64 {
        if process_name(pid).is_some_and(|n| filter.contains(&n)) {
            return true;
        }
        match parent_pid(pid) {
            Some(p) if p > 1 && p != pid => pid = p,
            _ => return false,
        }
    }
    false
}

// ───────────────────────────── seleção ─────────────────────────────

fn wanted(apps: &[AppStream], target: &AudioTarget) -> HashSet<u32> {
    let own = std::process::id();
    let apps = apps.iter().filter(|a| a.pid != Some(own));
    // Wayland: o app do som foi escolhido pelo nome.
    if let Some(name) = target.app_name.lock().unwrap().clone() {
        let name = name.to_lowercase();
        return apps.filter(|a| a.binary == name).map(|a| a.index).collect();
    }
    let app_pid = target.app_pid.load(Ordering::Relaxed);
    if app_pid != 0 {
        return apps.filter(|a| a.pid.is_some_and(|p| descends_from(p, app_pid))).map(|a| a.index).collect();
    }
    let filter: HashSet<String> = target.filter.lock().unwrap().iter().cloned().collect();
    apps.filter(|a| !filter.contains(&a.binary) && !a.pid.is_some_and(|p| under_filtered(p, &filter)))
        .map(|a| a.index)
        .collect()
}

/// Há servidor de áudio (PulseAudio ou PipeWire com pipewire-pulse)?
pub fn supported() -> bool {
    Pulse::connect().is_ok()
}

/// Programas para o filtro: os que tocam som agora e os que têm janela.
pub fn list_processes(window_pids: &HashSet<u32>) -> Vec<ProcessEntry> {
    let audio: HashSet<String> = Pulse::connect()
        .map(|p| p.app_streams().into_iter().map(|a| a.binary).filter(|b| !b.is_empty()).collect())
        .unwrap_or_default();
    let own = process_name(std::process::id());
    let windows: HashSet<String> = window_pids.iter().filter_map(|&p| process_name(p)).collect();
    let mut names: Vec<String> = audio.union(&windows).cloned().collect();
    names.retain(|n| Some(n) != own.as_ref());
    names.sort();
    names.into_iter().map(|name| ProcessEntry { audio: audio.contains(&name), name }).collect()
}

/// Apps tocando som agora (para escolher o som do app no Wayland).
pub fn audio_apps() -> Vec<String> {
    let mut names: Vec<String> = Pulse::connect()
        .map(|p| p.app_streams().into_iter().map(|a| a.binary).filter(|b| !b.is_empty() && b != "tela").collect())
        .unwrap_or_default();
    names.sort();
    names.dedup();
    names
}

// ───────────────────────────── captura e mistura ─────────────────────────────

struct Capture {
    stream: Stream,
    queue: VecDeque<[f32; 2]>,
    primed: bool,
}

impl Capture {
    fn drain(&mut self) -> bool {
        match self.stream.get_state() {
            StreamState::Failed | StreamState::Terminated => return false,
            StreamState::Ready => {}
            _ => return true, // ainda conectando
        }
        while self.stream.readable_size().is_some_and(|n| n > 0) {
            match self.stream.peek() {
                Ok(PeekResult::Data(bytes)) => {
                    self.queue.extend(bytes.chunks_exact(8).map(|f| {
                        let l = f32::from_le_bytes([f[0], f[1], f[2], f[3]]);
                        let r = f32::from_le_bytes([f[4], f[5], f[6], f[7]]);
                        [l, r]
                    }));
                    let _ = self.stream.discard();
                }
                Ok(PeekResult::Hole(_)) => {
                    let _ = self.stream.discard();
                }
                Ok(PeekResult::Empty) => break,
                Err(_) => return false,
            }
        }
        if self.queue.len() > MAX_QUEUE {
            let excess = self.queue.len() - PRIME;
            self.queue.drain(..excess);
        }
        true
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.stream.disconnect();
    }
}

/// Captura e mistura até `running` virar false, mandando blocos estéreo a 48 kHz.
pub fn run(target: AudioTarget, running: Arc<AtomicBool>, out: mpsc::SyncSender<Vec<[f32; 2]>>) {
    let Ok(pulse) = Pulse::connect() else { return };
    let mut captures: HashMap<u32, Capture> = HashMap::new();
    let mut failed: HashSet<u32> = HashSet::new();
    let mut last_scan = Instant::now() - RESCAN;
    let mut last_key = (0u32, None::<String>, Vec::<String>::new());
    let start = Instant::now();
    let mut emitted: u64 = 0;
    let mut mix: Vec<[f32; 2]> = Vec::new();

    while running.load(Ordering::Relaxed) {
        pulse.pump();

        // Rever quem capturar: periodicamente, ou na hora se o alvo mudou.
        let key = (
            target.app_pid.load(Ordering::Relaxed),
            target.app_name.lock().unwrap().clone(),
            target.filter.lock().unwrap().clone(),
        );
        if last_scan.elapsed() >= RESCAN || key != last_key {
            if key != last_key {
                failed.clear();
            }
            last_scan = Instant::now();
            last_key = key;
            let apps = pulse.app_streams();
            let monitors = pulse.monitors();
            let want = wanted(&apps, &target);
            captures.retain(|index, _| want.contains(index));
            for app in apps.iter().filter(|a| want.contains(&a.index)) {
                if captures.contains_key(&app.index) || failed.contains(&app.index) {
                    continue;
                }
                let Some(monitor) = monitors.get(&app.sink) else { continue };
                match pulse.record_app(app, monitor) {
                    Ok(stream) => {
                        captures.insert(app.index, Capture { stream, queue: VecDeque::new(), primed: false });
                    }
                    Err(_) => {
                        failed.insert(app.index);
                    }
                }
            }
        }

        captures.retain(|_, c| c.drain());

        // Quantos frames já deviam ter saído, pelo relógio.
        let due = (start.elapsed().as_secs_f64() * RATE as f64) as u64 - emitted;
        let due = due.min(MAX_QUEUE as u64) as usize;
        if due >= 480 {
            mix.clear();
            mix.resize(due, [0.0, 0.0]);
            for c in captures.values_mut() {
                if !c.primed {
                    if c.queue.len() < PRIME {
                        continue;
                    }
                    c.primed = true;
                }
                let take = due.min(c.queue.len());
                for (m, s) in mix.iter_mut().zip(c.queue.drain(..take)) {
                    m[0] += s[0];
                    m[1] += s[1];
                }
                if c.queue.is_empty() {
                    c.primed = false;
                }
            }
            for m in mix.iter_mut() {
                m[0] = m[0].clamp(-1.0, 1.0);
                m[1] = m[1].clamp(-1.0, 1.0);
            }
            emitted += due as u64;
            let _ = out.try_send(std::mem::take(&mut mix));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}
