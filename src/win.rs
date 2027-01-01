use anyhow::{Context, Result};
use std::{
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::{LazyLock, OnceLock},
};
use windows::{
    Win32::{
        Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HANDLE},
        Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1},
        Storage::FileSystem::GetDiskFreeSpaceExW,
        System::{
            Com::*, JobObjects::*, Performance::*, Registry::*, StationsAndDesktops::*,
            SystemInformation::GetLocalTime, Threading::*,
        },
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::{HSTRING, PCWSTR, PWSTR, w},
};

pub fn stamp() -> String {
    let t = unsafe { GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}-{:02}-{:02}-{:03}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    )
}
pub fn error(msg: &str) {
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(msg),
            w!("RustClipper"),
            MB_OK | MB_ICONERROR,
        );
    }
}
pub fn open(path: &Path) {
    unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            &HSTRING::from(path),
            None,
            None,
            SW_SHOWNORMAL,
        );
    }
}
pub fn free(path: &Path) -> Result<u64> {
    let mut bytes = 0;
    unsafe { GetDiskFreeSpaceExW(&HSTRING::from(path), Some(&mut bytes), None, None) }
        .with_context(|| format!("Checking free space on {}", path.display()))?;
    Ok(bytes)
}
/// Returns None when RustClipper is already running.
pub fn instance() -> Result<Option<OwnedHandle>> {
    unsafe {
        let mutex = CreateMutexW(None, false, w!(r"Local\RustClipper_v1"))?;
        let running = GetLastError() == ERROR_ALREADY_EXISTS;
        let mutex = OwnedHandle::from_raw_handle(mutex.0);
        Ok((!running).then_some(mutex))
    }
}

/// Windows closes this handle when the app ends, even in a crash, and stops every process in the job.
static JOB: LazyLock<windows::core::Result<OwnedHandle>> = LazyLock::new(|| unsafe {
    let job = CreateJobObjectW(None, None)?;
    let owned = OwnedHandle::from_raw_handle(job.0);
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    SetInformationJobObject(
        job,
        JobObjectExtendedLimitInformation,
        (&raw const info).cast(),
        size_of_val(&info) as u32,
    )?;
    Ok(owned)
});
/// Start a hidden process that cannot outlive the app.
pub fn spawn(cmd: &mut Command) -> Result<Child> {
    let job = JOB.as_ref().map_err(Clone::clone)?;
    let mut child = cmd
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()
        .context("Starting FFmpeg")?;
    let bound = unsafe {
        AssignProcessToJobObject(HANDLE(job.as_raw_handle()), HANDLE(child.as_raw_handle()))
    };
    if let Err(e) = bound {
        let _ = child.kill();
        let _ = child.wait();
        return Err(e.into());
    }
    Ok(child)
}

/// The performance counter in 100 ns units, the clock WASAPI uses for its timestamps.
pub fn qpc() -> u64 {
    static FREQUENCY: OnceLock<i64> = OnceLock::new();
    // Neither call can fail on Windows XP or later.
    unsafe {
        let frequency = *FREQUENCY.get_or_init(|| {
            let mut f = 0;
            let _ = QueryPerformanceFrequency(&mut f);
            f
        });
        let mut t = 0;
        let _ = QueryPerformanceCounter(&mut t);
        ((t as u128 * 10_000_000) / frequency as u128) as u64
    }
}

/// The primary display's DXGI output index, width and height in pixels.
pub fn primary_display() -> Result<(u32, u32, u32)> {
    unsafe {
        // DXGI lists the adapter that owns the primary display first.
        let adapter = CreateDXGIFactory1::<IDXGIFactory1>()?.EnumAdapters1(0)?;
        let mut index = 0;
        loop {
            let output = adapter
                .EnumOutputs(index)
                .context("No primary display found")?;
            let area = output.GetDesc()?.DesktopCoordinates;
            // Windows places the primary display at the origin.
            if (area.left, area.top) == (0, 0) {
                return Ok((index, area.right as u32, area.bottom as u32));
            }
            index += 1;
        }
    }
}
/// False on the lock screen and during a UAC prompt, when Windows blocks desktop capture.
pub fn desktop_visible() -> bool {
    unsafe {
        OpenInputDesktop(Default::default(), false, DESKTOP_READOBJECTS)
            .and_then(|desktop| CloseDesktop(desktop))
            .is_ok()
    }
}

const STARTUP: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const NAME: PCWSTR = w!("RustClipper");
pub fn starts_with_windows() -> bool {
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            STARTUP,
            NAME,
            RRF_RT_REG_SZ,
            None,
            None,
            None,
        )
    }
    .is_ok()
}
pub fn start_with_windows(on: bool) -> Result<()> {
    unsafe {
        if on {
            let exe = std::env::current_exe()?;
            let command = HSTRING::from(format!("\"{}\" --startup", exe.display()));
            // The size is in bytes and includes the closing null.
            let size = (command.len() as u32 + 1) * 2;
            let data = Some(command.as_ptr().cast());
            RegSetKeyValueW(HKEY_CURRENT_USER, STARTUP, NAME, REG_SZ.0, data, size)
        } else {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, STARTUP, NAME)
        }
    }
    .ok()
    .context("Changing Start with Windows")
}

/// COM for the current thread. Declare it before any COM object so that it drops last.
pub struct Com;
impl Com {
    pub fn new(model: COINIT) -> Result<Self> {
        unsafe { CoInitializeEx(None, model) }
            .ok()
            .context("Starting COM")?;
        Ok(Self)
    }
}
impl Drop for Com {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}
/// Copy a string that COM allocated, then free the original.
pub fn take_string(s: PWSTR) -> Result<String> {
    unsafe {
        let copy = s.to_string();
        CoTaskMemFree(Some(s.0.cast()));
        Ok(copy?)
    }
}
pub fn videos() -> Result<PathBuf> {
    let path = unsafe { SHGetKnownFolderPath(&FOLDERID_Videos, KF_FLAG_DEFAULT, None) }?;
    Ok(take_string(path)?.into())
}
/// Show the Windows folder picker. Returns None if it was cancelled.
pub fn pick_folder(current: &Path) -> Result<Option<PathBuf>> {
    let _com = Com::new(COINIT_APARTMENTTHREADED)?;
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetOptions(dialog.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)?;
        dialog.SetTitle(w!("Choose where RustClipper saves clips"))?;
        if let Ok(folder) =
            SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(current), None)
        {
            dialog.SetFolder(&folder)?;
        }
        if dialog.Show(None).is_err() {
            return Ok(None);
        }
        let path = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        Ok(Some(take_string(path)?.into()))
    }
}
