//! The tray icon, its menu and the keyboard shortcuts.
use crate::{
    ui::{self, Command, Controls, Row},
    *,
};
use std::collections::VecDeque;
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
