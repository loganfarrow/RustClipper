use crate::*;
use std::{
    collections::VecDeque,
    thread::{self, JoinHandle},
};
use windows::{
    Win32::{
        Foundation::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
    },
    core::{HSTRING, PCWSTR, w},
};

const CLASS: PCWSTR = w!("RustClipper.Tray.v1");
const TRAY: u32 = WM_APP + 21;
const OPEN: u32 = WM_APP + 22;
const SAVE_KEY: usize = 1;
const MENU_KEY: usize = 2;

enum Command {
    Menu,
    SaveReplay,
    /// This many seconds, or everything still buffered.
    Save(Option<u32>),
    Apply(Settings),
    OpenClips,
    ChooseFolder,
    StartWithWindows(bool),
    OpenLog,
    /// Explorer restarted and lost the tray icon.
    AddIcon,
    Quit,
}
static QUEUE: Mutex<VecDeque<Command>> = Mutex::new(VecDeque::new());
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
// Queue the command, close any menu, then wake the loop.
// This is a real top-level hidden window so the icon can return after an Explorer restart.
unsafe extern "system" fn proc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let command = match (msg, l.0 as u32) {
        (TRAY, WM_LBUTTONUP | WM_RBUTTONUP) | (OPEN, _) => Command::Menu,
        (TRAY, NIN_BALLOONUSERCLICK) => Command::OpenClips,
        (WM_HOTKEY, _) if w.0 == SAVE_KEY => Command::SaveReplay,
        (WM_HOTKEY, _) => Command::Menu,
        (WM_CLOSE, _) => Command::Quit,
        (WM_ENDSESSION, _) if w.0 != 0 => Command::Quit,
        _ if TASKBAR_CREATED.get() == Some(&msg) => Command::AddIcon,
        _ => return DefWindowProcW(h, msg, w, l),
    };
    QUEUE.lock().unwrap().push_back(command);
    let _ = EndMenu();
    let _ = PostMessageW(Some(h), WM_NULL, WPARAM(0), LPARAM(0));
    LRESULT(0)
}
fn next_command() -> Option<Command> {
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
fn clock(seconds: u32) -> String {
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
}
fn mic(s: &Settings, st: &Status) -> &'static str {
    if !s.mic {
        "Muted"
    } else if !s.active {
        "Enabled"
    } else if st.mic_live {
        "Live"
    } else {
        "Connecting"
    }
}

fn append(menu: HMENU, flags: MENU_ITEM_FLAGS, id: usize, text: &str) {
    // A single ampersand would underline the next letter.
    let text = HSTRING::from(text.replace('&', "&&"));
    let _ = unsafe { AppendMenuW(menu, flags, id, &text) };
}
fn note(menu: HMENU, text: &str) {
    append(menu, MF_GRAYED, 0, text)
}
fn divider(menu: HMENU) {
    append(menu, MF_SEPARATOR, 0, "")
}
fn submenu(menu: HMENU, text: &str) -> Result<HMENU> {
    let child = unsafe { CreatePopupMenu() }?;
    append(menu, MF_POPUP, child.0 as usize, text);
    Ok(child)
}
/// What each menu item does. Its Windows ID is its position here, counting from one.
#[derive(Default)]
struct Items(Vec<Command>);
impl Items {
    fn add(&mut self, menu: HMENU, text: &str, command: Command) {
        self.add_checked(menu, text, false, command)
    }
    fn add_checked(&mut self, menu: HMENU, text: &str, checked: bool, command: Command) {
        self.0.push(command);
        let flags = if checked { MF_CHECKED } else { MF_STRING };
        append(menu, flags, self.0.len(), text);
    }
}

