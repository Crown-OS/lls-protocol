/// Where a lane's delivery count stood when an attempt started: the start of its sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DeliveryMark {
    delivered_bytes: u64,
    at_micros: u64,
}

/// What a lane delivered, over every object on it, for delivery-rate samples.
///
/// A sample is the bytes that arrived between the mark and now, over that time (BBR delivery
/// rate, Cheng and Cardwell). Acknowledgements come in batches, so the time between two of them
/// says little about one chunk; counting everything that arrived since the mark does not care
/// how the acknowledgements were grouped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct DeliveryCounter {
    delivered_bytes: u64,
    last_ack_micros: u64,
}

impl DeliveryCounter {
    pub const NONE: Self = Self {
        delivered_bytes: 0,
        last_ack_micros: 0,
    };

    /// The mark for an attempt that starts now. While the lane still has started chunks with
    /// no acknowledgement, the sample runs from the last acknowledgement, so the chunks ahead
    /// share the time. On an idle lane it runs from now.
    pub(super) const fn mark(&self, busy: bool, now_micros: u64) -> DeliveryMark {
        DeliveryMark {
            delivered_bytes: self.delivered_bytes,
            at_micros: if busy && self.last_ack_micros > 0 {
                self.last_ack_micros
            } else {
                now_micros
            },
        }
    }

    /// Counts `len` bytes that arrived now, and returns the sample from `mark` if there is one.
    pub(super) const fn on_delivered(
        &mut self,
        len: u32,
        mark: Option<DeliveryMark>,
        now_micros: u64,
    ) -> Option<(u64, u64)> {
        self.delivered_bytes = self.delivered_bytes.saturating_add(len as u64);
        if now_micros > self.last_ack_micros {
            self.last_ack_micros = now_micros;
        }
        match mark {
            Some(mark) => Some((
                self.delivered_bytes.saturating_sub(mark.delivered_bytes),
                now_micros.saturating_sub(mark.at_micros),
            )),
            None => None,
        }
    }

    /// Takes what another object counted on the same lane.
    pub(super) const fn merge(&mut self, other: &Self) {
        if other.delivered_bytes > self.delivered_bytes {
            self.delivered_bytes = other.delivered_bytes;
        }
        if other.last_ack_micros > self.last_ack_micros {
            self.last_ack_micros = other.last_ack_micros;
        }
    }
}
