use crate::observer::Observer;
use crate::session::SessionCommand;
use crate::uibc::{InputPolicy, Uibc, trace};
use std::io;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

#[derive(Debug)]
struct Gesture {
    number: u64,
    opened: Instant,
    started: Instant,
    video: [u16; 2],
    initial: [u16; 2],
    permit: Weak<()>,
    pending: Mutex<Option<Update>>,
}

#[derive(Debug)]
enum Update {
    Move { at: [u16; 2], sent: Instant },
    Cancel,
}

#[derive(Debug, Clone, Copy)]
enum Phase {
    Down,
    Update,
    Up { at: [u16; 2], sent: Instant },
}

#[derive(Debug, Clone)]
pub struct TouchEvent {
    gesture: Arc<Gesture>,
    phase: Phase,
}

pub struct Touch {
    commands: Sender<SessionCommand>,
    gesture: Arc<Gesture>,
    finished: bool,
}

impl Touch {
    pub(crate) fn begin(
        commands: Sender<SessionCommand>,
        number: u64,
        opened: Instant,
        video: [u16; 2],
        initial: [u16; 2],
        permit: &Arc<()>,
    ) -> Option<Self> {
        let gesture = Arc::new(Gesture {
            number,
            opened,
            started: Instant::now(),
            video,
            initial,
            permit: Arc::downgrade(permit),
            pending: Mutex::new(None),
        });
        let event = TouchEvent { gesture: Arc::clone(&gesture), phase: Phase::Down };
        commands.send(SessionCommand::Touch(event)).ok()?;
        Some(Self { commands, gesture, finished: false })
    }

    fn update(&self, update: Update) {
        let mut pending = self.gesture.pending.lock().unwrap();
        if pending.replace(update).is_none() {
            self.enqueue(Phase::Update);
        }
    }

    fn enqueue(&self, phase: Phase) {
        let event = TouchEvent { gesture: Arc::clone(&self.gesture), phase };
        let _ = self.commands.send(SessionCommand::Touch(event));
    }

    pub fn move_to(&self, at: [u16; 2]) {
        self.update(Update::Move { at, sent: Instant::now() });
    }

    pub fn finish(mut self, at: [u16; 2]) {
        self.finished = true;
        self.enqueue(Phase::Up { at, sent: Instant::now() });
    }
}

impl Drop for Touch {
    fn drop(&mut self) {
        if !self.finished {
            self.update(Update::Cancel);
        }
    }
}

struct Contact {
    gesture: Arc<Gesture>,
    pressed: Instant,
    at: [u16; 2],
    moves: usize,
    bytes: usize,
}

pub(crate) struct TouchWriter<'a> {
    active: Option<Contact>,
    policy: &'a Mutex<InputPolicy>,
    observer: &'a dyn Observer,
    session: Instant,
    key: &'a [u8; 16],
}

impl<'a> TouchWriter<'a> {
    pub(crate) fn new(
        policy: &'a Mutex<InputPolicy>,
        observer: &'a dyn Observer,
        session: Instant,
        key: &'a [u8; 16],
    ) -> Self {
        Self { active: None, policy, observer, session, key }
    }

    fn report(&self, gesture: &Gesture, result: &str) {
        trace(self.observer, format!(
            "uibc_result n={} result={result} elapsed_ms={}",
            gesture.number, gesture.started.elapsed().as_millis()
        ));
    }

    fn release(&mut self, control: &mut Uibc, reason: Option<&str>) -> io::Result<()> {
        let Some(contact) = self.active.take() else { return Ok(()) };
        let bytes = control.write_point(1, contact.at, self.key)?;
        let n = contact.gesture.number;
        if contact.moves > 0 {
            trace(self.observer, format!(
                "uibc_write n={n} phase=move count={} bytes={}", contact.moves, contact.bytes
            ));
        }
        trace(self.observer, format!("uibc_write n={n} phase=up count=1 bytes={bytes}"));
        let result = if contact.moves > 0 {
            "swipe_written"
        } else if contact.pressed.elapsed() >= Duration::from_millis(500) {
            "hold_written"
        } else {
            "pair_written"
        };
        self.report(&contact.gesture, reason.unwrap_or(result));
        Ok(())
    }

