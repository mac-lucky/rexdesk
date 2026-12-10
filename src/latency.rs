//! Capture-to-screen latency for agent hosts. The agent stamps each frame with
//! its capture and encode times on its own uptime clock; we stamp arrival,
//! decode and the hand-off to Rex on ours, and add how long Rex took to answer
//! the frame (its Kitty OK). Pings give the offset between the two clocks: the
//! sample with the shortest round trip in the last few seconds, with half of
//! that round trip taken as the way there. Pings share the TCP tunnel with the
//! frames, so the shortest sample is the least queued one; the offset is good
//! to within half its round trip, which the log reports next to the numbers.

use std::collections::VecDeque;
use std::time::Instant;

/// Nanoseconds since the session started, on this Mac.
#[derive(Clone, Copy)]
pub struct Clock(Instant);

impl Clock {
    pub fn start() -> Clock {
        Clock(Instant::now())
    }

    pub fn now(&self) -> u64 {
        self.0.elapsed().as_nanos() as u64
    }
}

/// Recent pings: when each came back, its round trip and the clock offset
/// (agent minus ours) it implies.
#[derive(Default)]
pub struct Offset {
    samples: VecDeque<(u64, u64, i64)>,
}

impl Offset {
    const KEEP_NS: u64 = 10_000_000_000;

    /// A ping we sent at `sent`, stamped `agent` by the agent, back at `now`.
    pub fn add(&mut self, sent: u64, agent: u64, now: u64) {
        let rtt = now.saturating_sub(sent);
        self.samples.push_back((now, rtt, agent as i64 - (sent + rtt / 2) as i64));
        while self.samples.front().is_some_and(|s| now.saturating_sub(s.0) > Self::KEEP_NS) {
            self.samples.pop_front();
        }
    }

    /// (offset, round trip) of the least queued recent ping.
    pub fn best(&self) -> Option<(i64, u64)> {
        self.samples.iter().min_by_key(|s| s.1).map(|s| (s.2, s.1))
    }
}

/// One frame's times: the agent's (captured, encoded) and ours (arrived, decoded).
#[derive(Clone, Copy, Debug, Default)]
pub struct Stamp {
    pub captured: u64,
    pub encoded: u64,
    pub arrived: u64,
    pub decoded: u64,
}

/// Milliseconds per stage of one shown frame; `total` is capture to Rex's OK.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    pub total: f64,
    pub encode: f64,
    pub network: f64,
    pub decode: f64,
    pub wait: f64,
    pub rex: f64,
}

impl Stamp {
    /// The frame was handed to Rex at `shown` (ours) and Rex answers frames
    /// after `rex_ms`; `offset` is agent minus ours. None when the numbers
    /// cannot be right (an offset from before the agent restarted).
    pub fn sample(&self, shown: u64, offset: i64, rex_ms: f64) -> Option<Sample> {
        let ms = |ns: i64| ns as f64 / 1e6;
        let ours = |agent: u64| agent as i64 - offset;
        let s = Sample {
            total: ms(shown as i64 - ours(self.captured)) + rex_ms,
            encode: ms(self.encoded as i64 - self.captured as i64),
            network: ms(self.arrived as i64 - ours(self.encoded)),
            decode: ms(self.decoded as i64 - self.arrived as i64),
            wait: ms(shown as i64 - self.decoded as i64),
            rex: rex_ms,
        };
        (s.total > 0.0 && s.total < 10_000.0 && s.encode >= 0.0).then_some(s)
    }
}

/// Samples over a stretch of time.
#[derive(Default)]
pub struct Window {
    samples: Vec<Sample>,
}

/// A stage of a sample, by name.
type Stage = (&'static str, fn(&Sample) -> f64);

fn percentile(v: &mut [f64], p: f64) -> f64 {
    v.sort_by(f64::total_cmp);
    v[((v.len() - 1) as f64 * p).round() as usize]
}

impl Window {
    pub fn push(&mut self, s: Sample) {
        self.samples.push(s);
    }

    pub fn clear(&mut self) {
        self.samples.clear();
    }

    fn stage(&self, f: impl Fn(&Sample) -> f64, p: f64) -> f64 {
        let mut v: Vec<f64> = self.samples.iter().map(f).collect();
        percentile(&mut v, p)
    }

    pub fn median_total(&self) -> Option<f64> {
        (!self.samples.is_empty()).then(|| self.stage(|s| s.total, 0.5))
    }

    /// p50/p95 per stage, for the log.
    pub fn report(&self) -> Option<String> {
        if self.samples.is_empty() {
            return None;
        }
        let stages: [Stage; 6] = [
            ("total", |s| s.total),
            ("encode", |s| s.encode),
            ("network", |s| s.network),
            ("decode", |s| s.decode),
            ("wait", |s| s.wait),
            ("rex", |s| s.rex),
        ];
        let parts: Vec<String> = stages.iter().map(|(n, f)| format!("{n} {:.1}/{:.1}", self.stage(f, 0.5), self.stage(f, 0.95))).collect();
        Some(format!("latency ms p50/p95 over {} frames: {}", self.samples.len(), parts.join(" ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offset_takes_the_shortest_round_trip() {
        let mut o = Offset::default();
        // Agent clock is 1_000_000 ahead. A queued ping (rtt 40) and a clean one (rtt 10).
        o.add(100, 1_000_100 + 30, 140);
        o.add(200, 1_000_200 + 5, 210);
        assert_eq!(o.best(), Some((1_000_000, 10)));
    }

    #[test]
    fn offset_forgets_old_pings() {
        let mut o = Offset::default();
        o.add(0, 5, 10);
        o.add(20_000_000_000, 20_000_000_100, 20_000_000_200);
        assert_eq!(o.best().map(|b| b.1), Some(200));
    }

    #[test]
    fn stages_add_up() {
        let off = 1_000_000_000i64;
        let ms = 1_000_000u64;
        let st = Stamp { captured: off as u64 + 10 * ms, encoded: off as u64 + 15 * ms, arrived: 25 * ms, decoded: 28 * ms };
        let s = st.sample(40 * ms, off, 2.0).unwrap();
        assert_eq!((s.encode, s.network, s.decode, s.wait, s.rex), (5.0, 10.0, 3.0, 12.0, 2.0));
        assert_eq!(s.total, 32.0);
        assert!((s.encode + s.network + s.decode + s.wait + s.rex - s.total).abs() < 1e-9);
    }

    #[test]
    fn nonsense_is_dropped() {
        let st = Stamp { captured: 50, encoded: 60, arrived: 70, decoded: 80 };
        assert_eq!(st.sample(90, -1_000_000_000_000, 0.0), None);
    }

    #[test]
    fn window_report() {
        let mut w = Window::default();
        for t in [10.0, 20.0, 30.0] {
            w.push(Sample { total: t, encode: 1.0, network: 2.0, decode: 3.0, wait: 4.0, rex: 0.0 });
        }
        assert_eq!(w.median_total(), Some(20.0));
        assert!(w.report().unwrap().starts_with("latency ms p50/p95 over 3 frames: total 20.0/30.0 encode 1.0/1.0"));
    }
}
