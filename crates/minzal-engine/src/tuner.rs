//! Chooses how many connections to use, by measuring.
//!
//! It starts with a moderate number and keeps growing while growth pays. When
//! an increase does not raise throughput it goes back and stops, then tries
//! again much later in case conditions changed. If the server pushes back
//! (429, 503, refused connections) the count that worked becomes a ceiling,
//! which is tested again now and then with a few more.

/// Shortest and longest measurement per decision, in seconds. The actual time
/// follows the distance to the server, because nothing can be learned faster
/// than one round trip.
const WINDOW: (f64, f64) = (0.2, 0.8);
/// Time for new connections to get going before measuring.
const SETTLE: (f64, f64) = (0.1, 1.5);
/// An increase must raise throughput by at least this share to be kept.
const WORTHWHILE: f64 = 0.10;
/// Wait this long before trying to grow again after a failed attempt.
const RETRY_AFTER: f64 = 20.0;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    /// Letting new connections ramp up. Not measuring.
    Settle { until: f64 },
    Measure { since: f64, bytes: u64 },
    Hold { until: f64 },
}

#[derive(Debug, Clone)]
pub struct Tuner {
    target: usize,
    max: usize,
    ceiling: usize,
    phase: Phase,
    /// Target and throughput before the latest increase.
    previous: Option<(usize, f64)>,
}

impl Tuner {
    pub fn new(start: usize, max: usize, now: f64) -> Self {
        let max = max.max(1);
        Self {
            target: start.clamp(1, max),
            max,
            ceiling: max,
            phase: Phase::Settle { until: now + SETTLE.0 },
            previous: None,
        }
    }

    pub fn target(&self) -> usize {
        self.target
    }

    /// Feeds the total bytes received so far.
    ///
    /// `can_grow` is false while something else limits speed, such as a speed
    /// limit set by the user. Growing would then be pointless.
    pub fn tick(&mut self, total: u64, setup: f64, can_grow: bool, now: f64) {
        match self.phase {
            // Nothing has arrived yet, so there is nothing to compare with.
            Phase::Settle { until } if now >= until && total > 0 => {
                self.phase = Phase::Measure { since: now, bytes: total };
            }
            Phase::Measure { since, bytes } if now - since >= setup.clamp(WINDOW.0, WINDOW.1) => {
                let rate = total.saturating_sub(bytes) as f64 / (now - since);
                self.decide(rate, setup, can_grow, now);
            }
            Phase::Hold { until } if now >= until => {
                self.previous = None;
                self.ceiling = (self.ceiling + self.ceiling.div_ceil(4)).min(self.max);
                self.phase = Phase::Measure { since: now, bytes: total };
            }
            _ => {}
        }
    }

    fn decide(&mut self, rate: f64, setup: f64, can_grow: bool, now: f64) {
        if let Some((old_target, old_rate)) = self.previous
            && rate < old_rate * (1.0 + WORTHWHILE)
        {
            self.target = old_target.min(self.ceiling);
            self.previous = None;
            self.phase = Phase::Hold { until: now + RETRY_AFTER };
            return;
        }
        let next = (self.target * 2).min(self.max).min(self.ceiling);
        if next <= self.target || !can_grow {
            self.previous = None;
            self.phase = Phase::Hold { until: now + RETRY_AFTER };
            return;
        }
        self.previous = Some((self.target, rate));
        self.target = next;
        // New connections need a few round trips before they run at speed.
        self.phase = Phase::Settle { until: now + (setup * 1.5).clamp(SETTLE.0, SETTLE.1) };
    }

    /// This many connections are bringing data at once, so the server does
    /// accept that many.
    pub fn proven(&mut self, working: usize) {
        let working = working.min(self.max);
        self.ceiling = self.ceiling.max(working);
        self.target = self.target.max(working);
    }

    /// The server refused a connection while `working` others were fine.
    pub fn pushed_back(&mut self, working: usize, now: f64) {
        self.ceiling = working.clamp(1, self.ceiling);
        self.target = self.target.min(self.ceiling);
        self.previous = None;
        self.phase = Phase::Hold { until: now + RETRY_AFTER };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the tuner against a server where throughput depends on the count.
    fn settle(max: usize, throughput: impl Fn(usize) -> f64) -> usize {
        let mut tuner = Tuner::new(8, max, 0.0);
        let (mut now, mut total) = (0.0, 0.0);
        while now < 15.0 {
            now += 0.1;
            total += throughput(tuner.target()) * 0.1;
            tuner.tick(total as u64, 0.05, true, now);
        }
        tuner.target()
    }

    #[test]
    fn grows_to_the_maximum_when_each_connection_is_limited() {
        assert_eq!(settle(64, |n| n as f64 * 1.0e6), 64);
    }

    #[test]
    fn stays_put_when_the_line_is_already_full() {
        assert_eq!(settle(64, |_| 50.0e6), 8);
    }

    #[test]
    fn stops_where_growth_stops_paying() {
        assert_eq!(settle(64, |n| (n as f64 * 1.0e6).min(17.0e6)), 16);
    }

    #[test]
    fn respects_a_server_that_pushes_back() {
        let mut tuner = Tuner::new(8, 32, 0.0);
        tuner.pushed_back(3, 0.5);
        let mut refusals = 0;
        for i in 0..1000 {
            let now = i as f64 * 0.1;
            tuner.tick(i * 10_000_000, 0.05, true, now);
            assert!(tuner.target() <= 4);
            if tuner.target() > 3 {
                refusals += 1;
                tuner.pushed_back(3, now);
            }
        }
        assert!((1..=5).contains(&refusals), "asked {refusals} times in 100 s");
    }

    #[test]
    fn recovers_when_connections_prove_themselves_after_a_refusal() {
        let mut tuner = Tuner::new(32, 32, 0.0);
        tuner.pushed_back(0, 0.1);
        assert_eq!(tuner.target(), 1);
        tuner.proven(6);
        assert_eq!(tuner.target(), 6);
    }
}
