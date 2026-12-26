use crate::config::ReceiverConfig;
use crate::discovery;
use crate::observer::{Observer, ReceiverEvent};
use crate::protocol::audio::AudioNegotiation;
use crate::session::{self, SessionCommand};
use crate::sink::MediaSinkFactory;
use crate::touch::Touch;
use crate::uibc::{Key, MirrorInput};
use std::collections::HashSet;
use std::io::{self, ErrorKind};
use std::net::{IpAddr, TcpListener};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver as MpscReceiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct Controller {
    commands: Sender<SessionCommand>,
    shutdown: Arc<AtomicBool>,
}

impl Controller {
    pub fn begin_touch(
        &self,
        number: u64,
        opened: Instant,
        video: [u16; 2],
        at: [u16; 2],
        permit: &Arc<()>,
    ) -> Option<Touch> {
        Touch::begin(self.commands.clone(), number, opened, video, at, permit)
    }

    pub fn send_mirror_input(&self, input: MirrorInput, permit: &Arc<()>) -> bool {
        self.commands
            .send(SessionCommand::Input(input, Arc::downgrade(permit)))
            .is_ok()
    }

    pub fn send_key(&self, key: Key) -> bool {
        self.commands.send(SessionCommand::Key(key)).is_ok()
    }

    pub fn stop_session(&self) -> bool {
        self.commands.send(SessionCommand::Stop).is_ok()
    }

    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = self.commands.send(SessionCommand::Stop);
    }
}

pub struct ControlChannel {
    commands: MpscReceiver<SessionCommand>,
    shutdown: Arc<AtomicBool>,
}

pub fn control_channel() -> (Controller, ControlChannel) {
    let (commands, rx) = mpsc::channel();
    let shutdown = Arc::new(AtomicBool::new(false));
    (
        Controller {
            commands,
            shutdown: Arc::clone(&shutdown),
        },
        ControlChannel {
            commands: rx,
            shutdown,
        },
    )
}

pub struct CastPlusReceiver {
    config: ReceiverConfig,
    device_id: Option<[u8; 32]>,
    sink_factory: Arc<dyn MediaSinkFactory>,
    observer: Arc<dyn Observer>,
}

impl CastPlusReceiver {
    pub fn new(
        config: ReceiverConfig,
        sink_factory: Arc<dyn MediaSinkFactory>,
        observer: Arc<dyn Observer>,
    ) -> Result<Self, &'static str> {
        config.validate()?;
        Ok(Self {
            config,
            device_id: None,
            sink_factory,
            observer,
        })
    }

    pub fn with_device_id(mut self, id: [u8; 32]) -> Self {
        self.device_id = Some(id);
        self
    }

    pub fn run(self, mut control: ControlChannel) -> io::Result<()> {
        let listener = TcpListener::bind((self.config.local_ip, session::PORT))?;
        listener.set_nonblocking(true)?;
        let (local_id, profiles) = discovery::build_profile(
            self.config.local_ip,
            &self.config.identity.display_name,
            self.device_id,
        )?;
        let peers = match self.config.discovery_prefix {
            Some(prefix) => discovery::Peers::subnet(self.config.local_ip, prefix),
            None => discovery::Peers::Fixed(self.config.phone_ip),
        };

        self.observer.on_event(ReceiverEvent::Listening {
            local_ip: self.config.local_ip,
            phone_ip: self.config.phone_ip,
            display_name: self.config.identity.display_name.clone(),
            discovery_port: discovery::PORT,
            session_port: session::PORT,
        });

        let session_config = &self.config;
        let session_peers = &peers;
        let session_observer = Arc::clone(&self.observer);
        let session_sink_factory = Arc::clone(&self.sink_factory);
        let session_shutdown = Arc::clone(&control.shutdown);

        thread::scope(|scope| {
            scope.spawn(move || {
                let prefer_320 = std::env::var("CASTPLUS_AAC_320").as_deref() == Ok("1");
                let mut fallback_peers = HashSet::new();
                while !session_shutdown.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, peer)) => {
                            let IpAddr::V4(phone) = peer.ip() else {
                                continue;
                            };
                            if !session_peers.allows_session(phone) {
                                continue;
                            }
                            let mut connection = session_config.clone();
                            connection.phone_ip = phone;
                            connection.discovery_prefix = None;
                            let mut audio = AudioNegotiation::new(
                                prefer_320 && !fallback_peers.contains(&phone),
                            );
                            if let Err(error) = stream.set_nonblocking(false).and_then(|()| {
                                session::cast_with_audio(
                                    stream,
                                    &connection,
                                    local_id.as_bytes(),
                                    &mut control.commands,
                                    session_sink_factory.as_ref(),
                                    &session_observer,
                                    &mut audio,
                                )
                            }) {
                                session_observer.on_event(ReceiverEvent::SessionError {
                                    reason: error.to_string(),
                                });
                            } else {
                                session_observer.on_event(ReceiverEvent::SessionEnded);
                            }
                            if audio.retrying_default() {
                                fallback_peers.insert(phone);
                            }
                        }
                        Err(error) if error.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(50));
                        }
                        Err(error) => {
                            session_observer.on_event(ReceiverEvent::SessionError {
                                reason: error.to_string(),
                            });
                            thread::sleep(Duration::from_millis(200));
                        }
                    }
                }
            });

            let result = discovery::listen(
                self.config.local_ip,
                &peers,
                &control.shutdown,
                self.observer.as_ref(),
                |phone, index| discovery::advertisement(phone, &profiles[index]),
            );
            control.shutdown.store(true, Ordering::Release);
            result
        })
    }
}
