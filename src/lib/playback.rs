use crate::media_packet::{AccessUnit, Depacketizer};
use crate::observer::{MediaStats, Observer, ReceiverEvent};
use crate::sink::{MediaSink, MediaTrack};
use crate::transport_stream::is_adts;
use socket2::{Domain, Protocol, Socket, Type};
use std::io::{self, BufReader, ErrorKind, Read};
use std::net::{Ipv4Addr, Shutdown, SocketAddrV4, TcpStream};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_RTP_FRAME: usize = 10 * 1024 * 1024;
const ACCESS_UNIT_QUEUE: usize = 64;
const SOCKET_RECV_BUFFER: usize = 4 * 1024 * 1024;

fn aac_payload(data: &[u8]) -> (u64, f64) {
    const RATES: [u32; 13] = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    if !is_adts(data) {
        return (data.len() as u64, 1024.0 / 48000.0);
    }
    let header = if data[1] & 1 == 0 { 9 } else { 7 };
    let index = usize::from((data[2] >> 2) & 15);
    let Some(&rate) = RATES.get(index) else {
        return (0, 0.0);
    };
    let blocks = 1 + (data[6] & 3);
    (
        data.len().saturating_sub(header) as u64,
        1024.0 * f64::from(blocks) / f64::from(rate),
    )
}

pub struct MediaSockets {
    pub port: u16,
    video: Socket,
    audio: Socket,
}

impl MediaSockets {
    pub fn bind(local: Ipv4Addr) -> io::Result<Self> {
        for _ in 0..8 {
            let video = bind(local, 0)?;
            let address = video.local_addr()?;
            let port = address.as_socket_ipv4().unwrap().port();
            let Some(audio_port) = port.checked_add(1) else {
                continue;
            };
            match bind(local, audio_port) {
                Ok(audio) => return Ok(Self { port, video, audio }),
                Err(err) if err.kind() == ErrorKind::AddrInUse => continue,
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            ErrorKind::AddrInUse,
            "no adjacent Cast+ local ports",
        ))
    }

    pub fn connect(
        self,
        phone: Ipv4Addr,
        video: u16,
        audio: Option<u16>,
    ) -> io::Result<[TcpStream; 2]> {
        // Legacy Cast+ distinguishes audio and video by the adjacent *client* ports.
        let audio = audio.unwrap_or(video);
        Ok([
            connect(self.video, phone, video)?,
            connect(self.audio, phone, audio)?,
        ])
    }
}

fn bind(local: Ipv4Addr, port: u16) -> io::Result<Socket> {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    let _ = socket.set_recv_buffer_size(SOCKET_RECV_BUFFER);
    socket.bind(&SocketAddrV4::new(local, port).into())?;
    Ok(socket)
}

fn connect(socket: Socket, phone: Ipv4Addr, port: u16) -> io::Result<TcpStream> {
    socket.connect_timeout(&SocketAddrV4::new(phone, port).into(), CONNECT_TIMEOUT)?;
    let stream = TcpStream::from(socket);
    stream.set_nodelay(true)?;
    Ok(stream)
}

