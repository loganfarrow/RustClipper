//! Wayland capture. The desktop shares the screen over PipeWire, which FFmpeg cannot read, so
//! GStreamer passes the pictures on.
use crate::{
    engine::{Hold, Input, Recording, fit, log_errors},
    linux::{APP_ID, Event, Sound, query, spawn},
    ui::Command,
    *,
};
use ashpd::{
    Error,
    desktop::{
        PersistMode, ResponseError,
        global_shortcuts::{GlobalShortcuts, NewShortcut},
        screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType},
    },
};
use futures::{StreamExt, channel::oneshot, executor::block_on, future::select};
use std::{
    process::{self, Child, Stdio},
    sync::mpsc::{Receiver, RecvTimeoutError, Sender},
    thread,
    time::Duration,
};

/// Tell the desktop which app is asking. Older ones work that out on their own.
async fn introduce() -> Result<()> {
    let _ = ashpd::register_host_app(APP_ID.try_into()?).await;
    Ok(())
}

/// A screen the user shares. Dropping it ends the sharing.
struct Share {
    /// Gets the PipeWire node once the user agrees, and disconnects once the user stops sharing.
    node: Receiver<Result<u32>>,
    _open: oneshot::Sender<()>,
}
impl Share {
    /// The dialog can stay open for a while, so it gets a thread.
    fn ask() -> Self {
        let (sender, node) = mpsc::channel();
        let (open, done) = oneshot::channel();
        thread::spawn(move || {
            if let Err(e) = block_on(share(&sender, done)) {
                let _ = sender.send(Err(e));
            }
        });
        Self { node, _open: open }
    }
}
async fn share(node: &Sender<Result<u32>>, done: oneshot::Receiver<()>) -> Result<()> {
    introduce().await?;
    let portal = Screencast::new()
        .await
        .context("This desktop cannot share its screen")?;
    let session = portal.create_session(Default::default()).await?;
    let mut closed = session.receive_closed().await?;
    // The desktop remembers the user's choice under a token and skips the dialog.
    let file = state_dir().join("screen-token");
    let token = fs::read_to_string(&file).ok();
    let options = SelectSourcesOptions::default()
        .set_sources(SourceType::MONITOR)
        .set_cursor_mode(CursorMode::EMBEDDED)
        .set_persist_mode(PersistMode::ExplicitlyRevoked)
        .set_restore_token(token.as_deref());
    portal.select_sources(&session, options).await?.response()?;
    let answer = portal.start(&session, None, Default::default()).await?;
    let streams = match answer.response() {
        Err(Error::Response(ResponseError::Cancelled)) => {
            let why = "Screen sharing was declined";
            bail!(Hold { why, pause: true })
        }
        answer => answer?,
    };
    fs::write(file, streams.restore_token().unwrap_or_default())?;
    let stream = streams.streams().first().context("No screen was shared")?;
    node.send(Ok(stream.pipe_wire_node_id()))?;
    select(closed.next(), done).await;
    let _ = session.close().await;
    Ok(())
}

/// The shared screen's size in pixels. The desktop only reports it after scaling.
fn pixels(node: u32) -> Result<(u32, u32)> {
    let dump = query("pw-dump", &[&node.to_string()])?;
    let dump: Vec<serde_json::Value> =
        serde_json::from_slice(&dump).context("Reading the screen size from pw-dump")?;
    let size = dump
        .iter()
        .find(|object| object["id"] == node)
        .map(|object| &object["info"]["params"]["EnumFormat"][0]["size"])
        .context("The shared screen is gone")?;
    let size = size.get("default").unwrap_or(size);
    let side = |name| size[name].as_u64().context("No size for the screen");
    Ok((side("width")? as u32, side("height")? as u32))
}

/// A screen can be shared only once per recording. On Sway, reading it again freezes.
static ASKED: Mutex<Option<Share>> = Mutex::new(None);

