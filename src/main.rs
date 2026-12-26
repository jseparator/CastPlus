mod app_player;
mod live_feed;
mod mirror_click;
mod mpv_player;
#[cfg(target_os = "macos")]
mod native_player;

use app_player::AppPlayerFactory;
use castplus_discovery::{
    CastPlusReceiver, DeviceIdentity, FfplaySinkFactory, Key, MediaSinkFactory, Observer,
    ReceiverConfig, ReceiverEvent, VideoConfig, control_channel,
};
use clap::Parser;
use std::ffi::OsString;
use std::io::{self, Write};
use std::net::Ipv4Addr;
use std::process::ExitCode;
use std::sync::Arc;
use std::thread;

#[derive(Debug, Clone)]
enum Target {
    Fixed(Ipv4Addr),
    Subnet(u8),
}

fn parse_target(value: &str) -> Result<Target, String> {
    if let Some(prefix) = value.strip_prefix("auto/") {
        return prefix.parse::<u8>()
            .ok()
            .filter(|p| (1..=30).contains(p))
            .map(Target::Subnet)
            .ok_or_else(|| "expected auto/<prefix length 1–30>".to_owned());
    }
    value.parse().map(Target::Fixed).map_err(|_| "expected an IPv4 address or auto/<prefix>".to_owned())
}

#[derive(Debug, Parser)]
#[command(
    name = "castplus-discovery",
    version,
    about = "Huawei Cast+ screen mirroring receiver"
)]
struct Cli {
    #[arg(value_name = "PC IPv4")]
    local_ip: Ipv4Addr,

    #[arg(value_name = "phone IPv4 or auto/prefix", value_parser = parse_target)]
    target: Target,

    #[arg(value_name = "display name")]
    display_name: Option<String>,

    #[arg(long, value_name = "PATH")]
    ffplay: Option<OsString>,

    #[arg(long)]
    fps: Option<u32>,

    #[arg(long)]
    width: Option<u32>,

    #[arg(long)]
    height: Option<u32>,

    #[arg(long)]
    bitrate: Option<u32>,
}

impl Cli {
    fn into_receiver_parts(self) -> (ReceiverConfig, FfplaySinkFactory) {
        let mut config = match self.target {
            Target::Fixed(ip) => ReceiverConfig::new(self.local_ip, ip),
            Target::Subnet(prefix) => {
                let mut config = ReceiverConfig::new(self.local_ip, Ipv4Addr::UNSPECIFIED);
                config.discovery_prefix = Some(prefix);
                config
            }
        };
        config.identity = match self.display_name {
            Some(name) => DeviceIdentity::platform_default(name),
            None => DeviceIdentity::default(),
        };

        let mut video = VideoConfig::from_env();
        if let Some(fps) = self.fps {
            video.fps = fps;
        }
        if let Some(width) = self.width {
            video.width = width;
        }
        if let Some(height) = self.height {
            video.height = height;
        }
        if let Some(bitrate) = self.bitrate {
            video.bitrate = bitrate;
        }
        config.video = video.clamped();

        let sink_factory = match self.ffplay {
            Some(executable) => FfplaySinkFactory::new(executable),
            None => FfplaySinkFactory::from_env(),
        };
        (config, sink_factory)
    }
}

struct ConsoleObserver;

struct AppObserver;