    fn valid(&self, gesture: &Gesture) -> Result<(), &'static str> {
        if gesture.opened < self.session {
            return Err("stale");
        }
        if gesture.permit.strong_count() == 0
            || matches!(*gesture.pending.lock().unwrap(), Some(Update::Cancel))
        {
            return Err("cancelled");
        }
        Ok(())
    }

    fn write(&mut self, event: &TouchEvent, control: &mut Uibc) -> io::Result<()> {
        let gesture = &event.gesture;
        if matches!(event.phase, Phase::Down) {
            let mapped = self.valid(gesture).and_then(|()| {
                if gesture.started.elapsed() > Duration::from_millis(250) {
                    return Err("stale");
                }
                self.policy.lock().unwrap().map_point(gesture.video, gesture.initial, false)
            });
            let at = match mapped {
                Ok(at) => at,
                Err(reason) => {
                    self.report(gesture, reason);
                    return Ok(());
                }
            };
            self.release(control, Some("cancelled"))?;
            let bytes = control.write_point(0, at, self.key)?;
            self.active = Some(Contact {
                gesture: Arc::clone(gesture),
                pressed: Instant::now(),
                at,
                moves: 0,
                bytes: 0,
            });
            trace(self.observer, format!(
                "uibc_write n={} phase=down count=1 bytes={bytes}", gesture.number
            ));
            return Ok(());
        }
        let Some(contact) = &self.active else { return Ok(()) };
        if !Arc::ptr_eq(&contact.gesture, gesture) {
            return Ok(());
        }
        let (at, sent, up) = match event.phase {
            Phase::Down => unreachable!(),
            Phase::Up { at, sent } => (at, sent, true),
            Phase::Update => {
                let update = gesture.pending.lock().unwrap().take();
                let Some(Update::Move { at, sent }) = update else {
                    return self.release(control, Some("cancelled"));
                };
                (at, sent, false)
            }
        };
        if let Err(reason) = self.valid(gesture) {
            return self.release(control, Some(reason));
        }
        if sent.elapsed() > Duration::from_millis(250) {
            return self.release(control, Some("stale"));
        }
        let moving = contact.moves > 0 || at != gesture.initial;
        let point = self.policy.lock().unwrap().map_point(gesture.video, at, moving);
        let at = match point {
            Ok(at) => at,
            Err(reason) => return self.release(control, Some(reason)),
        };
        if let Some(contact) = self.active.as_mut() && contact.at != at {
            contact.bytes += control.write_point(2, at, self.key)?;
            contact.moves += 1;
            contact.at = at;
        }
        if up {
            self.release(control, None)?;
        }
        Ok(())
    }

    pub(crate) fn handle(&mut self, event: TouchEvent, channel: &mut Option<Uibc>) {
        let Some(control) = channel.as_mut() else {
            if matches!(event.phase, Phase::Down) {
                self.report(&event.gesture, "no_channel");
            }
            return;
        };
        if let Err(error) = self.write(&event, control) {
            self.report(&event.gesture, &format!("write_failed error={:?}", error.kind()));
            self.active = None;
            *channel = None;
        }
    }

    pub(crate) fn check(&mut self, channel: &mut Option<Uibc>, cancel: bool) {
        let Some(contact) = &self.active else { return };
        let gesture = &contact.gesture;
        let reason = if cancel {
            "cancelled"
        } else if let Err(reason) = self.valid(gesture) {
            reason
        } else {
            let valid = self.policy.lock().unwrap()
                .map_point(gesture.video, gesture.initial, contact.moves > 0);
            match valid {
                Ok(_) => return,
                Err(reason) => reason,
            }
        };
        if let Some(control) = channel.as_mut()
            && let Err(error) = self.release(control, Some(reason))
        {
            trace(self.observer, format!("uibc_block phase=up reason=write_failed error={:?}", error.kind()));
            *channel = None;
        }
    }
}
