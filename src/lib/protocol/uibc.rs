use crate::config::VideoConfig;
use crate::observer::{Observer, ReceiverEvent};
use aes::cipher::{KeyIvInit, StreamCipher};
use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorAction {
    Tap([u16; 2]),
    Swipe {
        from: [u16; 2],
        to: [u16; 2],
        duration_ms: u16,
    },
    Back,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MirrorInput {
    pub number: u64,
    pub action: MirrorAction,
    pub video: [u16; 2],
    pub opened: Instant,
    pub sent: Instant,
}

pub(crate) fn trace(observer: &dyn Observer, message: String) {
    observer.on_event(ReceiverEvent::InputTrace { message });
}

pub(crate) struct InputPolicy {
    enabled: bool,
    offered: bool,
    selected: Option<bool>,
    movement: Option<bool>,
    back: Option<bool>,
    mode: &'static str,
    app_screen: bool,
    screen_restricted: bool,
    cast_restricted: bool,
    display_restricted: bool,
    width: u16,
    height: u16,
}

impl InputPolicy {
    pub(crate) fn new(video: VideoConfig) -> Self {
        Self {
            enabled: std::env::var("CASTPLUS_MIRROR_TAP").as_deref() == Ok("1"),
            offered: false,
            selected: None,
            movement: None,
            back: None,
            mode: "unknown",
            app_screen: false,
            screen_restricted: false,
            cast_restricted: false,
            display_restricted: false,
            width: video.width as u16,
            height: video.height as u16,
        }
    }

    pub(crate) fn offer(&mut self, body: &mut String, observer: &dyn Observer) {
        self.offered = self.enabled;
        let generic = if self.offered {
            "left_point_down, left_point_up, left_move"
        } else {
            "none"
        };
        body.push_str(&format!(
            "his_uibc_capability: input_category_list=GENERIC;generic_cap_list={generic};hidc_cap_list=none;vendor_cap_list=virtualkey_back, virtualkey_home;\r\n"
        ));
        trace(
            observer,
            format!("uibc_offer generic={} vendor=back,home", generic.replace(' ', "")),
        );
    }

    pub(crate) fn collect(&mut self, raw: &str, observer: &dyn Observer) {
        for line in raw.lines() {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim().to_ascii_lowercase();
            match name.as_str() {
                "his_uibc_capability" => {
                    let list = |key: &str| {
                        value.split(';')
                            .filter_map(|s| s.split_once('='))
                            .find_map(|(k, v)| (k.trim() == key).then_some(v.trim()))
                    };
                    let generic = list("input_category_list")
                        .unwrap_or("")
                        .split(['/', ','])
                        .any(|s| s.trim() == "generic");
                    let contains = |items: &str, s: &str| items.split([',', '/']).any(|v| v.trim() == s);
                    let touch = list("generic_cap_list").unwrap_or("");
                    let has = |s: &str| contains(touch, s);
                    let down = has("left_point_down");
                    let up = has("left_point_up");
                    let mouse = has("mouse_down") && has("mouse_up");
                    self.selected = Some(generic && down && up);
                    self.movement = Some(has("left_move"));
                    self.back = list("vendor_cap_list").map(|v| contains(v, "virtualkey_back"));
                    let movement = has("left_move");
                    let back = match self.back {
                        Some(true) => "true",
                        Some(false) => "false",
                        None => "unreported",
                    };
                    trace(observer, format!(
                        "uibc_selection generic={generic} down={down} up={up} move={movement} mouse={mouse} back={back}"
                    ));
                }
                "his_video_formats" => {
                    for field in value.split(';') {
                        let Some((k, v)) = field.trim().split_once([' ', '=']) else {
                            continue;
                        };
                        if let Ok(n @ 1..=16384) = v.trim().parse::<u16>() {
                            match k {
                                "width" => self.width = n,
                                "height" => self.height = n,
                                _ => {}
                            }
                        }
                    }
                }
                "his_trigger_method" if value.trim_end_matches(';') == "send_event_change" => {
                    let number = |key: &str| {
                        raw.lines()
                            .filter_map(|s| s.split_once(':'))
                            .find(|(k, _)| k.trim().eq_ignore_ascii_case(key))
                            .and_then(|(_, v)| v.trim().trim_end_matches(';').parse::<i32>().ok())
                            .unwrap_or(-1)
                    };
                    trace(observer, format!(
                        "uibc_event module={} event={}", number("module_id"), number("event")
                    ));
                }
                "his_extended_field" | "param" => {
                    for part in value.split([';', ',', '{', '}']) {
                        let part = part.trim().trim_start_matches('"');
                        if let Some(v) = part.strip_prefix("projection_mode") {
                            self.mode_field("projection_mode", v, observer);
                        } else if let Some((k, v)) = part.split_once([':', '=', ' ']) {
                            self.mode_field(k.trim_end_matches('"'), v, observer);
                        }
                    }
                }
                _ => self.mode_field(&name, &value, observer),
            }
        }
    }

    fn mode_field(&mut self, name: &str, value: &str, observer: &dyn Observer) {
        let field = name.strip_prefix("his_").unwrap_or(name);
        let v = value.trim_matches([' ', '=', ':', '"', ';', '\t']);
        let label = match v {
            "mirror" | "mirroring" | "main" | "single_app" | "singleapp" | "app"
            | "app_mode" | "media_resource" | "true" | "false" => v.to_owned(),
            _ => v.parse::<u16>().map(|n| n.to_string()).unwrap_or_else(|_| "other".to_owned()),
        };
        let restricted = !matches!(v, "main" | "mirror" | "mirroring");
        match field {
            "projection_mode" | "projectionmode" => {
                self.mode = match v {
                    "mirror" | "mirroring" => "mirror",
                    "app" | "single_app" | "singleapp" | "app_mode" | "media_resource" => "other",
                    _ => "unknown",
                };
            }
            "app_mode" | "appmode" | "single_app" | "singleapp" | "isappmode" | "is_app_mode" => {
                self.app_screen = !matches!(v, "false" | "0");
            }
            "screen_mode" | "screenmode" => self.screen_restricted = restricted,
            "cast_mode" | "castmode" => self.cast_restricted = restricted,
            "display_mode" | "displaymode" => self.display_restricted = restricted,
            "display_id" | "displayid" => {}
            _ => return,
        }
        trace(observer, format!(
            "uibc_mode field={field} value={label} app_hint={} gate={}",
            self.app_screen, self.mirror_only().err().unwrap_or("mirror")
        ));
    }

    pub(crate) fn mirror_only(&self) -> Result<(), &'static str> {
        if self.app_screen || self.screen_restricted || self.cast_restricted
            || self.display_restricted || self.mode == "other"
        {
            return Err("non_mirror");
        }
        if self.mode != "mirror" {
            return Err("mode_unknown");
        }
        Ok(())
    }

    fn status(&self) -> &'static str {
        if !self.offered {
            "not_offered"
        } else if let Err(reason) = self.mirror_only() {
            reason
        } else {
            match self.selected {
                Some(true) => "selected",
                Some(false) => "declined",
                None => "unreported",
            }
        }
    }

    pub(crate) fn summary(&self, port: Option<u16>, connected: bool) -> String {
        format!("uibc_channel port={} connected={connected} touch={} projection={} video={}x{}",
            port.unwrap_or(0), self.status(), self.mode, self.width, self.height)
    }

    pub(crate) fn prepare(&self, input: MirrorInput, session: Instant) -> Result<MirrorAction, &'static str> {
        if input.opened < session || input.sent.elapsed() > Duration::from_millis(250) {
            return Err("stale");
        }
        if input.action == MirrorAction::Back {
            self.mirror_only()?;
            if !self.offered {
                return Err("not_offered");
            }
            return if self.back == Some(false) {
                Err("back_declined")
            } else {
                Ok(MirrorAction::Back)
            };
        }
        let moving = matches!(input.action, MirrorAction::Swipe { .. });
        let map = |point| self.map_point(input.video, point, moving);
        match input.action {
            MirrorAction::Tap(at) => Ok(MirrorAction::Tap(map(at)?)),
            MirrorAction::Swipe { from, to, duration_ms } => {
                let (from, to) = (map(from)?, map(to)?);
                if from == to {
                    return Err("no_motion");
                }
                Ok(MirrorAction::Swipe { from, to, duration_ms: duration_ms.clamp(96, 450) })
            }
            MirrorAction::Back => unreachable!(),
        }
    }

    pub(crate) fn map_point(
        &self,
        [width, height]: [u16; 2],
        [x, y]: [u16; 2],
        moving: bool,
    ) -> Result<[u16; 2], &'static str> {
        self.mirror_only()?;
        if !self.offered {
            return Err("not_offered");
        }
        if self.selected == Some(false) {
            return Err("declined");
        }
        if moving && self.movement == Some(false) {
            return Err("move_declined");
        }
        let a = u32::from(width) * u32::from(self.height);
        let b = u32::from(height) * u32::from(self.width);
        if x >= width || y >= height || a.abs_diff(b) > 4 * u32::from(self.width.max(self.height)) {
            return Err("geometry");
        }
        let scale = |p, from, to| (u32::from(p) * u32::from(to) / u32::from(from)) as u16;
        Ok([scale(x, width, self.width), scale(y, height, self.height)])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Back,
    Home,
}

