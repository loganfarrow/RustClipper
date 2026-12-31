# With -Background, sample only the running RustClipper for one minute.
# -Solo shows the same moving 4K scene with only RustClipper recording.
# The default comparison also needs NVIDIA Instant Replay on and runs for 40 seconds.
# No shortcuts are sent. No clips are saved. Only aggregate counters go into the CSV.
[CmdletBinding()]
param([switch]$Background, [switch]$Solo)
if ($Background -and $Solo) {throw 'Choose either -Background or -Solo.'}
$ErrorActionPreference = 'Stop'

$recorder = @(Get-Process -Name RustClipper -ErrorAction SilentlyContinue)
if ($recorder.Count -ne 1) {throw 'Start RustClipper first.'}
$encoder = Get-CimInstance Win32_Process -Filter "Name='ffmpeg.exe' AND ParentProcessId=$($recorder.Id)"
if ($encoder.CommandLine -notmatch 'gfxcapture=hmonitor=(\d+):capture_cursor=1:max_framerate=60:width=3840:height=2160') {
    throw 'Select the default 4K60 capture profile.'
}
$monitorId = $Matches[1]
$groups = [ordered]@{clipper=@($recorder.Id, $encoder.ProcessId)}
$gpu = [Diagnostics.PerformanceCounterCategory]::new('GPU Process Memory')
$null = $gpu.ReadCategory() # Warm up the Windows counter provider.
$work = Join-Path ([IO.Path]::GetTempPath()) ("RustClipper-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work | Out-Null
$sdldriver = $env:SDL_RENDER_DRIVER
$stream = $test = $nv = $null

try {
    if (!$Background -and !$Solo) {
        $overlays = @(Get-Process -Name 'NVIDIA Overlay')
        $hostId = (Get-CimInstance Win32_Process -Filter "Name='NVIDIA Overlay.exe'" |
            Where-Object { $_.ParentProcessId -notin $overlays.Id }).ParentProcessId
        if (@($hostId).Count -ne 1 -or (Get-Process -Id $hostId).ProcessName -ne 'nvcontainer') {
            throw 'Check the NVIDIA Overlay host.'
        }
        $groups.nvidia = @($hostId) + $overlays.Id
        $argsVideo = "-nostdin -loglevel error -init_hw_device d3d11va -re -f lavfi -i anullsrc=r=48000:cl=stereo " +
            "-filter_complex gfxcapture=hmonitor=$($monitorId):capture_cursor=1:max_framerate=60:width=3840:height=2160:resize_mode=scale_aspect:scale_mode=bicubic,setpts=PTS-STARTPTS,fps=60[v] " +
            "-map [v] -map 0:a -c:v av1_nvenc -preset p4 -surfaces 6 -delay 2 -bf 0 -rc vbr -cq 25 -b:v 40M -maxrate 60M -bufsize 120M -g 120 -forced-idr 1 -force_key_frames expr:gte(t,n_forced*2) " +
            "-c:a aac -b:a 192k -t 48 -f matroska -y NUL"
        $stream = Start-Process -FilePath $encoder.ExecutablePath -ArgumentList $argsVideo -WindowStyle Hidden -PassThru -RedirectStandardError "$work\ffmpeg.log"
        $groups.continuous = @($stream.Id)
    }
    if (!$Background) {
        $env:SDL_RENDER_DRIVER = 'direct3d11'
        $test = Start-Process -FilePath (Get-Command ffplay.exe).Source -ArgumentList '-loglevel error -an -autoexit -noborder -left 0 -top 0 -x 3840 -y 2160 -window_title RustClipper-Test -f lavfi -i testsrc2=size=1920x1080:rate=60:duration=44' -WindowStyle Hidden -PassThru
    }
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $ids = @($groups.Values | ForEach-Object { $_ })
    $filter = ($ids | ForEach-Object { "IDProcess=$_" }) -join ' OR '
    $nv = Start-Process -FilePath (Get-Command nvidia-smi.exe).Source -ArgumentList 'encodersessions -l 1' -WindowStyle Hidden -PassThru -RedirectStandardOutput "$work\nvenc.txt"
    Write-Host "Sampling in $work"
    $warmup = if ($Background) {0} else {10}
    $seconds = if ($Background) {60} else {30}
    $previous = @{}
    $data = foreach ($s in $warmup..($warmup+$seconds)) {
        $wait = $s * 1000 - $clock.ElapsedMilliseconds
        if ($wait -gt 0) {Start-Sleep -Milliseconds $wait}
        if ($test.HasExited -or $stream.HasExited) {throw "Benchmark stopped early. Check $work"}
        $rows = @(Get-CimInstance Win32_PerfRawData_PerfProc_Process -Filter $filter)
        if ($rows.Count -ne $ids.Count) {throw 'Process count changed during the run.'}
        $vram = @{}
        foreach ($entry in $gpu.ReadCategory()['Dedicated Usage'].Values) {
            if ($entry.InstanceName -match '^pid_(\d+)_') { $vram[[int]$Matches[1]] += $entry.RawValue }
        }
        $time = [long]$rows[0].Timestamp_Sys100NS
        $sample = [ordered]@{second=($s - $warmup)}
        foreach ($name in $groups.Keys) {
            $group = $rows | Where-Object { $_.IDProcess -in $groups[$name] }
            $cpu = ($group | Measure-Object PercentProcessorTime -Sum).Sum
            if ($s -gt $warmup) {
                $elapsed = $time - $previous[$name].time
                $percent = 100 * ($cpu - $previous[$name].cpu) / $elapsed / [Environment]::ProcessorCount
                $allocated = ($group | ForEach-Object {$vram[[int]$_.IDProcess]} | Measure-Object -Sum).Sum
                $sample['interval_ms'] = [math]::Round($elapsed / 10000, 3)
                $sample[$name+'_MiB'] = [math]::Round(($group | Measure-Object WorkingSetPrivate -Sum).Sum / 1MB, 3)
                $sample[$name+'_CPU_pct'] = [math]::Round($percent, 5)
                $sample[$name+'_GPU_MiB'] = [math]::Round($allocated / 1MB, 3)
            }
            $previous[$name] = @{time=$time; cpu=$cpu}
        }
        if ($s -gt $warmup) {
            $tray = $rows | Where-Object IDProcess -eq $recorder.Id
            $sample['tray_MiB'] = [math]::Round($tray.WorkingSetPrivate / 1MB, 3)
            [pscustomobject]$sample
        }
    }
} finally {
    foreach ($p in $test,$stream,$nv) {if ($p -and !$p.HasExited) {$p.Kill(); $p.WaitForExit()}}
    $env:SDL_RENDER_DRIVER = $sdldriver
}

# Reject idle overlays and streams using another resolution.
$lines = Get-Content -LiteralPath "$work\nvenc.txt"
foreach ($name in $groups.Keys) {
    $owner = if ($name -eq 'clipper') { $encoder.ProcessId } else { $groups[$name][0] }
    $sessions = @($lines -match "^\s*\d+\s+\d+\s+$owner\s+\S+\s+3840\s+2160\s+")
    if ($sessions.Count -lt $seconds * 0.9) {throw "Too few 4K encoder samples for $name. Check $work\nvenc.txt"}
    Write-Host "$name $($sessions.Count) samples $($sessions[0])"
}
$data | Export-Csv -NoTypeInformation -LiteralPath "$work\samples.csv"
$work
