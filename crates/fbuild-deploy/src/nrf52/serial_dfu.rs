//! Pure-Rust Nordic Legacy Serial DFU v0.5 transport (SLIP + HCI + CRC16).
//!
//! Matches `adafruit-nrfutil dfu serial --singlebank` protocol used by the
//! Adafruit / Seeed nRF52840 bootloader when entered via 1200-bps CDC touch
//! (`DFU_MAGIC_SERIAL_ONLY_RESET = 0x4e`) or UF2/CDC bootloader mode (`0x57`).

use fbuild_core::{FbuildError, Result};
use std::io::{Read, Write};
use std::time::{Duration, Instant};

const DATA_INTEGRITY_CHECK_PRESENT: u8 = 1;
const RELIABLE_PACKET: u8 = 1;
const HCI_PACKET_TYPE: u8 = 14;

const DFU_INIT_PACKET: u32 = 1;
const DFU_START_PACKET: u32 = 3;
const DFU_DATA_PACKET: u32 = 4;
const DFU_STOP_DATA_PACKET: u32 = 5;

const DFU_UPDATE_MODE_APP: u32 = 4;

/// Adafruit nRF52 bootloader required `device_type` (`ADAFRUIT_DEVICE_TYPE`).
const ADAFRUIT_DEVICE_TYPE: u16 = 0x0052;
const DEVICE_REV_ANY: u16 = 0xFFFF;
const APP_VERSION_ANY: u32 = 0xFFFF_FFFF;
const SD_REQ_ANY: u16 = 0xFFFE;

const DFU_PACKET_MAX_SIZE: usize = 512;
const FLASH_PAGE_SIZE: usize = 4096;
const SLIP_END: u8 = 0xC0;
const SLIP_ESC: u8 = 0xDB;
const SLIP_ESC_END: u8 = 0xDC;
const SLIP_ESC_ESC: u8 = 0xDD;

const ACK_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_PACKET_ATTEMPTS: usize = 3;

/// Timing knobs for DFU flash-erase and page-write pacing (zeroed in unit tests).
#[derive(Debug, Clone, Copy)]
pub struct SerialDfuTiming {
    pub erase_per_page: Duration,
    pub min_erase_wait: Duration,
    pub page_write_wait: Duration,
    pub ack_timeout: Duration,
}

impl Default for SerialDfuTiming {
    fn default() -> Self {
        Self {
            erase_per_page: Duration::from_millis(90),
            min_erase_wait: Duration::from_millis(500),
            page_write_wait: Duration::from_millis(105),
            ack_timeout: ACK_TIMEOUT,
        }
    }
}

/// Nordic CRC16-CCITT (init `0xFFFF`, matching `nordicsemi.dfu.crc16.calc_crc16`).
pub fn calc_crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &b in data {
        crc = crc.rotate_left(8);
        crc ^= u16::from(b);
        crc ^= (crc & 0x00FF) >> 4;
        crc ^= (crc << 8) << 4;
        crc ^= ((crc & 0x00FF) << 4) << 1;
    }
    crc
}

/// Build the 14-byte Nordic Legacy DFU v0.5 application init packet.
pub fn build_app_init_packet(app_bin: &[u8]) -> [u8; 14] {
    let crc = calc_crc16(app_bin);
    let mut out = [0u8; 14];
    out[0..2].copy_from_slice(&ADAFRUIT_DEVICE_TYPE.to_le_bytes());
    out[2..4].copy_from_slice(&DEVICE_REV_ANY.to_le_bytes());
    out[4..8].copy_from_slice(&APP_VERSION_ANY.to_le_bytes());
    out[8..10].copy_from_slice(&1u16.to_le_bytes()); // softdevice_len = 1
    out[10..12].copy_from_slice(&SD_REQ_ANY.to_le_bytes());
    out[12..14].copy_from_slice(&crc.to_le_bytes());
    out
}

fn slip_header(seq: u8, payload_len: usize) -> [u8; 4] {
    let b0 = (seq & 0x07)
        | (((seq.wrapping_add(1)) & 0x07) << 3)
        | (DATA_INTEGRITY_CHECK_PRESENT << 6)
        | (RELIABLE_PACKET << 7);
    let b1 = HCI_PACKET_TYPE | (((payload_len & 0x0F) as u8) << 4);
    let b2 = ((payload_len & 0x0FF0) >> 4) as u8;
    let b3 = (b0.wrapping_add(b1).wrapping_add(b2)).wrapping_neg();
    [b0, b1, b2, b3]
}

