//! Global save shortcut. X11 grabs a key. Wayland asks the desktop to assign one.
use super::{portal::register, ui, wait};
use crate::{Result, log, ui::Command};
use anyhow::{Context, bail};
use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
use futures_util::StreamExt;
use std::{
    sync::{Arc, Mutex, mpsc::Sender},
    thread,
    time::Duration,
};
use x11rb::{
    connection::Connection,
    protocol::{
        Event,
        xproto::{ConnectionExt, GrabMode, ModMask},
    },
};

const F10: u32 = 0xffc7;
const FOREVER: Duration = Duration::from_secs(u32::MAX as u64);
/// The shortcut in use, in the desktop's own words. Empty until one is available.
pub type Name = Arc<Mutex<String>>;

pub fn start(events: Sender<ui::Event>) -> Name {
    let name = Name::default();
    let shown = name.clone();
    thread::spawn(move || {
        let result = if super::wayland() {
            register();
            wait(FOREVER, portal(&events, &shown)).and_then(|r| r)
        } else {
            x11(&events, &shown)
        };
        shown.lock().unwrap().clear();
        if let Err(e) = result {
            log(format!("Save shortcut unavailable: {e:#}"));
        }
    });
    name
}
fn x11(events: &Sender<ui::Event>, shown: &Name) -> Result<()> {
    let (conn, screen) = x11rb::connect(None)?;
    let setup = conn.setup();
    let root = setup.roots[screen].root;
    let first = setup.min_keycode;
    let map = conn
        .get_keyboard_mapping(first, setup.max_keycode - first + 1)?
        .reply()?;
    let key = map
        .keysyms
        .chunks(map.keysyms_per_keycode.max(1) as usize)
        .position(|k| k.contains(&F10))
        .context("No F10 key")? as u8
        + first;
    // GNOME uses Alt+F10 to maximize windows, so keep a second choice.
    let choices = [
        ("Alt+F10", ModMask::M1),
        ("Alt+Shift+F10", ModMask::M1 | ModMask::SHIFT),
    ];
    // Caps Lock and Num Lock count as modifiers.
    let locks = [
        ModMask::default(),
        ModMask::LOCK,
        ModMask::M2,
        ModMask::LOCK | ModMask::M2,
    ];
    let taken = choices.iter().find(|(_, mods)| {
        let ok = locks.iter().all(|&lock| {
            conn.grab_key(
                false,
                root,
                *mods | lock,
                key,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .is_ok_and(|c| c.check().is_ok())
        });
        if !ok {
            for &lock in &locks {
                let _ = conn.ungrab_key(key, root, *mods | lock);
            }
        }
        ok
    });
    let Some((name, _)) = taken else {
        bail!("Alt+F10 and Alt+Shift+F10 belong to other apps")
    };
    conn.flush()?;
    *shown.lock().unwrap() = (*name).into();
    log(format!("{name} saves a clip"));
    // Holding the key sends release and press pairs with the same timestamp.
    let mut released = None;
    loop {
        match conn.wait_for_event()? {
            Event::KeyRelease(e) => released = Some(e.time),
            Event::KeyPress(e) if released != Some(e.time) => {
                events.send(ui::Event::Run(Command::SaveReplay))?
            }
            _ => {}
        }
    }
}
async fn portal(events: &Sender<ui::Event>, shown: &Name) -> Result<()> {
    let proxy = GlobalShortcuts::new()
        .await
        .context("This desktop has no shortcut portal")?;
    let session = proxy.create_session(Default::default()).await?;
    let mut pressed = proxy.receive_activated().await?;
    let save = NewShortcut::new("save", "Save the replay").preferred_trigger("ALT+F10");
    let bound = proxy
        .bind_shortcuts(&session, &[save], None, Default::default())
        .await?
        .response()?;
    let name = bound
        .shortcuts()
        .iter()
        .find(|s| s.id() == "save")
        .map(|s| s.trigger_description().to_string())
        .context("The desktop assigned no shortcut")?;
    log(format!("Desktop shortcut assigned: {name}"));
    *shown.lock().unwrap() = name;
    while let Some(e) = pressed.next().await {
        if e.shortcut_id() == "save" {
            events.send(ui::Event::Run(Command::SaveReplay))?;
        }
    }
    bail!("The desktop closed the shortcut session")
}
