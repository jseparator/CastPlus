use crate::live_feed::LiveFeed;
use crate::mirror_click::MirrorControls;
use castplus_discovery::{AccessUnit, Controller, MediaSink, MediaTrack};
use std::env;
use std::io::{self, BufRead, BufReader, Write};
#[cfg(target_os = "macos")]
use std::os::fd::AsRawFd;
#[cfg(target_os = "macos")]
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
struct PlayerControl {
    stream: UnixStream,
    pending: Option<(bool, Instant)>,
}

#[cfg(target_os = "macos")]
impl PlayerControl {
    fn attach(command: &mut Command) -> io::Result<(Self, UnixStream)> {
        let (stream, child) = UnixStream::pair()?;
        stream.set_nonblocking(true)?;
        socket2::SockRef::from(&child).set_cloexec(false)?;
        command.arg(format!("--input-ipc-client=fd://{}", child.as_raw_fd()));
        Ok((Self { stream, pending: None }, child))
    }

    fn update(&mut self, data: &mut serde_json::Value) {
        use std::io::Read;
        let mut reply = [0; 2048];
        while let Ok(n) = self.stream.read(&mut reply) {
            if n == 0 {
                data["audioSwitch"] = "disconnected".into();
                return;
            }
        }
        let (Some(want), Some(selected), Some(id)) = (
            data["sourceAudio"].as_bool(),
            data["audioSelected"].as_bool(),
            data["audioTrack"].as_u64(),
        ) else {
            return;
        };
        if want == selected {
            self.pending = None;
            return;
        }
        if self.pending.is_some_and(|(target, since)| {
            target == want && since.elapsed() < Duration::from_secs(1)
        }) {
            return;
        }
        let aid = if want { id.to_string() } else { "no".to_owned() };
        let command = format!("{{\"command\":[\"set_property\",\"aid\",\"{aid}\"]}}\n");
        self.pending = Some((want, Instant::now()));
        let result = match self.stream.write_all(command.as_bytes()) {
            Ok(()) if want => "attach",
            Ok(()) => "detach",
            Err(_) => "failed",
        };
        data["audioSwitch"] = result.into();
    }
}

pub struct MpvPlayer {
    child: Child,
    feed: Arc<LiveFeed>,
    writer: Option<thread::JoinHandle<io::Result<()>>>,
    first_video: Option<Instant>,
    ready: Arc<AtomicBool>,
}

