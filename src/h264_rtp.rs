//! Short, loss-aware reorder window for H.264 over RTP (packetization mode 1).
use std::time::{Duration, Instant};

use bytes::Bytes;
use webrtc::rtp::packet::Packet;

const REORDER_WAIT: Duration = Duration::from_millis(40);
const MAX_PENDING: usize = 64;
const MAX_UNIT: usize = 4 * 1024 * 1024;

#[derive(Default)]
pub struct Reorder {
    next: Option<u16>,
    pending: Vec<(Packet, Instant)>,
}

impl Reorder {
    pub fn push(&mut self, packet: Packet, now: Instant) {
        let seq = packet.header.sequence_number;
        let next = *self.next.get_or_insert(seq);
        // Hard cap on buffered out-of-order packets (the sequence window alone
        // would allow ~32k). The expected packet is always accepted so an
        // in-order stream can drain a full buffer.
        let capped = seq != next && self.pending.len() >= MAX_PENDING;
        if !capped
            && seq.wrapping_sub(next) < 0x8000
            && !self
                .pending
                .iter()
                .any(|(p, _)| p.header.sequence_number == seq)
        {
            self.pending.push((packet, now));
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.pending
            .iter()
            .map(|(_, t)| *t)
            .min()
            .map(|t| t + REORDER_WAIT)
    }

    pub fn pop(&mut self, now: Instant) -> Option<(Packet, bool)> {
        let next = self.next?;
        let (i, (packet, _)) = self
            .pending
            .iter()
            .enumerate()
            .min_by_key(|(_, (p, _))| p.header.sequence_number.wrapping_sub(next))?;
        let seq = packet.header.sequence_number;
        let gap = seq != next;
        if gap && self.pending.len() < MAX_PENDING && now < self.deadline()? {
            return None;
        }
        self.next = Some(seq.wrapping_add(1));
        Some((self.pending.swap_remove(i).0, gap))
    }
}

pub struct Assembler {
    data: Vec<u8>,
    timestamp: Option<u32>,
    damaged: bool,
    fragment: Option<u8>,
    idr: bool,
    inter: bool,
    pub need_keyframe: bool,
}

impl Default for Assembler {
    fn default() -> Self {
        // A stream can be joined mid-GOP (packets before promotion are
        // discarded upstream), so start out needing a keyframe: only a
        // complete IDR access unit clears recovery state.
        Self {
            data: Vec::new(),
            timestamp: None,
            damaged: false,
            fragment: None,
            idr: false,
            inter: false,
            need_keyframe: true,
        }
    }
}

impl Assembler {
    fn clear_unit(&mut self) {
        self.data.clear();
        self.fragment = None;
        self.damaged = false;
        self.idr = false;
        self.inter = false;
        self.timestamp = None;
    }

    fn append(&mut self, bytes: &[u8]) -> Option<()> {
        if bytes.len() > MAX_UNIT - self.data.len() {
            return None;
        }
        self.data.extend_from_slice(bytes);
        Some(())
    }

    fn start_nal(&mut self, header: u8) -> Option<()> {
        let kind = header & 31;
        if header & 0x80 != 0 || !(1..=23).contains(&kind) {
            return None;
        }
        self.idr |= kind == 5;
        self.inter |= (1..=4).contains(&kind);
        self.append(&[0, 0, 0, 1, header])
    }

    fn unpack(&mut self, payload: &[u8]) -> Option<()> {
        let (&header, rest) = payload.split_first()?;
        if header & 31 == 28 {
            let (&fu, body) = rest.split_first()?;
            let nal = (header & 0xe0) | (fu & 31);
            if fu & 0x80 != 0 {
                if self.fragment.is_some() || fu & 0x40 != 0 {
                    return None;
                }
                self.start_nal(nal)?;
                self.fragment = Some(nal);
            } else if self.fragment != Some(nal) {
                return None;
            }
            self.append(body)?;
            if fu & 0x40 != 0 {
                self.fragment = None;
            }
        } else if self.fragment.is_some() {
            return None;
        } else if header & 31 == 24 {
            let mut remaining = rest;
            if remaining.is_empty() {
                return None;
            }
            while !remaining.is_empty() {
                let (size, tail) = remaining.split_at_checked(2)?;
                let len = u16::from_be_bytes([size[0], size[1]]) as usize;
                let (nal, tail) = tail.split_at_checked(len)?;
                let (&hdr, body) = nal.split_first()?;
                self.start_nal(hdr)?;
                self.append(body)?;
                remaining = tail;
            }
        } else {
            self.start_nal(header)?;
            self.append(rest)?;
        }
        Some(())
    }

