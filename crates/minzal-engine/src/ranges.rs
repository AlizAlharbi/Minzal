//! A set of byte offsets, stored as sorted, non-touching half-open ranges.

use serde::{Deserialize, Serialize};
use std::ops::Range;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "Vec<(u64, u64)>", into = "Vec<(u64, u64)>")]
pub struct RangeSet {
    ranges: Vec<Range<u64>>,
}

impl RangeSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_range(range: Range<u64>) -> Self {
        let mut set = Self::new();
        set.insert(range);
        set
    }

    /// Number of bytes in the set.
    pub fn len(&self) -> u64 {
        self.ranges.iter().map(|r| r.end - r.start).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = Range<u64>> + '_ {
        self.ranges.iter().cloned()
    }

    /// Number of bytes of the set that come before `offset`.
    pub fn len_before(&self, offset: u64) -> u64 {
        self.ranges.iter().take_while(|r| r.start < offset).map(|r| r.end.min(offset) - r.start).sum()
    }

    /// Adds a range, merging it with any range it overlaps or touches.
    pub fn insert(&mut self, range: Range<u64>) {
        if range.start >= range.end {
            return;
        }
        let first = self.ranges.partition_point(|r| r.end < range.start);
        let last = self.ranges.partition_point(|r| r.start <= range.end);
        let mut merged = range;
        if first < last {
            merged.start = merged.start.min(self.ranges[first].start);
            merged.end = merged.end.max(self.ranges[last - 1].end);
        }
        self.ranges.splice(first..last, [merged]);
    }

    pub fn remove(&mut self, range: Range<u64>) {
        if range.start >= range.end {
            return;
        }
        let first = self.ranges.partition_point(|r| r.end <= range.start);
        let last = self.ranges.partition_point(|r| r.start < range.end);
        if first >= last {
            return;
        }
        let head = self.ranges[first].start..range.start;
        let tail = range.end..self.ranges[last - 1].end;
        self.ranges
            .splice(first..last, [head, tail].into_iter().filter(|r| r.start < r.end));
    }

    /// Everything in `0..size` that is not in the set.
    pub fn complement(&self, size: u64) -> RangeSet {
        let mut rest = RangeSet::from_range(0..size);
        for r in self.iter() {
            rest.remove(r);
        }
        rest
    }

    pub fn largest(&self) -> Option<Range<u64>> {
        self.ranges.iter().max_by_key(|r| r.end - r.start).cloned()
    }

    /// The range that begins exactly at `offset`, if there is one.
    pub fn starting_at(&self, offset: u64) -> Option<Range<u64>> {
        self.ranges
            .binary_search_by_key(&offset, |r| r.start)
            .ok()
            .map(|i| self.ranges[i].clone())
    }
}

impl From<Vec<(u64, u64)>> for RangeSet {
    fn from(pairs: Vec<(u64, u64)>) -> Self {
        let mut set = Self::new();
        for (start, end) in pairs {
            set.insert(start..end);
        }
        set
    }
}

impl From<RangeSet> for Vec<(u64, u64)> {
    fn from(set: RangeSet) -> Self {
        set.ranges.into_iter().map(|r| (r.start, r.end)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn touching_ranges_merge() {
        let set = RangeSet::from(vec![(0, 5), (10, 15), (5, 10)]);
        assert_eq!(Vec::from(set), vec![(0, 15)]);
    }

    #[test]
    fn removing_the_middle_leaves_both_ends() {
        let mut set = RangeSet::from_range(0..10);
        set.remove(3..6);
        assert_eq!(Vec::from(set), vec![(0, 3), (6, 10)]);
    }

    proptest! {
        /// The set must agree with a plain array of booleans.
        #[test]
        fn matches_a_bitmap(ops in prop::collection::vec((any::<bool>(), 0u64..64, 0u64..64), 0..40)) {
            let mut set = RangeSet::new();
            let mut bits = [false; 64];
            for (add, a, b) in ops {
                let (a, b) = (a.min(b), a.max(b));
                if add { set.insert(a..b) } else { set.remove(a..b) }
                bits[a as usize..b as usize].fill(add);
            }
            let mut seen = [false; 64];
            let mut last_end = None;
            for r in set.iter() {
                prop_assert!(r.start < r.end);
                prop_assert!(last_end.is_none_or(|e| e < r.start), "ranges must not touch");
                last_end = Some(r.end);
                seen[r.start as usize..r.end as usize].fill(true);
            }
            prop_assert_eq!(seen, bits);
            prop_assert_eq!(set.len() + set.complement(64).len(), 64);
            prop_assert_eq!(set.len_before(20), bits[..20].iter().filter(|b| **b).count() as u64);
        }
    }
}
