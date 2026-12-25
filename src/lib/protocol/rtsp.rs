//! Legacy Cast+ (HiSight) RTSP control channel.
//!
//! Wire protocol recovered from the shipped sink SDK
//! (`engine.jar: com.huawei.hisight.hisight.d.{a,b,c}`):
//!
//! * TCP, every message framed as `[u32 BE length][payload]`.
//! * Before the algorithm handshake the payload is the raw RTSP text.
//! * Both sides exchange a plaintext `ANNOUNCE` (ours first); after each is
//!   answered 200 OK in the clear, payloads are `[16B random IV][AES-128-CTR
//!   ciphertext]` with a fresh IV per message (`hisight.c.a`, alg `aes128ctr`).
//! * The phone then drives `OPTIONS`, `GET_PARAMETER` (M1) and
//!   `SET_PARAMETER` (M4); we answer, then issue `SETUP` (M6) and `PLAY`
//!   (M7) and keep the session alive with `GET_PARAMETER` (M10).
//!
//! Unsupported optional transports are simply left out of the capability
//! answer (notably `his_vtp`, so the source falls back to plain TCP video).

use crate::config::VideoConfig;
use crate::observer::{Observer, ReceiverEvent};
use crate::protocol::audio::AudioNegotiation;
use crate::uibc::InputPolicy;
use std::collections::HashMap;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aes::cipher::{KeyIvInit, StreamCipher};
use getrandom::fill;

type Aes128Ctr = ctr::Ctr128BE<aes::Aes128>;

/// Negotiated transport endpoints reported by the phone in the `SETUP`
/// response (`Transport` header: `server_port`, `remotectl_port`,
/// `rtcp_port`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ports {
    /// Source RTP video port (`server_port=`).
    pub video: u16,
    /// Source audio port, when advertised (`audio_port=`).
    pub audio: Option<u16>,
    /// Source UIBC (remote control) port (`remotectl_port=`).
    pub uibc: Option<u16>,
    /// Source RTCP port (`rtcp_port=`).
    pub rtcp: Option<u16>,
}

const MAX_FRAME: usize = 65_000;
const KEEPALIVE_PERIOD: Duration = Duration::from_secs(40);
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(5);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);

pub struct Rtsp {
    stream: TcpStream,
    /// Bytes read past the current frame boundary, not yet consumed.
    pending: Vec<u8>,
    encrypted: bool,
    key: [u8; 16],
    cseq: u32,
    /// RTSP session id from the SETUP response; empty until then (`*` target).
    session: String,
    his_version: u32,
    video: VideoConfig,
    pub(crate) input: Arc<Mutex<InputPolicy>>,
    observer: Arc<dyn Observer>,
}

/// A parsed RTSP message (request or response).
struct Message {
    start: String,
    /// Header names lowercased.
    headers: HashMap<String, String>,
    raw: String,
}

impl Message {
    fn parse(text: &str) -> Self {
        let mut headers = HashMap::new();
        let mut start = String::new();
        let mut in_body = false;
        for (i, line) in text.split("\r\n").enumerate() {
            if i == 0 {
                start = line.to_string();
                continue;
            }
            if in_body || line.is_empty() {
                in_body = true;
                continue;
            }
            if let Some((name, value)) = line.split_once(':')
                && !name.is_empty()
                && !value.trim().is_empty()
            {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
            }
        }
        Self {
            start,
            headers,
            raw: text.to_string(),
        }
    }

    fn is_response(&self) -> bool {
        self.start.starts_with("RTSP/")
    }

    fn method(&self, method: &str) -> bool {
        self.start.starts_with(method)
    }

    fn ok(&self) -> bool {
        self.start.contains("200 OK")
    }

    fn cseq(&self) -> u32 {
        self.headers
            .get("cseq")
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0)
    }

    /// Case-insensitive lookup of `name=` inside the whole message,
    /// mirroring the sink's `GetSpecificStr` scan terminated by `;`.
    fn find_token(&self, name: &str) -> Option<u16> {
        let needle = format!("{}=", name.to_ascii_lowercase());
        let hay = self.raw.to_ascii_lowercase();
        let mut rest = hay.as_str();
        while let Some(pos) = rest.find(&needle) {
            let value = &rest[pos + needle.len()..];
            let value = value.split(';').next().unwrap_or("");
            if let Ok(port) = value.trim().parse::<u16>() {
                return Some(port);
            }
            rest = value;
        }
        None
    }
}

