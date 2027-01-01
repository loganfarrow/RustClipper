//! Controls shared by every system: what the menu says and what each choice does.
use super::*;

pub const OPEN: usize = 1;
pub const SAVE: usize = 2;
pub const PAUSE: usize = 3;
pub const QUIT: usize = 4;
pub const MIC: usize = 5;
pub const CLIPS: usize = 7;
pub const ALL: usize = 8;
pub const LOG: usize = 9;
pub const PAUSE_ONLY: usize = 10;
pub const RESUME: usize = 11;
const MINUTES: &[u32] = &[1, 2, 5, 10, 15, 20, 30, 60];
const SIZES: &[u32] = &[1080, 1440, 2160];
const QUALITY: &[u32] = &[30, 25, 21];
const RATE: &[u32] = &[30, 60];
const SAVE_RECENT: &[u32] = &[30, 60, 120, 300, 600];
/// Recording, paused, needs attention.
pub const COLORS: [[u8; 3]; 3] = [[83, 238, 175], [186, 196, 210], [255, 180, 73]];

pub fn command(arg: &str) -> usize {
    match arg {
        "--save" => SAVE,
        "--pause" => PAUSE_ONLY,
        "--start" => RESUME,
        "--quit" => QUIT,
        _ => OPEN,
    }
}

