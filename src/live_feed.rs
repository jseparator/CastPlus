use castplus_discovery::{AccessUnit, MediaTrack, PTS_CLOCK_HZ, TransportStream};
use serde_json::Value;
use std::collections::VecDeque;
use std::io::{self, BufWriter};
use std::process::ChildStdin;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

const PREFILL: Duration = Duration::from_millis(400);
const INTERLEAVE_WAIT: Duration = Duration::from_millis(55);
const HIGH_WATER: Duration = Duration::from_millis(1100);
const SUSTAINED: Duration = Duration::from_millis(600);
const MAX_AGE: Duration = Duration::from_millis(2500);
const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_UNITS: usize = 288;
const PTS_MASK: u64 = (1 << 33) - 1;

fn delta(pts: u64, reference: u64) -> i64 {
    ((pts.wrapping_sub(reference) << 31) as i64) >> 31
}

struct Packet {
    unit: AccessUnit,
    arrived: Instant,
}

#[derive(Default)]
struct Arrivals {
    last: Option<Instant>,
    max_gap: Duration,
}

impl Arrivals {
    fn record(&mut self, now: Instant) {
        if let Some(last) = self.last.replace(now) {
            self.max_gap = self.max_gap.max(now.duration_since(last));
        }
    }

    fn take_max_ms(&mut self) -> u64 {
        std::mem::take(&mut self.max_gap).as_millis() as u64
    }
}

#[derive(Default)]
struct Queue {
    video: VecDeque<Packet>,
    audio: VecDeque<Packet>,
    video_arrivals: Arrivals,
    audio_arrivals: Arrivals,
    congested_since: Option<Instant>,
    bytes: usize,
    wait_for_idr: bool,
    audio_floor: Option<u64>,
    rebase: bool,
    closed: bool,
    skipped_video: u64,
    skipped_audio: u64,
    resyncs: u64,
    max_queue: Duration,
    max_write: Duration,
    writing: Option<Instant>,
}

impl Queue {
    fn age(&self, now: Instant) -> Duration {
        [self.video.front(), self.audio.front()]
            .into_iter()
            .flatten()
            .map(|packet| now.duration_since(packet.arrived))
            .max()
            .unwrap_or_default()
    }

    fn discard_video(&mut self, count: usize) {
        self.skipped_video += count as u64;
        for packet in self.video.drain(..count) {
            self.bytes -= packet.unit.data.len();
        }
    }

    fn discard_audio(&mut self, floor: Option<u64>) {
        while let Some(packet) = self.audio.front() {
            if floor.is_some_and(|pts| delta(packet.unit.pts, pts) >= 0) {
                break;
            }
            self.bytes -= packet.unit.data.len();
            self.audio.pop_front();
            self.skipped_audio += 1;
        }
    }

    fn full(&self, now: Instant, incoming: usize) -> bool {
        self.age(now) >= MAX_AGE
            || self.video.len() + self.audio.len() >= MAX_UNITS
            || (self.bytes > 0 && self.bytes + incoming > MAX_BYTES)
    }

    fn sustained_backlog(&mut self, now: Instant) -> bool {
        let Some(first) = self.video.front() else {
            self.congested_since = None;
            return false;
        };
        if now.duration_since(first.arrived) < HIGH_WATER {
            self.congested_since = None;
            return false;
        }
        now.duration_since(*self.congested_since.get_or_insert(now)) >= SUSTAINED
    }

    fn trim_to_keyframe(&mut self, count: usize, pts: u64) {
        self.discard_video(count);
        self.discard_audio(Some(pts));
        self.audio_floor = Some(pts);
        self.congested_since = None;
        self.rebase = true;
    }

    fn push(&mut self, track: MediaTrack, unit: &AccessUnit) {
        let now = Instant::now();
        match track {
            MediaTrack::Video => self.video_arrivals.record(now),
            MediaTrack::Audio => self.audio_arrivals.record(now),
        }
        self.max_queue = self.max_queue.max(self.age(now));
        let idr = track == MediaTrack::Video && unit.keyframe;
        let late = self.sustained_backlog(now);
        let incoming = unit.data.len();
        if late || self.full(now, incoming) {
            let retained = self.video.iter().enumerate().skip(1).rev().find(|(_, p)| {
                p.unit.keyframe && now.duration_since(p.arrived) < HIGH_WATER
            });
            if let Some((index, packet)) = retained {
                self.trim_to_keyframe(index, packet.unit.pts);
            } else if idr {
                self.trim_to_keyframe(self.video.len(), unit.pts);
            }
        }
        if self.full(now, incoming) {
            self.wait_for_idr |= !self.video.is_empty();
            self.discard_video(self.video.len());
            self.discard_audio(None);
            self.audio_floor = idr.then_some(unit.pts);
            self.congested_since = None;
            self.rebase = true;
        }

        let target = match track {
            MediaTrack::Video => {
                if self.wait_for_idr && !idr {
                    self.skipped_video += 1;
                    return;
                }
                self.wait_for_idr = false;
                &mut self.video
            }
            MediaTrack::Audio => {
                if let Some(floor) = self.audio_floor {
                    let offset = delta(unit.pts, floor);
                    if (-450_000..0).contains(&offset) {
                        self.skipped_audio += 1;
                        return;
                    }
                    self.audio_floor = None;
                }
                &mut self.audio
            }
        };
        self.bytes += unit.data.len();
        target.push_back(Packet {
            unit: unit.clone(),
            arrived: now,
        });
    }

