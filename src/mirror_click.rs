use castplus_discovery::Controller;
use castplus_discovery::touch::Touch;
use castplus_discovery::uibc::{MirrorAction, MirrorInput};
use serde::Deserialize;
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn log(message: String) {
    let event = serde_json::json!({"event":"uibc", "summary":message});
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{event}").and_then(|_| out.flush());
}

#[derive(Deserialize)]
struct Pointer {
    phase: String,
    time: f64,
    #[serde(default)]
    moved: bool,
    blocked: Option<String>,
    point: Option<Point>,
}

#[derive(Deserialize)]
struct Point {
    x: f64,
    y: f64,
    viewport: [f64; 4],
    crop: [f64; 4],
    video: [f64; 2],
    edge: f64,
    mode: f64,
}

impl Point {
    fn map(&self) -> Result<[u16; 2], &'static str> {
        let [left, top, vw, vh] = self.viewport;
        let [cx, cy, cw, ch] = self.crop;
        let [w, h] = self.video;
        if vw <= 0.0 || vh <= 0.0 || cw <= 0.0 || ch <= 0.0 || cx < 0.0 || cy < 0.0
            || cx + cw > w || cy + ch > h || w > 16384.0 || h > 16384.0
        {
            return Err("bad_dimensions");
        }
        let u = (self.x - left) / vw;
        let v = (self.y - top) / vh;
        if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) {
            return Err("outside_video");
        }
        let x = (cx + u * cw).floor();
        let y = (cy + v * ch).floor();
        if x < self.edge || x >= w - self.edge {
            return Err("side_margin");
        }
        Ok([x as u16, y as u16])
    }

    fn same_view(&self, other: &Self) -> bool {
        self.viewport == other.viewport && self.crop == other.crop && self.video == other.video
            && self.mode == other.mode && self.edge == other.edge
    }

    fn log_map(&self, n: u64, kind: &str) -> [u16; 2] {
        let [left, top, vw, vh] = self.viewport;
        let [cx, cy, cw, ch] = self.crop;
        let [width, height] = self.video;
        log(format!(
            "uibc_map n={n} action={kind} viewport={vw}x{vh}+{left}+{top} crop={cw}x{ch}+{cx}+{cy} frame={width}x{height} inside=true"
        ));
        [width as u16, height as u16]
    }

    fn release(&self, end: &Self, moved: bool, elapsed: f64) -> Result<MirrorAction, &'static str> {
        if !self.same_view(end) {
            return Err("view_changed");
        }
        let from = self.map()?;
        let to = end.map()?;
        if !(0.0..=4.0).contains(&elapsed) {
            return Err("gesture_timeout");
        }
        if (self.x - end.x).abs() <= 5.0 && (self.y - end.y).abs() <= 5.0 {
            if moved {
                return Err("returned_to_start");
            }
            if elapsed > 0.65 {
                return Err("long_press");
            }
            return Ok(MirrorAction::Tap(to));
        }
        Ok(MirrorAction::Swipe {
            from,
            to,
            duration_ms: (elapsed * 1000.0).round() as u16,
        })
    }

    fn swipe(&self, axis: usize, direction: f64) -> Result<MirrorAction, &'static str> {
        let at = self.map()?;
        let [cx, cy, cw, ch] = self.crop;
        let start = [cx.max(self.edge), cy];
        let end = [(cx + cw).min(self.video[0] - self.edge), cy + ch];
        let mut from = at;
        let mut to = at;
        for i in 0..2 {
            let span = end[i] - start[i];
            if span < 20.0 {
                return Err("bad_dimensions");
            }
            let radius = if i == axis { 0.21 } else { 0.0 };
            let center = ((f64::from(at[i]) - start[i]) / span)
                .clamp(0.12 + radius, 0.88 - radius);
            from[i] = (start[i] + (center - direction * radius) * span).floor() as u16;
            to[i] = (start[i] + (center + direction * radius) * span).floor() as u16;
        }
        Ok(MirrorAction::Swipe { from, to, duration_ms: 175 })
    }
}

struct Press {
    point: Point,
    time: f64,
    received: Instant,
}

pub struct MirrorControls {
    number: u64,
    down: Option<Press>,
    touch: Option<(Point, Touch)>,
    session_enabled: Arc<AtomicBool>,
    permit: Option<Arc<()>>,
}

impl MirrorControls {
    pub fn new(session_enabled: Arc<AtomicBool>) -> Self {
        let enabled = session_enabled.load(Ordering::Acquire);
        Self {
            number: 0,
            down: None,
            touch: None,
            session_enabled,
            permit: enabled.then(|| Arc::new(())),
        }
    }

    pub fn enabled(&self) -> bool {
        self.permit.is_some()
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.down = None;
        self.touch = None;
        self.permit = enabled.then(|| Arc::new(()));
        self.session_enabled.store(enabled, Ordering::Release);
        log(format!("uibc_control enabled={enabled} source=key"));
    }