pub fn record(s: &Settings) -> Result<Recording> {
    let mut asked = ASKED.lock().unwrap();
    let share = asked.get_or_insert_with(Share::ask);
    let node = match share.node.recv_timeout(Duration::from_millis(500)) {
        Err(RecvTimeoutError::Timeout) => {
            let why = "Choose a screen in the sharing dialog";
            bail!(Hold { why, pause: false })
        }
        node => node,
    };
    let share = asked.take().context("No shared screen")?;
    let node = node.context("The desktop stopped sharing")??;

    let (width, height) = pixels(node)?;
    let (w, h) = fit(s, (width, height));
    // The encoder needs an even height. GStreamer pads lines unless the width is a multiple of four,
    // and FFmpeg expects no padding.
    let (w, h) = (w & !3, h & !1);
    let (fps, wait) = (s.fps, 1000 / s.fps);
    // Desktops only send a picture when something changes, so repeat the last one in between.
    // GStreamer exits if the size changes. OpenGL scales and converts the pictures on the GPU.
    let pipeline = format!(
        "-q pipewiresrc path={node} do-timestamp=true keepalive-time={wait} \
         ! videorate skip-to-first=true \
         ! video/x-raw(ANY),framerate={fps}/1,width={width},height={height} \
         ! glupload ! glcolorconvert ! glcolorscale \
         ! video/x-raw(memory:GLMemory),format=RGBA,width={w},height={h},pixel-aspect-ratio=1/1 \
         ! glcolorconvert ! video/x-raw(memory:GLMemory),format=NV12,colorimetry=bt709 \
         ! gldownload ! video/x-raw,format=NV12 \
         ! queue max-size-buffers=2 leaky=downstream ! fdsink sync=false"
    );
    let gst = spawn(
        process::Command::new("gst-launch-1.0")
            .args(pipeline.split_whitespace())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )?;
    let mut stream = Stream {
        gst,
        share,
        sound: Sound::new(s),
    };
    if let Some(errors) = stream.gst.stderr.take() {
        log_errors("GStreamer", errors);
    }
    let pictures = stream.gst.stdout.take().context("GStreamer pipe")?;
    // The input rate only sets the precision of the clock. Arrival times decide when each picture
    // was on screen, and the output rate evens them out.
    let input = format!(
        "-probesize 32 -analyzeduration 0 -use_wallclock_as_timestamps 1 \
         -f rawvideo -pixel_format nv12 -color_range tv -colorspace bt709 -color_trc bt709 \
         -color_primaries bt709 -framerate 1000 -video_size {w}x{h} -i pipe:"
    );
    let video = format!("[0]hwupload_cuda[v] -r {fps} -fps_mode cfr");
    let (ffmpeg, format) = stream
        .sound
        .record(s, (w, h), &input, &video, pictures.into())?;
    Ok(Recording {
        id: stream.sound.id,
        ffmpeg,
        format,
        input: Box::new(stream),
    })
}
struct Stream {
    gst: Child,
    share: Share,
    sound: Sound,
}
impl Input for Stream {
    fn check(&mut self, s: &Settings) -> Result<(bool, bool)> {
        let exit = self.gst.try_wait()?;
        // GStreamer can notice the end of the sharing before the desktop announces it.
        let patience = Duration::from_secs(exit.is_some().into());
        if let Err(RecvTimeoutError::Disconnected) = self.share.node.recv_timeout(patience) {
            let why = "Screen sharing was stopped";
            bail!(Hold { why, pause: true })
        }
        if let Some(exit) = exit {
            bail!("GStreamer exited ({exit})")
        }
        self.sound.check(s)
    }
    fn stop(&mut self) {
        let _ = self.gst.kill();
    }
}
impl Drop for Stream {
    fn drop(&mut self) {
        self.stop();
        let _ = self.gst.wait();
    }
}

/// Ask the desktop for a shortcut that saves a clip.
pub fn shortcut(events: &Sender<Event>) -> Result<()> {
    block_on(async {
        introduce().await?;
        let portal = GlobalShortcuts::new()
            .await
            .context("This desktop has no shortcuts for apps")?;
        let session = portal.create_session(Default::default()).await?;
        let mut pressed = portal.receive_activated().await?;
        let save = NewShortcut::new("save", "Save the replay").preferred_trigger("ALT+F10");
        let bound = portal
            .bind_shortcuts(&session, &[save], None, Default::default())
            .await?
            .response()?;
        let save = bound.shortcuts().first().context("None was assigned")?;
        events.send(Event::Key(save.trigger_description().into()))?;
        while pressed.next().await.is_some() {
            events.send(Event::Run(Command::SaveReplay))?;
        }
        bail!("The desktop ended it")
    })
}