    fn pop(&mut self) -> Option<(bool, AccessUnit, bool)> {
        let audio = match (self.video.front(), self.audio.front()) {
            (Some(v), Some(a)) => delta(a.unit.pts, v.unit.pts) < 0,
            (None, Some(_)) => true,
            (Some(_), None) => false,
            (None, None) => return None,
        };
        let packet = if audio {
            self.audio.pop_front()?
        } else {
            self.video.pop_front()?
        };
        self.bytes -= packet.unit.data.len();
        let now = Instant::now();
        self.max_queue = self.max_queue.max(now.duration_since(packet.arrived));
        if self.congested_since.is_some() {
            self.sustained_backlog(now);
        }
        self.writing = Some(now);
        let rebase = std::mem::take(&mut self.rebase);
        if rebase {
            self.resyncs += 1;
        }
        Some((audio, packet.unit, rebase))
    }
}

#[derive(Default)]
struct Timeline {
    offset: u64,
    last: Option<u64>,
}

impl Timeline {
    fn map(&mut self, pts: u64, rebase: bool, step: u64) -> u64 {
        let mut mapped = pts.wrapping_sub(self.offset) & PTS_MASK;
        if rebase && let Some(last) = self.last {
            mapped = (last + step) & PTS_MASK;
            self.offset = pts.wrapping_sub(mapped) & PTS_MASK;
        }
        if self.last.is_none_or(|last| delta(mapped, last) > 0) {
            self.last = Some(mapped);
        }
        mapped
    }
}

#[derive(Default)]
pub struct LiveFeed {
    queue: Mutex<Queue>,
    available: Condvar,
}

impl LiveFeed {
    pub fn push(&self, track: MediaTrack, unit: &AccessUnit) {
        self.queue.lock().unwrap().push(track, unit);
        self.available.notify_one();
    }

    pub fn close(&self) {
        self.queue.lock().unwrap().closed = true;
        self.available.notify_one();
    }

    pub fn report(&self, data: &mut Value) {
        let mut q = self.queue.lock().unwrap();
        let now = Instant::now();
        let active = q.writing.map(|t| now.duration_since(t)).unwrap_or_default();
        let age = q.age(now);
        data["queueMs"] = Value::from(age.as_millis() as u64);
        data["maxQueueMs"] = Value::from(q.max_queue.max(age).as_millis() as u64);
        data["pipeMs"] = Value::from(q.max_write.max(active).as_millis() as u64);
        data["videoGapMs"] = Value::from(q.video_arrivals.take_max_ms());
        data["audioGapMs"] = Value::from(q.audio_arrivals.take_max_ms());
        data["skippedVideo"] = Value::from(q.skipped_video);
        data["skippedAudio"] = Value::from(q.skipped_audio);
        data["resyncs"] = Value::from(q.resyncs);
        q.max_queue = Duration::ZERO;
        q.max_write = Duration::ZERO;
    }

    pub fn stream(&self, stdin: ChildStdin, fps: u32) -> io::Result<()> {
        let mut mux = TransportStream::new(BufWriter::with_capacity(64 * 1024, stdin));
        let mut timeline = Timeline::default();
        let video_step = PTS_CLOCK_HZ / u64::from(fps.max(1));
        let mut starting = true;
        let mut q = self.queue.lock().unwrap();
        loop {
            if q.closed {
                return Ok(());
            }
            if q.video.is_empty() && q.audio.is_empty() {
                q = self.available.wait(q).unwrap();
                continue;
            }
            let delay = if starting {
                PREFILL
            } else if q.audio.is_empty() || q.video.is_empty() {
                INTERLEAVE_WAIT
            } else {
                Duration::ZERO
            };
            let remaining = delay.saturating_sub(q.age(Instant::now()));
            if !remaining.is_zero() {
                q = self.available.wait_timeout(q, remaining).unwrap().0;
                continue;
            }
            starting = false;
            let (audio, unit, rebase) = q.pop().unwrap();
            drop(q);
            let step = if audio { PTS_CLOCK_HZ * 1024 / 48000 } else { video_step };
            let pts = timeline.map(unit.pts, rebase, step);
            mux.write_unit(audio, pts, unit.keyframe, &unit.data)?;
            q = self.queue.lock().unwrap();
            if let Some(started) = q.writing.take() {
                q.max_write = q.max_write.max(started.elapsed());
            }
        }
    }
}
