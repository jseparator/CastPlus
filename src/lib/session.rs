use crate::config::{DeviceIdentity, ReceiverConfig};
use crate::dmsg::Dmsg;
use crate::exchange;
use crate::observer::{Observer, ReceiverEvent};
use crate::pake::Pake;
use crate::playback;
use crate::rtsp::Rtsp;
use crate::sink::MediaSinkFactory;
use crate::uibc::{Key, Uibc};
use aes::cipher::{KeyIvInit, StreamCipher};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, Shutdown, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::thread;
use std::time::Duration;
use zeroize::Zeroizing;

pub const PORT: u16 = 62110;
const TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionCommand {
    Key(Key),
    Stop,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    trigger_type: u8,
    device_name: String,
    device_ip: Ipv4Addr,
}

#[derive(Deserialize)]
struct Consult {
    port: String,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

fn expect<T: DeserializeOwned>(wire: &mut Dmsg<TcpStream>, op: u8) -> io::Result<T> {
    let incoming = wire.recv()?.ok_or_else(|| {
        io::Error::new(
            ErrorKind::UnexpectedEof,
            "phone closed the Cast+ pairing session",
        )
    })?;
    if incoming.oper_type != op {
        return Err(invalid("unexpected HiSight pairing message"));
    }
    Ok(serde_json::from_str(&incoming.data)?)
}

fn random_pin() -> io::Result<Zeroizing<[u8; 6]>> {
    const RANGE: u32 = 1_000_000;
    loop {
        let mut bytes = [0; 4];
        getrandom::fill(&mut bytes).map_err(io::Error::other)?;
        let mut n = u32::from_ne_bytes(bytes);
        if n >= (u32::MAX / RANGE) * RANGE {
            continue;
        }
        let mut pin = Zeroizing::new([b'0'; 6]);
        for digit in pin.iter_mut().rev() {
            *digit += (n % 10) as u8;
            n /= 10;
        }
        return Ok(pin);
    }
}

pub struct Projection {
    pub port: u16,
    pub key: Zeroizing<[u8; 16]>,
    wire: Dmsg<TcpStream>,
}

impl Projection {
    pub fn disconnect(&mut self) {
        let _ = self
            .wire
            .send(3, &json!({"consultResult": 9, "isVirginSink": false}));
    }
}

fn open_port(port: &str, key: &[u8; 16]) -> io::Result<u16> {
    let mut bytes = [0u8; 20];
    let mut chars = port.chars();
    for byte in &mut bytes {
        *byte = chars
            .next()
            .and_then(|c| u8::try_from(u32::from(c)).ok())
            .ok_or_else(|| invalid("invalid encoded HiSight port"))?;
    }
    if chars.next().is_some() {
        return Err(invalid("invalid encoded HiSight port length"));
    }
    let (iv, data) = bytes.split_first_chunk_mut::<16>().unwrap();
    let mut cipher = ctr::Ctr128BE::<aes::Aes128>::new(key.into(), (&*iv).into());
    cipher.apply_keystream(data);
    let port = u16::try_from(u32::from_be_bytes((&*data).try_into().unwrap()))
        .map_err(|_| invalid("invalid HiSight TCP port"))?;
    if port == 0 {
        return Err(invalid("invalid HiSight TCP port"));
    }
    Ok(port)
}

pub fn pair(
    stream: TcpStream,
    phone: Ipv4Addr,
    identity: &DeviceIdentity,
    local_id: &[u8],
    observer: &dyn Observer,
) -> io::Result<Option<Projection>> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    let mut wire = Dmsg::new(stream);
    let request: Request = expect(&mut wire, 1)?;
    if request.trigger_type != 0 || request.device_ip != phone {
        return Err(invalid("unsupported Cast+ pairing request"));
    }
    let mut handshake = json!({
        "productName": identity.product_name,
        "packageName": identity.package_name,
        "castpluskitVersionName": "",
        "triggerType": 0,
        "handshakeResult": 5,
        "authMode": 1,
        "isGenericTrusted": false,
        "isConfirmed": false,
    });
    wire.send(1, &handshake)?;
    let pin = random_pin()?;
    observer.on_event(ReceiverEvent::PairingRequested {
        device_name: request.device_name,
        phone_ip: phone,
        pin: std::str::from_utf8(pin.as_ref()).unwrap().to_owned(),
    });
    handshake["isConfirmed"] = Value::Bool(true);
    wire.send(1, &handshake)?;
    let (pake, response) = Pake::start(&expect(&mut wire, 2)?, &pin)?;
    drop(pin);
    wire.send(2, &response)?;
    let (response, keys) = pake.finish(&expect(&mut wire, 2)?)?;
    wire.send(2, &response)?;
    let response = exchange::respond(
        &expect(&mut wire, 2)?,
        &keys.session_key,
        &keys.phone_challenge,
        &keys.local_challenge,
        local_id,
    )?;
    wire.send(2, &response)?;

