use crate::observer::{Observer, ReceiverEvent};

const TARGET_BPS: u32 = 320_000;

#[derive(Default, PartialEq)]
enum Fallback {
    #[default]
    None,
    IncompatibleSelection,
    RetryingDefault,
}

#[derive(Default)]
pub(crate) struct AudioNegotiation {
    prefer_320: bool,
    proactive_cseq: Option<u32>,
    requested_cseq: Option<u32>,
    fallback: Fallback,
    codec: Option<u32>,
    rate: Option<u32>,
    width: Option<u32>,
    channels: Option<u32>,
    bitrate: Option<u32>,
}

impl AudioNegotiation {
    pub(crate) fn new(prefer_320: bool) -> Self {
        Self {
            prefer_320,
            ..Self::default()
        }
    }

    fn offered(&self) -> bool {
        self.proactive_cseq.is_some() || self.requested_cseq.is_some()
    }

    pub(crate) fn retrying_default(&self) -> bool {
        self.fallback == Fallback::RetryingDefault
    }

    pub(crate) fn retry_incompatible_selection(&mut self) -> bool {
        if self.fallback != Fallback::IncompatibleSelection {
            return false;
        }
        *self = Self {
            fallback: Fallback::RetryingDefault,
            ..Self::default()
        };
        true
    }

    pub(crate) fn answer(
        &mut self,
        raw: &str,
        cseq: u32,
        body: &mut String,
        observer: &dyn Observer,
    ) {
        let requested = |name: &str| {
            raw.lines().any(|line| {
                let key = line.split_once(':').map_or(line, |(key, _)| key);
                key.trim().trim_end_matches(';').eq_ignore_ascii_case(name)
            })
        };
        let formats = requested("his_audio_formats");
        let codecs = requested("his_audio_codecs");
        if !formats && !codecs && !requested("his_video_formats") {
            return;
        }
        let previous = if formats {
            self.requested_cseq
        } else {
            self.proactive_cseq
        };
        let action = if !formats && !codecs {
            "no_audio_query"
        } else if !self.prefer_320 {
            "default"
        } else if !formats && self.requested_cseq.is_some() {
            "already_requested"
        } else if previous.is_some_and(|previous| previous != cseq) {
            *self = Self::default();
            "fallback_repeated_query"
        } else {
            body.push_str(&format!(
                "his_audio_formats: sample-rate 48000; sample-bit-width 16; channel-config 2; bitrate {TARGET_BPS}\r\n"
            ));
            if formats {
                self.requested_cseq = Some(cseq);
                "request_320"
            } else {
                self.proactive_cseq = Some(cseq);
                "proactive_320"
            }
        };
        observer.on_event(ReceiverEvent::AudioNegotiation {
            message: format!(
                "audio_offer codecs_asked={codecs} formats_asked={formats} action={action}"
            ),
        });
    }

    pub(crate) fn collect(&mut self, raw: &str) {
        for (key, value) in raw.lines().filter_map(|line| line.split_once(':')) {
            if key.trim().eq_ignore_ascii_case("his_audio_codecs") {
                self.codec = value.trim().trim_end_matches(';').parse().ok();
            } else if key.trim().eq_ignore_ascii_case("his_audio_formats") {
                for field in value.split(';') {
                    let mut parts = field.split_ascii_whitespace();
                    let (Some(name), Some(value)) = (parts.next(), parts.next()) else {
                        continue;
                    };
                    let Ok(value) = value.parse::<u32>() else {
                        continue;
                    };
                    match name.to_ascii_lowercase().as_str() {
                        "sample-rate" => self.rate = Some(value),
                        "sample-bit-width" => self.width = Some(value),
                        "channel-config" => self.channels = Some(value),
                        "bitrate" => self.bitrate = Some(value),
                        _ => {}
                    }
                }
            }
        }
    }

    pub(crate) fn report(&mut self, observer: &dyn Observer) -> std::io::Result<()> {
        let field = |v: Option<u32>| v.map_or_else(|| "unknown".to_owned(), |n| n.to_string());
        let incompatible = self.offered()
            && (self.codec.is_some_and(|codec| codec > 1)
                || self.rate.is_some_and(|hz| hz > 0 && hz != 48000)
                || self.channels == Some(1));
        let result = match self.bitrate {
            _ if incompatible => "incompatible",
            _ if !self.offered() => "sender_default",
            None | Some(0) => "unconfirmed",
            Some(TARGET_BPS) => "target_reported",
            Some(_) => "sender_selected",
        };
        observer.on_event(ReceiverEvent::AudioNegotiation {
            message: format!(
                "audio_selection codec={} rate={} bits={} channel_config={} bitrate_bps={} result={result}",
                field(self.codec),
                field(self.rate),
                field(self.width),
                field(self.channels),
                field(self.bitrate)
            ),
        });
        if incompatible {
            self.fallback = Fallback::IncompatibleSelection;
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "incompatible audio selection",
            ));
        }
        Ok(())
    }
}
