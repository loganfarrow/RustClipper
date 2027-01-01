use super::*;
use anyhow::ensure;
use std::{collections::VecDeque, process::Stdio};

pub const RESERVE: u64 = 10_000_000_000;
pub const STEP: u32 = 2;
pub const EXTRA: u64 = 6_000;

pub struct Chunk {
    pub path: PathBuf,
    pub end: u64,
    pub expires: u64,
    pub bytes: u64,
    pub group: u64,
}
#[derive(Default)]
pub struct Ring {
    pub chunks: VecDeque<Chunk>,
}
impl Ring {
    pub fn add(&mut self, path: PathBuf, group: u64, minutes: u32, end: u64) -> Result<()> {
        let bytes = path.metadata()?.len();
        ensure!(bytes > 0, "Empty video segment");
        self.chunks.push_back(Chunk {
            path,
            group,
            bytes,
            end,
            expires: end + minutes as u64 * 60_000 + EXTRA,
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
            if now < c.expires {
                return true;
            }
            if let Err(e) = fs::remove_file(&c.path)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return true;
            }
            false
        })
    }
    pub fn stats(&self) -> (u32, u64) {
        (
            self.chunks.len() as u32 * STEP,
            self.chunks.iter().map(|x| x.bytes).sum(),
        )
    }
    pub fn pin(&self, dir: &Path, seconds: u32, at: u64) -> Result<PathBuf> {
        let mut selected: Vec<_> = self
            .chunks
            .iter()
            .filter(|x| x.end > at.saturating_sub(seconds as u64 * 1000) && x.end <= at + 5000)
            .collect();
        if seconds == 0 {
            selected = self.chunks.iter().collect()
        }
        if selected.is_empty() {
            bail!("The replay is still filling")
        }
        let max = seconds.div_ceil(STEP) as usize;
        if max > 0 && selected.len() > max {
            selected.drain(..selected.len() - max);
        }
        let bytes: u64 = selected.iter().map(|x| x.bytes).sum();
        fs::create_dir_all(dir)?;
        ensure!(
            os::free(dir) > RESERVE + bytes,
            "Saving would use the last 10 GB"
        );
        let id = os::stamp();
        let making = dir.join(format!("building-{id}"));
        let ready = dir.join(format!("save-{id}"));
        ensure!(!ready.exists(), "Already saving this moment");
        fs::create_dir(&making)?;
        let work = (|| -> Result<()> {
            let mut parts: Vec<Vec<String>> = vec![];
            let mut current = None;
            for (i, c) in selected.iter().enumerate() {
                if current != Some(c.group) {
                    parts.push(vec![]);
                    current = Some(c.group);
                }
                let name = format!("clip-{i:06}.mkv");
                let path = making.join(&name);
                fs::hard_link(&c.path, &path)
                    .context("Could not pin buffer (the replay drive must support hard links)")?;
                parts.last_mut().unwrap().push(name);
            }
            let mut file = fs::File::create(making.join("parts.json"))?;
            file.write_all(&serde_json::to_vec(&parts)?)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&making, &ready)?;
            Ok(())
        })();
        if let Err(e) = work {
            clean_job(&making);
            return Err(e);
        }
        Ok(ready)
    }
}
fn own_name(s: &str, prefix: &str, suffix: &str) -> bool {
    s.strip_prefix(prefix)
        .and_then(|n| n.strip_suffix(suffix))
        .is_some_and(|n| {
            !n.is_empty()
                && n.bytes()
                    .all(|b| b.is_ascii_digit() || b == b'-' || b == b' ')
        })
}
fn clean_job(dir: &Path) {
    if let Ok(files) = fs::read_dir(dir) {
        for f in files.flatten() {
            let name = f.file_name();
            let n = name.to_string_lossy();
            if own_name(&n, "clip-", ".mkv")
                || n == "parts.json"
                || n == "concat.txt"
                || own_name(&n, "video-", ".partial")
            {
                let _ = fs::remove_file(f.path());
            }
        }
    }
    let _ = fs::remove_dir(dir);
}
/// Only a segment with a successor is known to have been finalized by FFmpeg.
/// Leave unrelated files alone. Recover within the configured time limit.
pub fn recover(buffer: &Path, ring: &mut Ring, minutes: u32) -> Result<()> {
    let mut files = vec![];
    for f in fs::read_dir(buffer)?.flatten() {
        if !f.file_type()?.is_file() {
            continue;
        }
        let name = f.file_name();
        let Some((run, num)) = name
            .to_str()
            .and_then(|s| s.strip_prefix("RustClipper-"))
            .and_then(|s| s.strip_suffix(".mkv"))
            .and_then(|s| s.split_once('-'))
        else {
            continue;
        };
        if run.len() != 13 || num.len() != 8 {
            continue;
        }
        if let (Ok(id), Ok(seq)) = (run.parse::<u64>(), num.parse::<u64>()) {
            files.push((id, seq, f.path()))
        }
    }
    files.sort();
    let now = now_ms();
    for (idx, (id, seq, path)) in files.iter().enumerate() {
        let m = path.metadata()?;
        let end = m.modified()?.duration_since(UNIX_EPOCH)?.as_millis() as u64;
        let complete = files
            .get(idx + 1)
            .is_some_and(|(g, n, _)| g == id && *n == seq + 1);
        if complete && m.len() > 0 && end <= now && now - end < minutes as u64 * 60_000 + EXTRA {
            ring.add(path.clone(), *id, minutes, end)?;
        } else {
            let _ = fs::remove_file(path);
        }
    }
    if !ring.chunks.is_empty() {
        log(format!(
            "Recovered {} completed rolling segments",
            ring.chunks.len()
        ));
    }
    Ok(())
}
pub fn pending(dir: &Path) -> Vec<PathBuf> {
    let mut jobs = vec![];
    if let Ok(files) = fs::read_dir(dir) {
        for f in files.flatten() {
            if !f.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let n = f.file_name().to_string_lossy().into_owned();
            if own_name(&n, "save-", "") && f.path().join("parts.json").is_file() {
                jobs.push(f.path())
            }
            if own_name(&n, "building-", "") {
                clean_job(&f.path());
            }
        }
    }
    jobs.sort();
    jobs
}
pub fn finish(cfg: &Settings, job: &Path) -> Result<(PathBuf, usize)> {
    let name = job.file_name().context("Save folder")?.to_string_lossy();
    ensure!(own_name(&name, "save-", ""), "Invalid job name");
    let id = &name[5..];
    let parts: Vec<Vec<String>> = serde_json::from_slice(&fs::read(job.join("parts.json"))?)?;
    ensure!(!parts.is_empty(), "No video segments");
    let mut result = None;
    fs::create_dir_all(cfg.clips())?;
    for (i, part) in parts.iter().enumerate() {
        let suffix = if parts.len() == 1 {
            String::new()
        } else {
            format!(" - Part {:02}", i + 1)
        };
        let out = cfg.clips().join(format!("RustClipper {id}{suffix}.mp4"));
        if result.is_none() {
            result = Some(out.clone());
        }
        if out.exists() {
            continue;
        } // Already committed before interruption.
        let mut list = String::new();
        let mut total = 0;
        for file in part {
            ensure!(own_name(file, "clip-", ".mkv"), "Unexpected segment name");
            total += job.join(file).metadata()?.len();
            list.push_str(&format!("file '{file}'\nduration {STEP}.000000\n"));
        }
        ensure!(
            total > 0 && os::free(job) > RESERVE + total,
            "Insufficient disk space for clip"
        );
        fs::write(job.join("concat.txt"), list)?;
        let tmp = job.join(format!("video-{i}.partial"));
        let mut child = os::command(&cfg.ffmpeg)
            .current_dir(job)
            .args([
                "-nostdin",
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "concat",
                "-safe",
                "1",
                "-i",
                "concat.txt",
                "-map",
                "0:v:0",
                "-map",
                "0:a:0",
                "-c",
                "copy",
                "-movflags",
                "+faststart",
                "-f",
                "mp4",
            ])
            .arg(&tmp)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let _job = match os::bind(&mut child) {
            Ok(j) => j,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };
        let output = child.wait_with_output()?;
        ensure!(
            output.status.success(),
            "FFmpeg save failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        ensure!(
            tmp.metadata()?.len() > total / 2,
            "Incomplete clip, preserved original segments"
        );
        // Commit without overwriting another file. Both folders are on the same volume.
        fs::hard_link(&tmp, &out)?;
        fs::remove_file(tmp)?;
    }
    clean_job(job);
    Ok((result.unwrap(), parts.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn expiration_does_not_delete_a_pending_save() {
        let dir = std::env::temp_dir().join(format!("RustClipper-pinned-{}", now_ms()));
        fs::create_dir(&dir).unwrap();
        let mut ring = Ring::default();
        let clip = dir.join("test.mkv");
        fs::write(&clip, [1u8, 2, 3]).unwrap();
        ring.add(clip.clone(), 1, 10, 1000).unwrap();
        let job = ring.pin(&dir, 600, 2000).unwrap();
        ring.sweep(600_999);
        assert!(clip.is_file());
        ring.sweep(601_000 + EXTRA);
        assert!(!clip.exists());
        assert_eq!(fs::read(job.join("clip-000000.mkv")).unwrap(), [1u8, 2, 3]);
        assert_eq!(pending(&dir), vec![job.clone()]);
        clean_job(&job);
        fs::remove_dir(dir).unwrap();
    }
    #[test]
    fn restart_recovers_finalized_segments_only() {
        let dir = std::env::temp_dir().join(format!("RustClipper-recovery-{}", now_ms()));
        fs::create_dir(&dir).unwrap();
        for suffix in ["00000001", "00000002"] {
            fs::write(
                dir.join(format!("RustClipper-1750000000000-{suffix}.mkv")),
                [1, 2, 3],
            )
            .unwrap();
        }
        let mut ring = Ring::default();
        recover(&dir, &mut ring, 10).unwrap();
        assert_eq!(ring.stats(), (2, 3));
        ring.sweep(u64::MAX);
        fs::remove_dir(dir).unwrap();
    }
    #[test]
    fn shortening_keeps_existing_audio_and_video() {
        let mut r = Ring::default();
        r.chunks.push_back(Chunk {
            path: "ignored".into(),
            group: 1,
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
    #[test]
    fn rejects_non_segment_names() {
        assert!(!own_name("../../test", "clip-", ".mkv"));
        assert!(!own_name("RustClipper-other.mkv", "RustClipper-", ".mkv"));
        assert!(own_name("RustClipper-123-0001.mkv", "RustClipper-", ".mkv"));
    }
}
