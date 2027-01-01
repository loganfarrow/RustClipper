//! Win32 tray icon, menu, notifications and shortcuts.
use super::wide;
use crate::{
    ui::{CLIPS, COLORS, Controls, OPEN, QUIT, Row, SAVE, color, command, menu, pixel, tip},
    *,
};
use std::{
    mem::size_of,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::*,
    System::LibraryLoader::GetModuleHandleW,
    UI::{Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
};
const CLASS: &str = "RustClipper.Tray.v1";
const TRAY: u32 = WM_APP + 21;
const CONTROL: u32 = WM_APP + 22;
pub fn signal(arg: &str) {
    let cmd = command(arg);
    unsafe {
        let h = FindWindowW(wide(CLASS).as_ptr(), null());
        if !h.is_null() {
            PostMessageW(h, CONTROL, cmd, 0);
        }
    }
}

// Use a real top-level hidden window so the icon can return after an Explorer restart.
unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        TRAY if matches!(l as u32, WM_RBUTTONUP | WM_LBUTTONUP) => {
            PostMessageW(hwnd, CONTROL, OPEN, 0);
            0
        }
        WM_HOTKEY => {
            PostMessageW(hwnd, CONTROL, w, 0);
            0
        }
        WM_CLOSE => {
            PostMessageW(hwnd, CONTROL, QUIT, 0);
            0
        }
        WM_ENDSESSION if w != 0 => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}
