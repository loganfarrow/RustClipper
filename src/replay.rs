use super::*;
use std::process::{Command, Stdio};

pub const RESERVE: u64 = 10_000_000_000;
/// Seconds in each piece. FFmpeg cuts them to exactly this length.
pub const STEP: u32 = 2;
const EXTRA: u64 = 6_000;

struct Chunk {
    path: PathBuf,
    /// The FFmpeg run that made it, named after its start time in milliseconds.
    run: u64,
    /// Pieces with the same format share a clip.
    format: String,
    /// When the last frame was on screen, not when the file closed.
    end: u64,
    expires: u64,
    bytes: u64,
}
/// Read the run, format and position from a name like `RustClipper-1798762274499-3840x2160x60-00000001.mkv`.
fn parse(path: &Path) -> Option<(u64, &str, u64)> {
    let name = path.file_name()?.to_str()?;
    let name = name.strip_prefix("RustClipper-")?.strip_suffix(".mkv")?;
    let (run, rest) = name.split_once('-')?;
    let (format, seq) = rest.split_once('-')?;
    Some((run.parse().ok()?, format, seq.parse().ok()?))
}
#[derive(Default)]
pub struct Ring {
    chunks: Vec<Chunk>,
}
impl Ring {
    pub fn add(&mut self, path: PathBuf, minutes: u32) -> Result<()> {
        let (run, format, seq) = parse(&path).context("Segment name")?;
        let bytes = path.metadata()?.len();
        ensure!(bytes > 0, "Empty video segment");
        let end = run + (seq + 1) * STEP as u64 * 1000;
        self.chunks.push(Chunk {
            format: format.into(),
            path,
            run,
            end,
            expires: end + minutes as u64 * 60_000 + EXTRA,
            bytes,
        });
        Ok(())
    }
    pub fn extend(&mut self, minutes: u32) {
        // Shorter replay settings affect new chunks only. Never trim on Apply.
        for c in &mut self.chunks {
            c.expires = c.expires.max(c.end + minutes as u64 * 60_000 + EXTRA);
        }
    }
    pub fn sweep(&mut self, now: u64) {
        self.chunks.retain(|c| {
            now < c.expires
                || fs::remove_file(&c.path).is_err_and(|e| e.kind() != std::io::ErrorKind::NotFound)
        })
    }
    pub fn stats(&self) -> (u32, u64) {
        (
            self.chunks.len() as u32 * STEP,
            self.chunks.iter().map(|c| c.bytes).sum(),
        )
    }
    /// The buffer holds every frame up to this time.
    pub fn end(&self) -> u64 {
        self.chunks.last().map_or(0, |c| c.end)
    }
    /// Set aside the last `seconds` before `at`, or everything, in a job folder that outlives the buffer.
    pub fn pin(&self, dir: &Path, seconds: Option<u32>, at: u64) -> Result<PathBuf> {
        let from = seconds.map_or(0, |s| at.saturating_sub(s as u64 * 1000));
        let mut selected: Vec<_> = self.chunks.iter().filter(|c| c.end > from).collect();
        // The newest piece can run past `at`. Drop the oldest to keep the length.
        let limit = seconds.map_or(usize::MAX, |s| s.div_ceil(STEP) as usize);
        selected.drain(..selected.len().saturating_sub(limit));
        ensure!(!selected.is_empty(), "The replay is still filling");

        let id = win::stamp();
        let making = dir.join(format!("building-{id}"));
        let ready = dir.join(format!("save-{id}"));
        fs::create_dir_all(&making)?;
        let work = || -> Result<()> {
            for (i, part) in selected.chunk_by(|a, b| a.format == b.format).enumerate() {
                let mut list = String::new();
                for (n, c) in part.iter().enumerate() {
                    let name = c.path.file_name().context("Segment name")?;
                    let copy = making.join(name);
                    // A link is instant and takes no space. Other drives and file systems need a copy.
                    fs::hard_link(&c.path, &copy)
                        .or_else(|_| fs::copy(&c.path, &copy).map(drop))
                        .context("Setting the replay aside")?;
                    list += &format!("file '{}'\n", name.display());
                    // The last piece of a run can be cut short. Let it keep its own length.
                    if part.get(n + 1).is_some_and(|next| next.run == c.run) {
                        list += &format!("duration {STEP}\n");
                    }
                }
                let mut file = fs::File::create(making.join(format!("part-{:02}.txt", i + 1)))?;
                file.write_all(list.as_bytes())?;
                file.sync_all()?;
            }
            Ok(fs::rename(&making, &ready)?)
        };
        if let Err(e) = work() {
            let _ = fs::remove_dir_all(&making);
            return Err(e);
        }
        Ok(ready)
    }
}