impl Rtsp {
    /// Connect to the phone's RTSP control port. `key` is the 16-byte session
    /// key obtained during the DMsg consult (operType 3).
    pub fn connect(
        phone: Ipv4Addr,
        port: u16,
        key: &[u8; 16],
        video: VideoConfig,
        observer: Arc<dyn Observer>,
    ) -> io::Result<Self> {
        Self::connect_with_timeout(phone, port, key, video, observer, Duration::from_secs(60))
    }

    pub(crate) fn connect_with_timeout(
        phone: Ipv4Addr,
        port: u16,
        key: &[u8; 16],
        video: VideoConfig,
        observer: Arc<dyn Observer>,
        timeout: Duration,
    ) -> io::Result<Self> {
        let stream = TcpStream::connect_timeout(&SocketAddr::from((phone, port)), timeout)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        Ok(Self {
            stream,
            pending: Vec::new(),
            encrypted: false,
            key: *key,
            cseq: 0,
            session: String::new(),
            his_version: 1,
            video: video.clamped(),
            input: Arc::new(Mutex::new(InputPolicy::new(video.clamped()))),
            observer,
        })
    }

    /// Clones the control stream so the playback window/console can issue a
    /// teardown (e.g. `TEARDOWN`) while `run()` keeps owning the read loop.
    pub fn shutdown_handle(&self) -> io::Result<TcpStream> {
        self.stream.try_clone()
    }

    /// Handshake per `hisight.d.c.b` and the live capture: we open with a
    /// plaintext ANNOUNCE, the phone answers 200 clear, then sends its own
    /// plaintext ANNOUNCE (encrypt_description + traceid); we answer that in
    /// the clear too, and only then arm AES-128-CTR. OPTIONS is exchanged
    /// both ways, GET_PARAMETER answers our capabilities, SET_PARAMETER (M4)
    /// is acknowledged and `SETUP` (M6) returns the source's ports.
    pub fn setup(&mut self, local_video_port: u16) -> io::Result<Ports> {
        self.setup_with_audio(local_video_port, &mut AudioNegotiation::default())
    }

    pub(crate) fn setup_with_audio(
        &mut self,
        local_video_port: u16,
        audio: &mut AudioNegotiation,
    ) -> io::Result<Ports> {
        let body = "encrypt_description: encrypt_list=aes128ctr;version=1\r\n";
        let cseq = self.next_cseq();
        self.send(&format!(
            "ANNOUNCE * RTSP/1.0\r\nCSeq: {cseq}\r\nContent-Type: text/parameters\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        ))?;
        self.log("sent plaintext ANNOUNCE");

        let ack = self.recv_message()?;
        if !ack.is_response() || !ack.ok() {
            return Err(invalid(&format!("ANNOUNCE rejected: {}", ack.start)));
        }
        self.log("phone accepted ANNOUNCE");

        // The phone's own ANNOUNCE also arrives in the clear (with an extra
        // blank line after CSeq; the parser tolerates blank lines).
        let announce = self.recv_message()?;
        if !announce.method("ANNOUNCE") {
            return Err(invalid(&format!(
                "expected phone ANNOUNCE, got {}",
                announce.start
            )));
        }
        let encrypt = announce
            .raw
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("encrypt_description:"))
            .unwrap_or_default()
            .to_string();
        self.log(&format!("phone ANNOUNCE: {}", encrypt.trim()));
        self.send(&self.response(announce.cseq(), ""))?;
        self.encrypted = true;
        self.log("CTR armed");

        let mut options_sent = false;
        loop {
            let msg = self.recv_message()?;
            if msg.is_response() {
                if !msg.ok() {
                    return Err(invalid(&format!("request failed: {}", msg.start)));
                }
                continue;
            }
            if msg.method("OPTIONS") {
                self.send(&self.response(
                    msg.cseq(),
                    &format!(
                        "Public: hisight{}, GET_PARAMETER, SET_PARAMETER\r\n",
                        self.his_version
                    ),
                ))?;
                self.log("answered OPTIONS");
                if !options_sent {
                    // `h()` sends our OPTIONS right after answering the phone's.
                    options_sent = true;
                    let cseq = self.next_cseq();
                    self.send(&format!(
                        "OPTIONS * RTSP/1.0\r\nDate: {}\r\nCseq: {cseq}\r\n\
                         Require: hisight{}\r\n\r\n",
                        http_date(),
                        self.his_version
                    ))?;
                    self.log("sent OPTIONS");
                }
            } else if msg.method("GET_PARAMETER") {
                let body = self.capabilities(&msg, audio);
                let caps = if body.is_empty() {
                    self.response(msg.cseq(), "")
                } else {
                    let headers = format!(
                        "Content-Type: text/parameters\r\nContent-Length: {}\r\n",
                        body.len()
                    );
                    self.response(msg.cseq(), &headers) + &body
                };
                self.send(&caps)?;
            } else if msg.method("SET_PARAMETER") {
                self.collect_input(&msg);
                audio.collect(&msg.raw);
                let trigger = msg
                    .raw
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.trim().eq_ignore_ascii_case("his_trigger_method"))
                    .map(|(_, value)| value.trim().trim_end_matches(';'));
                for line in msg.raw.lines() {
                    let lower = line.to_ascii_lowercase();
                    if lower.starts_with("his_video_formats:")
                        || lower.starts_with("his_media_capability:")
                        || lower.starts_with("his_vtp:")
                    {
                        self.log(&format!("M4 {}", line.trim()));
                    }
                }
                self.send(&self.response(msg.cseq(), ""))?;
                if trigger == Some("SETUP") {
                    audio.report(self.observer.as_ref())?;
                    return self.setup_transport(local_video_port);
                }
            } else {
                return Err(invalid(&format!("unexpected request {}", msg.start)));
            }
        }
    }

