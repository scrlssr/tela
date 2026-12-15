# Diagnostico de memoria do tela.
# Uso: abra o tela, comece a transmitir e rode este script (ou o tela-debug.bat).
# Ele anota a memoria do tela a cada 5 segundos e, no fim, gera um relatorio e um .zip.
# Para encerrar antes do tempo: Ctrl+C (o relatorio e gerado mesmo assim).
param(
    [int]$Minutos = 15,
    [int]$Intervalo = 5
)

$ErrorActionPreference = 'Continue'
$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$dir = Join-Path ([Environment]::GetFolderPath('Desktop')) "tela-debug-$stamp"
New-Item -ItemType Directory -Force -Path $dir | Out-Null
$csv = Join-Path $dir 'amostras.csv'
$report = Join-Path $dir 'relatorio.txt'

function Write-Report([string]$text) {
    Add-Content -Path $report -Value $text -Encoding UTF8
    Write-Host $text
}

function Find-Tela {
    Get-Process -Name tela -ErrorAction SilentlyContinue | Sort-Object WorkingSet64 -Descending | Select-Object -First 1
}

# Memoria da GPU usada pelo processo (dedicada = VRAM, compartilhada = RAM usada pela GPU).
# Usa WMI porque os nomes dos contadores de desempenho mudam com o idioma do Windows.
function Get-GpuMemory([int]$procId) {
    $dedicated = 0; $shared = 0
    try {
        $rows = Get-CimInstance Win32_PerfFormattedData_GPUPerformanceCounters_GPUProcessMemory -ErrorAction Stop |
            Where-Object { $_.Name -like "pid_$($procId)_*" }
        foreach ($r in $rows) { $dedicated += [double]$r.DedicatedUsage; $shared += [double]$r.SharedUsage }
    } catch {}
    [pscustomobject]@{ Dedicated = $dedicated / 1MB; Shared = $shared / 1MB }
}

# ---------------- informacoes do sistema ----------------
Write-Report "=== Diagnostico do tela - $(Get-Date) ==="
$os = Get-CimInstance Win32_OperatingSystem
$cpu = Get-CimInstance Win32_Processor | Select-Object -First 1
Write-Report "Windows: $($os.Caption) $($os.Version) (build $($os.BuildNumber))"
Write-Report "CPU: $($cpu.Name)"
Write-Report ("RAM: {0:N1} GB" -f ($os.TotalVisibleMemorySize / 1MB))
foreach ($g in Get-CimInstance Win32_VideoController) {
    Write-Report "GPU: $($g.Name) | driver $($g.DriverVersion) ($($g.DriverDate)) | $($g.CurrentHorizontalResolution)x$($g.CurrentVerticalResolution) $($g.CurrentRefreshRate) Hz"
}
$monitors = (Get-CimInstance -Namespace root\wmi -ClassName WmiMonitorBasicDisplayParams -ErrorAction SilentlyContinue | Measure-Object).Count
Write-Report "Monitores: $monitors"

$p = Find-Tela
while (-not $p) {
    Write-Host "Abra o tela e comece a transmitir... (procurando o processo)"
    Start-Sleep 3
    $p = Find-Tela
}
$exe = $p.Path
if ($exe) {
    $info = (Get-Item $exe).VersionInfo
    Write-Report "tela.exe: $exe | versao $($info.FileVersion) | $((Get-Item $exe).Length) bytes | modificado $((Get-Item $exe).LastWriteTime)"
}
Write-Report ""
Write-Report "Coletando por ate $Minutos minutos (a cada $Intervalo s). Ctrl+C encerra antes."
Write-Report "Deixe a transmissao rodando como sempre (pode minimizar o tela, jogar, etc.)."
Write-Report ""

# ---------------- coleta ----------------
'hora,segundos,ram_privada_mb,ram_em_uso_mb,gpu_dedicada_mb,gpu_compartilhada_mb,handles,threads,cpu_s,janela_minimizada' |
    Set-Content -Path $csv -Encoding UTF8