/// Pick up after a crash or restart. Returns saves that still need exporting.
pub fn recover(dir: &Path, ring: &mut Ring, minutes: u32) -> Result<Vec<PathBuf>> {
    let (mut files, mut jobs) = (vec![], vec![]);
    for path in fs::read_dir(dir)?.flatten().map(|f| f.path()) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if name.starts_with("building-") {
            let _ = fs::remove_dir_all(&path);
        } else if name.starts_with("save-") {
            jobs.push(path);
        } else if let Some((run, _, seq)) = parse(&path) {
            files.push((run, seq, path));
        }
    }
    files.sort();
    jobs.sort();
    for (i, (run, seq, path)) in files.iter().enumerate() {
        // FFmpeg only starts a piece after it finishes the one before.
        let finished = files
            .get(i + 1)
            .is_some_and(|(r, n, _)| (*r, *n) == (*run, seq + 1));
        if !finished || ring.add(path.clone(), minutes).is_err() {
            let _ = fs::remove_file(path);
        }
    }
    ring.sweep(now_ms());
    if !ring.chunks.is_empty() {
        log(format!("Recovered {} pieces", ring.chunks.len()));
    }
    Ok(jobs)
}

/// Join each part of a pinned save into an MP4 in the clips folder, then delete the job.
pub fn export(ffmpeg: &Path, clips: &Path, job: &Path) -> Result<Vec<PathBuf>> {
    let name = job.file_name().context("Save folder")?.to_string_lossy();
    let id = name.strip_prefix("save-").context("Save folder")?;
    let (mut lists, mut total) = (vec![], 0);
    for file in fs::read_dir(job)? {
        let file = file?;
        total += file.path().metadata()?.len();
        if file.path().extension().is_some_and(|e| e == "txt") {
            lists.push(file.path());
        }
    }
    lists.sort();
    ensure!(!lists.is_empty(), "No video segments");
    ensure!(
        win::free(clips)? > RESERVE + total,
        "Insufficient disk space for clip"
    );
    let mut saved = vec![];
    for (i, list) in lists.iter().enumerate() {
        let part = if lists.len() == 1 {
            String::new()
        } else {
            format!(" - Part {:02}", i + 1)
        };
        let out = clips.join(format!("RustClipper {id}{part}.mp4"));
        // An interrupted export may have finished some parts already.
        if !out.exists() {
            let tmp = list.with_extension("mp4");
            // Without -xerror, FFmpeg reports success after skipping a damaged piece.
            let output = win::spawn(
                Command::new(ffmpeg)
                    .args(["-nostdin", "-y", "-hide_banner", "-loglevel", "error"])
                    .args(["-xerror", "-f", "concat", "-i"])
                    .arg(list)
                    .args(["-map", "0:v:0", "-map", "0:a:0", "-c", "copy"])
                    .args(["-movflags", "+faststart"])
                    .arg(&tmp)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped()),
            )?
            .wait_with_output()?;
            ensure!(
                output.status.success(),
                "FFmpeg save failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            fs::rename(tmp, &out)?;
        }
        saved.push(out);
    }
    // If this fails, the next launch finds the finished clips and tries again.
    let _ = fs::remove_dir_all(job);
    Ok(saved)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn temp(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("RustClipper-{name}-{}", now_ms()));
        fs::create_dir(&dir).unwrap();
        dir
    }
    fn chunk(dir: &Path, run: u64, format: &str, seq: u64) -> PathBuf {
        let path = dir.join(format!("RustClipper-{run}-{format}-{seq:08}.mkv"));
        fs::write(&path, [1u8, 2, 3]).unwrap();
        path
    }
    #[test]
    fn expiration_does_not_delete_a_pending_save() {
        let dir = temp("pinned");
        let mut ring = Ring::default();
        let clip = chunk(&dir, 0, "4x4x60", 0);
        ring.add(clip.clone(), 10).unwrap();
        assert_eq!(ring.end(), 2000);
        let job = ring.pin(&dir, Some(600), 2000).unwrap();
        ring.sweep(601_999);
        assert!(clip.is_file());
        ring.sweep(602_000 + EXTRA);
        assert!(!clip.exists());
        let kept = job.join("RustClipper-0-4x4x60-00000000.mkv");
        assert_eq!(fs::read(kept).unwrap(), [1u8, 2, 3]);
        assert_eq!(recover(&dir, &mut ring, 10).unwrap(), [job]);
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn a_save_keeps_the_newest_pieces_and_splits_between_formats() {
        let dir = temp("parts");
        let mut ring = Ring::default();
        for (run, format, seq) in [
            (0, "4x4x30", 0),
            (0, "4x4x30", 1),
            (4_000, "4x4x60", 0),
            (4_000, "4x4x60", 1),
            (10_000, "4x4x60", 0),
            (10_000, "4x4x60", 1),
        ] {
            ring.add(chunk(&dir, run, format, seq), 10).unwrap();
        }
        let list = |job: &Path, n| fs::read_to_string(job.join(format!("part-{n:02}.txt")));
        // The key press falls inside the last piece, which ends at 14 s.
        let job = ring.pin(&dir, Some(6), 13_000).unwrap();
        assert_eq!(
            list(&job, 1).unwrap(),
            "file 'RustClipper-4000-4x4x60-00000001.mkv'\n\
             file 'RustClipper-10000-4x4x60-00000000.mkv'\nduration 2\n\
             file 'RustClipper-10000-4x4x60-00000001.mkv'\n"
        );
        assert!(list(&job, 2).is_err());
        fs::remove_dir_all(job).unwrap();
        let job = ring.pin(&dir, None, 13_000).unwrap();
        assert_eq!(list(&job, 1).unwrap().matches("file").count(), 2);
        assert_eq!(list(&job, 2).unwrap().matches("file").count(), 4);
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn restart_recovers_finished_pieces_only() {
        let dir = temp("recovery");
        let now = now_ms();
        let old = chunk(&dir, now - 3_600_000, "4x4x60", 0);
        chunk(&dir, now - 3_600_000, "4x4x60", 1);
        chunk(&dir, now - 10_000, "4x4x60", 0);
        let unfinished = chunk(&dir, now - 10_000, "4x4x60", 1);
        let other = dir.join("notes.txt");
        fs::write(&other, "mine").unwrap();
        fs::create_dir(dir.join("building-1")).unwrap();
        let mut ring = Ring::default();
        assert!(recover(&dir, &mut ring, 10).unwrap().is_empty());
        assert_eq!(ring.stats(), (2, 3));
        assert!(!old.exists() && !unfinished.exists() && other.exists());
        assert!(!dir.join("building-1").exists());
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn shortening_keeps_existing_audio_and_video() {
        let mut r = Ring::default();
        r.chunks.push(Chunk {
            path: "ignored".into(),
            run: 1,
            format: String::new(),
            bytes: 6,
            end: 0,
            expires: 606_000,
        });
        r.extend(1);
        r.sweep(300_000);
        assert_eq!(r.stats(), (2, 6));
        r.extend(20);
        assert_eq!(r.chunks[0].expires, 1_206_000);
    }
}