pub fn run(
    streams: [TcpStream; 2],
    sink: &mut dyn MediaSink,
    key: &[u8; 16],
    observer: &dyn Observer,
    on_exit: impl FnOnce(),
) -> io::Result<()> {
    let handles = [streams[0].try_clone()?, streams[1].try_clone()?];
    thread::scope(|scope| {
        let (tx, rx) = mpsc::sync_channel(ACCESS_UNIT_QUEUE);
        for (track, stream) in [MediaTrack::Video, MediaTrack::Audio]
            .into_iter()
            .zip(streams)
        {
            let tx = tx.clone();
            scope.spawn(move || {
                let result = pump(stream, track, key, &tx);
                if let Err(error) = result {
                    let _ = tx.send(Err(error));
                }
            });
        }
        drop(tx);
        let outcome = (|| {
            let mut window_start = Instant::now();
            let mut video_frames = 0u32;
            let mut audio_frames = 0u32;
            let mut audio_bytes = 0u64;
            let mut audio_seconds = 0.0;
            let mut keyframes = 0u32;
            let mut video_bytes = 0usize;
            let mut write_time = Duration::ZERO;
            let mut max_write = Duration::ZERO;
            loop {
                match rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(Ok((track, unit))) => {
                        let started = Instant::now();
                        sink.push(track, &unit)?;
                        let elapsed = started.elapsed();
                        write_time += elapsed;
                        if elapsed > max_write {
                            max_write = elapsed;
                        }
                        if sink.is_closed()? {
                            return Ok(());
                        }
                        match track {
                            MediaTrack::Audio => {
                                let (bytes, duration) = aac_payload(&unit.data);
                                audio_frames += 1;
                                audio_bytes += bytes;
                                audio_seconds += duration;
                            }
                            MediaTrack::Video => {
                                video_frames += 1;
                                video_bytes += unit.data.len();
                                if unit.keyframe {
                                    keyframes += 1;
                                }
                            }
                        }
                    }
                    Ok(Err(err)) if err.kind() == ErrorKind::UnexpectedEof => return Ok(()),
                    Ok(Err(err)) => return Err(err),
                    Err(RecvTimeoutError::Disconnected) => return Ok(()),
                    Err(RecvTimeoutError::Timeout) if sink.is_closed()? => return Ok(()),
                    Err(RecvTimeoutError::Timeout) => {}
                }
                let elapsed = window_start.elapsed();
                if elapsed >= Duration::from_secs(1) {
                    let secs = elapsed.as_secs_f64();
                    observer.on_event(ReceiverEvent::MediaStats(MediaStats {
                        video_fps: f64::from(video_frames) / secs,
                        audio_fps: f64::from(audio_frames) / secs,
                        audio_bytes,
                        audio_seconds,
                        keyframes,
                        video_mbps: (video_bytes as f64 * 8.0) / (secs * 1_000_000.0),
                        sink_write_time: write_time,
                        max_sink_write: max_write,
                    }));
                    window_start = Instant::now();
                    video_frames = 0;
                    audio_frames = 0;
                    audio_bytes = 0;
                    audio_seconds = 0.0;
                    keyframes = 0;
                    video_bytes = 0;
                    write_time = Duration::ZERO;
                    max_write = Duration::ZERO;
                }
            }
        })();
        drop(rx);
        for socket in handles {
            let _ = socket.shutdown(Shutdown::Both);
        }
        on_exit();
        outcome
    })
}

fn pump(
    stream: TcpStream,
    track: MediaTrack,
    key: &[u8; 16],
    tx: &SyncSender<io::Result<(MediaTrack, AccessUnit)>>,
) -> io::Result<()> {
    let is_audio = matches!(track, MediaTrack::Audio);
    let mut rx = BufReader::with_capacity(128 * 1024, stream);
    let mut depacketizer = Depacketizer::new(key, is_audio);
    let mut header = [0; 4];
    let mut packet = Vec::new();
    loop {
        rx.read_exact(&mut header)?;
        let size = u32::from_be_bytes(header) as usize;
        if !(12..=MAX_RTP_FRAME).contains(&size) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "invalid Cast+ RTP length",
            ));
        }
        packet.resize(size, 0);
        rx.read_exact(&mut packet)?;
        let unit = depacketizer.push(&packet).map_err(|cause| {
            let label = if is_audio { "audio" } else { "video" };
            io::Error::new(
                cause.kind(),
                format!(
                    "{label}: {cause}; RTP header {:02x?}",
                    &packet[..packet.len().min(36)]
                ),
            )
        })?;
        if let Some(unit) = unit
            && tx.send(Ok((track, unit))).is_err()
        {
            return Ok(());
        }
    }
}
