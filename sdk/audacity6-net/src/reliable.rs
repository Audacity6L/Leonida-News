//! Reliable, ordered lane over the unreliable UDP transport (design after
//! VI:MP's REL/ACK: numbered items, cumulative ack plus a 32-bit mask, resend
//! after twice the round trip plus 30 ms, clamped to 60..=200 ms).

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use crate::protocol::PacketKind;

/// Items the receiver buffers ahead of the next one it waits for.
const WINDOW: u32 = 256;
/// Resend delay before the first round trip is known.
const RTO_DEFAULT: Duration = Duration::from_millis(200);
/// Round-trip samples the estimate keeps (it uses the quickest).
const RTT_SAMPLES: usize = 8;

/// Round-trip estimate: the quickest of the last [`RTT_SAMPLES`] samples.
#[derive(Clone, Debug, Default)]
pub struct RttEstimator {
    samples: VecDeque<Duration>,
}

impl RttEstimator {
    pub fn push(&mut self, rtt: Duration) {
        if self.samples.len() >= RTT_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(rtt);
    }

    pub fn best(&self) -> Option<Duration> {
        self.samples.iter().min().copied()
    }

    /// `clamp(2 * rtt + 30 ms, 60 ms, 200 ms)`, 200 ms before the first sample.
    pub fn rto(&self) -> Duration {
        match self.best() {
            Some(rtt) => (rtt * 2 + Duration::from_millis(30))
                .clamp(Duration::from_millis(60), Duration::from_millis(200)),
            None => RTO_DEFAULT,
        }
    }
}

#[derive(Debug)]
struct Pending {
    kind: PacketKind,
    last_sent: Option<Instant>,
    sends: u32,
}

/// One direction pair of the reliable lane for one peer.
#[derive(Debug, Default)]
pub struct ReliableLane {
    next_out: u32,
    pending: BTreeMap<u32, Pending>,
    /// Every item up to and including this one has been delivered.
    delivered_upto: u32,
    /// Items received past `delivered_upto + 1`, waiting for the gap.
    ahead: BTreeMap<u32, PacketKind>,
    ack_owed: bool,
    pub rtt: RttEstimator,
}

impl ReliableLane {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues `kind`; it goes out on the next [`Self::due`].
    pub fn queue(&mut self, kind: PacketKind) -> u32 {
        self.next_out += 1;
        self.pending.insert(
            self.next_out,
            Pending {
                kind,
                last_sent: None,
                sends: 0,
            },
        );
        self.next_out
    }

    /// Items to (re)send now, oldest first; marks them sent.
    pub fn due(&mut self, now: Instant) -> Vec<(u32, PacketKind)> {
        let rto = self.rtt.rto();
        let mut out = Vec::new();
        for (&seq, p) in &mut self.pending {
            if p.last_sent.is_none_or(|t| now.duration_since(t) >= rto) {
                p.last_sent = Some(now);
                p.sends += 1;
                out.push((seq, p.kind.clone()));
            }
        }
        out
    }

    pub fn unacked(&self) -> usize {
        self.pending.len()
    }

    /// Applies the peer's ack (`upto` plus `mask`: bit i = item `upto + 2 + i`).
    pub fn on_ack(&mut self, upto: u32, mask: u32, now: Instant) {
        let acked: Vec<u32> = self
            .pending
            .keys()
            .copied()
            .filter(|&s| s <= upto || (s >= upto + 2 && s - upto - 2 < 32 && mask & (1 << (s - upto - 2)) != 0))
            .collect();
        for s in acked {
            if let Some(p) = self.pending.remove(&s) {
                // Only items sent once give a clean sample (Karn's rule).
                if let (1, Some(t)) = (p.sends, p.last_sent) {
                    self.rtt.push(now.duration_since(t));
                }
            }
        }
    }

    /// Takes a received item; returns the items now deliverable, in order.
    pub fn on_receive(&mut self, seq: u32, kind: PacketKind) -> Vec<PacketKind> {
        self.ack_owed = true;
        if seq <= self.delivered_upto || seq > self.delivered_upto + WINDOW {
            return Vec::new();
        }
        self.ahead.entry(seq).or_insert(kind);
        let mut out = Vec::new();
        while let Some(k) = self.ahead.remove(&(self.delivered_upto + 1)) {
            self.delivered_upto += 1;
            out.push(k);
        }
        out
    }

