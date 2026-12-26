use crate::mirror_click::MirrorControls;
use castplus_discovery::{AccessUnit, Controller, MediaSink, MediaTrack};
use std::io::{self, Write};
use std::net::Shutdown;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

static NEXT_ID: AtomicU32 = AtomicU32::new(1);

#[derive(Clone, Default)]
pub struct NativeLink(Arc<Mutex<Option<Session>>>);

enum State {
    Starting,
    Playing,
    Failed,
    Closed,
}

struct Session {
    id: u32,
    opened: Instant,
    controls: MirrorControls,
    state: State,
}

#[repr(u8)]
enum Packet {
    Open = 1,
    Video = 2,
    Audio = 3,
    Close = 4,
}

pub struct NativePlayer {
    id: u32,
    link: NativeLink,
    stream: UnixStream,
    first_video: Option<Instant>,
}

impl NativeLink {
    pub fn open(&self, enabled: Arc<AtomicBool>) -> io::Result<NativePlayer> {
        let stream = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
        stream.set_write_timeout(Some(Duration::from_millis(600)))?;
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let mut player = NativePlayer {
            id,
            link: self.clone(),
            stream,
            first_video: None,
        };
        let controls = MirrorControls::new(enabled);
        let mut active = self.0.lock().unwrap();
        player.send(Packet::Open, controls.enabled(), 0, &[])?;
        *active = Some(Session {
            id,
            opened: Instant::now(),
            controls,
            state: State::Starting,
        });
        Ok(player)
    }

    pub fn handle(&self, input: &str, controller: &Controller) {
        let Ok(data) = serde_json::from_str::<serde_json::Value>(input) else {
            return;
        };
        let mut active = self.0.lock().unwrap();
        let Some(session) = active.as_mut() else {
            return;
        };
        if data["id"].as_u64() != Some(u64::from(session.id))
            || matches!(session.state, State::Closed | State::Failed)
        {
            return;
        }
        match data["event"].as_str() {
            Some("ready") => {
                session.state = State::Playing;
                session.controls.bindings(&data);
            }
            Some("failed") => {
                session.controls.cancel_touch();
                session.state = State::Failed;
            }
            Some("closed") => {
                session.controls.cancel_touch();
                session.state = State::Closed;
            }
            Some("control") => {
                if let Some(enabled) = data["enabled"].as_bool() {
                    session.controls.set_enabled(enabled);
                }
            }
            Some("pointer") if matches!(session.state, State::Playing) => {
                session.controls.expire();
                session.controls.handle(data, session.opened, controller);
            }
            _ => {}
        }
    }
}

impl NativePlayer {
    fn send(&mut self, kind: Packet, flag: bool, pts: u64, payload: &[u8]) -> io::Result<()> {
        let mut header = [0; 20];
        header[0] = kind as u8;
        header[1] = u8::from(flag);
        header[4..8].copy_from_slice(&self.id.to_be_bytes());
        header[8..16].copy_from_slice(&pts.to_be_bytes());
        header[16..].copy_from_slice(&(payload.len() as u32).to_be_bytes());
        let result = self
            .stream
            .write_all(&header)
            .and_then(|_| self.stream.write_all(payload));
        if result.is_err() {
            let _ = self.stream.shutdown(Shutdown::Write);
        }
        result
    }
}

impl MediaSink for NativePlayer {
    fn push(&mut self, track: MediaTrack, unit: &AccessUnit) -> io::Result<()> {
        let packet = match track {
            MediaTrack::Video => {
                self.first_video.get_or_insert_with(Instant::now);
                Packet::Video
            }
            MediaTrack::Audio => Packet::Audio,
        };
        self.send(packet, unit.keyframe, unit.pts, &unit.data)
    }

    fn is_closed(&mut self) -> io::Result<bool> {
        let active = self.link.0.lock().unwrap();
        let Some(session) = active.as_ref().filter(|s| s.id == self.id) else {
            return Ok(true);
        };
        match session.state {
            State::Closed => Ok(true),
            State::Failed => Err(io::Error::other("native playback failed")),
            State::Starting
                if self
                    .first_video
                    .is_some_and(|t| t.elapsed() > Duration::from_secs(6)) =>
            {
                Err(io::Error::new(io::ErrorKind::TimedOut, "native first frame"))
            }
            _ => Ok(false),
        }
    }
}

impl Drop for NativePlayer {
    fn drop(&mut self) {
        {
            let mut active = self.link.0.lock().unwrap();
            if active.as_ref().is_some_and(|s| s.id == self.id) {
                *active = None;
            }
        }
        let _ = self.send(Packet::Close, false, 0, &[]);
    }
}