fn slip_encode(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + 8);
    out.push(SLIP_END);
    for &b in raw {
        match b {
            SLIP_END => out.extend_from_slice(&[SLIP_ESC, SLIP_ESC_END]),
            SLIP_ESC => out.extend_from_slice(&[SLIP_ESC, SLIP_ESC_ESC]),
            other => out.push(other),
        }
    }
    out.push(SLIP_END);
    out
}

fn slip_decode(frame: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(frame.len());
    let mut idx = 0;
    while idx < frame.len() {
        let b = frame[idx];
        idx += 1;
        if b == SLIP_ESC {
            let next = *frame.get(idx).ok_or_else(|| {
                FbuildError::DeployFailed("truncated SLIP escape in DFU ACK".to_string())
            })?;
            idx += 1;
            match next {
                SLIP_ESC_END => out.push(SLIP_END),
                SLIP_ESC_ESC => out.push(SLIP_ESC),
                other => {
                    return Err(FbuildError::DeployFailed(format!(
                        "invalid SLIP escape 0xDB 0x{other:02X} in DFU ACK"
                    )));
                }
            }
        } else {
            out.push(b);
        }
    }
    Ok(out)
}

/// Build a SLIP-framed HCI reliable packet with CRC16.
pub fn build_hci_packet(seq: u8, payload: &[u8]) -> Vec<u8> {
    let header = slip_header(seq, payload.len());
    let mut body = Vec::with_capacity(4 + payload.len() + 2);
    body.extend_from_slice(&header);
    body.extend_from_slice(payload);
    let crc = calc_crc16(&body);
    body.extend_from_slice(&crc.to_le_bytes());
    slip_encode(&body)
}

