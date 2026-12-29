//! Decides which connection downloads which bytes.
//!
//! This is the heart of the speed-up and is deliberately pure: no I/O, no
//! locks, and the current time is an argument, so whole downloads can be
//! simulated in a unit test.
//!
//! Every byte of the file is in exactly one of three places: `free` (nobody is
//! on it), the unread part of an active segment, or already received.
//!
//! When a connection asks for work it gets a share of the free bytes. When
//! nothing is free it takes over part of the segment that would finish last,
//! sized so that both connections finish at the same moment.

use crate::ranges::RangeSet;
use std::collections::BTreeMap;
use std::ops::Range;
use tokio_util::sync::CancellationToken;

/// Never create a segment smaller than this. The request would cost more than
/// the time it saves.
pub const MIN_SPLIT: u64 = 256 * 1024;
/// Splits land on this boundary so that disk writes stay aligned.
const ALIGN: u64 = 64 * 1024;
/// A take-over must save at least this many seconds.
const MIN_GAIN: f64 = 0.15;
/// A segment that has received nothing for this long is treated as stuck.
pub const STALL_SECS: f64 = 3.0;

pub type SegId = u64;

#[derive(Debug, Clone)]
struct Segment {
    start: u64,
    pos: u64,
    end: u64,
    speed: SpeedMeter,
    last_data: f64,
    /// How long this segment may be silent before it counts as stuck. Doubles
    /// each time the same bytes change hands, so that a server which is merely
    /// slow to answer cannot make connections steal from each other forever.
    patience: f64,
    /// The connection is waiting for us (speed limit, disk), not for data.
    held: bool,
    /// Fired when the whole remainder was given to somebody else.
    cancel: CancellationToken,
}

impl Segment {
    fn remaining(&self) -> u64 {
        self.end - self.pos
    }
}

/// Work handed to a connection.
#[derive(Debug, Clone)]
pub struct Claim {
    pub id: SegId,
    pub range: Range<u64>,
    pub cancel: CancellationToken,
}

/// What a connection may do with bytes it just received.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Accepted {
    /// How many of the bytes belong to this segment. The rest must be dropped.
    pub take: u64,
    /// The segment has everything it needs.
    pub finished: bool,
    /// Current speed of this connection in bytes per second, 0 if unknown.
    pub rate: f64,
}

/// A connection asking for work.
#[derive(Debug, Clone, Copy)]
pub struct Ask {
    /// How many connections, this one included, are about to ask for free
    /// bytes. The free space is divided evenly between them.
    pub sharers: usize,
    /// Seconds until this connection would receive its first byte.
    pub setup: f64,
    /// Speed this connection reached before, or 0 for a new one.
    pub rate: f64,
}

/// A read-only view of one active segment, for display.
#[derive(Debug, Clone, PartialEq)]
pub struct SegmentView {
    pub start: u64,
    pub pos: u64,
    pub end: u64,
    pub bytes_per_sec: f64,
}

#[derive(Debug)]
pub struct Plan {
    free: RangeSet,
    active: BTreeMap<SegId, Segment>,
    next_id: SegId,
    /// Most bytes to ask for at once.
    largest: u64,
}

impl Plan {
    /// A plan for a file of `size` bytes, of which `done` are already on disk.
    pub fn new(size: u64, done: &RangeSet) -> Self {
        Self { free: done.complement(size), active: BTreeMap::new(), next_id: 0, largest: u64::MAX }
    }

    /// Some servers slow down long answers, so no request asks for more.
    pub fn with_largest(mut self, bytes: Option<u64>) -> Self {
        self.largest = bytes.map_or(u64::MAX, |b| b.max(MIN_SPLIT));
        self
    }

    pub fn active_count(&self) -> usize {
        self.active.len()
    }

    /// Bytes not yet received by anyone.
    pub fn remaining(&self) -> u64 {
        self.free.len() + self.active.values().map(Segment::remaining).sum::<u64>()
    }

