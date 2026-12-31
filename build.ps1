# Run from Windows PowerShell or PowerShell 7. This changes PATH for the build only.
[CmdletBinding()]
param([switch]$Test,[switch]$Install)
$ErrorActionPreference = 'Stop'
$originalPath = $env:Path
$originalFlags = $env:RUSTFLAGS
$originalMedia = $env:RD_FFMPEG
Push-Location -LiteralPath $PSScriptRoot
try {
    $env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
    if (-not (Get-Command cargo.exe -ErrorAction SilentlyContinue)) {throw 'Install stable Rust with rustup first.'}
    if ((rustc.exe -vV) -match 'host: x86_64-pc-windows-gnu') {
        $env:Path = "$PSScriptRoot\.build-tools\gnu;$env:Path"
        foreach ($tool in 'as.exe','dlltool.exe') {
            if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) {throw 'The GNU target requires MinGW-w64 binutils (as and dlltool) on PATH.'}
        }
        $env:RUSTFLAGS = "$originalFlags -C link-self-contained=yes".Trim()
    }
    if ($Test -or $Install) {
        $ffmpeg = (Get-Command ffmpeg.exe -CommandType Application).Source
        $filters = ffmpeg.exe -hide_banner -filters
        $encoders = ffmpeg.exe -hide_banner -encoders
        if (-not ($filters -match '\bgfxcapture\b') -or -not ($encoders -match '\bav1_nvenc\b')) {
            throw 'FFmpeg needs gfxcapture and av1_nvenc support.'
        }
    }
    if ($Test) {
        $env:RD_FFMPEG = $ffmpeg
        cargo.exe test --locked -- --include-ignored
        if ($LASTEXITCODE) {throw 'Tests failed.'}
    }
    cargo.exe build --locked --release
    if ($LASTEXITCODE) {throw 'Build failed.'}
    if ($Install) {
        # Keep the original Windows installation identity so upgrades reuse settings and clips.
        $app = Join-Path $env:LOCALAPPDATA 'ReplayDesk'
        $exe = Join-Path $app 'ReplayDesk.exe'
        if (Get-Process -Name ReplayDesk -ErrorAction SilentlyContinue) {
            throw 'Save any replay you want to keep, then quit Rust Clipper from its tray menu before installing an update.'
        }
        $newInstall = -not (Test-Path -LiteralPath (Join-Path $app 'settings.json'))
        if ($newInstall) {
            if ((Get-Volume -DriveLetter D).FileSystem -ne 'NTFS') {throw 'Rust Clipper requires a local NTFS D drive.'}
            if (Test-Path -LiteralPath 'D:\ReplayDesk') {throw 'D:\ReplayDesk already exists. Keep that folder safe and select an empty location for a new install.'}
            $folder = New-Item -ItemType Directory -Path 'D:\ReplayDesk'
            $acl = Get-Acl -LiteralPath $folder.FullName
            $acl.SetAccessRuleProtection($true,$false)
            foreach ($id in @([Security.Principal.WindowsIdentity]::GetCurrent().User.Value,'S-1-5-18','S-1-5-32-544')) {
                $sid = [Security.Principal.SecurityIdentifier]::new($id)
                $acl.SetAccessRule([Security.AccessControl.FileSystemAccessRule]::new($sid,'FullControl','ContainerInherit,ObjectInherit','None','Allow'))
            }
            Set-Acl -LiteralPath $folder.FullName -AclObject $acl
        }
        New-Item -ItemType Directory -Path $app -Force | Out-Null
        Copy-Item -LiteralPath '.\target\release\rust-clipper.exe' -Destination $exe -Force
        Copy-Item -LiteralPath '.\assets\rust-clipper.ico' -Destination $app -Force
        Copy-Item -LiteralPath $ffmpeg -Destination (Join-Path $app 'ffmpeg.exe') -Force
        $shell = New-Object -ComObject WScript.Shell
        $link = $shell.CreateShortcut((Join-Path ([Environment]::GetFolderPath('Programs')) 'Rust Clipper.lnk'))
        $link.TargetPath = $exe
        $link.Arguments = '--settings'
        $link.WorkingDirectory = $app
        $link.Description = 'Rust Clipper - Desktop replay controls'
        $link.IconLocation = (Join-Path $app 'rust-clipper.ico') + ',0'
        $link.Save()
        $mode = if ($newInstall) {'--activate'} else {'--background'}
        Start-Process -FilePath $exe -ArgumentList $mode -WorkingDirectory $app -WindowStyle Hidden
    }
} finally {
    Pop-Location
    $env:Path = $originalPath
    $env:RUSTFLAGS = $originalFlags
    $env:RD_FFMPEG = $originalMedia
}