impl Observer for AppObserver {
    fn on_event(&self, event: ReceiverEvent) {
        use serde_json::json;
        let message = match event {
            ReceiverEvent::Listening { .. } => json!({"event": "ready"}),
            ReceiverEvent::DiscoveryAdvertisementSent { peer, .. } => json!({"event": "discovery", "ip": peer.ip()}),
            ReceiverEvent::DiscoveryAck { peer, .. } => json!({"event": "ack", "ip": peer.ip()}),
            ReceiverEvent::DiscoveryPortUnreachable { .. } => json!({"event": "unreachable"}),
            ReceiverEvent::ServiceMessageUnsupported { .. } => json!({"event": "unsupported"}),
            ReceiverEvent::PairingRequested { pin, phone_ip, .. } => json!({"event": "pin", "pin": pin, "ip": phone_ip}),
            ReceiverEvent::PinVerified { .. } => json!({"event": "paired"}),
            ReceiverEvent::BindingStatus(status) => json!({"event": "binding", "status": status}),
            ReceiverEvent::BindingTrace { attempt, stage, result, elapsed, total } => json!({
                "event": "binding_trace", "attempt": attempt, "stage": stage, "result": result,
                "elapsedMs": elapsed.as_millis(), "totalMs": total.as_millis()
            }),
            ReceiverEvent::TransportNegotiated { .. } => json!({"event": "transport"}),
            ReceiverEvent::SessionStarted { .. } => json!({"event": "playing"}),
            ReceiverEvent::SessionEnded => json!({"event": "ended"}),
            ReceiverEvent::SessionError { reason } => json!({"event": "error", "reason": reason}),
            ReceiverEvent::AudioNegotiation { message } => json!({
                "event": "audio_negotiation", "summary": message
            }),
            ReceiverEvent::InputTrace { message } => json!({"event": "uibc", "summary": message}),
            ReceiverEvent::MediaStats(stats) => json!({
                "event": "stats", "fps": stats.video_fps, "audio": stats.audio_fps,
                "audioBytes": stats.audio_bytes, "audioSeconds": stats.audio_seconds,
                "mbps": stats.video_mbps, "maxWrite": stats.max_sink_write.as_millis()
            }),
            _ => return,
        };
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "{message}");
        let _ = out.flush();
    }
}