    pub fn bindings(&mut self, data: &serde_json::Value) {
        self.down = None;
        self.touch = None;
        log(format!(
            "uibc_bind left={} wheel={} arrows={} right={} esc={} toggle={}",
            data["left"], data["wheel"], data["arrows"], data["right"], data["esc"], data["toggle"]
        ));
        log(format!("uibc_control enabled={} source=player", self.enabled()));
    }

    pub fn expire(&mut self) {
        if self.down.as_ref().is_some_and(|p| p.received.elapsed() > Duration::from_secs(4)) {
            self.down = None;
            log(format!("uibc_block n={} reason=missing_up", self.number));
        }
    }

    pub fn cancel_touch(&mut self) {
        self.touch = None;
    }

    fn handle_touch(&mut self, event: Pointer, opened: Instant, controller: &Controller) {
        let phase = event.phase.as_str();
        if phase == "touch_cancel" {
            self.cancel_touch();
            return;
        }
        if phase == "touch_down" {
            self.cancel_touch();
            self.down = None;
            self.number += 1;
            log(format!("uibc_input n={} phase=touch_down", self.number));
        } else if self.touch.is_none() {
            return;
        }
        let n = self.number;
        let block = |reason: &str| log(format!("uibc_block n={n} reason={reason}"));
        let active = self.touch.take();
        if let Some(reason) = event.blocked {
            return block(&reason);
        }
        let Some(point) = event.point else { return block("missing_point") };
        let at = match point.map() {
            Ok(at) => at,
            Err(reason) => return block(reason),
        };
        if let Some((start, touch)) = active {
            if !start.same_view(&point) {
                return block("view_changed");
            }
            match phase {
                "touch_move" => {
                    touch.move_to(at);
                    self.touch = Some((start, touch));
                }
                "touch_up" => touch.finish(at),
                _ => block("unknown_phase"),
            }
        } else if let Some(permit) = &self.permit {
            let video = point.log_map(n, "touch");
            let Some(touch) = controller.begin_touch(n, opened, video, at, permit) else {
                return block("command_closed");
            };
            self.touch = Some((point, touch));
        }
    }

    pub fn handle(&mut self, data: serde_json::Value, opened: Instant, controller: &Controller) {
        let Some(permit) = self.permit.as_ref() else {
            return;
        };
        let Ok(event) = serde_json::from_value::<Pointer>(data) else {
            self.down = None;
            self.cancel_touch();
            log("uibc_block reason=invalid_pointer_message".into());
            return;
        };
        let now = Instant::now();
        let phase = event.phase.as_str();
        if phase.starts_with("touch_") {
            return self.handle_touch(event, opened, controller);
        }
        if self.touch.is_some() || (!matches!(phase, "down" | "press" | "up") && self.down.is_some()) {
            log(format!("uibc_block phase={phase} reason=pointer_busy"));
            return;
        }
        let start = self.down.take();
        if phase != "up" {
            if start.is_some() {
                log(format!("uibc_block n={} reason=replaced_down", self.number));
            }
            self.number += 1;
        }
        let n = self.number;
        log(format!("uibc_input n={n} phase={phase}"));
        let block = |why: &str| log(format!("uibc_block n={n} reason={why}"));
        if let Some(reason) = event.blocked {
            return block(&reason);
        }
        if phase == "down" {
            let Some(point) = event.point else {
                return block("missing_point");
            };
            self.down = Some(Press { point, time: event.time, received: now });
            return;
        }
        let (action, video) = if phase == "back_esc" {
            (MirrorAction::Back, [0, 0])
        } else {
            let Some(p) = event.point else {
                return block("missing_point");
            };
            let result = match phase {
                "up" => {
                    let Some(first) = start else {
                        return block("missing_down");
                    };
                    if first.received.elapsed() > Duration::from_secs(4) {
                        return block("gesture_timeout");
                    }
                    first.point.release(&p, event.moved, event.time - first.time)
                }
                "press" if start.is_some() => return block("ambiguous_press"),
                "press" => p.map().map(MirrorAction::Tap),
                "back_mouse" => p.map().map(|_| MirrorAction::Back),
                "wheel_up" | "arrow_up" => p.swipe(1, 1.0),
                "wheel_down" | "arrow_down" => p.swipe(1, -1.0),
                "wheel_left" | "arrow_left" => p.swipe(0, 1.0),
                "wheel_right" | "arrow_right" => p.swipe(0, -1.0),
                _ => return block("unknown_phase"),
            };
            let action = match result {
                Ok(action) => action,
                Err(reason) => return block(reason),
            };
            let kind = match action {
                MirrorAction::Swipe { .. } if phase == "up" => "drag",
                MirrorAction::Tap(_) => "tap",
                _ => phase,
            };
            (action, p.log_map(n, kind))
        };
        let input = MirrorInput { number: n, action, video, opened, sent: now };
        if !controller.send_mirror_input(input, permit) {
            block("command_closed");
        }
    }
}
