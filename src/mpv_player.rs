use crate::live_feed::LiveFeed;
use castplus_discovery::{AccessUnit, MediaSink, MediaTrack};
use std::env;
use std::io::{self, BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub struct MpvPlayer {
    child: Child,
    feed: Arc<LiveFeed>,
    writer: Option<thread::JoinHandle<io::Result<()>>>,
    first_video: Option<Instant>,
    ready: Arc<AtomicBool>,
}

impl MpvPlayer {
    pub fn open(title: &str, fps: u32) -> io::Result<Self> {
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
        command
            .args([
                "--no-config",
                "--player-operation-mode=cplayer",
                "--no-terminal",
                "--no-input-terminal",
                "--no-load-scripts",
                "--no-ytdl",
                "--no-osc",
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
        let mut child = command
            .arg("-")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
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
                    if data["event"] != "mpv_status" {
                        continue;
                    }
                    if matches!(
                        data["decoder"].as_str(),
                        Some("videotoolbox" | "videotoolbox-copy")
                    ) {
                        reported.store(true, Ordering::Release);
                    }
                    feed.report(&mut data);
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
