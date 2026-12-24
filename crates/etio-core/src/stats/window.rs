//! An exact sliding window of order statistics.
//!
//! Detectors need the median and the MAD of the last *n* observations of
//! every series, updated once per aggregation window. Approximate streaming
//! quantiles would work, but the windows are small (hundreds of points), so an
//! exact structure is both simpler to reason about and faster:
//!
//! * the values are kept sorted in a `Vec`; an update is two binary searches
//!   and two `memmove`s of at most `n` floats (a few hundred nanoseconds);
//! * any quantile is then `O(1)`;
//! * the MAD is `O(log n)`: the absolute deviations from the median are the
//!   merge of two sorted sequences (the values left of the median, read
//!   backwards, and the values right of it), so their median is a
//!   "k-th element of two sorted arrays" query, answered by binary search
//!   without materialising the deviations.

use serde::{Deserialize, Serialize};

/// Backing slice for compact constant-zero windows (`zero_len > 0`).
static ZEROS: [f64; 512] = [0.0; 512];

/// A fixed-capacity sliding window with exact order statistics.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SortedWindow {
    capacity: usize,
    /// Circular insertion-order ring (length <= `capacity`; oldest at `head` once full).
    order: Vec<f64>,
    head: usize,
    sorted: Vec<f64>,
    /// Compact representation when every value currently in the window is
    /// `+0.0` and `zero_len <= ZEROS.len()`. While `zero_len > 0`, `order` and
    /// `sorted` stay empty (zero heap allocation).
    #[serde(default)]
    zero_len: usize,
}

