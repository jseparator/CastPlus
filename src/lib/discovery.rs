use crate::coap;
use crate::observer::{Observer, ReceiverEvent};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub const PORT: u16 = 5684;
const DISCOVERY: &[u8] = b"device_discover";
const CAST_BUSINESS_TYPE: u8 = 4;
const MAX_SEARCHERS: usize = 64;
const SEARCH_TTL: Duration = Duration::from_secs(120);

pub(crate) enum Peers {
    Fixed(Ipv4Addr),
    Subnet {
        local: Ipv4Addr,
        mask: u32,
        searches: Mutex<VecDeque<(Ipv4Addr, Instant)>>,
    },
}

impl Peers {
    pub(crate) fn subnet(local: Ipv4Addr, prefix: u8) -> Self {
        Self::Subnet {
            local,
            mask: u32::MAX << (32 - prefix),
            searches: Mutex::default(),
        }
    }

    fn accepts_search(&self, ip: Ipv4Addr) -> bool {
        match self {
            Self::Fixed(phone) => *phone == ip,
            Self::Subnet { local, mask, .. } => {
                let host = u32::from(ip) & !*mask;
                ip != *local
                    && !ip.is_loopback()
                    && !ip.is_multicast()
                    && !ip.is_unspecified()
                    && (u32::from(ip) & *mask) == (u32::from(*local) & *mask)
                    && host != 0
                    && host != !*mask
            }
        }
    }

    fn remember(&self, ip: Ipv4Addr) {
        if let Self::Subnet { searches, .. } = self {
            let mut entries = searches.lock().unwrap();
            entries.retain(|(peer, time)| *peer != ip && time.elapsed() < SEARCH_TTL);
            if entries.len() == MAX_SEARCHERS {
                entries.pop_front();
            }
            entries.push_back((ip, Instant::now()));
        }
    }

    pub(crate) fn allows_session(&self, ip: Ipv4Addr) -> bool {
        match self {
            Self::Fixed(phone) => ip == *phone,
            Self::Subnet { searches, .. } => searches
                .lock()
                .unwrap()
                .iter()
                .any(|(peer, time)| *peer == ip && time.elapsed() < SEARCH_TTL),
        }
    }
}

#[derive(Deserialize)]
struct Search<'a> {
    #[serde(rename = "wlanIp")]
    ip: Ipv4Addr,
    #[serde(rename = "coapUri")]
    uri: &'a str,
    #[serde(rename = "bType")]
    business_type: Option<u8>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Advertisement<'a> {
    device_id: &'a str,
    devicename: &'a str,
    #[serde(rename = "type")]
    device_type: u8,
    hicomversion: &'static str,
    mode: u8,
    device_hash: &'a str,
    service_data: &'static str,
    extend_service_data: &'static str,
    wlan_ip: Ipv4Addr,
    capability_bitmap: [u32; 1],
    b_type: u8,
    b_data: &'static str,
}

pub struct DiscoveryPackets {
    pub replies: [Vec<u8>; 2],
    pub local_id: String,
}

pub fn reply_index(payload: &[u8], peer: Ipv4Addr) -> Option<usize> {
    let payload = payload.strip_suffix(&[0]).unwrap_or(payload);
    let search = serde_json::from_slice::<Search<'_>>(payload).ok()?;
    let matches_sender = search.ip == peer
        && search
            .uri
            .strip_prefix("coap://")
            .and_then(|uri| uri.strip_suffix("/device_discover"))
            .and_then(|host| host.parse::<Ipv4Addr>().ok())
            == Some(peer);
    if !matches_sender {
        return None;
    }
    match search.business_type.unwrap_or(0) {
        0 => Some(0),
        CAST_BUSINESS_TYPE => Some(1),
        _ => None,
    }
}

