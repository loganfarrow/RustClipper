//! Windows calls, screen capture and the tray.
use crate::{
    engine::{Hold, Input, Recording, fit, recorder},
    ui::{self, Command, Controls, Row},
    wasapi::{self, AudioState},
    *,
};
use std::{
    collections::VecDeque,
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    process::{self, Child, Stdio},
    sync::{LazyLock, atomic::Ordering::Relaxed},
    thread::JoinHandle,
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1},
        Storage::FileSystem::GetDiskFreeSpaceExW,
        System::{
            Com::*, JobObjects::*, LibraryLoader::GetModuleHandleW, Performance::*, Registry::*,
            StationsAndDesktops::*, SystemInformation::GetLocalTime, Threading::*,
        },
        UI::{HiDpi::*, Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
    },
    core::{HSTRING, PCWSTR, PWSTR, w},
};

/// Settings, log and the app itself.
pub fn state_dir() -> PathBuf {
    PathBuf::from(env::var_os("LOCALAPPDATA").unwrap_or_default()).join("RustClipper")
}
/// The installer puts a copy next to the app.
pub fn ffmpeg() -> PathBuf {
    env::current_exe()
        .unwrap_or_default()
        .with_file_name("ffmpeg.exe")
}
/// Without this, Windows reports a scaled size for the screen.
pub fn see_real_pixels() {
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}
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
pub fn spawn(cmd: &mut process::Command) -> Result<Child> {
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

/// The primary display through desktop duplication, which repeats frames while the screen is still.
pub fn record(s: &Settings) -> Result<Recording> {
    let (id, start) = (now_ms(), qpc());
    if !desktop_visible() {
        let why = "Waiting for Windows to unlock the screen";
        bail!(Hold { why, pause: false })
    }
    let (output, width, height) = primary_display()?;
    let (w, h) = fit(s, (width, height));
    // Native frames stay on the GPU. FFmpeg 8.1 cannot scale them there on NVIDIA.
    let scale = if h < height {
        format!(",hwdownload,format=bgra,scale={w}:{h}:flags=area,format=nv12")
    } else {
        String::new()
    };
    let fps = s.fps;
    // WASAPI starts before the first screen frame. Pad that gap to keep A/V aligned.
    let video = format!(
        "ddagrab=output_idx={output}:framerate={fps}{scale},setpts='PTS-STARTPTS+if(eq(N,0),st(0,max(0,(RTCTIME-{id}000)/1000000/TB)),ld(0))',fps=fps={fps}:start_time=0[v]"
    );
    capture(s, id, start, (w, h), &video)
}
/// Record what an FFmpeg filter produces, along with the sound since `start`.
pub fn capture(
    s: &Settings,
    id: u64,
    start: u64,
    (w, h): (u32, u32),
    video: &str,
) -> Result<Recording> {
    let format = format!("{w}x{h}x{}", s.fps);
    let input = "-init_hw_device d3d11va -probesize 32 -analyzeduration 0 \
                 -f s16le -ar 48000 -ac 2 -i pipe:0 -filter_complex";
    let input = input
        .split_whitespace()
        .chain([video, "-map", "[v]", "-map", "0:a"]);
    let mut ffmpeg = spawn(recorder(s, id, &format, input).stdin(Stdio::piped()))?;

    let audio = Arc::new(AudioState::default());
    audio.active.store(true, Relaxed);
    audio.mic_on.store(s.mic, Relaxed);
    let pipe = ffmpeg.stdin.take().context("FFmpeg sound pipe")?;
    let pump = Some(wasapi::spawn(pipe, start, audio.clone()));
    Ok(Recording {
        id,
        ffmpeg,
        format,
        input: Box::new(Sound { audio, pump }),
    })
}
/// The thread that mixes sound for FFmpeg.
struct Sound {
    audio: Arc<AudioState>,
    pump: Option<JoinHandle<()>>,
}
impl Input for Sound {
    fn check(&mut self, s: &Settings) -> Result<(bool, bool)> {
        self.audio.mic_on.store(s.mic, Relaxed);
        if self.pump.as_ref().is_some_and(|h| h.is_finished()) {
            bail!("Audio input disconnected")
        }
        let (mic, system) = (&self.audio.mic, &self.audio.system);
        Ok((mic.load(Relaxed), system.load(Relaxed)))
    }
    fn stop(&mut self) {
        self.audio.active.store(false, Relaxed);
    }
}
impl Drop for Sound {
    fn drop(&mut self) {
        if let Some(h) = self.pump.take() {
            let _ = h.join();
        }
    }
}

/// What the menu calls this setting.
pub const AUTOSTART: &str = "Start with Windows";
const STARTUP: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const NAME: PCWSTR = w!("RustClipper");
pub fn starts_at_sign_in() -> bool {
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
pub fn start_at_sign_in(on: bool) -> Result<()> {
    unsafe {
        if on {
            let exe = env::current_exe()?;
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

const CLASS: PCWSTR = w!("RustClipper.Tray.v1");
const TRAY: u32 = WM_APP + 21;
const OPEN: u32 = WM_APP + 22;
const SAVE_KEY: usize = 1;
const MENU_KEY: usize = 2;

enum Event {
    Menu,
    /// Explorer restarted and lost the tray icon.
    AddIcon,
    Run(Command),
}
static QUEUE: Mutex<VecDeque<Event>> = Mutex::new(VecDeque::new());
static TASKBAR_CREATED: OnceLock<u32> = OnceLock::new();

/// Open the menu of the copy that is already running.
pub fn open_running() {
    unsafe {
        if let Ok(h) = FindWindowW(CLASS, None) {
            let _ = PostMessageW(Some(h), OPEN, WPARAM(0), LPARAM(0));
        }
    }
}

// Windows calls this directly while a menu is open, when the loop in `run` sees no messages.
// Queue the event, close any menu, then wake the loop.
// This is a real top-level hidden window so the icon can return after an Explorer restart.
unsafe extern "system" fn proc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let event = match (msg, l.0 as u32) {
        (TRAY, WM_LBUTTONUP | WM_RBUTTONUP) | (OPEN, _) => Event::Menu,
        (TRAY, NIN_BALLOONUSERCLICK) => Event::Run(Command::OpenClips),
        (WM_HOTKEY, _) if w.0 == SAVE_KEY => Event::Run(Command::SaveReplay),
        (WM_HOTKEY, _) => Event::Menu,
        (WM_CLOSE, _) => Event::Run(Command::Quit),
        (WM_ENDSESSION, _) if w.0 != 0 => Event::Run(Command::Quit),
        _ if TASKBAR_CREATED.get() == Some(&msg) => Event::AddIcon,
        _ => return DefWindowProcW(h, msg, w, l),
    };
    QUEUE.lock().unwrap().push_back(event);
    let _ = EndMenu();
    let _ = PostMessageW(Some(h), WM_NULL, WPARAM(0), LPARAM(0));
    LRESULT(0)
}
fn next_event() -> Option<Event> {
    QUEUE.lock().unwrap().pop_front()
}

/// Load an icon that build.rs put in the executable, at the size the tray uses.
fn icon(id: usize) -> Result<HICON> {
    unsafe {
        let size = GetSystemMetrics(SM_CXSMICON);
        let module = GetModuleHandleW(None)?.into();
        let name = PCWSTR(id as *const u16);
        let icon = LoadImageW(Some(module), name, IMAGE_ICON, size, size, LR_DEFAULTCOLOR)
            .context("Loading the tray icon")?;
        Ok(HICON(icon.0))
    }
}
fn put<const N: usize>(buf: &mut [u16; N], s: &str) {
    for (d, ch) in buf.iter_mut().take(N - 1).zip(s.encode_utf16()) {
        *d = ch
    }
}
fn append(menu: HMENU, flags: MENU_ITEM_FLAGS, id: usize, text: &str) {
    // A single ampersand would underline the next letter.
    let text = HSTRING::from(text.replace('&', "&&"));
    let _ = unsafe { AppendMenuW(menu, flags, id, &text) };
}
/// Draw the rows. An item's Windows ID is its position in `items`, counting from one.
fn fill(menu: HMENU, rows: Vec<Row>, items: &mut Vec<Command>) -> Result<()> {
    for row in rows {
        match row {
            Row::Note(text) => append(menu, MF_GRAYED, 0, &text),
            Row::Divider => append(menu, MF_SEPARATOR, 0, ""),
            Row::Item(text, command) | Row::Check(text, false, command) => {
                items.push(command);
                append(menu, MF_STRING, items.len(), &text);
            }
            Row::Check(text, true, command) => {
                items.push(command);
                append(menu, MF_CHECKED, items.len(), &text);
            }
            Row::Submenu(text, rows) => {
                let child = unsafe { CreatePopupMenu() }?;
                append(menu, MF_POPUP, child.0 as usize, &text);
                fill(child, rows, items)?;
            }
        }
    }
    Ok(())
}

struct Tray {
    h: HWND,
    controls: Controls,
    icons: [HICON; 3],
    tooltip: String,
    save_hotkey: bool,
    added: bool,
}
impl Tray {
    fn data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.h,
            uID: 1,
            ..Default::default()
        }
    }
    fn balloon(&self, ok: bool, msg: &str) {
        let mut d = self.data();
        d.uFlags = NIF_INFO;
        d.dwInfoFlags = if ok { NIIF_INFO } else { NIIF_WARNING };
        put(&mut d.szInfoTitle, "RustClipper");
        put(&mut d.szInfo, msg);
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &d) };
    }
    fn refresh(&mut self) {
        let (st, notice) = (self.controls.status(), self.controls.notice());
        let tip = ui::tip(&self.controls.cfg, &st);
        if !self.added || self.tooltip != tip {
            let mut d = self.data();
            d.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
            d.uCallbackMessage = TRAY;
            d.hIcon = self.icons[ui::icon(&st)];
            put(&mut d.szTip, &tip);
            let action = if self.added { NIM_MODIFY } else { NIM_ADD };
            self.added = unsafe { Shell_NotifyIconW(action, &d) }.as_bool();
            self.tooltip = tip;
        }
        if let Some((ok, msg)) = notice {
            self.balloon(ok, &msg)
        }
    }
    fn menu(&self) -> Result<Option<Command>> {
        let st = self.controls.status();
        let key = if self.save_hotkey { "Alt+F10" } else { "" };
        let menu = unsafe { CreatePopupMenu() }?;
        let mut items = vec![];
        fill(menu, ui::menu(&self.controls.cfg, &st, key), &mut items)?;

        let choice = unsafe {
            let mut p = POINT::default();
            GetCursorPos(&mut p)?;
            let _ = SetForegroundWindow(self.h);
            let flags = TPM_RIGHTBUTTON | TPM_NONOTIFY | TPM_RETURNCMD;
            let choice = TrackPopupMenu(menu, flags, p.x, p.y, None, self.h, None).0;
            DestroyMenu(menu)?;
            choice as usize
        };
        Ok(items.into_iter().nth(choice.wrapping_sub(1)))
    }
    /// Returns false when the app should close.
    fn handle(&mut self, event: Event) -> Result<bool> {
        match event {
            Event::Menu => match self.menu()? {
                Some(command) => self.controls.dispatch(command),
                None => Ok(true),
            },
            Event::AddIcon => {
                self.added = false;
                Ok(true)
            }
            Event::Run(command) => self.controls.dispatch(command),
        }
    }
}
fn shortcut_message(save: bool, menu: bool) -> &'static str {
    match (save, menu) {
        (true, true) => "Alt+F10 saves a clip. Alt+Z opens controls.",
        (true, false) => "Alt+F10 saves a clip. Open controls from the tray.",
        (false, true) => "Alt+F10 is unavailable. Use Alt+Z to save from the menu.",
        _ => "Shortcuts unavailable. Use the tray icon to save a clip.",
    }
}
#[test]
fn only_advertise_available_shortcuts() {
    assert!(!shortcut_message(false, false).contains("Alt"));
    assert!(!shortcut_message(true, false).contains("Alt+Z"));
    assert!(!shortcut_message(false, true).contains("Alt+F10 saves"));
    assert!(shortcut_message(true, true).contains("Alt+F10 saves"));
}
fn create_window() -> Result<HWND> {
    unsafe {
        let _ = TASKBAR_CREATED.set(RegisterWindowMessageW(w!("TaskbarCreated")));
        let instance = GetModuleHandleW(None)?.into();
        let class = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance,
            lpszClassName: CLASS,
            ..Default::default()
        };
        ensure!(
            RegisterClassW(&class) != 0,
            "Could not register tray window"
        );
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            CLASS,
            w!("RustClipper"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(instance),
            None,
        )
        .context("Could not create the tray window")
    }
}
pub fn run(cfg: Settings, shared: Shared, tx: mpsc::Sender<Action>, show: bool) -> Result<()> {
    let h = create_window()?;
    let hotkey = |id: usize, key: VIRTUAL_KEY| unsafe {
        RegisterHotKey(Some(h), id as i32, MOD_ALT | MOD_NOREPEAT, key.0 as u32).is_ok()
    };
    let (save_hotkey, menu_hotkey) = (hotkey(SAVE_KEY, VK_F10), hotkey(MENU_KEY, VK_Z));
    let mut tray = Tray {
        h,
        controls: Controls::new(cfg, shared, tx),
        icons: [icon(2)?, icon(3)?, icon(4)?],
        tooltip: String::new(),
        save_hotkey,
        added: false,
    };
    tray.refresh();
    log(format!(
        "Tray added={}  Alt+F10={save_hotkey}  Alt+Z={menu_hotkey}",
        tray.added
    ));
    if tray.controls.cfg.active {
        let mic = if tray.controls.cfg.mic {
            "microphone on"
        } else {
            "microphone muted"
        };
        let help = shortcut_message(save_hotkey, menu_hotkey);
        tray.balloon(true, &format!("Desktop capture enabled, {mic}. {help}"));
    }
    if show {
        QUEUE.lock().unwrap().push_back(Event::Menu);
    }
    unsafe { SetTimer(Some(h), 1, 500, None) };
    let mut msg = MSG::default();
    'app: while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        unsafe { DispatchMessageW(&msg) };
        if msg.message == WM_TIMER {
            match tray.controls.take_folder() {
                Ok(Some(msg)) => tray.balloon(true, &msg),
                Ok(None) => {}
                Err(e) => tray.balloon(false, &format!("{e:#}")),
            }
            tray.refresh();
        }
        while let Some(event) = next_event() {
            match tray.handle(event) {
                Ok(true) => tray.refresh(),
                Ok(false) => break 'app,
                Err(e) => tray.balloon(false, &format!("{e:#}")),
            }
        }
    }
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &tray.data());
        // This also releases the timer and shortcuts.
        DestroyWindow(h)?;
    }
    Ok(())
}