/// One menu row. `hint` is the short value or shortcut shown beside the label.
#[derive(Debug, PartialEq)]
pub enum Row {
    Note(String),
    Line,
    Item {
        id: usize,
        label: String,
        hint: String,
    },
    /// Options use consecutive ids starting at `base`.
    Choices {
        base: usize,
        label: String,
        hint: String,
        current: Option<usize>,
        options: Vec<String>,
    },
    Group {
        label: String,
        rows: Vec<Row>,
    },
}
fn item(id: usize, label: impl Into<String>, hint: impl Into<String>) -> Row {
    Row::Item {
        id,
        label: label.into(),
        hint: hint.into(),
    }
}
fn choices(
    base: usize,
    label: &str,
    hint: String,
    opts: &[u32],
    current: u32,
    display: impl Fn(u32) -> String,
) -> Row {
    Row::Choices {
        base,
        label: label.into(),
        hint,
        current: opts.iter().position(|&v| v == current),
        options: opts.iter().map(|&v| display(v)).collect(),
    }
}
pub fn clock(seconds: u32) -> String {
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
/// Index into `COLORS`.
pub fn color(s: &Settings, st: &Status) -> usize {
    match st.phase {
        "Recording" if st.sound && (!s.mic || st.mic_live) => 0,
        "Paused" => 1,
        _ => 2,
    }
}
pub fn tip(s: &Settings, st: &Status) -> String {
    format!(
        "RustClipper  •  {}  •  {}\nMic {}  •  Desktop audio {}\n{}",
        st.phase,
        clock(st.seconds.min(s.minutes * 60)),
        mic(s, st),
        if st.sound { "live" } else { "off" },
        if st.saving {
            "Saving clip…"
        } else {
            &st.detail
        }
    )
}
pub fn menu(s: &Settings, st: &Status, save_key: &str) -> Vec<Row> {
    let mut rows = vec![
        Row::Note(format!(
            "RustClipper    •    {}    {}",
            st.phase,
            clock(st.seconds.min(s.minutes * 60))
        )),
        Row::Note(format!(
            "AV1    {}    {:.2} GB buffered",
            s.screen(),
            st.bytes as f64 / 1e9
        )),
    ];
    if matches!(st.phase, "Retrying" | "Waiting") || st.detail.contains("unavailable") {
        rows.push(Row::Note(st.detail.chars().take(78).collect()));
    }
    let mut recent: Vec<_> = SAVE_RECENT
        .iter()
        .enumerate()
        .filter(|(_, n)| **n <= s.minutes * 60)
        .map(|(i, &n)| {
            let label = if n < 60 {
                format!("Last {n} seconds")
            } else {
                format!("Last {} min", n / 60)
            };
            item(100 + i, label, "")
        })
        .collect();
    recent.push(item(ALL, "Everything still buffered", ""));
    rows.extend([
        Row::Line,
        item(SAVE, format!("Save last {} min", s.minutes), save_key),
        Row::Group {
            label: "Save a different length".into(),
            rows: recent,
        },
        item(CLIPS, "Open clips folder", ""),
        Row::Line,
        item(
            MIC,
            format!("{} microphone", if s.mic { "Mute" } else { "Unmute" }),
            mic(s, st),
        ),
        item(
            PAUSE,
            if s.active {
                "Pause recording"
            } else {
                "Resume recording"
            },
            "",
        ),
        Row::Line,
        choices(
            20,
            "Replay length",
            format!("{} min", s.minutes),
            MINUTES,
            s.minutes,
            |v| format!("{v} min"),
        ),
        choices(
            40,
            "Resolution",
            format!("{}p", s.height),
            SIZES,
            s.height,
            |h| format!("{} × {h}", h * 16 / 9),
        ),
        choices(
            50,
            "Frame rate",
            format!("{} fps", s.fps),
            RATE,
            s.fps,
            |v| format!("{v} fps"),
        ),
        choices(
            60,
            "Video quality",
            String::new(),
            QUALITY,
            s.quality,
            |v| {
                match v {
                    30 => "Smaller files",
                    25 => "Balanced",
                    _ => "More detail",
                }
                .into()
            },
        ),
        Row::Line,
        item(LOG, "Open recorder log", ""),
        item(QUIT, "Quit and discard unsaved replay", ""),
    ]);
    rows
}
/// Color of one pixel in the 32 × 32 tray icon, or None outside the badge.
pub fn pixel(x: usize, y: usize, rgb: [u8; 3]) -> Option<[u8; 3]> {
    let dx = x as f64 - 15.5;
    let dy = y as f64 - 15.5;
    let r = (dx * dx + dy * dy).sqrt();
    if r > 15.5 {
        return None;
    }
    Some(
        if r < 5.5
            || (9.0..=12.2).contains(&r) && !(dx < 0.0 && dy < 0.0 && dy > dx * 0.85)
            || ((5..=12).contains(&x) && (5..=11).contains(&y) && x + y <= 17)
        {
            rgb
        } else {
            [22, 28, 37]
        },
    )
}

pub struct Controls {
    pub cfg: Settings,
    pub shared: Shared,
    pub tx: mpsc::Sender<Action>,
}
impl Controls {
    pub fn status(&self) -> (Status, Option<(bool, String)>) {
        let mut g = self.shared.lock().unwrap();
        let notice = g.notice.take();
        (g.clone(), notice)
    }
    /// Returns false when the app should quit.
    pub fn dispatch(&mut self, id: usize) -> Result<bool> {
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
            CLIPS => {
                fs::create_dir_all(next.clips())?;
                os::open(&next.clips());
                return Ok(true);
            }
            LOG => {
                os::open(&state_dir().join("RustClipper.log"));
                return Ok(true);
            }
            20..=27 => next.minutes = MINUTES[id - 20],
            40..=42 => next.height = SIZES[id - 40],
            50..=51 => next.fps = RATE[id - 50],
            60..=62 => next.quality = QUALITY[id - 60],
            _ => return Ok(true),
        }
        if next != self.cfg {
            next.save()?;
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn menu_marks_current_settings_and_hides_longer_saves() {
        let s = Settings {
            minutes: 2,
            height: 1440,
            ..Default::default()
        };
        let rows = menu(&s, &Status::default(), "Alt+F10");
        assert!(rows.contains(&item(SAVE, "Save last 2 min", "Alt+F10")));
        let Some(Row::Group { rows: recent, .. }) =
            rows.iter().find(|r| matches!(r, Row::Group { .. }))
        else {
            panic!("No recent saves")
        };
        assert_eq!(recent.len(), 4, "30 s, 1 min, 2 min and everything");
        let picked: Vec<_> = rows
            .iter()
            .filter_map(|r| match r {
                Row::Choices { base, current, .. } => Some(base + current.unwrap()),
                _ => None,
            })
            .collect();
        assert_eq!(picked, [21, 41, 51, 61]);
    }
}
