//! Microphone audio over AAP/AACP (opcode 0x58).
//!
//! Ported from `superninjv/airpods-helper` (`aap/src/mic.rs`),
//! Copyright (c) 2026 Jack Hernandez, licensed under the MIT License
//! (see `THIRD_PARTY_LICENSES.md`).
//! Protocol constants originally derived from LibrePods PR #655
//! (`librepods-org/librepods`, GPL-3.0).

const HEADER: [u8; 4] = [0x04, 0x00, 0x04, 0x00];

/// AAP opcode carrying both the mic control packets and the audio.
pub const CMD_MIC_AUDIO: u8 = 0x58;

/// Start streaming the microphone (AAC-ELD over AACP).
pub const START: [u8; 19] = [
    HEADER[0], HEADER[1], HEADER[2], HEADER[3],
    CMD_MIC_AUDIO, 0x00, 0x00, 0x00, 0x09, 0x00,
    0x00, 0x01, 0x82, 0x00, 0x00, 0x00, 0x04, 0x96, 0x00,
];

/// Stop streaming the microphone.
pub const STOP: [u8; 12] = [
    HEADER[0], HEADER[1], HEADER[2], HEADER[3],
    CMD_MIC_AUDIO, 0x00, 0x00, 0x00, 0x02, 0x00,
    0x03, 0x01,
];

/// Subtype (u16 LE at offset 6) of a 0x58 packet that carries audio.
const SUBTYPE_AUDIO: u16 = 0x0001;

/// Audio SDUs start with a 22-byte header.
const AUDIO_HEADER_LEN: usize = 22;

/// Each access unit is framed as `[timestamp: u32 LE][length: u8][AU bytes]`.
const AU_PREFIX_LEN: usize = 5;

/// AirPods AAC-ELD AudioSpecificConfig: AOT 39 (ER AAC ELD), 48 kHz, mono,
/// 480-sample frames, no LD-SBR.
pub const ELD_ASC: [u8; 4] = [0xF8, 0xE6, 0x30, 0x00];

/// Receive buffer size needed for SEQPACKET so >1 KB audio SDUs are never truncated.
pub const MAX_SDU_LEN: usize = 4096;

fn u16le(data: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([data[at], data[at + 1]])
}

/// Fast check for incoming mic audio SDUs (~33/sec while streaming).
pub fn is_audio(sdu: &[u8]) -> bool {
    sdu.len() >= 8
        && sdu[0..4] == HEADER
        && u16le(sdu, 4) == CMD_MIC_AUDIO as u16
        && u16le(sdu, 6) == SUBTYPE_AUDIO
}

/// Walk the raw AAC-ELD access units inside an audio SDU, in order.
pub fn access_units(sdu: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut offset = AUDIO_HEADER_LEN;
    std::iter::from_fn(move || {
        if offset + AU_PREFIX_LEN > sdu.len() {
            return None;
        }
        let len = sdu[offset + 4] as usize;
        let start = offset + AU_PREFIX_LEN;
        let end = start + len;
        if end > sdu.len() {
            return None;
        }
        offset = end;
        Some(&sdu[start..end])
    })
}