    pub fn is_complete(&self) -> bool {
        self.free.is_empty() && self.active.is_empty()
    }

    pub fn has_free(&self) -> bool {
        !self.free.is_empty()
    }

    pub fn segments(&self) -> Vec<SegmentView> {
        self.active
            .values()
            .map(|s| SegmentView { start: s.start, pos: s.pos, end: s.end, bytes_per_sec: s.speed.rate() })
            .collect()
    }

    fn activate(&mut self, range: Range<u64>, patience: f64, now: f64) -> Claim {
        let id = self.next_id;
        self.next_id += 1;
        let cancel = CancellationToken::new();
        self.active.insert(
            id,
            Segment {
                start: range.start,
                pos: range.start,
                end: range.end,
                speed: SpeedMeter::new(now),
                last_data: now,
                patience,
                held: false,
                cancel: cancel.clone(),
            },
        );
        Claim { id, range, cancel }
    }

    /// Claims the first `max` free bytes at `offset`. Used for the opening
    /// request, which is sent before the size is known.
    pub fn claim_at(&mut self, offset: u64, max: u64, now: f64) -> Option<Claim> {
        let gap = self.free.starting_at(offset)?;
        let range = gap.start..gap.end.min(gap.start.saturating_add(max));
        self.free.remove(range.clone());
        Some(self.activate(range, STALL_SECS, now))
    }

    /// Finds work for a connection.
    pub fn claim(&mut self, ask: Ask, now: f64) -> Option<Claim> {
        if let Some(gap) = self.free.largest() {
            let share = self.free.len().div_ceil(ask.sharers.max(1) as u64).max(MIN_SPLIT);
            let mut end = gap.end;
            // Leave a piece behind only if it is worth a request of its own.
            if gap.end - gap.start > share + MIN_SPLIT / 2 {
                end = align_up(gap.start + share).min(gap.end);
            }
            let range = gap.start..end.min(gap.start.saturating_add(self.largest));
            self.free.remove(range.clone());
            return Some(self.activate(range, STALL_SECS, now));
        }
        self.take_over(ask.setup, ask.rate, now)
    }

    fn take_over(&mut self, setup: f64, rate: f64, now: f64) -> Option<Claim> {
        let measured: Vec<f64> =
            self.active.values().map(|s| s.speed.rate()).filter(|&v| v > 0.0).collect();
        // With nothing measured yet, all connections are assumed equal.
        let typical = if measured.is_empty() {
            1.0e6
        } else {
            measured.iter().sum::<f64>() / measured.len() as f64
        };

        let mine = if rate > 0.0 { rate } else { typical };

        let mut best: Option<(f64, SegId, u64)> = None;
        for (&id, seg) in &self.active {
            let rem = seg.remaining();
            if rem == 0 {
                continue;
            }
            let stuck = !seg.held && now - seg.last_data > seg.patience.max(setup * 4.0);
            let (split, gain) = if stuck {
                // Stuck: take everything. Prefer these over any live segment.
                (seg.pos, f64::MAX / 2.0 + rem as f64)
            } else {
                let own = match seg.speed.rate() {
                    v if v > 0.0 => v,
                    _ => typical,
                };
                // Give away x so that both finish together:
                //   setup + x / mine  ==  (rem - x) / own
                let x = mine * (rem as f64 - own * setup) / (mine + own);
                if x < MIN_SPLIT as f64 {
                    continue;
                }
                let split = align_up(seg.end - x as u64);
                if split >= seg.end || seg.end - split < MIN_SPLIT / 2 || split <= seg.pos {
                    continue;
                }
                let gain = rem as f64 / own - (split - seg.pos) as f64 / own;
                if gain < MIN_GAIN {
                    continue;
                }
                (split, gain)
            };
            if best.is_none_or(|(g, _, _)| gain > g) {
                best = Some((gain, id, split));
            }
        }

        let (_, id, split) = best?;
        let victim = self.active.get_mut(&id)?;
        let range = split..victim.end;
        victim.end = split;
        let mut patience = STALL_SECS;
        if victim.pos == victim.end {
            patience = victim.patience * 2.0;
            victim.cancel.cancel();
            self.active.remove(&id);
        }
        Some(self.activate(range, patience, now))
    }

