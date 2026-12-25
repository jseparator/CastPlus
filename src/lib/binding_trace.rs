use crate::dmsg::Dmsg;
use crate::observer::{Observer, ReceiverEvent};
use serde::de::DeserializeOwned;
use std::io::{self, ErrorKind};
use std::net::TcpStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

#[derive(Clone, Copy)]
pub(crate) struct Attempt {
    number: u64,
    started: Instant,
}

impl Attempt {
    pub(crate) fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let enabled = std::env::var("CASTPLUS_TRUST").as_deref() == Ok("1");
        Self {
            number: if enabled { NEXT.fetch_add(1, Ordering::Relaxed) } else { 0 },
            started: Instant::now(),
        }
    }

    pub(crate) fn trace(self, observer: &dyn Observer) -> Trace<'_> {
        Trace { attempt: self, observer }
    }
}

pub(crate) struct Trace<'a> {
    attempt: Attempt,
    observer: &'a dyn Observer,
}

pub(crate) fn failure(error: &io::Error) -> &'static str {
    if error.get_ref().is_some_and(|inner| inner.is::<serde_json::Error>()) {
        return "invalid_json";
    }
    match error.kind() {
        ErrorKind::UnexpectedEof => "peer_eof",
        ErrorKind::ConnectionReset => "connection_reset",
        ErrorKind::ConnectionAborted => "connection_aborted",
        ErrorKind::BrokenPipe => "broken_pipe",
        ErrorKind::NotConnected => "not_connected",
        ErrorKind::ConnectionRefused => "connection_refused",
        ErrorKind::WouldBlock | ErrorKind::TimedOut => "timeout",
        ErrorKind::InvalidData => "invalid_data",
        ErrorKind::InvalidInput => "invalid_input",
        ErrorKind::PermissionDenied => "rejected",
        ErrorKind::WriteZero => "write_zero",
        ErrorKind::Interrupted => "interrupted",
        _ => "io_error",
    }
}

impl Trace<'_> {
    pub(crate) fn mark(&self, stage: &'static str, result: &'static str) {
        self.report(stage, result, Instant::now());
    }

    fn report(&self, stage: &'static str, result: &'static str, started: Instant) {
        if self.attempt.number != 0 {
            self.observer.on_event(ReceiverEvent::BindingTrace {
                attempt: self.attempt.number,
                stage,
                result,
                elapsed: started.elapsed(),
                total: self.attempt.started.elapsed(),
            });
        }
    }

    pub(crate) fn step<T>(
        &self,
        stage: &'static str,
        run: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        let started = Instant::now();
        let result = run();
        let label = match &result {
            Ok(_) => "ok",
            Err(error) => failure(error),
        };
        self.report(stage, label, started);
        result
    }

    pub(crate) fn receive<T: DeserializeOwned>(
        &self,
        stage: &'static str,
        wire: &mut Dmsg<TcpStream>,
        op: u8,
    ) -> io::Result<T> {
        self.mark(stage, "waiting");
        let started = Instant::now();
        let frame = if op == 3 {
            wire.recv_consult(|result| self.mark("consult_sequence", result))
        } else {
            wire.recv()
        };
        let incoming = match frame {
            Ok(Some(message)) => message,
            Ok(None) => {
                self.report(stage, "peer_eof", started);
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "phone closed the Cast+ pairing session",
                ));
            }
            Err(error) => {
                let result = match failure(&error) {
                    "peer_eof" => "truncated_frame",
                    "invalid_data" => "invalid_frame",
                    other => other,
                };
                self.report(stage, result, started);
                return Err(error);
            }
        };
        if incoming.oper_type != op {
            let result = if op == 3 && incoming.oper_type == 2 {
                let auth = serde_json::from_str::<serde_json::Value>(&incoming.data).ok();
                match auth.and_then(|v| v["message"].as_u64()) {
                    Some(0x8080) => "peer_auth_error",
                    Some(0x12) => "repeated_proof",
                    Some(1) => "peer_requested_pin",
                    _ => "unexpected_auth_message",
                }
            } else {
                "unexpected_operation"
            };
            self.report(stage, result, started);
            return Err(io::Error::new(ErrorKind::InvalidData, "unexpected HiSight pairing message"));
        }
        match serde_json::from_str(&incoming.data) {
            Ok(value) => {
                self.report(stage, "ok", started);
                Ok(value)
            }
            Err(error) => {
                self.report(stage, "invalid_payload", started);
                Err(error.into())
            }
        }
    }
}