    let consult: Consult = expect(&mut wire, 3)?;
    let port = open_port(&consult.port, &keys.service_key)?;
    wire.send(3, &json!({"consultResult": 0, "isVirginSink": false}))?;
    Ok(Some(Projection {
        port,
        key: keys.service_key,
        wire,
    }))
}

pub fn cast(
    stream: TcpStream,
    config: &ReceiverConfig,
    local_id: &[u8],
    commands: &mut Receiver<SessionCommand>,
    sink_factory: &dyn MediaSinkFactory,
    observer: &Arc<dyn Observer>,
) -> io::Result<()> {
    let Some(mut session) = pair(
        stream,
        config.phone_ip,
        &config.identity,
        local_id,
        observer.as_ref(),
    )?
    else {
        return Ok(());
    };
    observer.on_event(ReceiverEvent::PinVerified {
        phone_ip: config.phone_ip,
        rtsp_port: session.port,
    });
    let result = play(&session, config, commands, sink_factory, observer);
    session.disconnect();
    result
}

fn play(
    session: &Projection,
    config: &ReceiverConfig,
    commands: &mut Receiver<SessionCommand>,
    sink_factory: &dyn MediaSinkFactory,
    observer: &Arc<dyn Observer>,
) -> io::Result<()> {
    let key = &*session.key;
    let mut rtsp = Rtsp::connect(
        config.phone_ip,
        session.port,
        key,
        config.video,
        Arc::clone(observer),
    )?;
    let sockets = playback::MediaSockets::bind(config.local_ip)?;
    let local_port = sockets.port;
    let ports = rtsp.setup(local_port)?;
    observer.on_event(ReceiverEvent::TransportNegotiated { ports });
    let streams = sockets.connect(config.phone_ip, ports.video, ports.audio)?;
    let mut uibc = if let Some(port) = ports.uibc {
        match Uibc::connect(config.phone_ip, port) {
            Ok(control) => Some(control),
            Err(error) => {
                observer.on_event(ReceiverEvent::ReverseControlUnavailable {
                    reason: error.to_string(),
                });
                None
            }
        }
    } else {
        None
    };
    let mut sink = sink_factory.open(&config.identity.display_name)?;
    let media = [streams[0].try_clone()?, streams[1].try_clone()?];
    let control = rtsp.shutdown_handle()?;
    rtsp.play(local_port)?;
    observer.on_event(ReceiverEvent::SessionStarted {
        uibc_available: uibc.is_some(),
    });

    let stopped = AtomicBool::new(false);
    let stop = || {
        if !stopped.swap(true, Ordering::AcqRel) {
            let _ = control.shutdown(Shutdown::Both);
            for socket in &media {
                let _ = socket.shutdown(Shutdown::Both);
            }
            true
        } else {
            false
        }
    };
    let stop_ref = &stop;
    thread::scope(|scope| {
        let stop_flag = &stopped;
        let cmd_observer = Arc::clone(observer);
        scope.spawn(move || {
            while !stop_flag.load(Ordering::Acquire) {
                let command = match commands.recv_timeout(Duration::from_millis(100)) {
                    Ok(cmd) => cmd,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                };
                let keypress = match command {
                    SessionCommand::Key(keypress) => keypress,
                    SessionCommand::Stop => {
                        stop_ref();
                        break;
                    }
                };
                match uibc.as_mut() {
                    Some(control) => {
                        if let Err(error) = control.send(keypress, key) {
                            cmd_observer.on_event(ReceiverEvent::ReverseControlFailed {
                                reason: error.to_string(),
                            });
                            uibc = None;
                        }
                    }
                    None => cmd_observer.on_event(ReceiverEvent::ReverseControlNotNegotiated),
                }
            }
        });
        let remote = scope.spawn(move || {
            let result = rtsp.run();
            if stop_ref() { result } else { Ok(()) }
        });
        let local = playback::run(streams, sink.as_mut(), key, observer.as_ref(), || {
            stop();
        });
        stop();
        local.and(remote.join().expect("Cast+ RTSP thread panicked"))
    })
}
