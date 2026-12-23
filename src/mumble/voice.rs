//! The announced version and the framing of voice packets.
//!
//! These belong together: the server picks the framing of the voice packets it sends to and expects from us by the
//! version we announce. Mumble 1.5 introduced a protobuf based format, for clients which announce 1.5 or later. We
//! announce 1.4 (and only in the old `version_v1` field, as `version_v2` implies 1.5), so every server, old or new,
//! uses the older binary format below. Changing one without the other results in silence.

use std::collections::VecDeque;
use std::time::Duration;

use mumble_protocol_2x::control::{RawControlPacket, msgs};
use mumble_protocol_2x::voice::{Serverbound, VoicePacket, VoicePacketPayload};
use tracing::warn;

/// 1.4.0
const VERSION_V1: u32 = 1 << 16 | 4 << 8;

/// Servers discard voice packets which are larger than this
const MAX_PACKET: usize = 1024;

/// One second of 20ms packets. If the connection can't keep up for longer than that, more buffering won't help.
const QUEUE_SIZE: usize = 50;

pub(super) fn version() -> msgs::Version {
    let mut version = msgs::Version::new();
    version.set_version_v1(VERSION_V1);
    version.set_release(concat!("rumzic ", env!("CARGO_PKG_VERSION")).into());
    version.set_os(std::env::consts::OS.into());
    version
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Packet {
    pub sequence: u64,
    pub opus: Vec<u8>,
    pub last: bool,
}

impl Packet {
    /// None if there is nothing which can be sent.
    pub fn frame(self, target: u8) -> Option<RawControlPacket> {
        let Packet { sequence, opus, last } = self;
        // An Opus packet which consists of just this byte is valid, and decodes to (almost) silence. It's used to end
        // the stream when the actual packet can't be sent.
        let toc = opus.first().map_or(0xfc, |toc| toc & 0xfc);
        if !opus.is_empty() {
            let size = opus.len();
            let packet = frame(target, sequence, opus, last);
            if packet.bytes.len() <= MAX_PACKET {
                return Some(packet);
            }
            warn!("dropping an audio packet of {size} bytes, which is too large for Mumble");
        }
        last.then(|| frame(target, sequence, vec![toc], true))
    }
}

fn frame(target: u8, sequence: u64, opus: Vec<u8>, last: bool) -> RawControlPacket {
    let packet: VoicePacket<Serverbound> = VoicePacket::Audio {
        _dst: Default::default(),
        target,
        session_id: (),
        seq_num: sequence,
        payload: VoicePacketPayload::Opus(opus.into(), last),
        position_info: None,
    };
    packet.into()
}

/// Audio waiting to be sent. Keeps counting across streams and connections, as clients take a sequence which goes
/// backwards for packets which arrive late.
#[derive(Default)]
pub(super) struct VoiceQueue {
    packets: VecDeque<Packet>,
    /// In units of 10ms
    sequence: u64,
    /// Used to log only once each time the connection can't keep up
    overflowed: bool,
}

impl VoiceQueue {
    /// Advances the sequence without sending anything.
    pub fn skip(&mut self, duration: Duration) {
        self.sequence += (duration.as_millis() as u64 / 10).max(1);
    }

    pub fn push(&mut self, opus: Vec<u8>, duration: Duration, last: bool) {
        let sequence = self.sequence;
        self.skip(duration);
        if self.packets.len() >= QUEUE_SIZE {
            if !std::mem::replace(&mut self.overflowed, true) {
                warn!("the connection can't keep up, dropping audio");
            }
            if !last {
                return;
            }
            // Without the end marker clients would show the bot as talking, so it replaces some other packet
            match self.packets.iter().rposition(|packet| !packet.last) {
                Some(index) => self.packets.remove(index),
                None => return,
            };
        }
        self.packets.push_back(Packet { sequence, opus, last });
    }

    pub fn pop(&mut self) -> Option<Packet> {
        let packet = self.packets.pop_front();
        if self.packets.is_empty() {
            self.overflowed = false;
        }
        packet
    }

    pub fn clear(&mut self) {
        self.packets.clear();
        self.overflowed = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LENGTH: Duration = Duration::from_millis(20);

    fn bytes(sequence: u64, opus: &[u8], last: bool, target: u8) -> Vec<u8> {
        let opus = opus.to_vec();
        let packet = Packet { sequence, opus, last }.frame(target).unwrap();
        assert_eq!(packet.id, 1, "voice is tunneled");
        packet.bytes.to_vec()
    }

    #[test]
    fn announces_a_version_with_the_old_framing() {
        let version = version();
        assert!(version.version_v1() < 0x0001_0500);
        assert!(!version.has_version_v2());
    }

    #[test]
    fn framing() {
        // Type 4 (Opus) and target, sequence, length and end marker, data
        assert_eq!(bytes(5, &[1, 2, 3], false, 0), [0x80, 5, 3, 1, 2, 3]);
        assert_eq!(bytes(5, &[1, 2, 3], true, 2), [0x82, 5, 0xa0, 3, 1, 2, 3]);
    }

    #[test]
    fn framing_of_longer_numbers() {
        assert_eq!(bytes(0x7f, &[9], false, 0)[..2], [0x80, 0x7f]);
        assert_eq!(bytes(0x80, &[9], false, 0)[..3], [0x80, 0x80, 0x80]);
        assert_eq!(bytes(0x4000, &[9], false, 0)[..4], [0x80, 0xc0, 0x40, 0]);
        assert_eq!(bytes(0x20_0000, &[9], false, 0)[..5], [0x80, 0xe0, 0x20, 0, 0]);
        assert_eq!(bytes(0x1000_0000, &[9], false, 0)[..6], [0x80, 0xf0, 0x10, 0, 0, 0]);
        // Length above 127 takes two bytes
        assert_eq!(bytes(0, &[9; 300], false, 0)[..4], [0x80, 0, 0x81, 0x2c]);
    }

    #[test]
    fn packets_are_limited_to_what_servers_accept() {
        let packet = |size, last| Packet {
            sequence: 0,
            opus: vec![0xff; size],
            last,
        };
        // Header, sequence and two bytes of length
        assert_eq!(packet(1020, false).frame(0).unwrap().bytes.len(), 1024);
        assert_eq!(packet(1021, false).frame(0), None);
        assert_eq!(packet(0, false).frame(0), None);
        // The end marker survives
        assert_eq!(packet(1021, true).frame(0).unwrap().bytes[..], [0x80, 0, 0xa0, 1, 0xfc]);
        assert_eq!(packet(0, true).frame(0).unwrap().bytes[..], [0x80, 0, 0xa0, 1, 0xfc]);
    }

    #[test]
    fn sequence_continues_across_streams_and_connections() {
        let mut queue = VoiceQueue::default();
        queue.push(vec![1], LENGTH, false);
        queue.push(vec![2], Duration::from_millis(10), true);
        queue.push(vec![3], Duration::from_millis(60), false);
        let sequences: Vec<_> = std::iter::from_fn(|| queue.pop()).map(|p| p.sequence).collect();
        assert_eq!(sequences, [0, 2, 3]);
        queue.clear();
        queue.skip(LENGTH);
        queue.push(vec![4], LENGTH, false);
        assert_eq!(queue.pop().unwrap().sequence, 11);
    }

    #[test]
    fn full_queue_drops_audio_but_not_the_end() {
        let mut queue = VoiceQueue::default();
        for _ in 0..QUEUE_SIZE + 10 {
            queue.push(vec![1], LENGTH, false);
        }
        queue.push(vec![2], LENGTH, true);
        let packets: Vec<_> = std::iter::from_fn(|| queue.pop()).collect();
        assert_eq!(packets.len(), QUEUE_SIZE);
        assert_eq!(packets[0].sequence, 0);
        let last = packets.last().unwrap();
        assert!(last.last && last.opus == [2]);
        assert_eq!(last.sequence, (QUEUE_SIZE as u64 + 10) * 2);
    }

    #[test]
    fn queue_is_bounded_even_for_ends() {
        let mut queue = VoiceQueue::default();
        for _ in 0..QUEUE_SIZE * 2 {
            queue.push(vec![1], LENGTH, true);
        }
        assert_eq!(std::iter::from_fn(|| queue.pop()).count(), QUEUE_SIZE);
    }
}
