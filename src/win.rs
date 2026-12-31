use anyhow::{Result, bail};
use std::{
    ffi::OsStr,
    io,
    mem::{size_of, zeroed},
    os::windows::{ffi::OsStrExt, io::AsRawHandle, process::CommandExt},
    path::Path,
    process::{Child, Command},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::*,
    Storage::FileSystem::GetDiskFreeSpaceExW,
    System::{
        JobObjects::*, Performance::*, Registry::*, SystemInformation::GetLocalTime, Threading::*,
    },
    UI::{Shell::ShellExecuteW, WindowsAndMessaging::*},
};
pub fn wide(v: impl AsRef<OsStr>) -> Vec<u16> {
    v.as_ref().encode_wide().chain(Some(0)).collect()
}
pub fn stamp() -> String {
    let mut t = SYSTEMTIME::default();
    unsafe { GetLocalTime(&mut t) };
    format!(
        "{:04}-{:02}-{:02} {:02}-{:02}-{:02}-{:03}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    )
}
pub fn error(msg: &str) {
    unsafe {
        MessageBoxW(
            null_mut(),
            wide(msg).as_ptr(),
            wide("Rust Clipper").as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}
pub fn open(path: &Path) {
    unsafe {
        ShellExecuteW(
            null_mut(),
            wide("open").as_ptr(),
            wide(path).as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        );
    }
}
pub fn free(path: &Path) -> u64 {
    let mut bytes = 0;
    unsafe {
        GetDiskFreeSpaceExW(wide(path).as_ptr(), &mut bytes, null_mut(), null_mut());
    }
    bytes
}
pub fn login(active: bool) -> Result<()> {
    unsafe {
        let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
        let name = wide("ReplayDesk");
        let mut reg = null_mut();
        let ret = RegOpenKeyExW(HKEY_CURRENT_USER, key.as_ptr(), 0, KEY_SET_VALUE, &mut reg);
        if ret != 0 {
            return Err(io::Error::from_raw_os_error(ret as i32).into());
        }
        let ret = if active {
            let arg = wide(format!(
                "\"{}\" --login",
                std::env::current_exe()?.display()
            ));
            RegSetValueExW(
                reg,
                name.as_ptr(),
                0,
                REG_SZ,
                arg.as_ptr().cast(),
                (arg.len() * 2) as u32,
            )
        } else {
            RegDeleteValueW(reg, name.as_ptr())
        };
        RegCloseKey(reg);
        if ret != 0 && (active || ret != ERROR_FILE_NOT_FOUND) {
            return Err(io::Error::from_raw_os_error(ret as i32).into());
        }
    }
    Ok(())
}
pub struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}
pub fn instance() -> Result<Option<Handle>> {
    unsafe {
        let h = CreateMutexW(null(), 0, wide(r"Local\ReplayDesk_v1").as_ptr());
        if h.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        let held = GetLastError() == ERROR_ALREADY_EXISTS;
        let guard = Handle(h);
        Ok(if held { None } else { Some(guard) })
    }
}
pub fn command(exe: &Path) -> Command {
    let mut c = Command::new(exe);
    c.creation_flags(CREATE_NO_WINDOW);
    c
}
// Bind each recorder to its own job. Closing the app also stops capture on a crash.
pub fn bind(p: &mut Child) -> Result<Handle> {
    unsafe {
        let job = CreateJobObjectW(null(), null());
        if job.is_null() {
            bail!("Could not create capture job")
        }
        let guard = Handle(job);
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) == 0
            || AssignProcessToJobObject(job, p.as_raw_handle()) == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        Ok(guard)
    }
}
pub fn qpc() -> u64 {
    static F: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    unsafe {
        let freq = *F.get_or_init(|| {
            let mut f = 0;
            QueryPerformanceFrequency(&mut f);
            f
        });
        let mut t = 0;
        QueryPerformanceCounter(&mut t);
        ((t as u128 * 10_000_000) / freq as u128) as u64
    }
}