impl SortedWindow {
    /// Creates an empty window that keeps the last `capacity` values.
    ///
    /// # Panics
    /// Panics if `capacity` is zero.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "window capacity must be positive");
        Self { capacity, order: Vec::new(), head: 0, sorted: Vec::new(), zero_len: 0 }
    }

    /// Adds a value, evicting and returning the oldest one if the window is full.
    ///
    /// Non-finite values are ignored (missing data must be handled by the
    /// caller, not smuggled into order statistics) and `None` is returned.
    pub fn push(&mut self, x: f64) -> Option<f64> {
        if !x.is_finite() {
            return None;
        }
        // Canonicalise -0.0 so that equal values have identical bits and plain
        // floating-point `<` / `>` comparisons match `total_cmp` exactly.
        let x = if x == 0.0 { 0.0 } else { x };
        // Compact zero-only fast path: zero heap allocations for constant-zero
        // series (error counts/rates, novel log rates, idle series).
        if x.to_bits() == 0 && (self.zero_len > 0 || (self.sorted.is_empty() && self.capacity <= ZEROS.len())) {
            if self.zero_len == self.capacity {
                return Some(0.0);
            }
            self.zero_len += 1;
            return None;
        }
        if self.zero_len > 0 {
            let z = self.zero_len;
            self.zero_len = 0;
            if z == self.capacity {
                let mut order = Vec::with_capacity(self.capacity);
                order.resize(self.capacity, 0.0);
                order[0] = x;
                let mut sorted = Vec::with_capacity(self.capacity);
                if x < 0.0 {
                    sorted.push(x);
                    sorted.resize(self.capacity, 0.0);
                } else {
                    sorted.resize(self.capacity - 1, 0.0);
                    sorted.push(x);
                }
                self.order = order;
                self.sorted = sorted;
                self.head = usize::from(self.capacity > 1);
                return Some(0.0);
            }
            let cap = (z + 1).next_power_of_two().max(32).min(self.capacity);
            self.order = Vec::with_capacity(cap);
            self.order.resize(z, 0.0);
            self.order.push(x);
            self.sorted = Vec::with_capacity(cap);
            if x < 0.0 {
                self.sorted.push(x);
                self.sorted.resize(z + 1, 0.0);
            } else {
                self.sorted.resize(z, 0.0);
                self.sorted.push(x);
            }
            self.head = 0;
            return None;
        }
        if self.order.len() == self.capacity {
            let old = self.order[self.head];
            self.order[self.head] = x;
            self.head += 1;
            if self.head == self.capacity {
                self.head = 0;
            }
            if x.to_bits() != old.to_bits() {
                let old_idx = self.sorted.partition_point(|&v| v < old);
                debug_assert!(old_idx < self.sorted.len() && self.sorted[old_idx].to_bits() == old.to_bits());
                // Single in-place shift instead of separate remove + insert.
                if x > old {
                    let tail = &self.sorted[old_idx + 1..];
                    let rel = tail.partition_point(|&v| v < x);
                    let new_idx = old_idx + rel;
                    if rel > 0 {
                        self.sorted.copy_within(old_idx + 1..=new_idx, old_idx);
                    }
                    self.sorted[new_idx] = x;
                } else {
                    let head = &self.sorted[..old_idx];
                    let new_idx = head.partition_point(|&v| v < x);
                    if new_idx < old_idx {
                        self.sorted.copy_within(new_idx..old_idx, new_idx + 1);
                    }
                    self.sorted[new_idx] = x;
                }
                // Collapse back to zero-heap mode once transient non-zero values age out.
                if x.to_bits() == 0
                    && self.capacity <= ZEROS.len()
                    && self.sorted[0].to_bits() == 0
                    && self.sorted[self.capacity - 1].to_bits() == 0
                {
                    self.zero_len = self.capacity;
                    self.order = Vec::new();
                    self.sorted = Vec::new();
                    self.head = 0;
                }
            }
            return Some(old);
        }
        if self.order.len() == self.order.capacity() {
            let next = (self.order.capacity().max(16) * 2).min(self.capacity);
            self.order.reserve_exact(next - self.order.len());
            self.sorted.reserve_exact(next - self.sorted.len());
        }
        let idx = self.sorted.partition_point(|&v| v < x);
        self.sorted.insert(idx, x);
        self.order.push(x);
        None
    }

    /// Number of values currently held.
    #[must_use]
    pub fn len(&self) -> usize {
        if self.zero_len > 0 { self.zero_len } else { self.sorted.len() }
    }

    /// Whether the window holds no values.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.zero_len == 0 && self.sorted.is_empty()
    }

    /// Whether the window holds `capacity` values.
    #[must_use]
    pub fn is_full(&self) -> bool {
        self.len() == self.capacity
    }

    /// Whether the internal structure is consistent (used after snapshot restore).
    #[must_use]
    pub fn is_valid(&self) -> bool {
        if self.zero_len > 0 {
            return self.capacity > 0
                && self.zero_len <= self.capacity
                && self.zero_len <= ZEROS.len()
                && self.head == 0
                && self.order.is_empty()
                && self.sorted.is_empty();
        }
        self.capacity > 0
            && self.head < self.capacity
            && (self.head == 0 || self.order.len() == self.capacity)
            && self.order.len() == self.sorted.len()
            && self.sorted.len() <= self.capacity
            && self.sorted.iter().all(|v| v.is_finite())
            && self.sorted.windows(2).all(|w| w[0].total_cmp(&w[1]).is_le())
    }

    /// Maximum number of values held.
    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Removes all values.
    pub fn clear(&mut self) {
        self.order.clear();
        self.head = 0;
        self.sorted.clear();
        self.zero_len = 0;
    }

    /// The values in insertion order, oldest first.
    pub fn iter(&self) -> impl Iterator<Item = f64> + '_ {
        let (first, second) = if self.zero_len > 0 {
            (&ZEROS[..self.zero_len], &[][..])
        } else if self.order.len() == self.capacity && self.head > 0 {
            (&self.order[self.head..], &self.order[..self.head])
        } else {
            (&self.order[..], &[][..])
        };
        first.iter().chain(second).copied()
    }

    /// The values in ascending order.
    #[must_use]
    pub fn sorted(&self) -> &[f64] {
        if self.zero_len > 0 { &ZEROS[..self.zero_len] } else { &self.sorted }
    }

    /// Quantile with linear interpolation (type 7). NaN if empty.
    #[must_use]
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub fn quantile(&self, q: f64) -> f64 {
        if self.zero_len > 0 {
            return 0.0;
        }
        let n = self.sorted.len();
        if n == 0 {
            return f64::NAN;
        }
        let pos = q.clamp(0.0, 1.0) * (n - 1) as f64;
        let lo = pos.floor() as usize;
        let hi = (lo + 1).min(n - 1);
        let frac = pos - lo as f64;
        self.sorted[lo] + frac * (self.sorted[hi] - self.sorted[lo])
    }

    /// Median. NaN if empty.
    #[must_use]
    pub fn median(&self) -> f64 {
        if self.zero_len > 0 {
            return 0.0;
        }
        let n = self.sorted.len();
        if n == 0 {
            return f64::NAN;
        }
        if n % 2 == 1 {
            self.sorted[n / 2]
        } else {
            let lo = n / 2 - 1;
            self.sorted[lo] + 0.5 * (self.sorted[lo + 1] - self.sorted[lo])
        }
    }

    /// Sample standard deviation (NaN with fewer than two values). `O(n)`,
    /// computed exactly on demand to avoid the drift of running sums.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn std_dev(&self) -> f64 {
        if self.zero_len > 0 {
            return if self.zero_len < 2 { f64::NAN } else { 0.0 };
        }
        let n = self.sorted.len();
        if n < 2 {
            return f64::NAN;
        }
        let mean = self.sorted.iter().sum::<f64>() / n as f64;
        let ss: f64 = self.sorted.iter().map(|x| (x - mean) * (x - mean)).sum();
        (ss / (n - 1) as f64).sqrt()
    }

    /// Interquartile range. NaN if empty.
    #[must_use]
    pub fn iqr(&self) -> f64 {
        if self.zero_len > 0 {
            return 0.0;
        }
        self.quantile(0.75) - self.quantile(0.25)
    }

    /// Median absolute deviation around the median (unscaled), in `O(log n)`.
    /// NaN if empty.
    #[must_use]
    pub fn mad(&self) -> f64 {
        if self.zero_len > 0 {
            return 0.0;
        }
        let n = self.sorted.len();
        if n == 0 {
            return f64::NAN;
        }
        let m = self.median();
        if n % 2 == 1 {
            kth_deviation(&self.sorted, m, n / 2)
        } else {
            let (lo, hi) = kth_deviation_pair(&self.sorted, m, n / 2 - 1);
            0.5 * (lo + hi)
        }
    }
}

