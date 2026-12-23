use std::io::{self, ErrorKind, Read, Write};

const MODULE: &str = "com.huawei.android.airsharing+CastPlusDiscoveryModule";
const MAX_PAYLOAD: usize = 0xFA000;

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Envelope<T> {
    module_name: T,
    data: T,
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Message<T, D = T> {
    pub version: T,
    pub oper_type: u8,
    pub data: D,
}

pub struct Dmsg<S> {
    stream: S,
    buffer: Vec<u8>,
    last_rx: Option<u32>,
    tx: u32,
    version: Option<String>,
}

impl<S: Read + Write> Dmsg<S> {
    pub fn new(stream: S) -> Self {
        Self {
            stream,
            buffer: Vec::new(),
            last_rx: None,
            tx: 0,
            version: None,
        }
    }

    pub fn recv(&mut self) -> io::Result<Option<Message<String>>> {
        let mut header = [0u8; 8];
        loop {
            match self.stream.read(&mut header[..1]) {
                Ok(0) => return Ok(None),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
                Ok(_) => {}
            }
            self.stream.read_exact(&mut header[1..])?;
            let len = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
            let seq = u32::from_be_bytes(header[4..].try_into().unwrap());
            if !(1..=MAX_PAYLOAD).contains(&len) {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "invalid DMsg frame length",
                ));
            }
            self.buffer.resize(len, 0);
            self.stream.read_exact(&mut self.buffer)?;
            if self.last_rx == Some(seq) {
                continue;
            }
            self.last_rx = Some(seq);
            let payload = self.buffer.strip_suffix(&[0]).unwrap_or(&self.buffer);
            let envelope: Envelope<String> = serde_json::from_slice(payload)?;
            if envelope.module_name != MODULE {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "unexpected DMsg module",
                ));
            }
            let message: Message<String, serde_json::Value> = serde_json::from_str(&envelope.data)?;
            if let Some(version) = &self.version {
                if version != &message.version {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "Cast+ message version changed during the session",
                    ));
                }
            } else {
                if message.version.is_empty()
                    || message.version.len() > 64
                    || !message.version.bytes().all(|b| b.is_ascii_graphic())
                {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "invalid Cast+ message version",
                    ));
                }
                self.version = Some(message.version.clone());
            }
            let data = match message.data {
                serde_json::Value::String(text) => text,
                object @ serde_json::Value::Object(_) if message.oper_type == 3 => {
                    serde_json::to_string(&object)?
                }
                _ => {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "unexpected Cast+ message data type",
                    ));
                }
            };
            return Ok(Some(Message {
                version: message.version,
                oper_type: message.oper_type,
                data,
            }));
        }
    }

    pub fn send(&mut self, oper_type: u8, data: &impl serde::Serialize) -> io::Result<()> {
        let data = serde_json::to_string(data)?;
        let message = serde_json::to_string(&Message {
            version: self.version.as_deref().unwrap_or("1.0"),
            oper_type,
            data: &data,
        })?;
        self.buffer.clear();
        self.buffer.extend_from_slice(&[0; 8]);
        serde_json::to_writer(
            &mut self.buffer,
            &Envelope {
                module_name: MODULE,
                data: message.as_str(),
            },
        )?;
        self.buffer.push(0);
        let len = self.buffer.len() - 8;
        if len > MAX_PAYLOAD {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "oversized DMsg frame",
            ));
        }
        self.tx = self.tx.wrapping_add(1);
        self.buffer[..4].copy_from_slice(&(len as u32).to_be_bytes());
        self.buffer[4..8].copy_from_slice(&self.tx.to_be_bytes());
        self.stream.write_all(&self.buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn handset_frame(seq: u32, op: u8) -> Vec<u8> {
        let payload = format!(
            r#"{{"moduleName":"com.huawei.android.airsharing+CastPlusDiscoveryModule","data":"{{\"version\":\"1.0\",\"operType\":{op},\"data\":\"{{}}\"}}"}}"#
        );
        let mut wire = ((payload.len() + 1) as u32).to_be_bytes().to_vec();
        wire.extend(seq.to_be_bytes());
        wire.extend_from_slice(payload.as_bytes());
        wire.push(0);
        wire
    }

    #[test]
    fn reads_multiple_frames_and_ignores_a_repeated_sequence() {
        let mut wire = handset_frame(1, 1);
        wire.extend(handset_frame(1, 1));
        wire.extend(handset_frame(2, 2));
        let mut session = Dmsg::new(Cursor::new(wire));
        assert_eq!(session.recv().unwrap().unwrap().oper_type, 1);
        assert_eq!(session.recv().unwrap().unwrap().oper_type, 2);
        assert!(session.recv().unwrap().is_none());
    }

    #[test]
    fn rejects_oversized_and_truncated_frames() {
        let header = [0, 0x0f, 0xa0, 1, 0, 0, 0, 1];
        let mut session = Dmsg::new(Cursor::new(header));
        assert!(matches!(session.recv(), Err(e) if e.kind() == ErrorKind::InvalidData));
        let mut frame = handset_frame(1, 1);
        frame.truncate(frame.len() - 1);
        let mut session = Dmsg::new(Cursor::new(frame));
        assert!(matches!(session.recv(), Err(e) if e.kind() == ErrorKind::UnexpectedEof));
    }
}