impl MpvPlayer {
    pub fn open(
        title: &str,
        fps: u32,
        controller: Controller,
        mirror_enabled: Arc<AtomicBool>,
    ) -> io::Result<Self> {
        let opened = Instant::now();
        let executable = env::var_os("CASTPLUS_MPV")
            .ok_or_else(|| io::Error::other("missing mpv executable"))?;
        let script = env::var("CASTPLUS_MPV_SCRIPT").map_err(io::Error::other)?;
        let scaling: &[&str] = match env::var("CASTPLUS_SCALER").as_deref() {
            Ok("lanczos2") => &[
                "--scale=lanczos",
                "--scale-radius=2",
                "--dscale=bilinear",
                "--cscale=bilinear",
                "--linear-downscaling=no",
            ],
            Ok("lanczos") => &["--scale=lanczos", "--dscale=lanczos", "--cscale=lanczos"],
            _ => &["--scale=bilinear", "--dscale=bilinear", "--cscale=bilinear"],
        };
        let mut command = Command::new(executable);
        let mut controls = MirrorControls::new(mirror_enabled);
        if env::var("CASTPLUS_MIRROR_TAP").as_deref() == Ok("1") {
            command.env("CASTPLUS_CONTROL_ENABLED", if controls.enabled() { "1" } else { "0" });
            command.args([
                "--input-doubleclick-time=0",
                "--input-builtin-dragging=no",
                "--window-dragging=no",
            ]);
        }
        command
            .args([
                "--no-config",
                "--player-operation-mode=cplayer",
                "--no-terminal",
                "--no-input-terminal",
                "--no-load-scripts",
                "--no-ytdl",
                "--no-osc",
                "--auto-window-resize=yes",
                "--keepaspect-window=yes",
                "--autofit-larger=94%x90%",
                "--no-media-controls",
                "--no-resume-playback",
                "--no-keep-open",
                "--no-idle",
                "--sub-auto=no",
                "--vo=gpu-next",
                "--gpu-context=macvk",
                "--hwdec=videotoolbox,videotoolbox-copy",
                "--hwdec-codecs=h264",
                "--vd-lavc-threads=1",
                "--interpolation=no",
                "--framedrop=vo",
                "--demuxer=lavf",
                "--demuxer-lavf-format=mpegts",
                "--demuxer-lavf-probesize=2097152",
                "--demuxer-lavf-analyzeduration=0.12",
                "--cache=yes",
                "--cache-secs=0.9",
                "--cache-pause=no",
                "--demuxer-readahead-secs=0.9",
                "--demuxer-max-bytes=4MiB",
                "--demuxer-max-back-bytes=0",
                "--stream-buffer-size=64KiB",
                "--video-sync=audio",
                "--autosync=12",
                "--mc=0.008",
                "--ao=coreaudio",
                "--audio-channels=stereo",
                "--audio-buffer=0.18",
                "--af=@meter:lavfi=[astats=metadata=1:reset=6:measure_perchannel=none:measure_overall=Peak_level]",
            ])
            .args(scaling)
            .arg(format!("--title={title}"))
            .arg(format!("--script={script}"));
        if env::var("CASTPLUS_VIDEO_VIEW").as_deref() == Ok("trim-sides") {
            command.arg("--video-crop=1740x1080+90+0");
        }
        if let Ok(rate) = env::var("CASTPLUS_AUDIO_RATE")
            && matches!(rate.as_str(), "44100" | "48000")
        {
            command.arg(format!("--audio-samplerate={rate}"));
        }
        #[cfg(target_os = "macos")]
        let (mut player_control, child_control) = PlayerControl::attach(&mut command)?;
        let mut child = command
            .arg("-")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        #[cfg(target_os = "macos")]
        drop(child_control);
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let ready = Arc::new(AtomicBool::new(false));
        let reported = Arc::clone(&ready);
        let mut player = Self {
            child,
            feed: Arc::new(LiveFeed::default()),
            writer: None,
            first_video: None,
            ready,
        };
        let writer = Arc::clone(&player.feed);
        player.writer = Some(
            thread::Builder::new()
                .name("castplus-mpv-writer".into())
                .spawn(move || writer.stream(stdin, fps))?,
        );
        let feed = Arc::clone(&player.feed);
        thread::Builder::new()
            .name("castplus-mpv".into())
            .spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    let Ok(mut data) = serde_json::from_str::<serde_json::Value>(&line) else {
                        continue;
                    };
                    if data["event"] == "mpv_latency" {
                        if let Some(active) = data["interactive"].as_bool() {
                            feed.set_interactive(active);
                        }
                        continue;
                    }
                    if data["event"] == "mpv_pointer_ready" {
                        controls.bindings(&data);
                        continue;
                    }
                    if data["event"] == "mpv_control" {
                        if let Some(enabled) = data["enabled"].as_bool() {
                            controls.set_enabled(enabled);
                        }
                        continue;
                    }
                    if data["event"] == "mpv_pointer" {
                        controls.handle(data, opened, &controller);
                        continue;
                    }
                    if data["event"] != "mpv_status" {
                        continue;
                    }
                    controls.expire();
                    if matches!(
                        data["decoder"].as_str(),
                        Some("videotoolbox" | "videotoolbox-copy")
                    ) {
                        reported.store(true, Ordering::Release);
                    }
                    feed.report(&mut data);
                    #[cfg(target_os = "macos")]
                    player_control.update(&mut data);
                    let mut out = io::stdout().lock();
                    if writeln!(out, "{data}").and_then(|_| out.flush()).is_err() {
                        break;
                    }
                }
            })?;
        Ok(player)
    }
}

impl MediaSink for MpvPlayer {
    fn push(&mut self, track: MediaTrack, unit: &AccessUnit) -> io::Result<()> {
        if track == MediaTrack::Video && unit.keyframe {
            self.first_video.get_or_insert_with(Instant::now);
        }
        self.feed.push(track, unit);
        Ok(())
    }

    fn is_closed(&mut self) -> io::Result<bool> {
        if let Some(status) = self.child.try_wait()? {
            return if status.success() {
                Ok(true)
            } else {
                Err(io::Error::other("mpv playback failed"))
            };
        }
        if self.writer.as_ref().is_some_and(thread::JoinHandle::is_finished) {
            let result = self.writer.take().unwrap().join();
            return match result {
                Ok(Err(error)) if error.kind() == io::ErrorKind::BrokenPipe
                    && self.child.wait()?.success() => Ok(true),
                Ok(Err(error)) => Err(error),
                _ => Err(io::Error::other("mpv writer exited")),
            };
        }
        if !self.ready.load(Ordering::Acquire)
            && self.first_video.is_some_and(|start| start.elapsed() > Duration::from_secs(10))
        {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "mpv hardware decoder"));
        }
        Ok(false)
    }
}

impl Drop for MpvPlayer {
    fn drop(&mut self) {
        self.feed.close();
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}