pub struct Uibc(TcpStream);

impl Uibc {
    pub fn connect(phone: Ipv4Addr, port: u16) -> io::Result<Self> {
        let socket = TcpStream::connect_timeout(
            &SocketAddrV4::new(phone, port).into(),
            Duration::from_secs(4),
        )?;
        socket.set_nodelay(true)?;
        socket.set_write_timeout(Some(Duration::from_secs(2)))?;
        Ok(Self(socket))
    }

    pub fn send(&mut self, key: Key, session_key: &[u8; 16]) -> io::Result<()> {
        let code = match key {
            Key::Back => 2,
            Key::Home => 3,
        };
        let packet = Self::packet(3, &[code, 0, 5, 0, 0, 0, 0, 0], session_key)?;
        self.0.write_all(&packet)
    }

    fn point(phase: u8, [x, y]: [u16; 2], session_key: &[u8; 16]) -> io::Result<Vec<u8>> {
        let [xh, xl] = x.to_be_bytes();
        let [yh, yl] = y.to_be_bytes();
        Self::packet(0, &[phase, 0, 7, 1, 0, xh, xl, yh, yl, 0], session_key)
    }

    pub(crate) fn write_point(
        &mut self,
        phase: u8,
        at: [u16; 2],
        session_key: &[u8; 16],
    ) -> io::Result<usize> {
        let packet = Self::point(phase, at, session_key)?;
        self.0.write_all(&packet)?;
        Ok(packet.len())
    }