pub(crate) fn build_profile(
    local: Ipv4Addr,
    name: &str,
    id: Option<[u8; 32]>,
) -> io::Result<(String, [Vec<u8>; 2])> {
    let id = match id {
        Some(id) => id,
        None => {
            let mut random = [0u8; 32];
            getrandom::fill(&mut random).map_err(io::Error::other)?;
            random
        }
    };
    let local_id = hex::encode_upper(id);
    let device_id = format!(r#"{{"UDID":"{local_id}"}}"#);
    let device_hash = u64::from_be_bytes(id[..8].try_into().unwrap()).to_string();

    // The Android demo registers TYPE_TV, HW_CAST_MIRROR, and the CastPlus discovery bit.
    let mut profile = Advertisement {
        device_id: &device_id,
        devicename: name,
        device_type: 46,
        hicomversion: "2.1.0.0",
        mode: 0,
        device_hash: &device_hash,
        service_data: "32",
        extend_service_data: "",
        wlan_ip: local,
        capability_bitmap: [1 << 3],
        b_type: 0,
        b_data: "",
    };
    let mut legacy = serde_json::to_vec(&profile)?;
    legacy.push(0);
    profile.b_type = CAST_BUSINESS_TYPE;
    let mut cast = serde_json::to_vec(&profile)?;
    cast.push(0);
    Ok((local_id, [legacy, cast]))
}

pub(crate) fn advertisement(phone: Ipv4Addr, payload: &[u8]) -> Vec<u8> {
    let mut reply = coap::post(&phone.to_string(), DISCOVERY);
    reply.extend_from_slice(payload);
    reply
}

pub fn build_packets(local: Ipv4Addr, phone: Ipv4Addr, name: &str) -> io::Result<DiscoveryPackets> {
    let (local_id, profiles) = build_profile(local, name, None)?;
    Ok(DiscoveryPackets {
        replies: profiles.map(|profile| advertisement(phone, &profile)),
        local_id,
    })
}

pub fn run(
    local: Ipv4Addr,
    phone: Ipv4Addr,
    replies: &mut [Vec<u8>; 2],
    shutdown: &AtomicBool,
    observer: &dyn Observer,
) -> io::Result<()> {
    listen(local, &Peers::Fixed(phone), shutdown, observer, |_, index| {
        replies[index].clone()
    })
}

pub(crate) fn listen(
    local: Ipv4Addr,
    peers: &Peers,
    shutdown: &AtomicBool,
    observer: &dyn Observer,
    reply_for: impl Fn(Ipv4Addr, usize) -> Vec<u8>,
) -> io::Result<()> {
    let tx = UdpSocket::bind((local, 0))?;
    tx.set_nonblocking(true)?;
    // A wildcard bind is needed to receive subnet broadcasts on Windows.
    let rx = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, PORT))?;
    rx.set_read_timeout(Some(Duration::from_millis(200)))?;

    let mut mid = 0u16;
    let mut buf = [0; 2048];
    while !shutdown.load(Ordering::Acquire) {
        match tx.recv_from(&mut buf) {
            Ok((len, SocketAddr::V4(sender)))
                if len >= 4 && buf[0] == 0x60 && sender.port() == PORT
                    && peers.allows_session(*sender.ip()) =>
            {
                let id = u16::from_be_bytes([buf[2], buf[3]]);
                observer.on_event(ReceiverEvent::DiscoveryAck {
                    peer: sender,
                    message_id: id,
                    code_class: buf[1] >> 5,
                    code_detail: buf[1] & 31,
                });
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionReset | ErrorKind::ConnectionRefused
                ) =>
            {
                if let Peers::Fixed(ip) = peers {
                    observer.on_event(ReceiverEvent::DiscoveryPortUnreachable {
                        peer: SocketAddrV4::new(*ip, PORT),
                    });
                }
            }
            Err(e) => return Err(e),
        }

        let (len, SocketAddr::V4(source)) = (match rx.recv_from(&mut buf) {
            Ok(result) => result,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => continue,
            // Winsock reports an oversized datagram instead of returning a truncated packet.
            Err(e) if cfg!(windows) && e.raw_os_error() == Some(10040) => continue,
            Err(e) => return Err(e),
        }) else {
            continue;
        };
        let phone = *source.ip();
        if !peers.accepts_search(phone) || len == buf.len() {
            continue;
        }
        let Some(request) = coap::parse_post(&buf[..len]) else {
            continue;
        };
        if request.path == DISCOVERY && request.non_confirmable {
            let Some(index) = reply_index(request.payload, phone) else {
                continue;
            };
            let mut reply = reply_for(phone, index);
            // nStackX answers a broadcast with a separate confirmable POST, not a CoAP response.
            mid = mid.wrapping_add(1);
            reply[2..4].copy_from_slice(&mid.to_be_bytes());
            let destination = SocketAddrV4::new(phone, PORT);
            if tx.send_to(&reply, destination).is_err() {
                observer.on_event(ReceiverEvent::DiscoveryPortUnreachable { peer: destination });
                continue;
            }
            peers.remember(phone);
            observer.on_event(ReceiverEvent::DiscoveryAdvertisementSent {
                peer: source,
                message_id: mid,
            });
        } else if request.path == b"service_msg" && peers.allows_session(phone) {
            observer.on_event(ReceiverEvent::ServiceMessageUnsupported { peer: source });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_matching_sender_can_request_a_reply() {
        let phone = Ipv4Addr::new(192, 168, 31, 49);
        assert_eq!(
            reply_index(
                br#"{"wlanIp":"192.168.31.49","coapUri":"coap://192.168.31.49/device_discover"}"#,
                phone
            ),
            Some(0)
        );
        assert_eq!(
            reply_index(
                br#"{"wlanIp":"192.168.31.49","coapUri":"coap://192.168.31.49/device_discover","bType":4}"#,
                phone
            ),
            Some(1)
        );
        assert_eq!(
            reply_index(
                br#"{"wlanIp":"192.168.31.49","coapUri":"coap://192.168.31.50/device_discover"}"#,
                phone
            ),
            None
        );
        assert_eq!(
            reply_index(
                br#"{"wlanIp":"192.168.31.49","coapUri":"coap://192.168.31.49/device_discover","bType":9}"#,
                phone
            ),
            None
        );
    }
}
