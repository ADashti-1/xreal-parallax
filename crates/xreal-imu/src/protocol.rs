use crate::types::RawImuSample;
use glam::Vec3;
use std::collections::VecDeque;
use thiserror::Error;

/// Packet framing markers from the XReal One TCP protocol.
const HEADER: [u8; 6] = [0x28, 0x36, 0x00, 0x00, 0x00, 0x80];
const FOOTER: [u8; 19] = [
    0x00, 0x00, 0x00, 0xcf, 0xf7, 0x53, 0xe3, 0xa5, 0x9b, 0x00, 0x00, 0xdb, 0x34, 0xb6, 0xd7,
    0x82, 0xde, 0x1b, 0x43,
];
const SENSOR_MSG: [u8; 6] = [0x00, 0x40, 0x1f, 0x00, 0x00, 0x40];

/// Expected XReal One IMU packet length in bytes.
const PACKET_LEN: usize = 134;
/// Bytes to skip after HEADER (session ID).
const SESSION_ID_LEN: usize = 8;
/// Bytes to skip at the start of the payload (timestamp + invariant + static).
const DATA_START_OFFSET: usize = 20;
/// Bytes to trim from the end of the payload (sensor_msg + date_info).
const DATA_END_OFFSET: usize = 26;
/// Size of the IMU data region: 6 x f32 = 24 bytes.
const IMU_DATA_LEN: usize = 24;

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("Packet too short after stripping framing")]
    PacketTooShort,
    #[error("Not a sensor data packet (missing SENSOR_MSG marker)")]
    NotSensorData,
}

/// Streaming parser for the XReal One IMU TCP protocol.
///
/// Feed raw TCP bytes via `push_data`, then drain parsed samples via `next_sample`.
pub struct ProtocolParser {
    buffer: VecDeque<u8>,
}

impl ProtocolParser {
    pub fn new() -> Self {
        Self {
            buffer: VecDeque::with_capacity(8192),
        }
    }

    /// Append received bytes to the internal buffer.
    pub fn push_data(&mut self, data: &[u8]) {
        self.buffer.extend(data);
    }

    /// Try to extract the next complete IMU sample from the buffer.
    /// Returns `None` if no complete packet is available yet.
    pub fn next_sample(&mut self) -> Option<Result<RawImuSample, ProtocolError>> {
        let (message, end) = {
            let buf = self.buffer.make_contiguous();
            let header_pos = find_pattern(buf, &HEADER)?;
            if header_pos > 0 {
                // Drain leading partial bytes before the first HEADER.
                self.buffer.drain(..header_pos);
                let buf = self.buffer.make_contiguous();
                let end = find_packet_end(buf)?;
                (buf[..end].to_vec(), end)
            } else {
                let end = find_packet_end(buf)?;
                (buf[..end].to_vec(), end)
            }
        };

        self.buffer.drain(..end);
        Some(parse_message(&message))
    }
}

fn find_packet_end(buf: &[u8]) -> Option<usize> {
    let search_start = HEADER.len();
    if search_start >= buf.len() {
        return None;
    }
    if let Some(next_hdr) = find_pattern(&buf[search_start..], &HEADER) {
        return Some(search_start + next_hdr);
    }
    if buf.len() >= PACKET_LEN {
        return Some(PACKET_LEN);
    }
    if let Some(footer_pos) = find_pattern(&buf[search_start..], &FOOTER) {
        return Some(search_start + footer_pos + FOOTER.len());
    }
    None
}

/// Parse a complete message (starting at HEADER) into an IMU sample.
fn parse_message(message: &[u8]) -> Result<RawImuSample, ProtocolError> {
    if message.len() < 58 {
        return Err(ProtocolError::PacketTooShort);
    }

    let imu_region = &message[34..58];

    // Decode 6 little-endian f32 values.
    let f = |offset: usize| -> f32 {
        let bytes: [u8; 4] = imu_region[offset..offset + 4].try_into().unwrap();
        f32::from_le_bytes(bytes)
    };

    // Layout: [gx, gy, gz, ax, ay, az]
    let gx = f(0);
    let gy = f(4);
    let gz = f(8);
    let ax = f(12);
    let ay = f(16);
    let az = f(20);

    let has_sensor_msg = message.len() >= 84 && message[78..84] == SENSOR_MSG;
    let physics_ok = message.len() == PACKET_LEN
        && [gx, gy, gz, ax, ay, az].iter().all(|v| v.is_finite())
        && (0.3..30.0).contains(&Vec3::new(ax, ay, az).length())
        && Vec3::new(gx, gy, gz).length() < 50.0;

    if !has_sensor_msg && !physics_ok {
        return Err(ProtocolError::NotSensorData);
    }

    Ok(RawImuSample {
        gyro: Vec3::new(gx, gy, gz),
        accel: Vec3::new(ax, ay, az),
    })
}