    pub(crate) fn perform(
        &mut self,
        action: MirrorAction,
        session_key: &[u8; 16],
        report: impl Fn(&str, usize, usize),
    ) -> io::Result<&'static str> {
        let (from, to, duration, steps) = match action {
            MirrorAction::Back => {
                self.send(Key::Back, session_key)?;
                return Ok("back_written");
            }
            MirrorAction::Tap(at) => (at, at, 36, 0),
            MirrorAction::Swipe { from, to, duration_ms } => {
                (from, to, u64::from(duration_ms), u32::from(duration_ms).div_ceil(16))
            }
        };
        let point = |phase, at| Self::point(phase, at, session_key);
        let down = point(0, from)?;
        let up = point(1, to)?;
        let mut moves = Vec::with_capacity(steps as usize);
        for i in 1..=steps {
            let axis = |j: usize| {
                ((u32::from(from[j]) * (steps - i) + u32::from(to[j]) * i) / steps) as u16
            };
            moves.push(point(2, [axis(0), axis(1)])?);
        }
        self.0.write_all(&down)?;
        let started = Instant::now();
        report("down", 1, down.len());
        let wait = |ms| std::thread::sleep(Duration::from_millis(ms).saturating_sub(started.elapsed()));
        for (i, packet) in moves.iter().enumerate() {
            wait(duration * (i as u64 + 1) / (u64::from(steps) + 1));
            self.0.write_all(packet)?;
        }
        wait(duration);
        self.0.write_all(&up)?;
        if !moves.is_empty() {
            report("move", moves.len(), moves.iter().map(Vec::len).sum());
        }
        report("up", 1, up.len());
        Ok(if steps == 0 { "pair_written" } else { "swipe_written" })
    }

    fn packet(category: u8, event: &[u8], session_key: &[u8; 16]) -> io::Result<Vec<u8>> {
        let length = 4 + 16 + 6 + event.len();
        let mut packet = vec![0; length];
        packet[1] = category;
        packet[2..4].copy_from_slice(&(length as u16).to_be_bytes());
        let (iv, body) = packet[4..].split_first_chunk_mut::<16>().unwrap();
        getrandom::fill(iv).map_err(io::Error::other)?;
        body[..6].fill(0xff);
        body[6..].copy_from_slice(event);
        ctr::Ctr128BE::<aes::Aes128>::new(session_key.into(), (&*iv).into()).apply_keystream(body);
        Ok(packet)
    }
}
