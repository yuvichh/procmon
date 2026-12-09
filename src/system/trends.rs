//! CPU time over a rolling minute, keyed by process lifetime.
use crate::units::Pid;
use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};

#[derive(Default)]
pub struct Trends(HashMap<Pid, Trend>);
struct Trend {
    start: u64,
    readings: VecDeque<(Instant, u64)>,
}

impl Trends {
    pub fn observe(
        &mut self,
        pid: Pid,
        start: u64,
        cpu_ms: u64,
        now: Instant,
    ) -> Option<(Duration, f64)> {
        let t = self.0.entry(pid).or_insert_with(|| Trend {
            start,
            readings: VecDeque::new(),
        });
        if t.start != start {
            t.readings.clear();
            t.start = start;
        }
        while t
            .readings
            .get(1)
            .is_some_and(|(at, _)| now.duration_since(*at).as_secs() >= 60)
        {
            t.readings.pop_front();
        }
        t.readings.push_back((now, cpu_ms));
        let &(at, prev) = t.readings.front()?;
        let elapsed = now.duration_since(at);
        if elapsed.is_zero() {
            return None;
        }
        Some((
            elapsed,
            cpu_ms.checked_sub(prev)? as f64 / (elapsed.as_secs_f64() * 10.),
        ))
    }

    pub fn finish(&mut self, now: Instant) {
        self.0
            .retain(|_, t| t.readings.back().is_some_and(|(at, _)| *at == now));
    }
}
