//! Diagnóstico do encoder: `tela.exe --diag-encoder`.
//!
//! Codifica imagens sintéticas em 1080p60 por algumas fases e mede a memória do processo
//! em cada uma, para descobrir se o vazamento vem de mudar o bitrate, de forçar keyframes
//! ou de simplesmente codificar. O resultado vai para um .txt na Área de Trabalho.

use crate::encoder::{VideoEncoder, Yuv};
use std::fmt::Write as _;
use std::time::{Duration, Instant};

const W: u32 = 1920;
const H: u32 = 1080;
const FPS: u32 = 60;
const PHASE: Duration = Duration::from_secs(30);

/// Memória privada (commit) do processo, em MB.
fn private_mb() -> f64 {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
        use windows::Win32::System::Threading::GetCurrentProcess;
        let mut c = PROCESS_MEMORY_COUNTERS_EX::default();
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        if GetProcessMemoryInfo(GetCurrentProcess(), &mut c as *mut _ as *mut PROCESS_MEMORY_COUNTERS, size).is_ok() {
            return c.PrivateUsage as f64 / (1024.0 * 1024.0);
        }
    }
    0.0
}

/// Imagem que muda a cada frame (o encoder tem trabalho de verdade, como numa tela com movimento).
fn frame(i: u32) -> Yuv {
    let (w, h) = (W as usize, H as usize);
    let mut y = vec![0u8; w * h];
    for (row, line) in y.chunks_exact_mut(w).enumerate() {
        for (col, p) in line.iter_mut().enumerate() {
            *p = ((col + row / 2 + i as usize * 7) & 0xFF) as u8 ^ (((row + i as usize * 3) / 40) as u8 * 37);
        }
    }
    let u = vec![(128 + (i % 64)) as u8; w * h / 4];
    let v = vec![(128 - (i % 64)) as u8; w * h / 4];
    Yuv { w: W, h: H, y, u, v }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Constant,
    BitrateChanges,
    Keyframes,
}

struct Phase {
    name: &'static str,
    gpu: bool,
    mode: Mode,
}

pub fn run() {
    let mut report = String::new();
    let _ = writeln!(report, "=== Diagnostico do encoder do tela ===");
    let _ = writeln!(report, "{}x{} a {} fps, {} s por fase\n", W, H, FPS, PHASE.as_secs());
    // Imagens pré-geradas (gerar 1080p a cada frame seria mais lento que o encoder).
    let frames: Vec<Yuv> = (0..120).map(frame).collect();

    let phases = [
        Phase { name: "GPU, bitrate fixo", gpu: true, mode: Mode::Constant },
        Phase { name: "GPU, bitrate mudando a cada 500 ms", gpu: true, mode: Mode::BitrateChanges },
        Phase { name: "GPU, keyframe forcado a cada 500 ms", gpu: true, mode: Mode::Keyframes },
        Phase { name: "GPU, bitrate fixo de novo", gpu: true, mode: Mode::Constant },
        Phase { name: "CPU (OpenH264), bitrate mudando a cada 500 ms", gpu: false, mode: Mode::BitrateChanges },
    ];
    let base_bps = 8_000_000u32;
    let mut encoder: Option<(bool, VideoEncoder)> = None;

    for phase in &phases {
        if encoder.as_ref().map(|(g, _)| *g) != Some(phase.gpu) {
            drop(encoder.take());
            match VideoEncoder::new(W, H, FPS, base_bps, phase.gpu) {
                Ok((e, gpu_error)) => {
                    let _ = writeln!(report, "Encoder: {}{}", e.name(), gpu_error.map(|g| format!(" (GPU indisponivel: {g})")).unwrap_or_default());
                    encoder = Some((phase.gpu, e));
                }
                Err(e) => {
                    let _ = writeln!(report, "Falha ao criar o encoder: {e:#}");
                    continue;
                }
            }
        }
        let enc = &mut encoder.as_mut().unwrap().1;
        let start_mb = private_mb();
        let start = Instant::now();
        let t0 = Instant::now();
        let (mut n, mut calls, mut errors, mut bytes) = (0u32, 0u32, 0u32, 0u64);
        let mut last_change = Instant::now();
        let mut samples = Vec::new();
        let mut last_sample = Instant::now();
        while start.elapsed() < PHASE {
            let frame_start = Instant::now();
            let mut key = n == 0;
            if last_change.elapsed() >= Duration::from_millis(500) {
                last_change = Instant::now();
                match phase.mode {
                    Mode::BitrateChanges => {
                        // Como o controle automático: sobe 5% por vez, e de vez em quando corta 25%.
                        let step = calls % 16;
                        let bps = if step == 15 { base_bps * 3 / 4 } else { (base_bps as f64 * 0.75 * 1.05f64.powi(step as i32)) as u32 };
                        enc.set_bitrate(bps);
                        calls += 1;
                    }
                    Mode::Keyframes => {
                        key = true;
                        calls += 1;
                    }
                    Mode::Constant => {}
                }
            }
            match enc.encode(&frames[(n % frames.len() as u32) as usize], t0.elapsed().as_millis() as u64, key) {
                Ok(Some(p)) => bytes += p.data.len() as u64,
                Ok(None) => {}
                Err(_) => errors += 1,
            }
            n += 1;
            if last_sample.elapsed() >= Duration::from_secs(5) {
                last_sample = Instant::now();
                samples.push(format!("{:.0}", private_mb()));
            }
            if let Some(rest) = (Duration::from_secs(1) / FPS).checked_sub(frame_start.elapsed()) {
                std::thread::sleep(rest);
            }
        }
        let end_mb = private_mb();
        let secs = start.elapsed().as_secs_f64();
        let _ = writeln!(report, "\n[{}]", phase.name);
        let _ = writeln!(report, "  frames: {} ({:.0} fps), {:.1} Mbps, erros: {}, mudancas: {}", n, n as f64 / secs, bytes as f64 * 8.0 / secs / 1e6, errors, calls);
        let _ = writeln!(report, "  memoria: {:.0} -> {:.0} MB ({:+.0} MB)  amostras: {}", start_mb, end_mb, end_mb - start_mb, samples.join(" "));
        if calls > 0 {
            let _ = writeln!(report, "  por mudanca: {:+.2} MB", (end_mb - start_mb) / calls as f64);
        }
    }
    drop(encoder);
    let _ = writeln!(report, "\nMemoria final (encoder fechado): {:.0} MB", private_mb());

    let desktop = std::env::var("USERPROFILE").map(|p| std::path::PathBuf::from(p).join("Desktop")).unwrap_or_default();
    let path = desktop.join("tela-encoder-diag.txt");
    // BOM: o Bloco de Notas abre como UTF-8 (nomes como "Intel® Quick Sync").
    let _ = std::fs::write(&path, format!("\u{feff}{report}"));
    #[cfg(windows)]
    let _ = std::process::Command::new("notepad").arg(&path).spawn();
}
