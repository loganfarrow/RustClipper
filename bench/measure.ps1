# Compare RustClipper with NVIDIA Instant Replay while both record the same moving 4K pattern.
# Start both recorders first. The pattern covers a 4K primary display for 104 seconds.
# No clips are saved. Only process counters go into the CSV.
$ErrorActionPreference = 'Stop'

$recorder = @(Get-Process -Name RustClipper -ErrorAction SilentlyContinue)
if ($recorder.Count -ne 1) {throw 'Start RustClipper first.'}
$encoder = Get-CimInstance Win32_Process -Filter "Name='ffmpeg.exe' AND ParentProcessId=$($recorder.Id)"
if ($encoder.CommandLine -notmatch '-filter_complex ddagrab=output_idx=\d+:framerate=60,setpts.+ -cq 25 ') {
    throw 'Select the default 4K60 capture profile.'
}
$overlays = @(Get-Process -Name 'NVIDIA Overlay' -ErrorAction SilentlyContinue)
$hostId = (Get-CimInstance Win32_Process -Filter "Name='NVIDIA Overlay.exe'" |
    Where-Object { $_.ParentProcessId -notin $overlays.Id }).ParentProcessId
if (@($hostId).Count -ne 1 -or (Get-Process -Id $hostId).ProcessName -ne 'nvcontainer') {
    throw 'Turn on NVIDIA Overlay and Instant Replay first.'
}
$groups = [ordered]@{rustclipper=@($recorder.Id, $encoder.ProcessId); nvidia=@($hostId) + $overlays.Id}
$encoders = @{rustclipper=$encoder.ProcessId; nvidia=$hostId}
$ids = @($groups.Values | ForEach-Object { $_ })
$filter = ($ids | ForEach-Object { "IDProcess=$_" }) -join ' OR '
$work = Join-Path ([IO.Path]::GetTempPath()) ("RustClipper-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work | Out-Null
$sdldriver = $env:SDL_RENDER_DRIVER
$pattern = $nv = $null
$warmup, $seconds = 10, 90

try {
    $env:SDL_RENDER_DRIVER = 'direct3d11'
    $pattern = Start-Process -FilePath (Get-Command ffplay.exe).Source -ArgumentList '-loglevel error -an -autoexit -noborder -left 0 -top 0 -x 3840 -y 2160 -window_title RustClipper-Test -f lavfi -i testsrc2=size=1920x1080:rate=60:duration=104' -WindowStyle Hidden -PassThru
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $nv = Start-Process -FilePath (Get-Command nvidia-smi.exe).Source -ArgumentList 'encodersessions -l 1' -WindowStyle Hidden -PassThru -RedirectStandardOutput "$work\nvenc.txt"
    $previous = @{}
    $data = foreach ($s in $warmup..($warmup + $seconds)) {
        $wait = $s * 1000 - $clock.ElapsedMilliseconds
        if ($wait -gt 0) {Start-Sleep -Milliseconds $wait}
        if ($pattern.HasExited) {throw 'The test pattern closed early.'}
        $rows = @(Get-CimInstance Win32_PerfRawData_PerfProc_Process -Filter $filter)
        if ($rows.Count -ne $ids.Count) {throw 'Process count changed during the run.'}
        $time = [long]$rows[0].Timestamp_Sys100NS
        $sample = [ordered]@{second=$s - $warmup}
        foreach ($name in $groups.Keys) {
            $group = $rows | Where-Object { $_.IDProcess -in $groups[$name] }
            $cpu = ($group | Measure-Object PercentProcessorTime -Sum).Sum
            if ($s -gt $warmup) {
                $elapsed = $time - $previous[$name].time
                $sample[$name + '_MiB'] = [math]::Round(($group | Measure-Object WorkingSetPrivate -Sum).Sum / 1MB, 3)
                $sample[$name + '_CPU_pct'] = [math]::Round(100 * ($cpu - $previous[$name].cpu) / $elapsed / [Environment]::ProcessorCount, 5)
            }
            $previous[$name] = @{time=$time; cpu=$cpu}
        }
        if ($s -gt $warmup) {[pscustomobject]$sample}
    }
} finally {
    foreach ($p in $pattern,$nv) {if ($p -and !$p.HasExited) {$p.Kill(); $p.WaitForExit()}}
    $env:SDL_RENDER_DRIVER = $sdldriver
}

# Both must have encoded 4K video for the whole run.
$lines = Get-Content -LiteralPath "$work\nvenc.txt"
foreach ($name in $groups.Keys) {
    $sessions = @($lines -match "^\s*\d+\s+\d+\s+$($encoders[$name])\s+\S+\s+3840\s+2160\s+")
    if ($sessions.Count -lt $seconds * 0.9) {throw "$name did not encode 4K for the whole run. See $work\nvenc.txt"}
}
$data | Export-Csv -NoTypeInformation -LiteralPath "$work\samples.csv"
foreach ($name in $groups.Keys) {
    '{0}: {1:N1} MiB, {2:N2}% CPU' -f $name, ($data | Measure-Object "${name}_MiB" -Average).Average, ($data | Measure-Object "${name}_CPU_pct" -Average).Average
}
"$work\samples.csv"