    /// `(upto, mask)` describing what this side has received.
    pub fn ack_header(&self) -> (u32, u32) {
        let mut mask = 0u32;
        for &s in self.ahead.keys() {
            let bit = s - self.delivered_upto - 2;
            if bit < 32 {
                mask |= 1 << bit;
            }
        }
        (self.delivered_upto, mask)
    }

    /// Whether an item came in since the last [`Self::ack_sent`].
    pub fn ack_owed(&self) -> bool {
        self.ack_owed
    }

    pub fn ack_sent(&mut self) {
        self.ack_owed = false;
    }
}

/// Encoded size limit for one datagram (stays under a 1280-byte IPv6 MTU).
pub const DATAGRAM_BUDGET: usize = 1200;

/// Splits `items` into runs whose `size(run)` stays within `budget`; an item
/// that alone exceeds it goes in a run of its own.
pub fn split_by_size<T: Clone>(items: &[T], budget: usize, size: impl Fn(&[T]) -> usize) -> Vec<Vec<T>> {
    let mut out: Vec<Vec<T>> = Vec::new();
    let mut run: Vec<T> = Vec::new();
    for item in items {
        run.push(item.clone());
        if run.len() > 1 && size(&run) > budget {
            let last = run.pop().expect("run has the item just pushed");
            out.push(std::mem::take(&mut run));
            run.push(last);
        }
    }
    if !run.is_empty() {
        out.push(run);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(n: u32) -> PacketKind {
        PacketKind::Command { line: format!("c{n}") }
    }

    fn line(k: &PacketKind) -> String {
        match k {
            PacketKind::Command { line } => line.clone(),
            _ => String::new(),
        }
    }

    #[test]
    fn delivers_in_order_once_despite_reorder_and_duplicates() {
        let mut rx = ReliableLane::new();
        assert!(rx.on_receive(2, cmd(2)).is_empty());
        assert_eq!(rx.ack_header(), (0, 0b1));
        let got: Vec<String> = rx.on_receive(1, cmd(1)).iter().map(line).collect();
        assert_eq!(got, ["c1", "c2"]);
        assert!(rx.on_receive(1, cmd(1)).is_empty());
        assert!(rx.on_receive(2, cmd(2)).is_empty());
        assert_eq!(rx.ack_header(), (2, 0));
    }

    #[test]
    fn resends_until_acked_and_mask_acks_out_of_order() {
        let t0 = Instant::now();
        let mut tx = ReliableLane::new();
        for n in 1..=3 {
            tx.queue(cmd(n));
        }
        assert_eq!(tx.due(t0).len(), 3);
        assert!(tx.due(t0 + Duration::from_millis(10)).is_empty());
        // Items 1 and 3 arrived, 2 did not: upto 1, bit 0 = item 3.
        tx.on_ack(1, 0b1, t0 + Duration::from_millis(20));
        assert_eq!(tx.unacked(), 1);
        let again = tx.due(t0 + RTO_DEFAULT);
        assert_eq!(again.iter().map(|(s, _)| *s).collect::<Vec<_>>(), [2]);
        tx.on_ack(2, 0, t0 + RTO_DEFAULT);
        assert_eq!(tx.unacked(), 0);
    }

    #[test]
    fn rto_follows_quickest_round_trip_within_bounds() {
        let mut r = RttEstimator::default();
        assert_eq!(r.rto(), Duration::from_millis(200));
        r.push(Duration::from_millis(5));
        assert_eq!(r.rto(), Duration::from_millis(60));
        r.push(Duration::from_millis(1));
        assert_eq!(r.rto(), Duration::from_millis(60));
        let mut slow = RttEstimator::default();
        slow.push(Duration::from_millis(50));
        assert_eq!(slow.rto(), Duration::from_millis(130));
        slow.push(Duration::from_millis(500));
        assert_eq!(slow.best(), Some(Duration::from_millis(50)));
    }

    #[test]
    fn window_refuses_far_ahead_items() {
        let mut rx = ReliableLane::new();
        assert!(rx.on_receive(WINDOW + 1, cmd(9)).is_empty());
        assert_eq!(rx.ack_header(), (0, 0));
    }

    #[test]
    fn split_keeps_runs_under_budget() {
        let items: Vec<u32> = (0..10).collect();
        let runs = split_by_size(&items, 30, |r| r.len() * 10);
        assert_eq!(runs.len(), 4);
        assert!(runs.iter().all(|r| r.len() * 10 <= 30));
        assert_eq!(runs.concat(), items);
        let big = split_by_size(&[1u32, 2], 5, |r| r.len() * 10);
        assert_eq!(big, vec![vec![1], vec![2]]);
    }
}