fn read_ack_nr<R: Read + ?Sized>(reader: &mut R, timeout: Duration) -> Result<u8> {
    let deadline = Instant::now() + timeout;
    let mut raw = Vec::with_capacity(16);
    let mut c0_count = 0usize;
    let mut buf = [0u8; 16];

    while c0_count < 2 {
        if Instant::now() >= deadline {
            return Err(FbuildError::DeployFailed(
                "timed out waiting for nRF52 Serial DFU ACK".to_string(),
            ));
        }
        match reader.read(&mut buf) {
            Ok(0) => fbuild_core::time::sleep_blocking(Duration::from_millis(5)),
            Ok(n) => {
                for &b in &buf[..n] {
                    if c0_count == 0 && b != SLIP_END {
                        continue;
                    }
                    raw.push(b);
                    if b == SLIP_END {
                        c0_count += 1;
                        if c0_count >= 2 {
                            break;
                        }
                    }
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                fbuild_core::time::sleep_blocking(Duration::from_millis(5));
            }
            Err(e) => {
                return Err(FbuildError::DeployFailed(format!(
                    "serial read error during nRF52 DFU ACK: {e}"
                )));
            }
        }
    }

    if raw.len() < 3 {
        return Err(FbuildError::DeployFailed(
            "empty SLIP frame received from nRF52 DFU bootloader".to_string(),
        ));
    }
    let decoded = slip_decode(&raw[1..raw.len() - 1])?;
    if decoded.is_empty() {
        return Err(FbuildError::DeployFailed(
            "empty decoded ACK payload from nRF52 DFU bootloader".to_string(),
        ));
    }
    Ok((decoded[0] >> 3) & 0x07)
}

fn send_hci_and_wait_ack<T: Read + Write + ?Sized>(
    transport: &mut T,
    seq: &mut u8,
    payload: &[u8],
    ack_timeout: Duration,
) -> Result<()> {
    *seq = seq.wrapping_add(1) & 0x07;
    let expected_ack = seq.wrapping_add(1) & 0x07;
    let pkt = build_hci_packet(*seq, payload);

    let mut last_err = None;
    for attempt in 1..=MAX_PACKET_ATTEMPTS {
        transport.write_all(&pkt).map_err(|e| {
            FbuildError::DeployFailed(format!("failed writing nRF52 DFU packet: {e}"))
        })?;
        transport.flush().map_err(|e| {
            FbuildError::DeployFailed(format!("failed flushing nRF52 DFU packet: {e}"))
        })?;
        match read_ack_nr(transport, ack_timeout) {
            Ok(ack) if ack == expected_ack => return Ok(()),
            Ok(ack) => {
                tracing::debug!(
                    attempt,
                    seq = *seq,
                    expected_ack,
                    got_ack = ack,
                    "unexpected nRF52 DFU ACK; retrying packet"
                );
                last_err = Some(FbuildError::DeployFailed(format!(
                    "nRF52 DFU ACK mismatch on seq {}: expected {expected_ack}, got {ack}",
                    *seq
                )));
            }
            Err(e) => {
                tracing::debug!(attempt, seq = *seq, error = %e, "nRF52 DFU ACK wait failed");
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| {
        FbuildError::DeployFailed("nRF52 Serial DFU packet failed after retries".to_string())
    }))
}

/// Flash a contiguous application binary (`app_bin`) over Nordic Legacy Serial DFU.
pub fn flash_app_over_serial_dfu<T: Read + Write + ?Sized>(
    transport: &mut T,
    app_bin: &[u8],
    timing: SerialDfuTiming,
) -> Result<()> {
    if app_bin.is_empty() {
        return Err(FbuildError::DeployFailed(
            "cannot flash empty nRF52 application binary".to_string(),
        ));
    }

    let mut seq: u8 = 0;

    // 1. Start DFU (APP mode, sd_size=0, bl_size=0, app_size=len).
    let mut start_payload = Vec::with_capacity(20);
    start_payload.extend_from_slice(&DFU_START_PACKET.to_le_bytes());
    start_payload.extend_from_slice(&DFU_UPDATE_MODE_APP.to_le_bytes());
    start_payload.extend_from_slice(&0u32.to_le_bytes());
    start_payload.extend_from_slice(&0u32.to_le_bytes());
    start_payload.extend_from_slice(&(app_bin.len() as u32).to_le_bytes());
    send_hci_and_wait_ack(transport, &mut seq, &start_payload, timing.ack_timeout)?;

    let pages = (app_bin.len() / FLASH_PAGE_SIZE) + 1;
    let erase_wait = timing
        .erase_per_page
        .saturating_mul(pages as u32)
        .max(timing.min_erase_wait);
    if !erase_wait.is_zero() {
        fbuild_core::time::sleep_blocking(erase_wait);
    }

    // 2. Init packet (14-byte Legacy v0.5 + 2-byte zero padding).
    let init_bytes = build_app_init_packet(app_bin);
    let mut init_payload = Vec::with_capacity(4 + init_bytes.len() + 2);
    init_payload.extend_from_slice(&DFU_INIT_PACKET.to_le_bytes());
    init_payload.extend_from_slice(&init_bytes);
    init_payload.extend_from_slice(&0u16.to_le_bytes());
    send_hci_and_wait_ack(transport, &mut seq, &init_payload, timing.ack_timeout)?;

    // 3. Firmware data packets (512-byte chunks, pacing every 8 chunks = 4096 B page).
    for (idx, chunk) in app_bin.chunks(DFU_PACKET_MAX_SIZE).enumerate() {
        let mut data_payload = Vec::with_capacity(4 + chunk.len());
        data_payload.extend_from_slice(&DFU_DATA_PACKET.to_le_bytes());
        data_payload.extend_from_slice(chunk);
        send_hci_and_wait_ack(transport, &mut seq, &data_payload, timing.ack_timeout)?;

        if idx % 8 == 0 && !timing.page_write_wait.is_zero() {
            fbuild_core::time::sleep_blocking(timing.page_write_wait);
        }
    }
    if !timing.page_write_wait.is_zero() {
        fbuild_core::time::sleep_blocking(timing.page_write_wait);
    }

    // 4. Stop data packet — bootloader verifies CRC16 and boots new app.
    let stop_payload = DFU_STOP_DATA_PACKET.to_le_bytes();
    send_hci_and_wait_ack(transport, &mut seq, &stop_payload, timing.ack_timeout)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct MockDfuBootloader {
        rx_frames: Vec<Vec<u8>>,
        tx_queue: VecDeque<u8>,
    }

    impl MockDfuBootloader {
        fn new() -> Self {
            Self {
                rx_frames: Vec::new(),
                tx_queue: VecDeque::new(),
            }
        }
    }

    impl Write for MockDfuBootloader {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            assert_eq!(buf.first(), Some(&SLIP_END));
            assert_eq!(buf.last(), Some(&SLIP_END));
            let decoded = slip_decode(&buf[1..buf.len() - 1]).unwrap();
            assert!(decoded.len() >= 6);
            let seq = decoded[0] & 0x07;
            // Verify packet CRC16 matches trailing 2 bytes.
            let body_end = decoded.len() - 2;
            let got_crc = u16::from_le_bytes([decoded[body_end], decoded[body_end + 1]]);
            assert_eq!(calc_crc16(&decoded[..body_end]), got_crc);

            self.rx_frames.push(decoded[4..body_end].to_vec());

            // Enqueue SLIP ACK packet with ack_nr = (seq + 1) % 8.
            let ack_nr = (seq + 1) & 0x07;
            let ack_hdr = [ack_nr << 3, 0, 0, (ack_nr << 3).wrapping_neg()];
            for b in slip_encode(&ack_hdr) {
                self.tx_queue.push_back(b);
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Read for MockDfuBootloader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let mut n = 0;
            while n < buf.len() {
                let Some(b) = self.tx_queue.pop_front() else {
                    break;
                };
                buf[n] = b;
                n += 1;
            }
            Ok(n)
        }
    }

    #[test]
    fn crc16_matches_nordic_reference_vector() {
        // Matches nordicsemi.dfu.crc16.calc_crc16(b"123456789") == 0x29B1.
        assert_eq!(calc_crc16(b"123456789"), 0x29B1);
    }

    #[test]
    fn full_serial_dfu_exchange_sends_start_init_data_stop_and_validates_crc() {
        let mut mock = MockDfuBootloader::new();
        let firmware: Vec<u8> = (0..1200u32).map(|i| (i & 0xFF) as u8).collect();
        let zero_timing = SerialDfuTiming {
            erase_per_page: Duration::ZERO,
            min_erase_wait: Duration::ZERO,
            page_write_wait: Duration::ZERO,
            ack_timeout: Duration::from_millis(200),
        };

        flash_app_over_serial_dfu(&mut mock, &firmware, zero_timing).unwrap();

        // Start + Init + 3 data chunks (512 + 512 + 176) + Stop = 6 packets.
        assert_eq!(mock.rx_frames.len(), 6);
        assert_eq!(
            u32::from_le_bytes(mock.rx_frames[0][0..4].try_into().unwrap()),
            DFU_START_PACKET
        );
        assert_eq!(
            u32::from_le_bytes(mock.rx_frames[0][16..20].try_into().unwrap()),
            firmware.len() as u32
        );
        assert_eq!(
            u32::from_le_bytes(mock.rx_frames[1][0..4].try_into().unwrap()),
            DFU_INIT_PACKET
        );
        let init = &mock.rx_frames[1][4..18];
        assert_eq!(
            u16::from_le_bytes(init[0..2].try_into().unwrap()),
            ADAFRUIT_DEVICE_TYPE
        );
        assert_eq!(
            u16::from_le_bytes(init[10..12].try_into().unwrap()),
            SD_REQ_ANY
        );
        assert_eq!(
            u16::from_le_bytes(init[12..14].try_into().unwrap()),
            calc_crc16(&firmware)
        );

        let mut reassembled = Vec::new();
        for frame in &mock.rx_frames[2..5] {
            assert_eq!(
                u32::from_le_bytes(frame[0..4].try_into().unwrap()),
                DFU_DATA_PACKET
            );
            reassembled.extend_from_slice(&frame[4..]);
        }
        assert_eq!(reassembled, firmware);
        assert_eq!(
            u32::from_le_bytes(mock.rx_frames[5][0..4].try_into().unwrap()),
            DFU_STOP_DATA_PACKET
        );
    }
}