    /// M6: `SETUP` with our video port, parse the source's ports.
    fn setup_transport(&mut self, local_video_port: u16) -> io::Result<Ports> {
        let cseq = self.next_cseq();
        self.send(&format!(
            "SETUP * RTSP/1.0\r\nCSeq: {cseq}\r\n\
             Transport: RTP/AVP/UDP;unicast;client_port={local_video_port}\r\n\r\n"
        ))?;
        let response = self.expect_response(cseq)?;
        if let Some(transport) = response.headers.get("transport") {
            self.log(&format!("Transport: {transport}"));
        }
        if let Some(session) = response.headers.get("session") {
            self.session = session.clone();
        }
        let video = response
            .find_token("server_port")
            .ok_or_else(|| invalid("SETUP response without server_port"))?;
        let ports = Ports {
            video,
            audio: response.find_token("audio_port"),
            uibc: response.find_token("remotectl_port"),
            rtcp: response.find_token("rtcp_port").filter(|&port| port != 0),
        };
        self.log(&format!("SETUP ok: {ports:?}"));
        Ok(ports)
    }

    /// M7: `PLAY` with the local video port.
    pub fn play(&mut self, local_video_port: u16) -> io::Result<()> {
        let cseq = self.next_cseq();
        let target = if self.session.is_empty() {
            "*"
        } else {
            &self.session
        };
        self.send(&format!(
            "PLAY {target} RTSP/1.0\r\nCSeq: {cseq}\r\n\
             Transport: RTP/AVP/UDP;unicast;client_port={local_video_port}\r\n\r\n"
        ))?;
        self.expect_response(cseq)?;
        self.log("PLAY ok");
        Ok(())
    }

