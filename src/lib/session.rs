use crate::binding_trace::{self, Attempt, Trace};
use crate::config::{DeviceIdentity, ReceiverConfig};
use crate::dmsg::{Dmsg, sequence_number};
use crate::exchange;
use crate::observer::{Observer, ReceiverEvent};
use crate::pake::Pake;
use crate::playback;
use crate::protocol::audio::AudioNegotiation;
use crate::protocol::trust::{self, Authentication, Binding, Slot};
use crate::rtsp::Rtsp;
use crate::sink::MediaSinkFactory;
use crate::touch::{TouchEvent, TouchWriter};
use crate::uibc::{Key, MirrorInput, Uibc, trace};
use aes::cipher::{KeyIvInit, StreamCipher};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, Shutdown, TcpStream};
use std::sync::{Arc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::thread;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

pub const PORT: u16 = 62110;
const TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub enum SessionCommand {
    Key(Key),
    Input(MirrorInput, Weak<()>),
    Touch(TouchEvent),
    Stop,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    trigger_type: u8,
    device_name: String,
    device_ip: Ipv4Addr,
    #[serde(default)]
    device_type: Value,
    #[serde(default)]
    is_generic_trusted: Value,
    #[serde(default)]
    auth_version: Value,
    #[serde(default)]
    sequence_number: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Consult {
    port: String,
    #[serde(default)]
    sequence_number: Value,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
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
    pending: Option<(Slot, Binding)>,
    paired_with_pin: bool,
    attempt: Attempt,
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

type ServiceKey = Zeroizing<[u8; 16]>;

#[derive(Clone, Copy)]
enum ReplyMode {
    Standard,
    OhTrusted,
}

impl ReplyMode {
    fn send(
        self,
        wire: &mut Dmsg<TcpStream>,
        log: &Trace<'_>,
        stage: &'static str,
        op: u8,
        request_sequence: &Value,
        mut reply: Value,
    ) -> io::Result<()> {
        if matches!(self, Self::Standard) {
            return log.step(stage, || wire.send(op, &reply));
        }
        let outer = wire.reply_sequence(op);
        let inner = sequence_number(request_sequence);
        if let Some(number) = inner {
            reply["sequenceNumber"] = number.into();
        }
        let correlation = match (outer, inner) {
            (Some(_), Some(_)) => "envelope_and_body",
            (Some(_), None) => "envelope",
            (None, Some(_)) => "body",
            (None, None) => "absent",
        };
        log.mark("reply_sequence", correlation);
        log.step(stage, || wire.send_with_sequence(op, &reply, outer))
    }
}

fn consult(
    wire: &mut Dmsg<TcpStream>,
    key: &[u8; 16],
    log: &Trace<'_>,
    mode: ReplyMode,
) -> io::Result<u16> {
    let consult: Consult = log.receive("receive_consult", wire, 3)?;
    let port = log.step("validate_port", || open_port(&consult.port, key))?;
    mode.send(
        wire,
        log,
        "send_consult_ack",
        3,
        &consult.sequence_number,
        json!({"consultResult": 0, "isVirginSink": false}),
    )?;
    Ok(port)
}

enum Reconnect {
    Verified(u16, ServiceKey),
    Pin(Option<Value>),
}

fn reconnect(
    wire: &mut Dmsg<TcpStream>,
    local_id: &[u8],
    binding: &Binding,
    handshake: &Value,
    peer: &Request,
    observer: &dyn Observer,
    log: &Trace<'_>,
) -> io::Result<Reconnect> {
    let mut offer = handshake.clone();
    offer["isGenericTrusted"] = Value::Bool(true);
    let mode = if wire.is_oh_v1() && peer.is_generic_trusted.as_bool() == Some(true) {
        log.mark("trusted_handshake", "oh_single_confirmed");
        if peer.auth_version.is_null() || peer.auth_version.as_str() == Some("1.0") {
            offer["authVersion"] = json!("1.0");
            let version = if peer.auth_version.is_null() { "default_v1" } else { "v1" };
            log.mark("auth_version", version);
        } else {
            log.mark("auth_version", "other_not_echoed");
        }
        offer["isPwdTrusted"] = Value::Bool(false);
        offer["allowedAlways"] = Value::Bool(true);
        ReplyMode::OhTrusted
    } else {
        log.mark("trusted_handshake", "standard_two_step");
        log.step("send_offer", || wire.send(1, &offer))?;
        ReplyMode::Standard
    };
    offer["isConfirmed"] = Value::Bool(true);
    mode.send(wire, log, "send_confirmation", 1, &peer.sequence_number, offer)?;
    let request: Value = log.receive("receive_challenge", wire, 2)?;
    if request["message"].as_u64() == Some(1) {
        observer.on_event(ReceiverEvent::BindingStatus("peer_requested_pin"));
        return Ok(Reconnect::Pin(Some(request)));
    }
    if request["message"].as_u64() != Some(0x11) {
        observer.on_event(ReceiverEvent::BindingStatus("peer_unsupported"));
        return Ok(Reconnect::Pin(None));
    }
    observer.on_event(ReceiverEvent::BindingStatus("challenge"));
    let operation = match request["payload"]["operationCode"].as_u64() {
        Some(2) => "operation_2",
        Some(6) => "operation_6",
        _ => "other",
    };
    log.mark("auth_operation", operation);
    let (auth, reply) = log.step("prepare_response", || {
        Authentication::start(&request, local_id, binding)
    })?;
    mode.send(wire, log, "send_response", 2, &request["sequenceNumber"], reply)?;
    let proof: Value = log.receive("receive_peer_proof", wire, 2)?;
    if proof["message"].as_u64() != Some(0x12) {
        log.mark("peer_proof_type", "unexpected_message");
    }
    let (mut reply, key) = log.step("verify_peer", || auth.finish(&proof))?;
    if wire.is_oh_v1() {
        let shape = match proof.get("authForm") {
            None => {
                reply
                    .as_object_mut()
                    .ok_or_else(|| invalid("invalid HiChain reply"))?
                    .remove("authForm");
                "oh_compact"
            }
            Some(form) if form.as_u64() == Some(0) => "oh_explicit_zero",
            Some(_) => "oh_other_form_default",
        };
        log.mark("auth_ack_format", shape);
    } else {
        log.mark("auth_ack_format", "standard");
    }
    mode.send(wire, log, "send_auth_ack", 2, &proof["sequenceNumber"], reply)?;
    Ok(Reconnect::Verified(consult(wire, &key, log, mode)?, key))
}

fn pin_pair(
    wire: &mut Dmsg<TcpStream>,
    request: Request,
    local_id: &[u8],
    mut handshake: Value,
    start: Option<Value>,
    observer: &dyn Observer,
    log: &Trace<'_>,
) -> io::Result<(u16, ServiceKey, Binding)> {
    wire.send(1, &handshake)?;
    let pin = random_pin()?;
    observer.on_event(ReceiverEvent::PairingRequested {
        device_name: request.device_name,
        phone_ip: request.device_ip,
        pin: std::str::from_utf8(pin.as_ref()).unwrap().to_owned(),
    });
    handshake["isConfirmed"] = Value::Bool(true);
    wire.send(1, &handshake)?;
    let first = match start {
        Some(message) => message,
        None => log.receive("receive_pin_start", wire, 2)?,
    };
    let (pake, response) = Pake::start(&first, &pin)?;
    drop(pin);
    wire.send(2, &response)?;
    let confirm = log.receive("receive_pin_confirmation", wire, 2)?;
    let (response, keys) = pake.finish(&confirm)?;
    wire.send(2, &response)?;
    let signing = trust::new_signing_key()?;
    let (response, peer) = exchange::respond_signed(
        &log.receive("receive_pin_identity", wire, 2)?,
        &keys.session_key,
        &keys.phone_challenge,
        &keys.local_challenge,
        local_id,
        &signing,
    )?;
    wire.send(2, &response)?;
    let port = consult(wire, &keys.service_key, log, ReplyMode::Standard)?;
    Ok((port, keys.service_key, Binding { signing, peer }))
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
    let attempt = Attempt::new();
    let log = attempt.trace(observer);
    let request: Request = log.receive("receive_request", &mut wire, 1)?;
    if request.trigger_type != 0 || request.device_ip != phone {
        log.mark("check_request", "rejected");
        return Err(invalid("unsupported Cast+ pairing request"));
    }
    log.mark("peer_trust", match request.is_generic_trusted.as_bool() {
        Some(true) => "reported_bound",
        Some(false) => "reported_unbound",
        None => "unreported",
    });
    let handshake = json!({
        "productName": identity.product_name,
        "packageName": identity.package_name,
        "castpluskitVersionName": "",
        "triggerType": 0,
        "handshakeResult": 5,
        "authMode": 1,
        "isGenericTrusted": false,
        "isConfirmed": false,
    });
    let status = |label| observer.on_event(ReceiverEvent::BindingStatus(label));
    let slot = Slot::for_device(local_id, &request.device_name, &request.device_type);
    let mut start = None;
    let mut fallback = false;
    let mut can_save = true;
    if let Some(ref store) = slot {
        let saved = if store.pin_required() {
            status("retry_pin");
            None
        } else if request.is_generic_trusted.as_bool() == Some(false) {
            status("peer_unbound");
            None
        } else {
            match log.step("load_binding", || store.load()) {
                Ok(Some(record)) => Some(record),
                Ok(None) => {
                    status("new_device");
                    None
                }
                Err(_) => {
                    can_save = false;
                    status("read_unavailable");
                    None
                }
            }
        };
        if let Some(binding) = saved {
            status("checking");
            log.step("set_auth_timeout", || wire.set_read_timeout(Duration::from_secs(6)))?;
            let result = reconnect(
                &mut wire, local_id, &binding, &handshake, &request, observer, &log,
            );
            log.step("restore_timeout", || wire.set_read_timeout(TIMEOUT))?;
            match result {
                Ok(Reconnect::Verified(port, key)) => {
                    log.mark("reconnect", "verified");
                    status("verified");
                    return Ok(Some(Projection {
                        port, key, wire, pending: None, paired_with_pin: false, attempt,
                    }));
                }
                Ok(Reconnect::Pin(message)) => start = message,
                Err(error) => {
                    status(match error.kind() {
                        ErrorKind::PermissionDenied => "proof_rejected",
                        ErrorKind::InvalidData => "incompatible",
                        ErrorKind::WouldBlock | ErrorKind::TimedOut => "timeout",
                        _ => binding_trace::failure(&error),
                    });
                    if !matches!(error.kind(), ErrorKind::InvalidData | ErrorKind::PermissionDenied) {
                        store.require_pin();
                        log.mark("fallback", "pin_next_connection");
                        status("retry_pin");
                        return Err(io::Error::other("设备未完成自动认证，请重新选择 CastPlus，下一次将使用配对码。"));
                    }
                }
            }
            fallback = true;
            store.require_pin();
            log.mark("fallback", "pin_same_connection");
            status("fallback_pin");
        }
    } else {
        log.mark("load_binding", "not_eligible");
    }
    let (port, key, binding) = log
        .step("pin_pair", || {
            pin_pair(&mut wire, request, local_id, handshake, start, observer, &log)
        })
        .map_err(|e| {
            if fallback && e.kind() != ErrorKind::PermissionDenied {
                io::Error::other("设备未完成本次配对，请重新选择 CastPlus 并输入新的配对码。")
            } else {
                e
            }
        })?;
    Ok(Some(Projection {
        port,
        key,
        wire,
        pending: slot.filter(|_| can_save).map(|store| (store, binding)),
        paired_with_pin: true,
        attempt,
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
    cast_with_audio(
        stream,
        config,
        local_id,
        commands,
        sink_factory,
        observer,
        &mut AudioNegotiation::default(),
    )
}

pub(crate) fn cast_with_audio(
    stream: TcpStream,
    config: &ReceiverConfig,
    local_id: &[u8],
    commands: &mut Receiver<SessionCommand>,
    sink_factory: &dyn MediaSinkFactory,
    observer: &Arc<dyn Observer>,
    audio: &mut AudioNegotiation,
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
    if session.paired_with_pin {
        observer.on_event(ReceiverEvent::PinVerified {
            phone_ip: config.phone_ip,
            rtsp_port: session.port,
        });
    }
    let mut attempt = |audio: &mut AudioNegotiation| {
        play(&mut session, config, commands, sink_factory, observer, audio)
    };
    let mut result = attempt(audio);
    if result.is_err() && audio.retry_incompatible_selection() {
        observer.on_event(ReceiverEvent::AudioNegotiation {
            message: "audio_fallback stage=selection reason=incompatible retry=default".into(),
        });
        result = attempt(audio);
    }
    session.disconnect();
    result
}

fn play(
    session: &mut Projection,
    config: &ReceiverConfig,
    commands: &mut Receiver<SessionCommand>,
    sink_factory: &dyn MediaSinkFactory,
    observer: &Arc<dyn Observer>,
    audio: &mut AudioNegotiation,
) -> io::Result<()> {
    let key = &*session.key;
    let log = session.attempt.trace(observer.as_ref());
    let mut rtsp = log.step("rtsp_connect", || {
        Rtsp::connect_with_timeout(
            config.phone_ip,
            session.port,
            key,
            config.video,
            Arc::clone(observer),
            if audio.retrying_default() { Duration::from_secs(3) } else { TIMEOUT },
        )
    })?;
    let sockets = log.step("bind_media", || playback::MediaSockets::bind(config.local_ip))?;
    let local_port = sockets.port;
    let ports = log.step("rtsp_setup", || rtsp.setup_with_audio(local_port, audio))?;
    observer.on_event(ReceiverEvent::TransportNegotiated { ports });
    let streams = log.step("connect_media", || {
        sockets.connect(config.phone_ip, ports.video, ports.audio)
    })?;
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
    let policy = Arc::clone(&rtsp.input);
    trace(observer.as_ref(), policy.lock().unwrap().summary(ports.uibc, uibc.is_some()));
    let opened = Instant::now();
    let mut sink = log.step("open_player", || sink_factory.open(&config.identity.display_name))?;
    let media = [streams[0].try_clone()?, streams[1].try_clone()?];
    let control = rtsp.shutdown_handle()?;
    log.step("rtsp_play", || rtsp.play(local_port))?;
    if let Some((store, binding)) = session.pending.take() {
        let status = match log.step("save_binding", || store.save(&binding)) {
            Ok(()) => "saved",
            Err(_) => "write_unavailable",
        };
        observer.on_event(ReceiverEvent::BindingStatus(status));
    }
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
            let mut touch = TouchWriter::new(&policy, cmd_observer.as_ref(), opened, key);
            while !stop_flag.load(Ordering::Acquire) {
                let command = match commands.recv_timeout(Duration::from_millis(100)) {
                    Ok(cmd) => cmd,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        touch.check(&mut uibc, false);
                        continue;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                };
                if stop_flag.load(Ordering::Acquire) {
                    break;
                }
                let keypress = match command {
                    SessionCommand::Touch(event) => {
                        touch.handle(event, &mut uibc);
                        continue;
                    }
                    SessionCommand::Key(keypress) => {
                        touch.check(&mut uibc, true);
                        let allowed = policy.lock().unwrap().mirror_only();
                        if let Err(reason) = allowed {
                            trace(cmd_observer.as_ref(), format!("uibc_block phase=key reason={reason}"));
                            continue;
                        }
                        keypress
                    }
                    SessionCommand::Input(input, permit) => {
                        let n = input.number;
                        let report = |result: &str| {
                            trace(cmd_observer.as_ref(), format!(
                                "uibc_result n={n} result={result} elapsed_ms={}", input.sent.elapsed().as_millis()
                            ));
                        };
                        if permit.upgrade().is_none() {
                            report("cancelled");
                            continue;
                        }
                        touch.check(&mut uibc, true);
                        let Some(control) = uibc.as_mut() else {
                            report("no_channel");
                            continue;
                        };
                        let action = policy.lock().unwrap().prepare(input, opened);
                        match action {
                            Err(reason) => report(reason),
                            Ok(action) => match control.perform(action, key, |phase, count, bytes| {
                                trace(cmd_observer.as_ref(), format!(
                                    "uibc_write n={n} phase={phase} count={count} bytes={bytes}"
                                ));
                            }) {
                                Ok(result) => report(result),
                                Err(error) => {
                                    report(&format!("write_failed error={:?}", error.kind()));
                                    uibc = None;
                                }
                            },
                        }
                        continue;
                    }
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
            touch.check(&mut uibc, true);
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