/// Find the first occurrence of `pattern` in `data`.
fn find_pattern(data: &[u8], pattern: &[u8]) -> Option<usize> {
    data.windows(pattern.len())
        .position(|window| window == pattern)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a synthetic packet for testing.
    fn make_test_packet(gx: f32, gy: f32, gz: f32, az: f32, ay: f32, ax: f32) -> Vec<u8> {
        let mut packet = Vec::new();

        // HEADER
        packet.extend_from_slice(&HEADER);
        // Session ID (8 bytes of zeros)
        packet.extend_from_slice(&[0u8; 8]);
        // Payload front padding (DATA_START_OFFSET = 20 bytes)
        packet.extend_from_slice(&[0u8; 20]);
        // IMU data: 6 x f32 LE
        packet.extend_from_slice(&gx.to_le_bytes());
        packet.extend_from_slice(&gy.to_le_bytes());
        packet.extend_from_slice(&gz.to_le_bytes());
        packet.extend_from_slice(&az.to_le_bytes());
        packet.extend_from_slice(&ay.to_le_bytes());
        packet.extend_from_slice(&ax.to_le_bytes());
        // Payload end padding (DATA_END_OFFSET - SENSOR_MSG = 20 bytes)
        packet.extend_from_slice(&[0u8; 20]);
        // SENSOR_MSG marker
        packet.extend_from_slice(&SENSOR_MSG);
        // Tail (31 bytes)
        packet.extend_from_slice(&[0u8; 31]);
        // FOOTER
        packet.extend_from_slice(&FOOTER);

        packet
    }

    #[test]
    fn parse_single_packet() {
        let packet = make_test_packet(1.0, 2.0, 3.0, 4.0, 5.0, 6.0);
        let mut parser = ProtocolParser::new();
        parser.push_data(&packet);

        let sample = parser.next_sample().unwrap().unwrap();
        assert!((sample.gyro.x - 1.0).abs() < 1e-6);
        assert!((sample.gyro.y - 2.0).abs() < 1e-6);
        assert!((sample.gyro.z - 3.0).abs() < 1e-6);
        assert!((sample.accel.x - 4.0).abs() < 1e-6);
        assert!((sample.accel.y - 5.0).abs() < 1e-6);
        assert!((sample.accel.z - 6.0).abs() < 1e-6);

        // No more packets.
        assert!(parser.next_sample().is_none());
    }

    #[test]
    fn parse_fragmented_data() {
        let packet = make_test_packet(0.5, -0.5, 0.1, 9.8, 0.0, 0.0);
        let mid = packet.len() / 2;

        let mut parser = ProtocolParser::new();

        // Feed first half — no complete packet yet.
        parser.push_data(&packet[..mid]);
        assert!(parser.next_sample().is_none());

        // Feed second half — now we can parse.
        parser.push_data(&packet[mid..]);
        let sample = parser.next_sample().unwrap().unwrap();
        assert!((sample.gyro.x - 0.5).abs() < 1e-6);
    }

    #[test]
    fn parse_multiple_packets() {
        let p1 = make_test_packet(1.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        let p2 = make_test_packet(2.0, 0.0, 0.0, 0.0, 0.0, 0.0);

        let mut parser = ProtocolParser::new();
        parser.push_data(&p1);
        parser.push_data(&p2);

        let s1 = parser.next_sample().unwrap().unwrap();
        assert!((s1.gyro.x - 1.0).abs() < 1e-6);

        let s2 = parser.next_sample().unwrap().unwrap();
        assert!((s2.gyro.x - 2.0).abs() < 1e-6);

        assert!(parser.next_sample().is_none());
    }
}
