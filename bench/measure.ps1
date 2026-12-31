# Run on a 3840x2160 primary monitor with Rust Clipper and NVIDIA Instant Replay already on.
# Shows a moving test pattern for about 40 seconds. No shortcuts are sent and no clips are saved.
[CmdletBinding()]
param()
# Aggregate one-second intervals after warm-up. Keep machine identifiers and absolute times out of the report.
function ConvertTo-ClipperSamples($Rows) {
    $previous = @{}
    foreach ($sec in 10..40) {
        $sample = [ordered]@{second=($sec - 10)}
        $at = $Rows | Where-Object { [int]$_.sec -eq $sec }
        foreach ($label in 'clipper','nvidia','continuous') {
            $roles = switch ($label) {
                'clipper' { 'tray','encoder' }
                'nvidia' { 'overlay','host' }
                'continuous' { 'continuous' }
            }
            $group = @($at | Where-Object { $_.role -in $roles })
            $cpu = ($group | Measure-Object cpu -Sum).Sum
            $time = [long]$group[0].time
            if ($sec -gt 10) {
                $elapsed = $time - $previous[$label].time
                $percent = 100 * ($cpu - $previous[$label].cpu) / $elapsed / [Environment]::ProcessorCount
                $sample[$label+'_MiB'] = [math]::Round(($group | Measure-Object bytes -Sum).Sum / 1MB, 3)
                $sample[$label+'_CPU_pct'] = [math]::Round($percent, 5)
                $sample['interval_ms'] = [math]::Round($elapsed / 10000, 3)
            }
            $previous[$label] = @{time=$time; cpu=$cpu}
        }
        if ($sec -gt 10) { [pscustomobject]$sample }
    }
}

$ErrorActionPreference = 'Stop'
$recorder = @(Get-Process -Name ReplayDesk,rust-clipper -ErrorAction SilentlyContinue)
if ($recorder.Count -ne 1) {throw 'Start Rust Clipper first.'}
$encoder = Get-CimInstance Win32_Process -Filter "Name='ffmpeg.exe' AND ParentProcessId=$($recorder.Id)"
if ($encoder.CommandLine -notmatch 'gfxcapture=hmonitor=(\d+):' -or $encoder.CommandLine -notmatch 'width=3840:height=2160') {
    throw 'Select the default 4K60 capture profile.'
}
$monitorId = [regex]::Match($encoder.CommandLine, 'gfxcapture=hmonitor=(\d+)').Groups[1].Value
$overlays = @(Get-Process -Name 'NVIDIA Overlay')
$hostId = (Get-CimInstance Win32_Process -Filter "Name='NVIDIA Overlay.exe'" | Where-Object { $_.ParentProcessId -notin $overlays.Id }).ParentProcessId
if (@($hostId).Count -ne 1 -or (Get-Process -Id $hostId).ProcessName -ne 'nvcontainer') {throw 'Check the NVIDIA Overlay host.'}
$ids = @($recorder.Id, $encoder.ProcessId, $hostId) + $overlays.Id
$work = Join-Path ([IO.Path]::GetTempPath()) ("clipper-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work | Out-Null
$sdldriver = $env:SDL_RENDER_DRIVER
try {
    $env:SDL_RENDER_DRIVER = 'direct3d11'
    $argsVideo = "-nostdin -loglevel error -init_hw_device d3d11va -re -f lavfi -i anullsrc=r=48000:cl=stereo " +
        "-filter_complex gfxcapture=hmonitor=$($monitorId):capture_cursor=1:max_framerate=60:width=3840:height=2160:resize_mode=scale_aspect:scale_mode=bicubic,setpts=PTS-STARTPTS,fps=60[v] " +
        "-map [v] -map 0:a -c:v av1_nvenc -preset p4 -surfaces 6 -delay 2 -bf 0 -rc vbr -cq 25 -b:v 40M -maxrate 60M -bufsize 120M -g 120 -forced-idr 1 -force_key_frames expr:gte(t,n_forced*2) " +
        "-c:a aac -b:a 192k -t 48 -f matroska -y NUL"
    $stream = Start-Process -FilePath $encoder.ExecutablePath -ArgumentList $argsVideo -WindowStyle Hidden -PassThru -RedirectStandardError "$work\ffmpeg.log"
    $ids += $stream.Id
    $filter = ($ids | ForEach-Object { "IDProcess=$_" }) -join ' OR '
    $groups = @{}
    foreach ($i in $overlays.Id) {$groups[[int]$i]='overlay'}
    $groups[[int]$hostId]='host'
    $groups[[int]$recorder.Id]='tray'
    $groups[[int]$encoder.ProcessId]='encoder'
    $groups[[int]$stream.Id]='continuous'
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $test = Start-Process -FilePath (Get-Command ffplay.exe).Source -ArgumentList '-loglevel error -an -autoexit -noborder -left 0 -top 0 -x 3840 -y 2160 -window_title Rust-Clipper-Test -f lavfi -i testsrc2=size=1920x1080:rate=60:duration=44' -WindowStyle Hidden -PassThru
    $nv = Start-Process -FilePath (Get-Command nvidia-smi.exe).Source -ArgumentList 'encodersessions -l 1' -WindowStyle Hidden -PassThru -RedirectStandardOutput "$work\nvenc.txt"
    Write-Host "Counters in $work. Rust FFmpeg $($encoder.ProcessId), overlay host $hostId, continuous $($stream.Id)"
    $data = foreach ($s in 0..40) {
        $wait = $s * 1000 - $clock.ElapsedMilliseconds
        if ($wait -gt 0) {Start-Sleep -Milliseconds $wait}
        if ($test.HasExited -or $stream.HasExited) {throw "Benchmark stopped early. Check $work"}
        $rows = @(Get-CimInstance Win32_PerfRawData_PerfProc_Process -Filter $filter)
        if ($rows.Count -ne $ids.Count) {throw 'Process count changed during the run.'}
        foreach ($row in $rows) {
            [pscustomobject]@{sec=$s; role=$groups[[int]$row.IDProcess]; bytes=$row.WorkingSetPrivate; cpu=$row.PercentProcessorTime; time=$row.Timestamp_Sys100NS}
        }
    }
    ConvertTo-ClipperSamples $data | Export-Csv -NoTypeInformation -LiteralPath "$work\samples.csv"
    Get-Content -LiteralPath "$work\nvenc.txt" -Tail 9
} finally {
    foreach ($p in $test,$stream,$nv) {if ($p -and !$p.HasExited) {$p.Kill(); $p.WaitForExit()}}
    $env:SDL_RENDER_DRIVER = $sdldriver
}