    /// Records `n` bytes received by a segment and says how many to keep.
    pub fn advance(&mut self, id: SegId, n: u64, now: f64) -> Accepted {
        let Some(seg) = self.active.get_mut(&id) else {
            return Accepted { take: 0, finished: true, rate: 0.0 };
        };
        let take = n.min(seg.remaining());
        if seg.pos == seg.start {
            // Do not count connection set-up as slowness.
            seg.speed = SpeedMeter::new(now);
        }
        seg.pos += take;
        seg.last_data = now;
        seg.speed.add(take, now);
        let rate = seg.speed.rate();
        let finished = seg.remaining() == 0;
        if finished {
            self.active.remove(&id);
        }
        Accepted { take, finished, rate }
    }

    /// Marks a connection as waiting for us rather than for the server.
    pub fn set_held(&mut self, id: SegId, held: bool, now: f64) {
        if let Some(seg) = self.active.get_mut(&id) {
            seg.held = held;
            seg.last_data = now;
        }
    }

    /// More work for a connection whose answer goes on until `reach`: what
    /// nobody is on, if it comes next. If new requests are not welcome for
    /// `wait` seconds, it may also read past what is there already, and it does
    /// not count on requests that have brought nothing yet.
    pub fn follow(&mut self, pos: u64, reach: u64, rate: f64, wait: f64, now: f64) -> Option<Claim> {
        if wait > 0.0 {
            let silent = |s: &Segment| s.pos == s.start && s.start >= pos && s.start < reach;
            let ids: Vec<SegId> = self.active.iter().filter(|(_, s)| silent(s)).map(|(&id, _)| id).collect();
            for id in ids {
                self.active[&id].cancel.cancel();
                self.release(id);
            }
        }
        let gap = self.free.iter().find(|g| g.start >= pos && g.start < reach)?;
        let skip = (gap.start - pos) as f64;
        let delay = if skip > 0.0 { skip / rate.max(1.0) } else { 0.0 };
        if skip > 0.0 && delay >= wait {
            return None;
        }
        let range = gap.start..gap.end.min(reach);
        self.free.remove(range.clone());
        Some(self.activate(range, STALL_SECS + delay * 2.0, now))
    }

    /// Gives back whatever a segment did not receive.
    pub fn release(&mut self, id: SegId) {
        if let Some(seg) = self.active.remove(&id) {
            self.free.insert(seg.pos..seg.end);
        }
    }

    /// Ends the plan early: cancels every segment and hands out nothing more.
    pub fn close(&mut self) {
        self.free = RangeSet::new();
        for seg in std::mem::take(&mut self.active).into_values() {
            seg.cancel.cancel();
        }
    }

    /// True if an extra connection asking now would be given something to do.
    pub fn has_work(&self, setup: f64, now: f64) -> bool {
        if self.has_free() {
            return true;
        }
        let mut trial = Plan { free: RangeSet::new(), active: self.active.clone(), next_id: 0, largest: self.largest };
        // The trial must not cancel real segments.
        for seg in trial.active.values_mut() {
            seg.cancel = CancellationToken::new();
        }
        trial.next_id = self.next_id;
        trial.take_over(setup, 0.0, now).is_some()
    }
}

fn align_up(v: u64) -> u64 {
    v.div_ceil(ALIGN) * ALIGN
}

/// Average speed over roughly the last two seconds.
#[derive(Debug, Clone)]
pub struct SpeedMeter {
    window_start: f64,
    window_bytes: u64,
    rate: f64,
    samples: u32,
    /// Seconds since the last byte.
    silent: f64,
}

