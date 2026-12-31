# Run from Windows PowerShell or PowerShell 7. This changes PATH for the build only.
[CmdletBinding()]
param([switch]$Test,[switch]$Install)
$ErrorActionPreference = 'Stop'
$originalPath = $env:Path
$originalFlags = $env:RUSTFLAGS
$originalMedia = $env:RUSTCLIPPER_FFMPEG
Push-Location -LiteralPath $PSScriptRoot
try {
    $env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
    if (-not (Get-Command cargo.exe -ErrorAction SilentlyContinue)) {throw 'Install stable Rust with rustup first.'}
    if ((rustc.exe -vV) -match 'host: x86_64-pc-windows-gnu') {
        $env:Path = "$PSScriptRoot\.build-tools\gnu;$env:Path"
        foreach ($tool in 'as.exe','dlltool.exe','windres.exe') {
            if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) {throw 'The GNU target requires MinGW-w64 binutils (as, dlltool and windres) on PATH.'}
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
        $newInstall = -not (Test-Path -LiteralPath (Join-Path $app 'settings.json'))
        if ($newInstall) {
            if ((Get-Volume -DriveLetter D).FileSystem -ne 'NTFS') {throw 'RustClipper requires a local NTFS D drive.'}
            if (Test-Path -LiteralPath 'D:\RustClipper') {throw 'D:\RustClipper already exists. Keep that folder safe and select an empty location for a new install.'}
            $folder = New-Item -ItemType Directory -Path 'D:\RustClipper'
            $acl = Get-Acl -LiteralPath $folder.FullName
            $acl.SetAccessRuleProtection($true,$false)
            foreach ($id in @([Security.Principal.WindowsIdentity]::GetCurrent().User.Value,'S-1-5-18','S-1-5-32-544')) {
                $sid = [Security.Principal.SecurityIdentifier]::new($id)
                $acl.SetAccessRule([Security.AccessControl.FileSystemAccessRule]::new($sid,'FullControl','ContainerInherit,ObjectInherit','None','Allow'))
            }
            Set-Acl -LiteralPath $folder.FullName -AclObject $acl
        }
        New-Item -ItemType Directory -Path $app -Force | Out-Null
        Copy-Item -LiteralPath '.\target\release\RustClipper.exe' -Destination $exe -Force
        Copy-Item -LiteralPath $ffmpeg -Destination (Join-Path $app 'ffmpeg.exe') -Force
        $shell = New-Object -ComObject WScript.Shell
        $link = $shell.CreateShortcut((Join-Path ([Environment]::GetFolderPath('Programs')) 'RustClipper.lnk'))
        $link.TargetPath = $exe
        $link.Arguments = '--settings'
        $link.WorkingDirectory = $app
        $link.Description = 'RustClipper - Desktop replay controls'
        $link.IconLocation = $exe + ',0'
        $link.Save()
        Write-Host 'Installed RustClipper. Open it from Start and select Resume recording to begin on a new installation.'
    }
} finally {
    Pop-Location
    $env:Path = $originalPath
    $env:RUSTFLAGS = $originalFlags
    $env:RUSTCLIPPER_FFMPEG = $originalMedia
}
