//! Áudio por programa (Windows 10 2004+ / Windows 11): captura o som de processos
//! específicos em vez da mistura inteira do PC.
//!
//! - Tela inteira: captura cada programa que está tocando som, MENOS os filtrados
//!   (Discord, TeamSpeak...), e mistura. Assim quem assiste não ouve a própria voz.
//! - App específico: captura só o processo daquele app (e os filhos dele).
//!
//! O Windows só deixa EXCLUIR um programa por captura; por isso, para filtrar
//! vários, capturamos cada programa permitido separadamente e misturamos.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use windows::core::{implement, Interface, Ref};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, BLOB, CLSCTX_ALL, COINIT_MULTITHREADED};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Variant::VT_BLOB;

/// Taxa e formato que pedimos ao Windows (ele converte sozinho).
const RATE: u32 = 48_000;
/// Quanto áudio cada programa acumula antes de entrar na mistura (absorve atrasos).
const PRIME: usize = (RATE as usize) * 30 / 1000; // 30 ms
/// Fila máxima por programa: acima disso descarta o mais antigo (evita atraso crescente).
const MAX_QUEUE: usize = (RATE as usize) * 200 / 1000; // 200 ms
const RESCAN: Duration = Duration::from_secs(2);

/// Programas de chat de voz filtrados por padrão (nome do executável, minúsculo).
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

/// O que capturar agora. Lido a cada volta, então pode mudar ao vivo.
pub struct AudioTarget {
    /// PID do app compartilhado (0 = tela inteira).
    pub app_pid: Arc<AtomicU32>,
    /// Executáveis filtrados no modo tela inteira (minúsculos).
    pub filter: Arc<Mutex<Vec<String>>>,
}

// ───────────────────────────── filtro salvo ─────────────────────────────

fn filter_file() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("APPDATA")?;
    Some(std::path::Path::new(&base).join("tela").join("audio_filter.txt"))
}

/// Filtro salvo; na primeira vez, os apps de chat de voz conhecidos.
pub fn load_filter() -> Vec<String> {
    match filter_file().and_then(|p| std::fs::read_to_string(p).ok()) {
        Some(text) => text.lines().map(|l| l.trim().to_lowercase()).filter(|l| !l.is_empty()).collect(),
        None => DEFAULT_FILTER.iter().map(|s| s.to_string()).collect(),
    }
}

pub fn save_filter(names: &[String]) {
    if let Some(path) = filter_file() {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, names.join("\n"));
    }
}

// ───────────────────────────── processos ─────────────────────────────

struct Proc {
    name: String,
    parent: u32,
}

/// Todos os processos: pid → (nome do executável em minúsculas, pid do pai).
fn snapshot() -> HashMap<u32, Proc> {
    let mut map = HashMap::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return map };
        let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut ok = Process32FirstW(snap, &mut entry).is_ok();
        while ok {
            let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]).to_lowercase();
            map.insert(entry.th32ProcessID, Proc { name, parent: entry.th32ParentProcessID });
            ok = Process32NextW(snap, &mut entry).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    map
}

/// PIDs com sessão de áudio na saída padrão (programas que tocam ou podem tocar som).
fn audio_session_pids() -> Vec<u32> {
    unsafe {
        let run = || -> Result<Vec<u32>> {
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let manager: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None)?;
            let sessions = manager.GetSessionEnumerator()?;
            let mut pids = Vec::new();
            for i in 0..sessions.GetCount()? {
                let control = sessions.GetSession(i)?;
                if let Ok(c2) = control.cast::<IAudioSessionControl2>() {
                    if let Ok(pid) = c2.GetProcessId() {
                        if pid != 0 {
                            pids.push(pid);
                        }
                    }
                }
            }
            Ok(pids)
        };
        run().unwrap_or_default()
    }
}

/// Um programa na lista do filtro.
pub struct ProcessEntry {
    pub name: String,
    /// Tem sessão de áudio agora (provável fonte de som).
    pub audio: bool,
}