struct Tray {
    h: HWND,
    cfg: Settings,
    shared: Shared,
    tx: mpsc::Sender<Action>,
    icons: [HICON; 3],
    tooltip: String,
    save_hotkey: bool,
    added: bool,
    picker: Option<JoinHandle<Result<Option<PathBuf>>>>,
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
        let (st, notice) = {
            let mut g = self.shared.lock().unwrap();
            let n = g.notice.take();
            (g.clone(), n)
        };
        let mut tip = format!(
            "RustClipper  •  {:?}  •  {}\nMic {}  •  Desktop audio {}",
            st.phase,
            clock(st.seconds.min(self.cfg.minutes * 60)),
            mic(&self.cfg, &st),
            if st.sound { "live" } else { "off" },
        );
        if st.saving {
            tip += "\nSaving clip…";
        } else if let Some(problem) = &st.problem {
            tip += &format!("\n{problem}");
        }
        if !self.added || self.tooltip != tip {
            let mut d = self.data();
            d.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
            d.uCallbackMessage = TRAY;
            d.hIcon = self.icons[match st.phase {
                Phase::Recording if st.problem.is_none() => 0,
                Phase::Paused => 1,
                _ => 2,
            }];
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
        let s = &self.cfg;
        let st = self.shared.lock().unwrap().clone();
        let menu = unsafe { CreatePopupMenu() }?;
        let mut items = Items::default();

        let length = clock(st.seconds.min(s.minutes * 60));
        note(
            menu,
            &format!("RustClipper    •    {:?}    {length}", st.phase),
        );
        let size = st.bytes as f64 / 1e9;
        note(
            menu,
            &format!("AV1    {}    {size:.2} GB buffered", s.screen()),
        );
        if let Some(problem) = &st.problem {
            note(menu, &problem.chars().take(78).collect::<String>());
        }
        divider(menu);

        let key = if self.save_hotkey { "\tAlt+F10" } else { "" };
        let text = format!("Save last {} min{key}", s.minutes);
        items.add(menu, &text, Command::SaveReplay);
        let recent = submenu(menu, "Save a different length")?;
        for n in [30, 60, 120, 300, 600] {
            if n <= s.minutes * 60 {
                let text = if n < 60 {
                    format!("Last {n} seconds")
                } else {
                    format!("Last {} min", n / 60)
                };
                items.add(recent, &text, Command::Save(Some(n)));
            }
        }
        items.add(recent, "Everything still buffered", Command::Save(None));
        items.add(menu, "Open clips folder", Command::OpenClips);
        let text = format!("Change clips folder…\t{}", s.root.display());
        items.add(menu, &text, Command::ChooseFolder);
        divider(menu);

        let toggle = if s.mic { "Mute" } else { "Unmute" };
        let text = format!("{toggle} microphone\t{}", mic(s, &st));
        let mut next = s.clone();
        next.mic = !s.mic;
        items.add(menu, &text, Command::Apply(next));
        let toggle = if s.active { "Pause" } else { "Resume" };
        let mut next = s.clone();
        next.active = !s.active;
        items.add(menu, &format!("{toggle} recording"), Command::Apply(next));
        divider(menu);

        let mut choices = |title: &str,
                           options: &[u32],
                           field: fn(&mut Settings) -> &mut u32,
                           label: fn(u32) -> String|
         -> Result<()> {
            let child = submenu(menu, title)?;
            for &v in options {
                let mut next = s.clone();
                *field(&mut next) = v;
                items.add_checked(child, &label(v), next == *s, Command::Apply(next));
            }
            Ok(())
        };
        choices(
            &format!("Replay length\t{} min", s.minutes),
            &[1, 2, 5, 10, 15, 20, 30, 60],
            |s| &mut s.minutes,
            |v| format!("{v} min"),
        )?;
        choices(
            &format!("Resolution\t{}p", s.height),
            &[1080, 1440, 2160],
            |s| &mut s.height,
            |v| format!("{v}p"),
        )?;
        choices(
            &format!("Frame rate\t{} fps", s.fps),
            &[30, 60],
            |s| &mut s.fps,
            |v| format!("{v} fps"),
        )?;
        choices(
            "Video quality",
            &[30, 25, 21],
            |s| &mut s.quality,
            |v| match v {
                30 => "Smaller files".into(),
                25 => "Balanced".into(),
                _ => "More detail".into(),
            },
        )?;
        let on = win::starts_with_windows();
        let command = Command::StartWithWindows(!on);
        items.add_checked(menu, "Start with Windows", on, command);
        divider(menu);
        items.add(menu, "Open recorder log", Command::OpenLog);
        items.add(menu, "Quit and discard unsaved replay", Command::Quit);

        let choice = unsafe {
            let mut p = POINT::default();
            GetCursorPos(&mut p)?;
            let _ = SetForegroundWindow(self.h);
            let flags = TPM_RIGHTBUTTON | TPM_NONOTIFY | TPM_RETURNCMD;
            let choice = TrackPopupMenu(menu, flags, p.x, p.y, None, self.h, None).0;
            DestroyMenu(menu)?;
            choice as usize
        };
        Ok(items.0.into_iter().nth(choice.wrapping_sub(1)))
    }
    /// Returns false when the app should close.
    fn dispatch(&mut self, command: Command) -> Result<bool> {
        match command {
            Command::Menu => {
                if let Some(command) = self.menu()? {
                    return self.dispatch(command);
                }
            }
            Command::SaveReplay => {
                let seconds = self.cfg.minutes * 60;
                self.tx.send(Action::Save(Some(seconds)))?;
            }
            Command::Save(seconds) => self.tx.send(Action::Save(seconds))?,
            Command::Apply(next) => self.apply(next)?,
            Command::OpenClips => {
                fs::create_dir_all(&self.cfg.root)?;
                win::open(&self.cfg.root);
            }
            Command::ChooseFolder => {
                // The dialog gets its own thread so that shortcuts keep working while it is open.
                if self.picker.is_none() {
                    let current = self.cfg.root.clone();
                    self.picker = Some(thread::spawn(move || win::pick_folder(&current)));
                }
            }
            Command::StartWithWindows(on) => win::start_with_windows(on)?,
            Command::OpenLog => win::open(&state_dir().join("RustClipper.log")),
            Command::AddIcon => self.added = false,
            Command::Quit => return Ok(false),
        }
        Ok(true)
    }
    fn apply(&mut self, next: Settings) -> Result<()> {
        if next == self.cfg {
            return Ok(());
        }
        next.save()?;
        self.tx.send(Action::Apply(next.clone()))?;
        self.cfg = next;
        log(format!(
            "Settings / {} / {} min / mic {} / active {} / {}",
            self.cfg.screen(),
            self.cfg.minutes,
            self.cfg.mic,
            self.cfg.active,
            self.cfg.root.display()
        ));
        Ok(())
    }
    /// Move to the folder from the picker, once it has closed.
    fn take_folder(&mut self) -> Result<()> {
        let Some(picker) = self.picker.take_if(|p| p.is_finished()) else {
            return Ok(());
        };
        let Some(root) = picker.join().unwrap_or(Ok(None))? else {
            return Ok(());
        };
        let next = Settings {
            root,
            ..self.cfg.clone()
        };
        fs::create_dir_all(next.buffer())
            .with_context(|| format!("Cannot save clips in {}", next.root.display()))?;
        self.apply(next)?;
        let msg = format!("New clips will go to {}", self.cfg.root.display());
        self.balloon(true, &msg);
        Ok(())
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
        cfg,
        shared,
        tx,
        icons: [icon(2)?, icon(3)?, icon(4)?],
        tooltip: String::new(),
        save_hotkey,
        added: false,
        picker: None,
    };
    tray.refresh();
    log(format!(
        "Tray added={}  Alt+F10={save_hotkey}  Alt+Z={menu_hotkey}",
        tray.added
    ));
    if tray.cfg.active {
        let mic = if tray.cfg.mic {
            "microphone on"
        } else {
            "microphone muted"
        };
        let help = shortcut_message(save_hotkey, menu_hotkey);
        tray.balloon(true, &format!("Desktop capture enabled, {mic}. {help}"));
    }
    if show {
        QUEUE.lock().unwrap().push_back(Command::Menu);
    }
    unsafe { SetTimer(Some(h), 1, 500, None) };
    let mut msg = MSG::default();
    'app: while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        unsafe { DispatchMessageW(&msg) };
        if msg.message == WM_TIMER {
            if let Err(e) = tray.take_folder() {
                tray.balloon(false, &format!("{e:#}"));
            }
            tray.refresh();
        }
        while let Some(command) = next_command() {
            match tray.dispatch(command) {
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