    pub fn push(&mut self, packet: &Packet, gap: bool) -> Option<Bytes> {
        let ts = packet.header.timestamp;
        if gap {
            self.need_keyframe = true;
            self.clear_unit();
            self.damaged = true;
            self.timestamp = Some(ts);
        }
        // Padding-only packets participate in RTP sequencing but carry no H.264 data.
        if packet.payload.is_empty() {
            return None;
        }
        if self.timestamp.is_some_and(|old| old != ts) {
            self.need_keyframe = true;
            self.clear_unit();
        }
        self.timestamp = Some(ts);
        if !self.damaged && self.unpack(&packet.payload).is_none() {
            self.need_keyframe = true;
            self.damaged = true;
            self.data.clear();
        }
        if !packet.header.marker {
            return None;
        }
        if self.fragment.is_some() {
            self.need_keyframe = true;
            self.damaged = true;
        }
        let mut unit = None;
        if !self.damaged {
            if self.idr {
                self.need_keyframe = false;
            }
            if !self.need_keyframe || !self.inter {
                unit = Some(Bytes::copy_from_slice(&self.data));
            }
        }
        self.clear_unit();
        unit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use webrtc::rtp::header::Header;

    fn packet(seq: u16, ts: u32, marker: bool, payload: &[u8]) -> Packet {
        Packet {
            header: Header {
                sequence_number: seq,
                timestamp: ts,
                marker,
                ..Default::default()
            },
            payload: Bytes::copy_from_slice(payload),
        }
    }

    #[test]
    fn fragmented_frame_survives_reordering_duplicates_padding_and_wrap() {
        let now = Instant::now();
        let mut reorder = Reorder::default();
        let mut au = Assembler::default();
        let mut output = Vec::new();
        for pkt in [
            packet(65534, 0, false, &[0x7c, 0x85, 1]),
            packet(1, 0, true, &[0x7c, 0x45, 3]),
            packet(1, 0, true, &[0x7c, 0x45, 3]),
            packet(65535, 0, false, &[]),
            packet(0, 0, false, &[0x7c, 0x05, 2]),
            packet(65535, 0, false, &[]),
        ] {
            reorder.push(pkt, now);
            while let Some((pkt, gap)) = reorder.pop(now) {
                assert!(!gap);
                if let Some(data) = au.push(&pkt, gap) {
                    output.push(data);
                }
            }
        }
        assert_eq!(output, [Bytes::from_static(&[0, 0, 0, 1, 0x65, 1, 2, 3])]);
        assert!(reorder.deadline().is_none());
        assert!(!au.need_keyframe);
    }

    #[test]
    fn missing_fragment_expires_and_recovery_waits_for_complete_idr() {
        let now = Instant::now();
        let mut reorder = Reorder::default();
        let mut au = Assembler::default();
        reorder.push(packet(1, 1, false, &[0x7c, 0x81, 1]), now);
        let (p, gap) = reorder.pop(now).unwrap();
        assert!(au.push(&p, gap).is_none());
        reorder.push(packet(3, 1, true, &[0x7c, 0x41, 3]), now);
        assert!(reorder.pop(now).is_none());
        let (p, gap) = reorder.pop(now + REORDER_WAIT).unwrap();
        assert!(gap && au.push(&p, gap).is_none());
        assert!(au.push(&packet(4, 2, true, &[0x41, 4]), false).is_none());
        assert!(au.need_keyframe);
        // The IDR and parameter sets can arrive together in a STAP-A.
        let idr = packet(5, 3, true, &[24, 0, 2, 0x67, 5, 0, 2, 0x65, 6]);
        assert_eq!(
            &au.push(&idr, false).unwrap()[..],
            &[0, 0, 0, 1, 0x67, 5, 0, 0, 0, 1, 0x65, 6]
        );
        assert!(!au.need_keyframe);
        assert!(au.push(&packet(6, 4, true, &[0x41, 7]), false).is_some());
    }

    #[test]
    fn reordered_encoded_fragments_decode_to_the_original_picture() {
        use openh264::{
            decoder::Decoder,
            encoder::{Encoder, EncoderConfig},
            formats::YUVBuffer,
            OpenH264API,
        };
        use webrtc::rtp::{codecs::h264::H264Payloader, packetizer::Payloader};

        let pixels = (0..128 * 128 * 3 / 2).map(|n| (n * 71) as u8).collect();
        let yuv = YUVBuffer::from_vec(pixels, 128, 128);
        let mut encoder = Encoder::with_api_config(
            OpenH264API::from_source(),
            EncoderConfig::new()
                .max_frame_rate(30.0)
                .set_bitrate_bps(500_000),
        )
        .unwrap();
        let encoded = Bytes::from(encoder.encode(&yuv).unwrap().to_vec());
        let payloads = H264Payloader::default().payload(128, &encoded).unwrap();
        assert!(payloads.len() >= 4);
        let mut packets: Vec<_> = payloads
            .iter()
            .enumerate()
            .map(|(i, data)| packet(i as u16, 42, i + 1 == payloads.len(), data))
            .collect();
        packets.swap(1, 3);

        let mut assembler = Assembler::default();
        let mut reorder = Reorder::default();
        let now = Instant::now();
        let mut output = Vec::new();
        for packet in packets {
            reorder.push(packet, now);
            while let Some((packet, gap)) = reorder.pop(now) {
                assert!(!gap);
                output.extend(assembler.push(&packet, gap));
            }
        }
        assert_eq!(output.len(), 1);
        let decode = |bytes: &[u8]| {
            let mut decoder = Decoder::new().unwrap();
            let frame = decoder.decode(bytes).unwrap().unwrap();
            let mut rgb = vec![0; 128 * 128 * 3];
            frame.write_rgb8(&mut rgb);
            rgb
        };
        assert_eq!(decode(&encoded), decode(&output[0]));
    }

    #[test]
    fn malformed_aggregate_or_orphan_tail_never_reaches_decoder() {
        let mut au = Assembler::default();
        for payload in [&[24, 0, 2, 0x65, 1, 0][..], &[0x7c, 0x45, 2]] {
            assert!(au.push(&packet(0, 0, true, payload), false).is_none());
            assert!(au.need_keyframe);
        }
    }
}