/// Programas para mostrar no filtro: os que têm áudio e os que têm janela,
/// sem repetir e sem processos do sistema. Chame numa thread com COM (MTA).
pub fn list_processes(window_pids: &HashSet<u32>) -> Vec<ProcessEntry> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let procs = snapshot();
    let audio: HashSet<String> = audio_session_pids().iter().filter_map(|p| procs.get(p)).map(|p| p.name.clone()).collect();
    let windows: HashSet<String> = window_pids.iter().filter_map(|p| procs.get(p)).map(|p| p.name.clone()).collect();
    let own = std::env::current_exe().ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()));
    let mut names: Vec<String> = audio.union(&windows).cloned().collect();
    names.retain(|n| Some(n) != own.as_ref() && !matches!(n.as_str(), "explorer.exe" | "audiodg.exe" | "svchost.exe"));
    names.sort();
    names.into_iter().map(|name| ProcessEntry { audio: audio.contains(&name), name }).collect()
}

// ───────────────────────────── captura de um processo ─────────────────────────────

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(Mutex<Option<mpsc::Sender<()>>>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _op: Ref<'_, IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        if let Some(tx) = self.0.lock().unwrap().take() {
            let _ = tx.send(());
        }
        Ok(())
    }
}

/// Captura do som de um processo (e dos filhos dele).
struct ProcessCapture {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    queue: VecDeque<[f32; 2]>,
    primed: bool,
}