fn put<const N: usize>(buf: &mut [u16; N], s: &str) {
    buf.fill(0);
    for (d, ch) in buf.iter_mut().take(N - 1).zip(s.encode_utf16()) {
        *d = ch
    }
}
fn icon(rgb: [u8; 3]) -> HICON {
    let mut pixels = [0u8; 32 * 32 * 4];
    let mut mask = [0xffu8; 32 * 4];
    for y in 0..32usize {
        for x in 0..32usize {
            let Some([red, green, blue]) = pixel(x, y, rgb) else {
                continue;
            };
            mask[4 * y + x / 8] &= !(1u8 << (7 - x % 8));
            let n = (y * 32 + x) * 4;
            pixels[n..n + 4].copy_from_slice(&[blue, green, red, 255]);
        }
    }
    unsafe { CreateIcon(null_mut(), 32, 32, 1, 32, mask.as_ptr(), pixels.as_ptr()) }
}
struct Tray {
    h: HWND,
    controls: Controls,
    icons: [HICON; 3],
    tooltip: String,
    save_hotkey: bool,
    menu_hotkey: bool,
    added: bool,
}
fn text(m: HMENU, cmd: usize, s: &str, flags: u32) {
    unsafe {
        AppendMenuW(m, flags, cmd, wide(s).as_ptr());
    }
}
fn append(m: HMENU, rows: &[Row]) {
    let join = |label: &str, hint: &str| {
        if hint.is_empty() {
            label.to_string()
        } else {
            format!("{label}\t{hint}")
        }
    };
    for row in rows {
        match row {
            Row::Note(s) => text(m, 0, s, MF_GRAYED),
            Row::Line => text(m, 0, "", MF_SEPARATOR),
            Row::Item { id, label, hint } => text(m, *id, &join(label, hint), MF_STRING),
            Row::Choices {
                base,
                label,
                hint,
                current,
                options,
            } => {
                let child = unsafe { CreatePopupMenu() };
                for (i, option) in options.iter().enumerate() {
                    let flags = if *current == Some(i) { MF_CHECKED } else { 0 };
                    text(child, base + i, option, flags);
                }
                text(m, child as usize, &join(label, hint), MF_POPUP);
            }
            Row::Group { label, rows } => {
                let child = unsafe { CreatePopupMenu() };
                append(child, rows);
                text(m, child as usize, label, MF_POPUP);
            }
        }
    }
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
        unsafe {
            Shell_NotifyIconW(NIM_MODIFY, &d);
        }
    }
    fn refresh(&mut self) {
        let (st, notice) = self.controls.status();
        let tip = tip(&self.controls.cfg, &st);
        if !self.added || self.tooltip != tip {
            let mut d = self.data();
            d.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
            d.uCallbackMessage = TRAY;
            d.hIcon = self.icons[color(&self.controls.cfg, &st)];
            put(&mut d.szTip, &tip);
            self.added = unsafe {
                Shell_NotifyIconW(if self.added { NIM_MODIFY } else { NIM_ADD }, &d) != 0
            };
            self.tooltip = tip;
        }
        if let Some((ok, msg)) = notice {
            self.balloon(ok, &msg)
        }
    }
    fn menu(&self) -> usize {
        let st = self.controls.shared.lock().unwrap().clone();
        let key = if self.save_hotkey { "Alt+F10" } else { "" };
        unsafe {
            let m = CreatePopupMenu();
            append(m, &menu(&self.controls.cfg, &st, key));
            let mut p = POINT::default();
            GetCursorPos(&mut p);
            SetForegroundWindow(self.h);
            let choice = TrackPopupMenu(
                m,
                TPM_RIGHTBUTTON | TPM_NONOTIFY | TPM_RETURNCMD,
                p.x,
                p.y,
                0,
                self.h,
                null(),
            );
            PostMessageW(self.h, WM_NULL, 0, 0);
            DestroyMenu(m);
            choice as usize
        }
    }
    fn dispatch(&mut self, mut id: usize) -> Result<bool> {
        if id == OPEN {
            id = self.menu();
        }
        self.controls.dispatch(id)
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
pub fn run(cfg: Settings, shared: Shared, tx: mpsc::Sender<Action>, show: bool) -> Result<()> {
    unsafe {
        let class = wide(CLASS);
        let inst = GetModuleHandleW(null());
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: inst,
            lpszClassName: class.as_ptr(),
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            bail!("Could not register tray window")
        }
        let h = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class.as_ptr(),
            wide("RustClipper").as_ptr(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            null_mut(),
            null_mut(),
            inst,
            null(),
        );
        if h.is_null() {
            bail!("Could not create the tray window")
        }
        let taskbar = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
        let save_hotkey =
            RegisterHotKey(h, SAVE as i32, MOD_ALT | MOD_NOREPEAT, VK_F10 as u32) != 0;
        let menu_hotkey = RegisterHotKey(h, OPEN as i32, MOD_ALT | MOD_NOREPEAT, b'Z' as u32) != 0;
        let mut tray = Tray {
            h,
            controls: Controls { cfg, shared, tx },
            icons: COLORS.map(icon),
            tooltip: String::new(),
            save_hotkey,
            menu_hotkey,
            added: false,
        };
        tray.refresh();
        log(format!(
            "Tray added={}  Alt+F10={}  Alt+Z={}",
            tray.added, tray.save_hotkey, tray.menu_hotkey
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
            PostMessageW(h, CONTROL, OPEN, 0);
        }
        SetTimer(h, 1, 500, None);
        let mut m = MSG::default();
        while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
            let cmd = match m.message {
                WM_HOTKEY | CONTROL => m.wParam,
                TRAY if matches!(m.lParam as u32, WM_RBUTTONUP | WM_LBUTTONUP) => OPEN,
                TRAY if m.lParam as u32 == NIN_BALLOONUSERCLICK => CLIPS,
                WM_TIMER => {
                    tray.refresh();
                    continue;
                }
                x if x == taskbar => {
                    tray.added = false;
                    tray.refresh();
                    continue;
                }
                _ => {
                    TranslateMessage(&m);
                    DispatchMessageW(&m);
                    continue;
                }
            };
            match tray.dispatch(cmd) {
                Ok(true) => tray.refresh(),
                Ok(false) => break,
                Err(e) => tray.balloon(false, &e.to_string()),
            }
        }
        KillTimer(h, 1);
        UnregisterHotKey(h, 1);
        UnregisterHotKey(h, 2);
        Shell_NotifyIconW(NIM_DELETE, &tray.data());
        for ic in tray.icons {
            DestroyIcon(ic);
        }
        DestroyWindow(h);
    }
    Ok(())
}