    /// Maintenance loop: answers source requests, sends M10 keepalives every
    /// 40 s (5 s deadline) and returns when the source tears the session down
    /// or the connection dies.
    pub fn run(&mut self) -> io::Result<()> {
        let mut next_keepalive = Instant::now() + KEEPALIVE_PERIOD;
        loop {
            let wait = next_keepalive.saturating_duration_since(Instant::now());
            self.stream
                .set_read_timeout(Some(wait.max(Duration::from_millis(100))))?;
            match self.recv_frame() {
                Ok(text) => {
                    let msg = Message::parse(&text);
                    if msg.is_response() {
                        continue; // keepalive ack or late response
                    }
                    if msg.method("TEARDOWN") {
                        self.send(&self.response(msg.cseq(), "")).ok();
                        self.log("TEARDOWN from source");
                        return Ok(());
                    }
                    // M5 trigger, SEND_EVENT_CHANGE, OPTIONS or
                    // GET_PARAMETER keepalive probes from the source.
                    self.collect_input(&msg);
                    self.send(&self.response(msg.cseq(), ""))?;
                }
                Err(error)
                    if error.kind() == ErrorKind::WouldBlock
                        || error.kind() == ErrorKind::TimedOut =>
                {
                    if Instant::now() >= next_keepalive {
                        let cseq = self.next_cseq();
                        self.send(&format!(
                            "GET_PARAMETER rtsp://localhost/hisight{} RTSP/1.0\r\nDate: {}\r\n\
                             Cseq: {cseq}\r\n\r\n",
                            self.his_version,
                            http_date()
                        ))?;
                        self.stream.set_read_timeout(Some(KEEPALIVE_TIMEOUT))?;
                        let ack = self.recv_message()?;
                        if !ack.is_response() || !ack.ok() {
                            return Err(invalid("keepalive rejected"));
                        }
                        next_keepalive = Instant::now() + KEEPALIVE_PERIOD;
                        self.log("keepalive ok");
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn collect_input(&self, msg: &Message) {
        if msg.method("SET_PARAMETER") {
            self.input.lock().unwrap().collect(&msg.raw, self.observer.as_ref());
        }
    }

    // ---- capability answer -------------------------------------------------

    /// Answers the requested capabilities, optionally adding AAC format details.
    fn capabilities(&self, request: &Message, audio: &mut AudioNegotiation) -> String {
        let asked = request.raw.to_ascii_lowercase();
        let mut body = String::new();
        if asked.contains("his_version") {
            body.push_str(&format!("his_version: {}\r\n", self.his_version));
        }
        if asked.contains("his_video_formats") {
            let VideoConfig {
                fps,
                width,
                height,
                bitrate,
            } = self.video;
            let gop = if std::env::var_os("CASTPLUS_MPV").is_some() {
                fps.clamp(30, 600)
            } else {
                (fps * 2).clamp(30, 600)
            };
            let vbr_min = (bitrate / 4).max(500_000);
            let vbr_max = (bitrate + bitrate / 2).min(20_000_000);
            let dpi = if height >= 1080 { 240 } else { 160 };
            body.push_str(&format!(
                "his_video_formats: codecs 1; fps {fps}; gop {gop}; bitrate {bitrate}; \
                 vbr-min {vbr_min}; vbr-max {vbr_max}; dpi {dpi}; scr-w {width}; scr-h {height}; \
                 width {width}; height {height}\r\n"
            ));
        }
        if asked.contains("his_audio_codecs") {
            // 1 = AAC (sink default `h = 1` in `hisight.d.b.a`).
            body.push_str("his_audio_codecs: 1\r\n");
        }
        audio.answer(
            &request.raw,
            request.cseq(),
            &mut body,
            self.observer.as_ref(),
        );
        if asked.contains("his_uibc_capability") {
            self.input.lock().unwrap().offer(&mut body, self.observer.as_ref());
        }
        if asked.contains("his_feature") {
            body.push_str("his_feature: input_feature_set=101, 102, 103;\r\n");
        }
        if asked.contains("his_media_capability") {
            body.push_str("his_media_capability: {\"h265_supported\":false,\"slice_num_splice\":false,\"slice_num_advance\":false,\"max_inputbuffer_size_slice_num\":1,\"slice_size_splice\":false,\"slice_size_advance\":false,\"max_inputbuffer_size_slice_size\":1,\"none_slice\":true};\r\n");
        }
        // his_vtp intentionally absent: request plain TCP media transport.
        body
    }

    // ---- framing and crypto ------------------------------------------------

    fn next_cseq(&mut self) -> u32 {
        self.cseq += 1;
        self.cseq
    }

    fn response(&self, cseq: u32, extra_headers: &str) -> String {
        let mut msg = format!(
            "RTSP/1.0 200 OK\r\nDate: {}\r\nCseq: {cseq}\r\n",
            http_date()
        );
        msg.push_str(extra_headers);
        msg.push_str("\r\n");
        msg
    }

    fn send(&mut self, text: &str) -> io::Result<()> {
        self.send_raw(&self.seal(text.as_bytes()))
    }

    /// `[4B BE length][payload]`, length and payload flushed separately like
    /// the reference implementation.
    fn send_raw(&mut self, payload: &[u8]) -> io::Result<()> {
        if payload.len() > MAX_FRAME - 16 {
            return Err(invalid("RTSP message too large"));
        }
        self.stream
            .write_all(&(payload.len() as u32).to_be_bytes())?;
        self.stream.flush()?;
        self.stream.write_all(payload)?;
        self.stream.flush()
    }

    /// Prefixes a fresh random IV and encrypts under AES-128-CTR.
    fn seal(&self, plaintext: &[u8]) -> Vec<u8> {
        if !self.encrypted {
            return plaintext.to_vec();
        }
        let mut iv = [0u8; 16];
        fill(&mut iv).expect("system RNG");
        let mut out = Vec::with_capacity(16 + plaintext.len());
        out.extend_from_slice(&iv);
        out.extend_from_slice(plaintext);
        Aes128Ctr::new(&self.key.into(), &iv.into()).apply_keystream(&mut out[16..]);
        out
    }

    fn open(&self, payload: &[u8]) -> io::Result<String> {
        let plain: Vec<u8> = if !self.encrypted {
            payload.to_vec()
        } else {
            if payload.len() < 16 {
                return Err(invalid("encrypted frame shorter than IV"));
            }
            let (iv, body) = payload.split_at(16);
            let mut body = body.to_vec();
            Aes128Ctr::new(&self.key.into(), iv.into()).apply_keystream(&mut body);
            body
        };
        String::from_utf8(plain).map_err(|_| invalid("RTSP message is not UTF-8"))
    }

    fn recv_message(&mut self) -> io::Result<Message> {
        Ok(Message::parse(&self.recv_frame()?))
    }

    fn recv_frame(&mut self) -> io::Result<String> {
        let mut length = [0u8; 4];
        self.read_exact_buffered(&mut length)?;
        let len = u32::from_be_bytes(length) as usize;
        if len == 0 || len > MAX_FRAME {
            return Err(invalid("invalid RTSP frame length"));
        }
        let mut payload = vec![0u8; len];
        self.read_exact_buffered(&mut payload)?;
        self.open(&payload)
    }

    /// `read_exact` served from `pending` first, tolerating `Interrupted`.
    fn read_exact_buffered(&mut self, out: &mut [u8]) -> io::Result<()> {
        let mut filled = 0;
        while filled < out.len() {
            let take = self.pending.len().min(out.len() - filled);
            out[filled..filled + take].copy_from_slice(&self.pending[..take]);
            self.pending.drain(..take);
            filled += take;
            if filled == out.len() {
                return Ok(());
            }
            let mut chunk = [0u8; 8192];
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err(io::Error::from(ErrorKind::UnexpectedEof)),
                Ok(n) => self.pending.extend_from_slice(&chunk[..n]),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn expect_response(&mut self, cseq: u32) -> io::Result<Message> {
        loop {
            let response = self.recv_message()?;
            if response.is_response() && response.cseq() == cseq {
                if response.ok() {
                    return Ok(response);
                }
                return Err(invalid(&format!(
                    "request CSeq {cseq} failed: {}",
                    response.start
                )));
            }
            if response.method("SET_PARAMETER") || response.method("GET_PARAMETER") {
                self.collect_input(&response);
                self.send(&self.response(response.cseq(), ""))?;
            } else if !response.is_response() {
                return Err(invalid(&format!(
                    "expected response to CSeq {cseq}, got {}",
                    response.start
                )));
            }
        }
    }
    fn log(&self, message: &str) {
        self.observer.on_event(ReceiverEvent::RtspTrace {
            message: message.to_owned(),
        });
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

/// `Date: yyyy-MM-dd HH:mm:ss aa EE` like the reference `SimpleDateFormat`.
fn http_date() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64;
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let (hour, minute, second) = (
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60,
        secs_of_day % 60,
    );
    let weekday = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"]
        [usize::try_from(days.rem_euclid(7)).expect("weekday index")];
    let (am_pm, hour12) = if hour < 12 {
        ("AM", if hour == 0 { 12 } else { hour })
    } else {
        ("PM", hour - 12)
    };
    format!("{year:04}-{month:02}-{day:02} {hour12:02}:{minute:02}:{second:02} {am_pm} {weekday}")
}

/// Howard Hinnant's days-to-civil-date algorithm.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}
