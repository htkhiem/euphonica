/* time_provider.rs
 *
 * Copyright 2026 htkhiem2000
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU General Public License as published by
 * the Free Software Foundation, either version 3 of the License, or
 * (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * GNU General Public License for more details.
 *
 * You should have received a copy of the GNU General Public License
 * along with this program.  If not, see <https://www.gnu.org/licenses/>.
 *
 * SPDX-License-Identifier: GPL-3.0-or-later
 */

// Server-time synchronization code, ported from snapcast-client's `TimeProvider` (also GPL3).
// It receives client-to-server and server-to-client latency pairs from the echoed
// `Time` messages, estimates base diff via a simple median window, and exposes it as
// `diff_to_server_usec()` which is added to the local clock (`now_usec()`) to
// obtain server time. The `(c2s − s2c) / 2` formula cancels symmetric network latency.
// This is a much simpler algorithm than whatever that crate used.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use snapcast_proto::Timeval;

struct MedianWindow {
    samples: VecDeque<i64>,
    capacity: usize,
}

impl MedianWindow {
    fn new(capacity: usize) -> Self {
        Self {
            samples: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    fn add(&mut self, value: i64) {
        if self.samples.len() >= self.capacity {
            self.samples.pop_front();
        }
        self.samples.push_back(value);
    }

    fn median(&self) -> i64 {
        if self.samples.is_empty() {
            return 0;
        }
        let mut copied: Vec<i64> = self.samples.iter().copied().collect();
        let mid_idx = copied.len() / 2;
        let (_, mid, _) = copied.select_nth_unstable(mid_idx);
        *mid
    }

    fn clear(&mut self) {
        self.samples.clear();
    }

    fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }
}

pub struct TimeProvider {
    diff_window: MedianWindow,
    diff_to_server_usec: AtomicI64,
    last_sync: Option<Instant>,
}

impl Default for TimeProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl TimeProvider {
    pub fn new() -> Self {
        Self {
            diff_window: MedianWindow::new(192),
            diff_to_server_usec: AtomicI64::new(0),
            last_sync: None,
        }
    }

    /// Calculate base diff from a c2s/s2c latency pair, add to window & update estimated base diff.
    pub fn calculate_diff(&mut self, c2s: &Timeval, s2c: &Timeval) {
        let diff_ms = (f64::from(c2s.sec) / 2.0 - f64::from(s2c.sec) / 2.0) * 1000.0
            + (f64::from(c2s.usec) / 2.0 - f64::from(s2c.usec) / 2.0) / 1000.0;
        let now = Instant::now();
        if let Some(last) = self.last_sync
            && now.duration_since(last) > Duration::from_secs(60)
            && !self.diff_window.is_empty()
        {
            self.diff_to_server_usec
                .store((diff_ms * 1000.0) as i64, Ordering::Relaxed);
            self.diff_window.clear();
        }
        self.last_sync = Some(now);
        self.diff_window.add((diff_ms * 1000.0) as i64);
        let median = self.diff_window.median();
        self.diff_to_server_usec.store(median, Ordering::Relaxed);
    }

    /// Get the current diff to server in microseconds.
    pub fn diff_to_server_usec(&self) -> i64 {
        self.diff_to_server_usec.load(Ordering::Relaxed)
    }
}