impl Observer for ConsoleObserver {
    fn on_event(&self, event: ReceiverEvent) {
        match event {
            ReceiverEvent::Listening {
                local_ip,
                phone_ip,
                display_name,
                discovery_port,
                session_port,
            } => {
                println!(
                    "Listening on UDP {discovery_port}: {local_ip} <- {phone_ip}; name={display_name:?}"
                );
                println!("Cast+ DMsg on TCP {session_port}. Ctrl+C stops the receiver.");
            }
            ReceiverEvent::DiscoveryAck {
                peer,
                message_id,
                code_class,
                code_detail,
            } => {
                println!("{peer}: CoAP ACK id={message_id:04x} code={code_class}.{code_detail:02}");
            }
            ReceiverEvent::DiscoveryAdvertisementSent { peer, message_id } => {
                println!("{peer}: discovery broadcast -> advertisement id={message_id:04x}");
            }
            ReceiverEvent::DiscoveryPortUnreachable { peer } => {
                eprintln!("{peer}: UDP reply port unreachable");
            }
            ReceiverEvent::ServiceMessageUnsupported { peer } => {
                println!("{peer}: /service_msg received; session setup is not implemented");
            }
            ReceiverEvent::PairingRequested {
                device_name,
                phone_ip,
                pin,
            } => {
                println!("Cast+ request from {device_name:?} ({phone_ip}).");
                println!("Cast+ PIN: {pin}");
                let _ = io::stdout().flush();
            }
            ReceiverEvent::PinVerified {
                phone_ip,
                rtsp_port,
            } => {
                println!("Cast+ PIN verified. Connecting to HiSight on {phone_ip}:{rtsp_port}.");
            }
            ReceiverEvent::TransportNegotiated { ports } => {
                println!(
                    "Cast+ transport: video {}, audio {:?}, UIBC {:?}, RTCP {:?}",
                    ports.video, ports.audio, ports.uibc, ports.rtcp
                );
            }
            ReceiverEvent::SessionStarted { uibc_available } => {
                println!("Cast+ playing. Type stop and press Enter to disconnect.");
                if uibc_available {
                    println!("Phone controls: back, home.");
                }
            }
            ReceiverEvent::SessionEnded => println!("Cast+ session ended."),
            ReceiverEvent::ReverseControlUnavailable { reason } => {
                eprintln!("Cast+ reverse control unavailable: {reason}");
            }
            ReceiverEvent::ReverseControlFailed { reason } => {
                eprintln!("Cast+ reverse control failed: {reason}");
            }
            ReceiverEvent::ReverseControlNotNegotiated => {
                eprintln!("The phone did not negotiate Cast+ reverse control.");
            }
            ReceiverEvent::SessionError { reason } => {
                eprintln!("Cast+ session: {reason}");
            }
            ReceiverEvent::RtspTrace { message } => {
                eprintln!("[rtsp] {message}");
            }
            ReceiverEvent::AudioNegotiation { message } => eprintln!("[audio] {message}"),
            ReceiverEvent::InputTrace { message } => eprintln!("[uibc] {message}"),
            ReceiverEvent::BindingStatus(status) => eprintln!("[binding] {status}"),
            ReceiverEvent::BindingTrace { attempt, stage, result, elapsed, total } => eprintln!(
                "[binding] attempt={attempt} stage={stage} result={result} elapsed_ms={} total_ms={}",
                elapsed.as_millis(), total.as_millis()
            ),
            ReceiverEvent::MediaStats(stats) => {
                eprintln!(
                    "[stats] video={:.1}fps ({} idr, {:.2} Mbps) audio={:.1}fps ({:.1} kbps) pipe_write={:.1}ms (max {:.1}ms)",
                    stats.video_fps,
                    stats.keyframes,
                    stats.video_mbps,
                    stats.audio_fps,
                    if stats.audio_seconds > 0.0 {
                        stats.audio_bytes as f64 * 0.008 / stats.audio_seconds
                    } else {
                        0.0
                    },
                    stats.sink_write_time.as_secs_f64() * 1000.0,
                    stats.max_sink_write.as_secs_f64() * 1000.0,
                );
            }
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let (config, sink_factory) = cli.into_receiver_parts();
    let app_mode = std::env::var_os("CASTPLUS_APP_EVENTS").is_some();
    let observer: Arc<dyn Observer> = if app_mode {
        Arc::new(AppObserver)
    } else {
        Arc::new(ConsoleObserver)
    };
    let (controller, control_channel) = control_channel();
    let player = AppPlayerFactory::new(sink_factory.clone(), config.video.fps, controller.clone());
    let output: Arc<dyn MediaSinkFactory> = if app_mode {
        Arc::new(player.clone())
    } else {
        Arc::new(sink_factory)
    };
    let mut receiver = CastPlusReceiver::new(config, output, observer)?;
    if app_mode && let Some(value) = std::env::var_os("CASTPLUS_DEVICE_ID") {
        let mut id = [0u8; 32];
        hex::decode_to_slice(value.to_str().ok_or("invalid receiver device ID")?, &mut id)?;
        receiver = receiver.with_device_id(id);
    }
    thread::Builder::new()
        .name("castplus-console".into())
        .spawn(move || {
            for line in io::stdin().lines().map_while(Result::ok) {
                let sent = match line.trim() {
                    "back" => controller.send_key(Key::Back),
                    "home" => controller.send_key(Key::Home),
                    "stop" => controller.stop_session(),
                    #[cfg(target_os = "macos")]
                    message if app_mode && message.starts_with("native ") => {
                        player.native.handle(&message[7..], &controller);
                        true
                    }
                    "recover-audio" if app_mode => {
                        player.recover_audio();
                        true
                    }
                    "hide" | "resume" if app_mode => {
                        player.set_hidden(line.trim() == "hide");
                        true
                    }
                    _ => true,
                };
                if !sent {
                    break;
                }
            }
            if app_mode {
                std::process::exit(0);
            }
        })?;

    receiver.run(control_channel)?;
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            if std::env::var_os("CASTPLUS_APP_EVENTS").is_some() {
                println!("{}", serde_json::json!({"event": "fatal", "reason": e.to_string()}));
            } else {
                eprintln!("{e}");
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_positional_and_optional_flags() {
        let cli = Cli::try_parse_from([
            "castplus-discovery",
            "192.168.1.10",
            "192.168.1.20",
            "Living Room",
            "--fps",
            "30",
            "--width",
            "1280",
            "--height",
            "720",
            "--bitrate",
            "6000000",
            "--ffplay",
            "custom-ffplay",
        ])
        .unwrap();
        assert_eq!(cli.ffplay, Some(OsString::from("custom-ffplay")));
        let (config, _) = cli.into_receiver_parts();
        assert_eq!(config.local_ip, Ipv4Addr::new(192, 168, 1, 10));
        assert_eq!(config.phone_ip, Ipv4Addr::new(192, 168, 1, 20));
        assert_eq!(config.identity.display_name, "Living Room");
        assert_eq!(
            config.video,
            VideoConfig {
                fps: 30,
                width: 1280,
                height: 720,
                bitrate: 6_000_000,
            }
        );
    }

    #[test]
    fn rejects_missing_required_arguments() {
        assert!(Cli::try_parse_from(["castplus-discovery"]).is_err());
        assert!(Cli::try_parse_from(["castplus-discovery", "192.168.1.10"]).is_err());
    }
}
