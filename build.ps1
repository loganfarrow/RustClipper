# Run from Windows PowerShell or PowerShell 7. This changes PATH for the build only.
[CmdletBinding()]
param([switch]$Test,[switch]$Install)
$ErrorActionPreference = 'Stop'
$originalPath = $env:Path
$originalMedia = $env:RUSTCLIPPER_FFMPEG
Push-Location -LiteralPath $PSScriptRoot
try {
    $env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
    if (-not (Get-Command cargo.exe -ErrorAction SilentlyContinue)) {throw 'Install stable Rust with rustup first.'}
    if ((rustc.exe -vV) -match 'windows-gnu' -and -not (Get-Command windres.exe -ErrorAction SilentlyContinue)) {
        throw 'The GNU Rust toolchain needs MinGW-w64. Run "winget install BrechtSanders.WinLibs.POSIX.MSVCRT", then open a new PowerShell window.'
    }
    if ($Test -or $Install) {
        $ffmpeg = (Get-Command ffmpeg.exe -CommandType Application).Source
        $filters = ffmpeg.exe -hide_banner -filters
        $encoders = ffmpeg.exe -hide_banner -encoders
        if (-not ($filters -match '\bddagrab\b') -or -not ($encoders -match '\bav1_nvenc\b')) {
            throw 'FFmpeg needs ddagrab and av1_nvenc support.'
        }
    }
    if ($Test) {
        $env:RUSTCLIPPER_FFMPEG = $ffmpeg
        cargo.exe test --locked -- --include-ignored
        if ($LASTEXITCODE) {throw 'Tests failed.'}
    }
    cargo.exe build --locked --release
    if ($LASTEXITCODE) {throw 'Build failed.'}
    if ($Install) {
        $app = Join-Path $env:LOCALAPPDATA 'RustClipper'
        $exe = Join-Path $app 'RustClipper.exe'
        if (Get-Process -Name RustClipper -ErrorAction SilentlyContinue) {
            throw 'Save any replay you want to keep, then quit RustClipper from its tray menu before installing an update.'
        }
        New-Item -ItemType Directory -Path $app -Force | Out-Null
        Copy-Item -LiteralPath '.\target\release\RustClipper.exe' -Destination $exe -Force
        Copy-Item -LiteralPath $ffmpeg -Destination (Join-Path $app 'ffmpeg.exe') -Force
        $shell = New-Object -ComObject WScript.Shell
        $link = $shell.CreateShortcut((Join-Path ([Environment]::GetFolderPath('Programs')) 'RustClipper.lnk'))
        $link.TargetPath = $exe
        $link.WorkingDirectory = $app
        $link.Description = 'RustClipper - Desktop replay controls'
        $link.IconLocation = $exe + ',0'
        $link.Save()
        Write-Host 'Installed RustClipper. Open it from Start and select Resume recording to begin on a new installation.'
    }
} finally {
    Pop-Location
    $env:Path = $originalPath
    $env:RUSTCLIPPER_FFMPEG = $originalMedia
}