/// The `k`-th smallest (0-based) value of `|x - m|` over a sorted slice.
fn kth_deviation(sorted: &[f64], m: f64, k: usize) -> f64 {
    let n = sorted.len();
    debug_assert!(k < n);
    let s = sorted.partition_point(|v| *v < m);
    let (nl, nr) = (s, n - s);
    let left = |j: usize| m - sorted[s - 1 - j];
    let right = |j: usize| sorted[s + j] - m;

    let need = k + 1;
    let mut lo = need.saturating_sub(nr);
    let mut hi = need.min(nl);
    while lo < hi {
        let i = lo + (hi - lo) / 2;
        if left(i) < right(need - i - 1) {
            lo = i + 1;
        } else {
            hi = i;
        }
    }
    let i = lo;
    let from_left = if i > 0 { left(i - 1) } else { f64::NEG_INFINITY };
    let from_right = if need > i { right(need - i - 1) } else { f64::NEG_INFINITY };
    from_left.max(from_right)
}

/// The `k`-th and `(k + 1)`-th smallest (0-based) values of `|x - m|` over a
/// sorted slice, computed in a single partition search + binary search.
fn kth_deviation_pair(sorted: &[f64], m: f64, k: usize) -> (f64, f64) {
    let n = sorted.len();
    debug_assert!(k + 1 < n);
    let s = sorted.partition_point(|v| *v < m);
    let (nl, nr) = (s, n - s);
    let left = |j: usize| m - sorted[s - 1 - j];
    let right = |j: usize| sorted[s + j] - m;

    let need = k + 1;
    let mut lo = need.saturating_sub(nr);
    let mut hi = need.min(nl);
    while lo < hi {
        let i = lo + (hi - lo) / 2;
        if left(i) < right(need - i - 1) {
            lo = i + 1;
        } else {
            hi = i;
        }
    }
    let i = lo;
    let from_left = if i > 0 { left(i - 1) } else { f64::NEG_INFINITY };
    let from_right = if need > i { right(need - i - 1) } else { f64::NEG_INFINITY };
    let first = from_left.max(from_right);
    let next_left = if i < nl { left(i) } else { f64::INFINITY };
    let next_right = if need - i < nr { right(need - i) } else { f64::INFINITY };
    (first, next_left.min(next_right))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::robust;
    use proptest::prelude::*;

    #[test]
    fn evicts_in_insertion_order() {
        let mut w = SortedWindow::new(3);
        assert_eq!(w.push(5.0), None);
        assert_eq!(w.push(1.0), None);
        assert_eq!(w.push(3.0), None);
        assert!(w.is_full());
        assert_eq!(w.push(4.0), Some(5.0));
        assert_eq!(w.sorted(), &[1.0, 3.0, 4.0]);
        assert_eq!(w.iter().collect::<Vec<_>>(), vec![1.0, 3.0, 4.0]);
        assert_eq!(w.push(f64::NAN), None);
        assert_eq!(w.len(), 3);
    }

    #[test]
    fn statistics_of_small_window() {
        let mut w = SortedWindow::new(10);
        for x in [1.0, 2.0, 3.0, 4.0, 100.0] {
            w.push(x);
        }
        assert!((w.median() - 3.0).abs() < 1e-12);
        assert!((w.mad() - 1.0).abs() < 1e-12);
        assert!((w.iqr() - 2.0).abs() < 1e-12);
        assert!(SortedWindow::new(1).mad().is_nan());
    }

    #[test]
    fn standard_deviation() {
        let mut w = SortedWindow::new(4);
        for x in [2.0, 4.0, 4.0, 6.0] {
            w.push(x);
        }
        assert!((w.std_dev() - (8.0f64 / 3.0).sqrt()).abs() < 1e-12);
        assert!(SortedWindow::new(2).std_dev().is_nan());
    }

    #[test]
    fn handles_duplicates_and_signed_zero() {
        let mut w = SortedWindow::new(4);
        for x in [0.0, -0.0, 0.0, -0.0, 0.0, 2.0] {
            w.push(x);
        }
        assert_eq!(w.len(), 4);
        assert!(w.median().abs() < 1e-12);
        assert!(w.mad().abs() < 1e-12);
    }

    #[test]
    fn rejects_crafted_deserialised_windows() {
        let bad_head: SortedWindow =
            serde_json::from_str(r#"{"capacity":4,"order":[1.0],"head":5,"sorted":[1.0],"zero_len":0}"#).unwrap();
        assert!(!bad_head.is_valid());
        let bad_zero: SortedWindow =
            serde_json::from_str(r#"{"capacity":4,"order":[0.0],"head":0,"sorted":[0.0],"zero_len":2}"#).unwrap();
        assert!(!bad_zero.is_valid());
        let huge_zero: SortedWindow =
            serde_json::from_str(r#"{"capacity":4,"order":[],"head":0,"sorted":[],"zero_len":1000}"#).unwrap();
        assert!(!huge_zero.is_valid());
        let unsorted: SortedWindow =
            serde_json::from_str(r#"{"capacity":4,"order":[2.0,1.0],"head":0,"sorted":[2.0,1.0],"zero_len":0}"#)
                .unwrap();
        assert!(!unsorted.is_valid());
    }

    proptest! {
        #[test]
        fn matches_batch_statistics(
            xs in prop::collection::vec(prop_oneof![-50.0f64..50.0, Just(0.0), Just(1.0)], 1..400),
            cap in 1usize..64,
        ) {
            let mut w = SortedWindow::new(cap);
            for (i, &x) in xs.iter().enumerate() {
                w.push(x);
                let start = (i + 1).saturating_sub(cap);
                let tail = &xs[start..=i];
                let want_med = robust::median(tail);
                let want_mad = robust::mad(tail);
                let want_iqr = robust::iqr(tail);
                prop_assert!((w.median() - want_med).abs() < 1e-9);
                prop_assert!((w.mad() - want_mad).abs() < 1e-9, "mad {} vs {}", w.mad(), want_mad);
                prop_assert!((w.iqr() - want_iqr).abs() < 1e-9);
            }
        }
    }
}
