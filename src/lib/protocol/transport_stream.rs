use crate::media_packet::PTS_CLOCK_HZ;
use std::io::{self, ErrorKind, Write};

const VIDEO: u16 = 0x100;
const AUDIO: u16 = 0x101;
const PMT: u16 = 0x1000;
const PAT: &[u8] = &[0, 0xb0, 13, 0, 1, 0xc1, 0, 0, 0, 1, 0xf0, 0];
const PROGRAM: &[u8] = &[
    2, 0xb0, 23, 0, 1, 0xc1, 0, 0, 0xe1, 0, 0xf0, 0, // PCR is carried on video
    0x1b, 0xe1, 0, 0xf0, 0, // AVC
    0x0f, 0xe1, 1, 0xf0, 0, // AAC with ADTS
];

pub struct TransportStream<W> {
    out: W,
    continuity: [u8; 4],
    last_tables: Option<u64>,
}

impl<W: Write> TransportStream<W> {
    pub fn new(out: W) -> Self {
        Self {
            out,
            continuity: [0; 4],
            last_tables: None,
        }
    }

    pub fn write_unit(
        &mut self,
        audio: bool,
        pts: u64,
        keyframe: bool,
        data: &[u8],
    ) -> io::Result<()> {
        let pts = pts & ((1 << 33) - 1);
        if self
            .last_tables
            .is_none_or(|last| pts.abs_diff(last) >= PTS_CLOCK_HZ / 10)
            && (self.last_tables.is_none() || !audio)
        {
            self.table(0, PAT)?;
            self.table(PMT, PROGRAM)?;
            self.last_tables = Some(pts);
        }
        let mut header = [0u8; 21];
        header[..4].copy_from_slice(&[0, 0, 1, if audio { 0xc0 } else { 0xe0 }]);
        header[6..9].copy_from_slice(&[0x84, 0x80, 5]);
        header[9..14].copy_from_slice(&[
            0x21 | ((pts >> 29) as u8 & 0x0e),
            (pts >> 22) as u8,
            (pts >> 14) as u8 | 1,
            (pts >> 7) as u8,
            ((pts << 1) as u8) | 1,
        ]);
        let n = if audio && !is_adts(data) {
            let len = data.len() + 7;
            if len > 8191 {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "oversized AAC frame",
                ));
            }
            header[14..].copy_from_slice(&[
                0xff,
                0xf1,
                0x4c,
                0x80 | (len >> 11) as u8,
                (len >> 3) as u8,
                ((len << 5) as u8) | 0x1f,
                0xfc,
            ]);
            21
        } else {
            14
        };
        let pes_len = u16::try_from(n - 6 + data.len()).unwrap_or(0);
        header[4..6].copy_from_slice(&pes_len.to_be_bytes());
        let pid = if audio { AUDIO } else { VIDEO };
        self.packetize(
            pid,
            &header[..n],
            data,
            (!audio).then_some(pts),
            keyframe && !audio,
        )?;
        self.out.flush()
    }

    fn table(&mut self, pid: u16, table: &[u8]) -> io::Result<()> {
        let mut header = [0; 27];
        header[1..1 + table.len()].copy_from_slice(table);
        header[1 + table.len()..5 + table.len()].copy_from_slice(&crc32(table).to_be_bytes());
        self.packetize(pid, &header[..5 + table.len()], &[], None, false)
    }

    fn packetize(
        &mut self,
        pid: u16,
        mut prefix: &[u8],
        mut data: &[u8],
        mut pcr: Option<u64>,
        mut random_access: bool,
    ) -> io::Result<()> {
        let slot = match pid {
            0 => 0,
            PMT => 1,
            VIDEO => 2,
            AUDIO => 3,
            _ => unreachable!(),
        };
        let mut first = true;
        while !prefix.is_empty() || !data.is_empty() {
            let max = if pcr.is_some() { 176 } else { 184 };
            let payload = (prefix.len() + data.len()).min(max);
            let mut packet = [0xff; 188];
            packet[0] = 0x47;
            packet[1] = (pid >> 8) as u8 | if first { 0x40 } else { 0 };
            packet[2] = pid as u8;
            packet[3] = (if payload == 184 { 0x10 } else { 0x30 }) | self.continuity[slot];
            self.continuity[slot] = (self.continuity[slot] + 1) & 15;
            let start = 188 - payload;
            if start > 4 {
                packet[4] = (start - 5) as u8;
                if start > 5 {
                    packet[5] = (if pcr.is_some() { 0x10 } else { 0 })
                        | if random_access { 0x40 } else { 0 };
                }
                if let Some(pts) = pcr.take() {
                    packet[6..12].copy_from_slice(&(pts << 15 | 0x7e00).to_be_bytes()[2..]);
                }
            }
            let n = prefix.len().min(payload);
            packet[start..start + n].copy_from_slice(&prefix[..n]);
            packet[start + n..].copy_from_slice(&data[..payload - n]);
            prefix = &prefix[n..];
            data = &data[payload - n..];
            self.out.write_all(&packet)?;
            first = false;
            random_access = false;
        }
        Ok(())
    }
}

fn crc32(table: &[u8]) -> u32 {
    table.iter().fold(!0u32, |mut crc, byte| {
        crc ^= u32::from(*byte) << 24;
        for _ in 0..8 {
            crc = (crc << 1) ^ (if crc >> 31 == 1 { 0x04c11db7 } else { 0 });
        }
        crc
    })
}

pub(crate) fn is_adts(data: &[u8]) -> bool {
    let Some((header, _)) = data.split_first_chunk::<7>() else {
        return false;
    };
    let len = (usize::from(header[3] & 3) << 11)
        | (usize::from(header[4]) << 3)
        | usize::from(header[5] >> 5);
    header[0] == 0xff && header[1] & 0xf6 == 0xf0 && len == data.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mux_does_not_add_a_second_header_to_huawei_aac() {
        let mut frame = [0; 348];
        frame[..7].copy_from_slice(&[0xff, 0xf9, 0x4c, 0x80, 0x2b, 0x9f, 0xfc]);
        let mut out = Vec::new();
        TransportStream::new(&mut out)
            .write_unit(true, 0, false, &frame)
            .unwrap();
        let third = &out[2 * 188..3 * 188];
        let payload = if third[3] & 32 != 0 {
            5 + usize::from(third[4])
        } else {
            4
        };
        assert_eq!(&third[payload + 14..payload + 21], &frame[..7]);
        assert_eq!(
            u16::from_be_bytes(third[payload + 4..payload + 6].try_into().unwrap()),
            356
        );
    }

    #[test]
    fn mux_adds_adts_to_raw_aac() {
        let frame = [0x21, 0x10, 0x40, 0x12];
        let mut out = Vec::new();
        TransportStream::new(&mut out)
            .write_unit(true, 0, false, &frame)
            .unwrap();
        let third = &out[2 * 188..3 * 188];
        assert_eq!(&third[177..184], &[0xff, 0xf1, 0x4c, 0x80, 1, 0x7f, 0xfc]);
        assert_eq!(&third[184..], &frame);
    }
}