$samples = New-Object System.Collections.Generic.List[object]
$start = Get-Date
$telaPid = $p.Id

Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class TelaDbg { [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h); }
"@

try {
    while (((Get-Date) - $start).TotalMinutes -lt $Minutos) {
        $p = Get-Process -Id $telaPid -ErrorAction SilentlyContinue
        if (-not $p) { Write-Report "O tela fechou (ou travou) as $(Get-Date -Format HH:mm:ss)."; break }
        $gpu = Get-GpuMemory $telaPid
        $min = if ($p.MainWindowHandle -ne 0) { [TelaDbg]::IsIconic($p.MainWindowHandle) } else { $true }
        $s = [pscustomobject]@{
            Time      = Get-Date -Format 'HH:mm:ss'
            Secs      = [int]((Get-Date) - $start).TotalSeconds
            Private   = $p.PrivateMemorySize64 / 1MB
            Working   = $p.WorkingSet64 / 1MB
            GpuDed    = $gpu.Dedicated
            GpuShared = $gpu.Shared
            Handles   = $p.HandleCount
            Threads   = $p.Threads.Count
            Cpu       = $p.TotalProcessorTime.TotalSeconds
            Minimized = $min
        }
        $samples.Add($s)
        # Ponto decimal fixo: com o Windows em portugues a virgula decimal embaralhava as colunas.
        [string]::Format([Globalization.CultureInfo]::InvariantCulture, '{0},{1},{2:F1},{3:F1},{4:F1},{5:F1},{6},{7},{8:F1},{9}', $s.Time, $s.Secs, $s.Private, $s.Working, $s.GpuDed, $s.GpuShared, $s.Handles, $s.Threads, $s.Cpu, $s.Minimized) |
            Add-Content -Path $csv -Encoding UTF8
        Write-Host ('{0}  RAM {1,7:F0} MB | GPU dedicada {2,6:F0} MB | GPU compart. {3,6:F0} MB | handles {4,6} | threads {5,4} | minimizado {6}' -f $s.Time, $s.Private, $s.GpuDed, $s.GpuShared, $s.Handles, $s.Threads, $s.Minimized)
        Start-Sleep $Intervalo
    }
}
finally {
    # ---------------- relatorio ----------------
    Write-Report ""
    Write-Report "=== Resultado ==="
    if ($samples.Count -ge 4) {
        # Ignora o primeiro minuto (inicializacao do encoder, buffers etc.).
        $all = $samples.ToArray()
        $used = @($all | Where-Object { $_.Secs -ge 60 })
        if ($used.Count -lt 4) { $used = $all }
        # Media do primeiro quarto contra a do ultimo quarto: a memoria oscila um pouco
        # o tempo todo, e comparar duas amostras soltas daria falso alarme.
        $q = [math]::Max([int]($used.Count / 4), 1)
        $head = $used[0..($q - 1)]
        $tail = $used[($used.Count - $q)..($used.Count - 1)]
        $avg = { param($rows, $k) ($rows | Measure-Object -Property $k -Average).Average }
        $base = [pscustomobject]@{ Secs = (& $avg $head 'Secs') }
        $last = [pscustomobject]@{ Secs = (& $avg $tail 'Secs') }
        foreach ($k in 'Private', 'Working', 'GpuDed', 'GpuShared', 'Handles', 'Threads') {
            $base | Add-Member $k (& $avg $head $k)
            $last | Add-Member $k (& $avg $tail $k)
        }
        $mins = [math]::Max(($last.Secs - $base.Secs) / 60.0, 0.1)
        $rate = @{}
        $grew = @{}
        foreach ($k in 'Private', 'Working', 'GpuDed', 'GpuShared', 'Handles', 'Threads') {
            $rate[$k] = ($last.$k - $base.$k) / $mins
            $grew[$k] = $last.$k - $base.$k
        }
        Write-Report ("Duracao analisada: {0:F1} min" -f $mins)
        Write-Report ("RAM privada:        {0,8:F0} -> {1,8:F0} MB  ({2:+0.0;-0.0} MB/min)" -f $base.Private, $last.Private, $rate.Private)
        Write-Report ("GPU dedicada:       {0,8:F0} -> {1,8:F0} MB  ({2:+0.0;-0.0} MB/min)" -f $base.GpuDed, $last.GpuDed, $rate.GpuDed)
        Write-Report ("GPU compartilhada:  {0,8:F0} -> {1,8:F0} MB  ({2:+0.0;-0.0} MB/min)" -f $base.GpuShared, $last.GpuShared, $rate.GpuShared)
        Write-Report ("Handles:            {0,8:F0} -> {1,8:F0}     ({2:+0.0;-0.0} /min)" -f $base.Handles, $last.Handles, $rate.Handles)
        Write-Report ("Threads:            {0,8:F0} -> {1,8:F0}     ({2:+0.0;-0.0} /min)" -f $base.Threads, $last.Threads, $rate.Threads)
        $minimizedPct = 100.0 * ($samples | Where-Object { $_.Minimized }).Count / $samples.Count
        Write-Report ("Tempo com a janela minimizada: {0:F0}%" -f $minimizedPct)
        Write-Report ""
        $leak = $false
        if ($rate.Private -gt 5 -and $grew.Private -gt 50)     { $leak = $true; Write-Report "-> A RAM do processo cresce (heap do app ou do driver de video)." }
        if ($rate.GpuShared -gt 5 -and $grew.GpuShared -gt 50) { $leak = $true; Write-Report "-> A memoria compartilhada da GPU cresce (texturas/superficies de captura ou do encoder nao liberadas)." }
        if ($rate.GpuDed -gt 5 -and $grew.GpuDed -gt 50)       { $leak = $true; Write-Report "-> A VRAM cresce (texturas na GPU nao liberadas)." }
        if ($rate.Handles -gt 20 -and $grew.Handles -gt 200)   { $leak = $true; Write-Report "-> Os handles crescem (objetos do Windows nao fechados)." }
        if ($rate.Threads -gt 1 -and $grew.Threads -gt 10)     { $leak = $true; Write-Report "-> As threads crescem (threads criadas e nunca encerradas)." }
        if (-not $leak) { Write-Report "-> Nenhum crescimento relevante neste periodo." }
    } else {
        Write-Report "Poucas amostras para analisar (deixe rodar alguns minutos)."
    }

    # Programas que se injetaram no tela (overlays, gravadores, antivirus) podem causar vazamento.
    Write-Report ""
    Write-Report "=== DLLs de terceiros carregadas no tela ==="
    $p = Get-Process -Id $telaPid -ErrorAction SilentlyContinue
    if ($p) {
        try {
            $win = $env:windir.ToLower()
            $p.Modules | Where-Object { $_.FileName -and -not $_.FileName.ToLower().StartsWith($win) } |
                ForEach-Object { "{0}  [{1}]" -f $_.FileName, $_.FileVersionInfo.CompanyName } |
                Sort-Object -Unique | ForEach-Object { Write-Report $_ }
        } catch { Write-Report "Nao foi possivel listar: $_" }
    }

    # Programas conhecidos por injetar overlays rodando agora.
    Write-Report ""
    Write-Report "=== Overlays/gravadores rodando ==="
    $known = 'Discord', 'MSIAfterburner', 'RTSS', 'EncoderServer', 'RTSSHooksLoader64', 'NVIDIA Overlay', 'nvcontainer', 'NVIDIA Share', 'obs64', 'Overwolf', 'Medal', 'GameBar', 'XboxGameBar', 'steam', 'FPSMonitor', 'Bandicam'
    Get-Process | Where-Object { $known -contains $_.ProcessName } | Select-Object -ExpandProperty ProcessName -Unique |
        ForEach-Object { Write-Report $_ }

    $zip = "$dir.zip"
    Compress-Archive -Path "$dir\*" -DestinationPath $zip -Force
    Write-Host ""
    Write-Host "Pronto! Envie este arquivo: $zip" -ForegroundColor Green
    Write-Host "Envie tambem um print do painel de estatisticas do tela (botao de estatisticas na aba Transmitir)."
}
