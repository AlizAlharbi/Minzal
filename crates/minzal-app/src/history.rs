//! How fast a download was, from the first byte to the last.

/// Bars of the graph. Each stands for an equal part of the file, so that a
/// finished download fills the whole width however long it took.
const BARS: usize = 60;

#[derive(Debug, Default, Clone)]
pub struct History {
    /// Bytes and seconds spent in each part of the file.
    parts: Vec<(f64, f64)>,
    /// When it was last looked at while running, and what was done then.
    last: Option<(f64, u64)>,
    bytes: f64,
    seconds: f64,
}

impl History {
    /// Takes note of `done` bytes at the time `now`, in seconds. Time in which
    /// the download does not run is left out.
    pub fn note(&mut self, now: f64, done: u64, size: Option<u64>, running: bool) {
        if let Some((then, before)) = self.last
            && now > then
        {
            let secs = now - then;
            let bytes = done.saturating_sub(before) as f64;
            self.bytes += bytes;
            self.seconds += secs;
            if let Some(size) = size.filter(|s| *s > 0) {
                let is_first = self.parts.is_empty();
                self.parts.resize(BARS, (0.0, 0.0));
                let part = |at: u64| ((at as f64 / size as f64 * BARS as f64) as usize).min(BARS - 1);
                let (first, last) = (part(before.min(done)), part(done.saturating_sub(1).max(before.min(done))));
                let share = (last - first + 1) as f64;
                for p in &mut self.parts[first..=last] {
                    p.0 += bytes / share;
                    p.1 += secs / share;
                }
                if is_first {
                    // Nobody measured the very first bytes.
                    let like = self.parts[first];
                    self.parts[..first].fill(like);
                }
            }
        }
        self.last = running.then_some((now, done));
    }

    fn speeds(&self) -> impl Iterator<Item = f64> + '_ {
        self.parts.iter().map(|(bytes, secs)| if *secs > 0.0 { bytes / secs } else { 0.0 })
    }

    /// The heights of the bars, from 0 to 1.
    pub fn heights(&self) -> Vec<f32> {
        let peak = self.speeds().fold(1.0, f64::max);
        self.speeds().map(|s| (s / peak) as f32).collect()
    }

    pub fn caption(&self) -> String {
        use crate::format::{duration, speed};
        use crate::lang::tr;
        // Less says nothing about the speed.
        if self.seconds < 0.4 || self.bytes < 1.0 {
            return String::new();
        }
        tr!("{} on average, {}", speed(self.bytes / self.seconds), duration(self.seconds.round().max(1.0) as u64))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_where_in_the_file_it_was_slow() {
        let mut h = History::default();
        let size = Some(60_000_000);
        h.note(0.0, 0, size, true);
        h.note(3.0, 30_000_000, size, true);
        h.note(9.0, 60_000_000, size, false);
        let bars = h.heights();
        assert_eq!(bars.len(), BARS);
        assert!(bars[..30].iter().all(|b| *b == 1.0) && bars[30..].iter().all(|b| (*b - 0.5).abs() < 1e-3), "{bars:?}");
        assert_eq!(h.caption(), "6.36 MB/s on average, 9 s");
    }

    #[test]
    fn a_pause_is_not_slowness() {
        let mut h = History::default();
        h.note(0.0, 0, None, true);
        h.note(1.0, 1 << 20, None, false);
        h.note(500.0, 1 << 20, None, true);
        h.note(501.0, 2 << 20, None, false);
        assert_eq!(h.caption(), "1.00 MB/s on average, 2 s");
    }

    #[test]
    fn says_nothing_about_what_was_too_quick() {
        let mut h = History::default();
        h.note(1.0, 5000, Some(5000), false);
        assert_eq!((h.caption(), h.heights().len()), (String::new(), 0));
    }
}