impl ProcessCapture {
    fn open(pid: u32) -> Result<Self> {
        unsafe {
            let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
                ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
                Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                    ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                        TargetProcessId: pid,
                        ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                    },
                },
            };
            // ManuallyDrop: o PROPVARIANT do windows-rs libera o conteúdo ao sair de escopo
            // (PropVariantClear), e o blob aqui aponta para a pilha, não para memória do COM.
            // Sem isso, o Windows tentaria liberar a pilha e corromperia o heap.
            let prop = std::mem::ManuallyDrop::new(PROPVARIANT {
                Anonymous: PROPVARIANT_0 {
                    Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                        vt: VT_BLOB,
                        wReserved1: 0,
                        wReserved2: 0,
                        wReserved3: 0,
                        Anonymous: PROPVARIANT_0_0_0 {
                            blob: BLOB {
                                cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                                pBlobData: (&mut params as *mut AUDIOCLIENT_ACTIVATION_PARAMS).cast(),
                            },
                        },
                    }),
                },
            });
            let (tx, rx) = mpsc::channel();
            let handler: IActivateAudioInterfaceCompletionHandler = Activated(Mutex::new(Some(tx))).into();
            let op = ActivateAudioInterfaceAsync(
                VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                &IAudioClient::IID,
                Some(&*prop),
                &handler,
            )?;
            rx.recv_timeout(Duration::from_secs(3)).map_err(|_| anyhow!("ativação de áudio demorou demais"))?;
            let mut hr = windows::core::HRESULT(0);
            let mut unknown = None;
            op.GetActivateResult(&mut hr, &mut unknown)?;
            hr.ok()?;
            let client: IAudioClient = unknown.context("sem IAudioClient")?.cast()?;

            // 16 bits, 48 kHz, estéreo: o Windows converte do formato do app.
            let format = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: 2,
                nSamplesPerSec: RATE,
                nAvgBytesPerSec: RATE * 4,
                nBlockAlign: 4,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                2_000_000, // 200 ms de buffer
                0,
                &format,
                None,
            )?;
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok(Self { client, capture, queue: VecDeque::new(), primed: false })
        }
    }

    /// Lê tudo o que chegou desde a última vez para a fila.
    fn drain(&mut self) -> Result<()> {
        unsafe {
            while self.capture.GetNextPacketSize()? > 0 {
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
                if silent || data.is_null() {
                    self.queue.extend(std::iter::repeat([0.0, 0.0]).take(frames as usize));
                } else {
                    let samples = std::slice::from_raw_parts(data as *const i16, frames as usize * 2);
                    self.queue.extend(samples.chunks_exact(2).map(|s| [s[0] as f32 / 32768.0, s[1] as f32 / 32768.0]));
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
        if self.queue.len() > MAX_QUEUE {
            let excess = self.queue.len() - PRIME;
            self.queue.drain(..excess);
        }
        Ok(())
    }
}

impl Drop for ProcessCapture {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

// ───────────────────────────── seleção e mistura ─────────────────────────────

/// Quais PIDs capturar agora.
fn wanted_pids(target: &AudioTarget, own_pid: u32) -> HashSet<u32> {
    let app = target.app_pid.load(Ordering::Relaxed);
    if app != 0 {
        return HashSet::from([app]);
    }
    let filter: HashSet<String> = target.filter.lock().unwrap().iter().cloned().collect();
    let procs = snapshot();
    let filtered = |pid: u32| procs.get(&pid).is_some_and(|p| filter.contains(&p.name));
    // Algum ancestral é filtrado? (ex.: processo filho do Discord que toca o áudio dele)
    let under_filtered = |mut pid: u32| {
        for _ in 0..32 {
            if filtered(pid) {
                return true;
            }
            match procs.get(&pid) {
                Some(p) if p.parent != 0 && p.parent != pid => pid = p.parent,
                _ => return false,
            }
        }
        false
    };
    let is_ancestor = |anc: u32, mut pid: u32| {
        for _ in 0..32 {
            match procs.get(&pid) {
                Some(p) if p.parent == anc => return true,
                Some(p) if p.parent != 0 && p.parent != pid => pid = p.parent,
                _ => return false,
            }
        }
        false
    };
    // Processos com algum descendente filtrado não podem ser capturados "em árvore":
    // capturar o pai levaria junto o Discord que ele abriu.
    let filtered_pids: Vec<u32> = procs.keys().copied().filter(|&p| filtered(p)).collect();
    let has_filtered_child = |pid: u32| filtered_pids.iter().any(|&f| is_ancestor(pid, f));

    let mut candidates: Vec<u32> = audio_session_pids()
        .into_iter()
        .filter(|&p| p != own_pid && procs.contains_key(&p) && !under_filtered(p) && !has_filtered_child(p))
        .collect();
    candidates.sort();
    candidates.dedup();
    // Se um já é ancestral de outro, a captura em árvore do ancestral cobre os dois.
    let all = candidates.clone();
    candidates.retain(|&p| !all.iter().any(|&other| other != p && is_ancestor(other, p)));
    candidates.into_iter().collect()
}

/// Testa se o Windows tem captura por processo (Windows 10 2004+).
pub fn supported() -> bool {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    ProcessCapture::open(std::process::id()).is_ok()
}

/// Captura e mistura até `running` virar false, mandando blocos estéreo a 48 kHz.
pub fn run(target: AudioTarget, running: Arc<AtomicBool>, out: mpsc::SyncSender<Vec<[f32; 2]>>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let own_pid = std::process::id();
    let mut captures: HashMap<u32, ProcessCapture> = HashMap::new();
    let mut failed: HashSet<u32> = HashSet::new();
    let mut last_scan = Instant::now() - RESCAN;
    let mut last_app = u32::MAX;
    let mut last_filter: Vec<String> = Vec::new();
    let start = Instant::now();
    let mut emitted: u64 = 0;
    let mut mix: Vec<[f32; 2]> = Vec::new();

    while running.load(Ordering::Relaxed) {
        // Rever quem capturar: periodicamente, ou na hora se o alvo mudou.
        let app = target.app_pid.load(Ordering::Relaxed);
        let filter = target.filter.lock().unwrap().clone();
        if last_scan.elapsed() >= RESCAN || app != last_app || filter != last_filter {
            if app != last_app || filter != last_filter {
                failed.clear();
            }
            last_scan = Instant::now();
            last_app = app;
            last_filter = filter;
            let wanted = wanted_pids(&target, own_pid);
            captures.retain(|pid, _| wanted.contains(pid));
            for pid in wanted {
                if !captures.contains_key(&pid) && !failed.contains(&pid) {
                    match ProcessCapture::open(pid) {
                        Ok(c) => {
                            captures.insert(pid, c);
                        }
                        Err(_) => {
                            failed.insert(pid);
                        }
                    }
                }
            }
        }

        // Ler o que cada programa tocou.
        captures.retain(|_, c| c.drain().is_ok());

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
                    c.primed = false; // esvaziou: acumula de novo antes de voltar
                }
            }
            for m in mix.iter_mut() {
                m[0] = m[0].clamp(-1.0, 1.0);
                m[1] = m[1].clamp(-1.0, 1.0);
            }
            emitted += due as u64;
            if out.try_send(std::mem::take(&mut mix)).is_err() {
                // o encoder está atrasado: perde este bloco em vez de acumular atraso
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}
