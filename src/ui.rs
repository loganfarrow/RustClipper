use crate::{win::wide, *};
use std::{
    mem::size_of,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::*,
    System::LibraryLoader::GetModuleHandleW,
    UI::{Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
};
const CLASS: &str = "ReplayDesk.Tray.v1";
const TRAY: u32 = WM_APP + 21;
const CONTROL: u32 = WM_APP + 22;
const OPEN: usize = 1;
const SAVE: usize = 2;
const PAUSE: usize = 3;
const QUIT: usize = 4;
const MIC: usize = 5;
const LOGIN: usize = 6;
const CLIPS: usize = 7;
const ALL: usize = 8;
const LOG: usize = 9;
const PAUSE_ONLY: usize = 10;
const RESUME: usize = 11;
const MINUTES: &[u32] = &[1, 2, 5, 10, 15, 20, 30, 60];
const SIZES: &[u32] = &[1080, 1440, 2160];
const QUALITY: &[u32] = &[30, 25, 21];
const RATE: &[u32] = &[30, 60];
const SAVE_RECENT: &[u32] = &[30, 60, 120, 300, 600];
pub fn signal(arg: &str) {
    let cmd = match arg {
        "--save" => SAVE,
        "--pause" => PAUSE_ONLY,
        "--start" => RESUME,
        "--quit" => QUIT,
        _ => OPEN,
    };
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
            let dx = x as f64 - 15.5;
            let dy = y as f64 - 15.5;
            let r = (dx * dx + dy * dy).sqrt();
            if r > 15.5 {
                continue;
            }
            let [red, green, blue] = if r < 5.5
                || (9.0..=12.2).contains(&r) && !(dx < 0.0 && dy < 0.0 && dy > dx * 0.85)
                || ((5..=12).contains(&x) && (5..=11).contains(&y) && x + y <= 17)
            {
                rgb
            } else {
                [22, 28, 37]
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
    cfg: Settings,
    shared: Shared,
    tx: mpsc::Sender<Action>,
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
fn item(m: HMENU, cmd: usize, s: &str) {
    text(m, cmd, s, MF_STRING)
}
fn divider(m: HMENU) {
    text(m, 0, "", MF_SEPARATOR)
}
fn choices(
    m: HMENU,
    title: &str,
    base: usize,
    opts: &[u32],
    current: u32,
    display: impl Fn(u32) -> String,
) {
    let child = unsafe { CreatePopupMenu() };
    for (i, &v) in opts.iter().enumerate() {
        text(
            child,
            base + i,
            &display(v),
            if current == v { MF_CHECKED } else { 0 },
        )
    }
    text(m, child as usize, title, MF_POPUP);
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
        put(&mut d.szInfoTitle, "Rust Clipper");
        put(&mut d.szInfo, msg);
        unsafe {
            Shell_NotifyIconW(NIM_MODIFY, &d);
        }
    }
    fn refresh(&mut self) {
        let (st, notice) = {
            let mut g = self.shared.lock().unwrap();
            let n = g.notice.take();
            (g.clone(), n)
        };
        let tip = format!(
            "Rust Clipper  •  {}  •  {}\nMic {}  •  Desktop audio {}\n{}",
            st.phase,
            clock(st.seconds.min(self.cfg.minutes * 60)),
            mic(&self.cfg, &st),
            if st.sound { "live" } else { "off" },
            if st.saving {
                "Saving clip…"
            } else {
                &st.detail
            }
        );
        if !self.added || self.tooltip != tip {
            let mut d = self.data();
            d.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
            d.uCallbackMessage = TRAY;
            d.hIcon = self.icons[match st.phase {
                "Recording" if st.sound && (!self.cfg.mic || st.mic_live) => 0,
                "Paused" => 1,
                _ => 2,
            }];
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
        let s = &self.cfg;
        let st = self.shared.lock().unwrap().clone();
        unsafe {
            let m = CreatePopupMenu();
            text(
                m,
                0,
                &format!(
                    "Rust Clipper    •    {}    {}",
                    st.phase,
                    clock(st.seconds.min(s.minutes * 60))
                ),
                MF_GRAYED,
            );
            text(
                m,
                0,
                &format!(
                    "AV1    {}    {:.2} GB buffered",
                    s.screen(),
                    st.bytes as f64 / 1e9
                ),
                MF_GRAYED,
            );
            if st.phase == "Retrying" || st.detail.contains("unavailable") {
                text(
                    m,
                    0,
                    &st.detail.chars().take(78).collect::<String>(),
                    MF_GRAYED,
                );
            }
            divider(m);
            item(m, SAVE, &format!("Save last {} min\tAlt+F10", s.minutes));
            let recent = CreatePopupMenu();
            for (i, &n) in SAVE_RECENT.iter().enumerate() {
                if n <= s.minutes * 60 {
                    item(
                        recent,
                        100 + i,
                        &if n < 60 {
                            format!("Last {n} seconds")
                        } else {
                            format!("Last {} min", n / 60)
                        },
                    );
                }
            }
            item(recent, ALL, "Everything still buffered");
            text(m, recent as usize, "Save a different length", MF_POPUP);
            item(m, CLIPS, "Open clips folder");
            divider(m);
            item(
                m,
                MIC,
                &format!(
                    "{} microphone\t{}",
                    if s.mic { "Mute" } else { "Unmute" },
                    mic(s, &st)
                ),
            );
            item(
                m,
                PAUSE,
                if s.active {
                    "Pause recording"
                } else {
                    "Resume recording"
                },
            );
            divider(m);
            choices(
                m,
                &format!("Replay length\t{} min", s.minutes),
                20,
                MINUTES,
                s.minutes,
                |v| format!("{v} min"),
            );
            choices(
                m,
                &format!("Resolution\t{}p", s.height),
                40,
                SIZES,
                s.height,
                |h| format!("{} × {h}", h * 16 / 9),
            );
            choices(
                m,
                &format!("Frame rate\t{} fps", s.fps),
                50,
                RATE,
                s.fps,
                |v| format!("{v} fps"),
            );
            choices(m, "Video quality", 60, QUALITY, s.quality, |v| {
                match v {
                    30 => "Smaller files",
                    25 => "Balanced",
                    _ => "More detail",
                }
                .into()
            });
            text(
                m,
                LOGIN,
                "Start at sign-in",
                if s.login { MF_CHECKED } else { 0 },
            );
            divider(m);
            item(m, LOG, "Open recorder log");
            item(m, QUIT, "Quit and discard unsaved replay");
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
        let mut next = self.cfg.clone();
        match id {
            QUIT => return Ok(false),
            SAVE | ALL | 100..=104 => {
                let seconds = match id {
                    SAVE => next.minutes * 60,
                    ALL => 0,
                    _ => SAVE_RECENT[id - 100],
                };
                self.tx.send(Action::Save(seconds))?;
                return Ok(true);
            }
            MIC => next.mic = !next.mic,
            PAUSE => next.active = !next.active,
            PAUSE_ONLY => next.active = false,
            RESUME => next.active = true,
            LOGIN => {
                next.login = !next.login;
                win::login(next.login)?;
            }
            CLIPS => {
                fs::create_dir_all(next.clips())?;
                win::open(&next.clips());
                return Ok(true);
            }
            LOG => {
                win::open(&state_dir().join("replaydesk.log"));
                return Ok(true);
            }
            20..=27 => next.minutes = MINUTES[id - 20],
            40..=42 => next.height = SIZES[id - 40],
            50..=51 => next.fps = RATE[id - 50],
            60..=62 => next.quality = QUALITY[id - 60],
            _ => return Ok(true),
        }
        if next != self.cfg {
            if let Err(e) = next.save() {
                if id == LOGIN {
                    let _ = win::login(self.cfg.login);
                }
                return Err(e);
            }
            self.tx.send(Action::Apply(next.clone()))?;
            self.cfg = next;
            log(format!(
                "Settings / {} / {} min / mic {} / active {}",
                self.cfg.screen(),
                self.cfg.minutes,
                self.cfg.mic,
                self.cfg.active
            ));
        }
        Ok(true)
    }
}
// Some drivers keep the standard replay shortcuts reserved even after disabling
// their overlay. In that case sample only the two shortcut combinations.
fn pressed_edges(was: &mut [bool; 2], now: [bool; 2]) -> Option<usize> {
    let first = now[0] && !was[0];
    let second = now[1] && !was[1];
    *was = now;
    if first {
        Some(SAVE)
    } else if second {
        Some(OPEN)
    } else {
        None
    }
}
fn fallback(tray: &Tray, was: &mut [bool; 2]) -> Option<usize> {
    let down = |key: u16| unsafe { GetAsyncKeyState(key as i32) < 0 };
    let alt = down(VK_MENU) && !down(VK_CONTROL) && !down(VK_SHIFT);
    pressed_edges(
        was,
        [
            alt && !tray.save_hotkey && down(VK_F10),
            alt && !tray.menu_hotkey && down(b'Z' as u16),
        ],
    )
}
#[test]
fn hotkeys_fire_once_per_press() {
    let mut held = [false; 2];
    assert_eq!(pressed_edges(&mut held, [true, false]), Some(SAVE));
    assert_eq!(pressed_edges(&mut held, [true, false]), None);
    assert_eq!(pressed_edges(&mut held, [false, false]), None);
    assert_eq!(pressed_edges(&mut held, [false, true]), Some(OPEN));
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
            wide("Rust Clipper").as_ptr(),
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
            shared,
            tx,
            cfg,
            icons: [
                icon([83, 238, 175]),
                icon([186, 196, 210]),
                icon([255, 180, 73]),
            ],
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
        let mut held = [false; 2];
        if !save_hotkey || !menu_hotkey {
            log("Reserved hotkeys use key-state fallback");
            SetTimer(h, 2, 16, None);
        }
        if tray.cfg.active {
            tray.balloon(true,if tray.cfg.mic{"Desktop and microphone capture enabled. Alt+F10 saves a clip. Alt+Z opens controls."}else{"Desktop capture enabled. Microphone muted. Alt+Z opens controls."})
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
                WM_TIMER if m.wParam == 2 => match fallback(&tray, &mut held) {
                    Some(cmd) => cmd,
                    None => continue,
                },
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
        KillTimer(h, 2);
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