impl SpeedMeter {
    const WINDOW: f64 = 0.25;
    const SMOOTHING: f64 = 1.5;
    /// After this many seconds without a byte the speed is 0, and not a
    /// number that gets smaller and smaller.
    const SILENCE: f64 = 4.0;

    pub fn new(now: f64) -> Self {
        Self { window_start: now, window_bytes: 0, rate: 0.0, samples: 0, silent: 0.0 }
    }

    pub fn add(&mut self, bytes: u64, now: f64) {
        self.window_bytes += bytes;
        let elapsed = now - self.window_start;
        if elapsed >= Self::WINDOW {
            self.silent = if self.window_bytes == 0 { self.silent + elapsed } else { 0.0 };
            if self.silent >= Self::SILENCE {
                *self = Self { silent: self.silent, ..Self::new(now) };
                return;
            }
            let current = self.window_bytes as f64 / elapsed;
            self.samples += 1;
            // A plain average at first, so that the slow start fades quickly.
            let weight = (1.0 - (-elapsed / Self::SMOOTHING).exp()).max(1.0 / self.samples as f64);
            self.rate += (current - self.rate) * weight;
            self.window_start = now;
            self.window_bytes = 0;
        }
    }

    /// Bytes per second, or 0 before the first measurement.
    pub fn rate(&self) -> f64 {
        self.rate
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const MB: u64 = 1024 * 1024;

    fn ask(sharers: usize, setup: f64) -> Ask {
        Ask { sharers, setup, rate: 0.0 }
    }

    #[test]
    fn free_space_is_shared_evenly() {
        let mut plan = Plan::new(80 * MB, &RangeSet::new());
        let sizes: Vec<u64> = (0..8)
            .map(|i| {
                let c = plan.claim(ask(8 - i, 0.1), 0.0).unwrap();
                c.range.end - c.range.start
            })
            .collect();
        assert_eq!(sizes, vec![10 * MB; 8]);
        assert!(!plan.has_free());
    }

    #[test]
    fn a_split_lets_both_sides_finish_together() {
        let mut plan = Plan::new(100 * MB, &RangeSet::new());
        let slow = plan.claim(ask(2, 0.0), 0.0).unwrap();
        let fast = plan.claim(ask(1, 0.0), 0.0).unwrap();
        // The slow side runs at 1 MB/s and the fast side at 9 MB/s.
        for tick in 1..=4 {
            let t = tick as f64 * 0.5;
            plan.advance(slow.id, MB / 2, t);
            plan.advance(fast.id, 9 * MB / 2, t);
        }
        plan.advance(fast.id, 50 * MB, 2.0);
        let stolen = plan.claim(ask(1, 0.0), 2.0).unwrap();
        // The slow segment has 48 MB left. Only it is active, so its own speed
        // is the only measurement, and the split is even.
        assert_eq!(stolen.range.end, 50 * MB);
        assert!((stolen.range.end - stolen.range.start).abs_diff(24 * MB) <= ALIGN);
    }

    #[test]
    fn a_stuck_segment_is_taken_over_whole() {
        let mut plan = Plan::new(10 * MB, &RangeSet::new());
        let stuck = plan.claim(ask(1, 0.1), 0.0).unwrap();
        plan.advance(stuck.id, MB, 0.5);
        assert!(!stuck.cancel.is_cancelled());
        let rescue = plan.claim(ask(1, 0.1), 5.0).unwrap();
        assert_eq!(rescue.range, MB..10 * MB);
        assert!(stuck.cancel.is_cancelled());
        // Late data from the stuck connection must be thrown away.
        assert_eq!(plan.advance(stuck.id, 100, 5.1).take, 0);
    }

    #[test]
    fn tiny_remainders_are_left_alone() {
        let mut plan = Plan::new(MIN_SPLIT, &RangeSet::new());
        let c = plan.claim(ask(1, 0.05), 0.0).unwrap();
        plan.advance(c.id, 1000, 0.1);
        assert!(plan.claim(ask(1, 0.05), 0.2).is_none());
        assert!(!plan.has_work(0.05, 0.2));
    }

    #[test]
    fn no_request_is_larger_than_allowed() {
        let mut plan = Plan::new(50 * MB, &RangeSet::new()).with_largest(Some(10 * MB));
        let first = plan.claim(ask(1, 0.1), 0.0).unwrap();
        assert_eq!(first.range, 0..10 * MB);
        assert_eq!(plan.claim(ask(1, 0.1), 0.0).unwrap().range, 10 * MB..20 * MB);
    }

    #[test]
    fn asking_whether_there_is_work_changes_nothing() {
        let mut plan = Plan::new(10 * MB, &RangeSet::new());
        let c = plan.claim(ask(1, 0.1), 0.0).unwrap();
        assert!(plan.has_work(0.1, 10.0));
        assert!(!c.cancel.is_cancelled());
        assert_eq!(plan.active_count(), 1);
    }

    #[test]
    fn a_connection_held_back_by_a_speed_limit_is_not_stuck() {
        let mut plan = Plan::new(MIN_SPLIT, &RangeSet::new());
        let c = plan.claim(ask(1, 0.1), 0.0).unwrap();
        plan.set_held(c.id, true, 0.1);
        assert!(!plan.has_work(0.1, 100.0));
    }

    #[test]
    fn a_server_that_is_slow_to_answer_is_eventually_waited_for() {
        // Every request takes 20 s to answer, and idle connections are always
        // ready to take over.
        let mut plan = Plan::new(10 * MB, &RangeSet::new());
        let mut held: [Option<(Claim, f64)>; 4] = Default::default();
        let mut now = 0.0;
        while !plan.is_complete() {
            for h in &mut held {
                if let Some((c, since)) = h {
                    let answered = now - *since >= 20.0;
                    if c.cancel.is_cancelled() || (answered && plan.advance(c.id, u64::MAX, now).finished) {
                        *h = None;
                    }
                }
                if h.is_none() {
                    *h = plan.claim(ask(1, 0.1), now).map(|c| (c, now));
                }
            }
            now += 0.5;
            assert!(now < 200.0, "connections keep stealing from each other");
        }
    }

    /// Simulates a download with the given connection speeds in bytes/s.
    /// Returns the time taken.
    fn simulate(size: u64, speeds: &[f64], setup: f64) -> f64 {
        let mut plan = Plan::new(size, &RangeSet::new());
        let mut held: Vec<Option<(Claim, f64)>> = vec![None; speeds.len()];
        let mut rates = vec![0.0; speeds.len()];
        let dt = 0.01;
        let mut now = 0.0;
        while !plan.is_complete() {
            for (i, speed) in speeds.iter().enumerate() {
                if held[i].is_none() {
                    let idle = held.iter().filter(|h| h.is_none()).count();
                    let ask = Ask { sharers: idle, setup, rate: rates[i] };
                    held[i] = plan.claim(ask, now).map(|c| (c, now + setup));
                }
                if let Some((claim, ready)) = &held[i] {
                    if claim.cancel.is_cancelled() {
                        held[i] = None;
                    } else if now >= *ready {
                        let a = plan.advance(claim.id, (speed * dt) as u64, now);
                        rates[i] = a.rate;
                        if a.finished {
                            held[i] = None;
                        }
                    }
                }
            }
            now += dt;
            assert!(now < 100_000.0, "the download never finishes");
        }
        now
    }

    #[test]
    fn uneven_connections_finish_close_to_the_ideal_time() {
        let speeds = [8.0e6, 1.0e6, 1.0e6, 0.2e6];
        let size = 200 * MB;
        let ideal = size as f64 / speeds.iter().sum::<f64>();
        let took = simulate(size, &speeds, 0.1);
        assert!(took < ideal * 1.08, "took {took:.1}s, ideal {ideal:.1}s");
    }

    proptest! {
        /// Whatever happens, no byte is handed out twice and none is lost.
        #[test]
        fn every_byte_is_received_exactly_once(
            size in 1u64..40_000_000,
            ops in prop::collection::vec((0u8..4, any::<prop::sample::Index>(), 1u64..3_000_000), 1..300),
        ) {
            let mut plan = Plan::new(size, &RangeSet::new());
            let mut held: Vec<(Claim, u64)> = Vec::new();
            let mut got = RangeSet::new();
            let mut total = 0;
            let mut now = 0.0;
            for (op, idx, n) in ops {
                now += 0.05;
                match op {
                    0 => if let Some(c) = plan.claim(ask(3, 0.05), now) {
                        let start = c.range.start;
                        held.push((c, start));
                    },
                    1 if !held.is_empty() => {
                        let (c, _) = held.swap_remove(idx.index(held.len()));
                        plan.release(c.id);
                    }
                    2 => now += 5.0,
                    _ if !held.is_empty() => {
                        let i = idx.index(held.len());
                        let (c, pos) = &mut held[i];
                        let a = plan.advance(c.id, n, now);
                        got.insert(*pos..*pos + a.take);
                        *pos += a.take;
                        total += a.take;
                        if a.finished { held.swap_remove(i); }
                    }
                    _ => {}
                }
                prop_assert_eq!(total + plan.remaining(), size);
                prop_assert_eq!(got.len(), total, "a byte was received twice");
            }
            for (c, _) in &held { plan.release(c.id); }
            while let Some(c) = plan.claim(ask(1, 0.0), now) {
                got.insert(c.range.clone());
                plan.advance(c.id, u64::MAX, now);
            }
            prop_assert_eq!(got, RangeSet::from_range(0..size));
            prop_assert!(plan.is_complete());
        }
    }

    #[test]
    fn the_speed_of_a_silent_line_is_zero() {
        let mut m = SpeedMeter::new(0.0);
        let at = |i: u32| f64::from(i) * 0.25;
        (1..=40).for_each(|i| m.add(250_000, at(i)));
        assert!((m.rate() - 1e6).abs() < 1e4, "{}", m.rate());
        (41..=50).for_each(|i| m.add(0, at(i)));
        assert!(m.rate() > 0.0, "a short gap is no silence");
        (51..=57).for_each(|i| m.add(0, at(i)));
        assert_eq!(m.rate(), 0.0);
        // Back at full speed at once, and not from a slow average.
        m.add(250_000, at(58));
        assert!(m.rate() > 0.9e6, "{}", m.rate());
    }

    #[test]
    fn a_long_answer_goes_on_where_nobody_is() {
        let mb = 1 << 20;
        let mut plan = Plan::new(100 * mb, &RangeSet::from_range(20 * mb..30 * mb));
        let first = plan.claim_at(0, 10 * mb, 0.0).unwrap();
        plan.advance(first.id, 10 * mb, 1.0);
        let next = plan.follow(10 * mb, 100 * mb, 10e6, 0.0, 1.0).unwrap();
        assert_eq!(next.range, 10 * mb..20 * mb);
        plan.advance(next.id, 10 * mb, 2.0);
        // Reading 10 MB again takes a second, which pays only during a wait.
        assert!(plan.follow(20 * mb, 100 * mb, 10e6, 0.0, 2.0).is_none());
        let silent = plan.claim(Ask { sharers: 1, setup: 0.1, rate: 0.0 }, 2.0).unwrap();
        let far = plan.follow(20 * mb, 100 * mb, 10e6, 9.0, 2.0).unwrap();
        assert_eq!(far.range, 30 * mb..100 * mb);
        assert!(silent.cancel.is_cancelled());
    }
}
