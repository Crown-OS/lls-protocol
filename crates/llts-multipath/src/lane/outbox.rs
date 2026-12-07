use std::collections::VecDeque;

use crate::route::TrafficClass;
use crate::wire::{FrameHeader, FrameKind};

/// A frame waiting for its lane, not yet sealed.
///
/// Sealing waits until the lane's writer takes the frame, so the nonce counter goes up in wire
/// order. `frame` holds [`FrameHeader::LEN`] bytes of space and then the plaintext body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutgoingFrame {
    pub kind: FrameKind,
    pub class: TrafficClass,
    pub frame: Vec<u8>,
}

impl OutgoingFrame {
    pub fn new(kind: FrameKind, class: TrafficClass, body: &[u8]) -> Self {
        let mut frame = Vec::with_capacity(FrameHeader::LEN + body.len() + crate::wire::TAG_LEN);
        frame.resize(FrameHeader::LEN, 0);
        frame.extend_from_slice(body);
        Self { kind, class, frame }
    }

    pub const fn len(&self) -> usize {
        self.frame.len()
    }

    /// The length on the wire, once sealing appends the tag.
    pub const fn sealed_len(&self) -> usize {
        self.frame.len().saturating_add(crate::wire::TAG_LEN)
    }

    pub const fn is_empty(&self) -> bool {
        self.frame.len() <= FrameHeader::LEN
    }
}

/// What a lane's writer should send next.
#[derive(Debug, PartialEq, Eq)]
pub enum Turn {
    Frame(OutgoingFrame),
    /// Nothing queued outranks bulk now: send the next slice of a chunk.
    Bulk,
}

#[derive(Debug, Default)]
struct ClassQueue {
    frames: VecDeque<OutgoingFrame>,
    bytes: usize,
}

/// The frames waiting on one lane, a queue per traffic class.
///
/// Control, input and audio are served strictly first. Video comes next, but data and bulk get a
/// turn after every [`Outbox::LOW_PRIORITY_TURN_BYTES`] of video, so a mirror session never
/// starves a file transfer. Input, audio and video drop their oldest frames when their queue
/// holds more than the lane can send in a short window: a stale frame is worth less than the
/// latency it adds.
#[derive(Debug, Default)]
pub struct Outbox {
    queues: [ClassQueue; TrafficClass::COUNT],
    bytes_since_low_priority: usize,
    dropped: u64,
}

impl Outbox {
    pub const LOW_PRIORITY_TURN_BYTES: usize = 128 * 1024;

    pub fn push(&mut self, frame: OutgoingFrame, drop_above_bytes: usize) {
        let droppable = matches!(
            frame.class,
            TrafficClass::Input | TrafficClass::Audio | TrafficClass::Video
        );
        let Some(queue) = self.queues.get_mut(frame.class.index()) else {
            return;
        };
        if droppable {
            while queue.bytes.saturating_add(frame.len()) > drop_above_bytes {
                let Some(oldest) = queue.frames.pop_front() else {
                    break;
                };
                queue.bytes = queue.bytes.saturating_sub(oldest.len());
                self.dropped = self.dropped.saturating_add(1);
            }
        }
        queue.bytes = queue.bytes.saturating_add(frame.len());
        queue.frames.push_back(frame);
    }

    /// The next thing to send. `bulk_waiting` says whether a bulk slice could go now.
    pub fn next(&mut self, bulk_waiting: bool) -> Option<Turn> {
        for class in [
            TrafficClass::Control,
            TrafficClass::Input,
            TrafficClass::Audio,
        ] {
            if let Some(frame) = self.pop(class) {
                return Some(Turn::Frame(frame));
            }
        }
        let low_priority_due = self.bytes_since_low_priority >= Self::LOW_PRIORITY_TURN_BYTES
            || self.queued_bytes(TrafficClass::Video) == 0;
        if low_priority_due {
            if let Some(frame) = self.pop(TrafficClass::Data) {
                self.bytes_since_low_priority = 0;
                return Some(Turn::Frame(frame));
            }
            if bulk_waiting {
                self.bytes_since_low_priority = 0;
                return Some(Turn::Bulk);
            }
        }
        if let Some(frame) = self.pop(TrafficClass::Video) {
            self.bytes_since_low_priority =
                self.bytes_since_low_priority.saturating_add(frame.len());
            return Some(Turn::Frame(frame));
        }
        self.pop(TrafficClass::Data).map(Turn::Frame)
    }

    /// Removes and returns every frame of `class`, oldest first.
    pub fn take_class(&mut self, class: TrafficClass) -> Vec<OutgoingFrame> {
        self.queues
            .get_mut(class.index())
            .map(|queue| {
                queue.bytes = 0;
                queue.frames.drain(..).collect()
            })
            .unwrap_or_default()
    }

    pub fn queued_bytes(&self, class: TrafficClass) -> usize {
        self.queues
            .get(class.index())
            .map_or(0, |queue| queue.bytes)
    }

    /// Bytes that go out before a frame of `class` would.
    pub fn bytes_ahead_of(&self, class: TrafficClass) -> usize {
        self.queues
            .iter()
            .take(class.index().saturating_add(1))
            .map(|queue| queue.bytes)
            .sum()
    }

    pub fn total_bytes(&self) -> usize {
        self.queues.iter().map(|queue| queue.bytes).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.queues.iter().all(|queue| queue.frames.is_empty())
    }

    pub const fn dropped(&self) -> u64 {
        self.dropped
    }

    fn pop(&mut self, class: TrafficClass) -> Option<OutgoingFrame> {
        let queue = self.queues.get_mut(class.index())?;
        let frame = queue.frames.pop_front()?;
        queue.bytes = queue.bytes.saturating_sub(frame.len());
        Some(frame)
    }
}
