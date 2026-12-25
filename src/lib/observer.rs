use crate::rtsp::Ports;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MediaStats {
    pub video_fps: f64,
    pub audio_fps: f64,
    pub audio_bytes: u64,
    pub audio_seconds: f64,
    pub keyframes: u32,
    pub video_mbps: f64,
    pub sink_write_time: Duration,
    pub max_sink_write: Duration,
}

#[derive(Debug, Clone)]
pub enum ReceiverEvent {
    Listening {
        local_ip: Ipv4Addr,
        phone_ip: Ipv4Addr,
        display_name: String,
        discovery_port: u16,
        session_port: u16,
    },
    DiscoveryAck {
        peer: SocketAddrV4,
        message_id: u16,
        code_class: u8,
        code_detail: u8,
    },
    DiscoveryAdvertisementSent {
        peer: SocketAddrV4,
        message_id: u16,
    },
    DiscoveryPortUnreachable {
        peer: SocketAddrV4,
    },
    ServiceMessageUnsupported {
        peer: SocketAddrV4,
    },
    PairingRequested {
        device_name: String,
        phone_ip: Ipv4Addr,
        pin: String,
    },
    PinVerified {
        phone_ip: Ipv4Addr,
        rtsp_port: u16,
    },
    BindingStatus(&'static str),
    BindingTrace {
        attempt: u64,
        stage: &'static str,
        result: &'static str,
        elapsed: Duration,
        total: Duration,
    },
    TransportNegotiated {
        ports: Ports,
    },
    SessionStarted {
        uibc_available: bool,
    },
    SessionEnded,
    ReverseControlUnavailable {
        reason: String,
    },
    ReverseControlFailed {
        reason: String,
    },
    ReverseControlNotNegotiated,
    SessionError {
        reason: String,
    },
    RtspTrace {
        message: String,
    },
    AudioNegotiation {
        message: String,
    },
    InputTrace {
        message: String,
    },
    MediaStats(MediaStats),
}

pub trait Observer: Send + Sync {
    fn on_event(&self, event: ReceiverEvent);
}

pub struct NoopObserver;

impl Observer for NoopObserver {
    fn on_event(&self, _event: ReceiverEvent) {}
}
