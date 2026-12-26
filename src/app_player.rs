use crate::mpv_player::MpvPlayer;
use castplus_discovery::{
    AccessUnit, Controller, FfplaySinkFactory, MediaSink, MediaSinkFactory, MediaTrack,
};
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone)]
pub struct AppPlayerFactory {
    #[cfg(target_os = "macos")]
    pub native: crate::native_player::NativeLink,
    controller: Controller,
    factory: FfplaySinkFactory,
    fps: u32,
    hidden: Arc<AtomicBool>,
    reopen: Arc<AtomicBool>,
}

impl AppPlayerFactory {
    pub fn new(factory: FfplaySinkFactory, fps: u32, controller: Controller) -> Self {
        Self {
            #[cfg(target_os = "macos")]
            native: Default::default(),
            controller,
            factory,
            fps,
            hidden: Arc::new(AtomicBool::new(false)),
            reopen: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn set_hidden(&self, hidden: bool) {
        self.reopen.store(false, Ordering::Release);
        self.hidden.store(hidden, Ordering::Release);
    }

    pub fn recover_audio(&self) {
        if !self.hidden.load(Ordering::Acquire) {
            self.reopen.store(true, Ordering::Release);
        }
    }
}

impl MediaSinkFactory for AppPlayerFactory {
    fn open(&self, title: &str) -> io::Result<Box<dyn MediaSink>> {
        self.set_hidden(false);
        let mut app = AppPlayer {
            control: self.clone(),
            title: title.to_owned(),
            player: None,
            mirror_enabled: Arc::new(AtomicBool::new(true)),
            use_native: cfg!(target_os = "macos")
                && std::env::var("CASTPLUS_NATIVE").as_deref() == Ok("1"),
            use_mpv: std::env::var_os("CASTPLUS_MPV").is_some(),
            hidden: false,
            headers: Default::default(),
        };
        app.player = Some(app.open_player()?);
        Ok(Box::new(app))
    }
}

struct AppPlayer {
    control: AppPlayerFactory,
    title: String,
    player: Option<Box<dyn MediaSink>>,
    mirror_enabled: Arc<AtomicBool>,
    use_native: bool,
    use_mpv: bool,
    hidden: bool,
    headers: [Vec<u8>; 2],
}

fn notify(event: &str) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{}", serde_json::json!({ "event": event }));
    let _ = out.flush();
}

impl AppPlayer {
    fn open_player(&mut self) -> io::Result<Box<dyn MediaSink>> {
        #[cfg(target_os = "macos")]
        if self.use_native {
            match self.control.native.open(Arc::clone(&self.mirror_enabled)) {
                Ok(player) => return Ok(Box::new(player)),
                Err(_) => {
                    self.use_native = false;
                    notify("native_start_failed");
                }
            }
        }
        if self.use_mpv {
            match MpvPlayer::open(
                &self.title,
                self.control.fps,
                self.control.controller.clone(),
                Arc::clone(&self.mirror_enabled),
            ) {
                Ok(player) => return Ok(Box::new(player)),
                Err(_) => {
                    self.use_mpv = false;
                    notify("mpv_start_failed");
                }
            }
        }
        self.control.factory.open(&self.title)
    }

    fn fallback(&mut self, error: io::Error) -> io::Result<()> {
        let event = if self.use_native {
            self.use_native = false;
            "native_failed"
        } else if self.use_mpv {
            self.use_mpv = false;
            if error.kind() == io::ErrorKind::TimedOut {
                "mpv_timeout"
            } else {
                "mpv_failed"
            }
        } else {
            return Err(error);
        };
        self.player = None;
        self.control.reopen.store(false, Ordering::Release);
        notify(event);
        Ok(())
    }

    fn sync_visibility(&mut self) {
        let hidden = self.control.hidden.load(Ordering::Acquire);
        if hidden != self.hidden {
            self.hidden = hidden;
            if hidden {
                self.player = None;
                notify("hidden");
            } else {
                notify("awaiting_video");
            }
        }
    }

    fn update_headers(&mut self, data: &[u8]) -> bool {
        let mut remaining = data;
        let mut present = 0;
        while let Some(offset) = remaining.windows(3).position(|w| w == [0, 0, 1]) {
            remaining = &remaining[offset + 3..];
            let Some(&first) = remaining.first() else {
                break;
            };
            match first & 31 {
                1..=5 => break,
                kind @ (7 | 8) => {
                    let len = remaining
                        .windows(3)
                        .position(|w| w == [0, 0, 1])
                        .unwrap_or(remaining.len());
                    if len <= 65536 {
                        present |= 1 << (kind - 7);
                        let header = &mut self.headers[(kind - 7) as usize];
                        header.clear();
                        header.extend_from_slice(&[0, 0, 0, 1]);
                        header.extend_from_slice(&remaining[..len]);
                    }
                    remaining = &remaining[len..];
                }
                _ => {}
            }
        }
        present == 3
    }

    fn with_headers(&self, unit: &AccessUnit) -> AccessUnit {
        let mut data = Vec::with_capacity(
            unit.data.len() + self.headers.iter().map(Vec::len).sum::<usize>(),
        );
        for header in &self.headers {
            data.extend_from_slice(header);
        }
        data.extend_from_slice(&unit.data);
        AccessUnit { data, pts: unit.pts, keyframe: true }
    }
}

impl MediaSink for AppPlayer {
    fn push(&mut self, track: MediaTrack, unit: &AccessUnit) -> io::Result<()> {
        self.sync_visibility();
        let has_headers = track == MediaTrack::Video && self.update_headers(&unit.data);
        if self.hidden {
            return Ok(());
        }
        let recovering = track == MediaTrack::Video
            && unit.keyframe
            && self.control.reopen.swap(false, Ordering::AcqRel);
        let complete = (track == MediaTrack::Video && unit.keyframe && !has_headers
            && (self.use_native || self.use_mpv || recovering || self.player.is_none()))
            .then(|| self.with_headers(unit));
        let unit = complete.as_ref().unwrap_or(unit);
        if !recovering && let Some(player) = &mut self.player {
            if let Err(error) = player.push(track, unit) {
                self.fallback(error)?;
            }
            return Ok(());
        }
        if track != MediaTrack::Video || !unit.keyframe {
            return Ok(());
        }
        let mut player = match self.open_player() {
            Ok(player) => player,
            Err(_) => {
                if let Some(current) = &mut self.player {
                    notify("reopen_failed");
                    return current.push(track, unit);
                }
                self.control.set_hidden(true);
                self.hidden = true;
                notify("resume_failed");
                return Ok(());
            }
        };
        if let Err(error) = player.push(track, unit) {
            if let Some(current) = &mut self.player {
                notify("reopen_failed");
                return current.push(track, unit);
            }
            return self.fallback(error);
        }
        self.player = Some(player);
        notify(if recovering { "reopened" } else { "resumed" });
        Ok(())
    }

    fn is_closed(&mut self) -> io::Result<bool> {
        self.sync_visibility();
        if let Some(player) = &mut self.player {
            match player.is_closed() {
                Ok(closed) => return Ok(closed),
                Err(error) => self.fallback(error)?,
            }
        }
        Ok(false)
    }
}
