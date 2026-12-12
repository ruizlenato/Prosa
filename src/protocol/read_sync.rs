// Serialized read-state sync with exponential backoff adapted from ZapFast (MIT License).

use std::time::{Duration, Instant};

#[derive(Default)]
pub struct ReadSync {
    in_flight: Option<(String, i64, bool)>,
    retry_at: Option<Instant>,
    failures: u32,
}

impl ReadSync {
    pub fn ready(&self, now: Instant) -> bool {
        self.in_flight.is_none() && self.retry_at.is_none_or(|retry| now >= retry)
    }

    pub fn start(&mut self, chat: &str, through: i64, now: Instant) -> bool {
        self.begin(chat, through, true, now)
    }

    pub fn finish(&mut self, chat: &str, through: i64, success: bool, now: Instant) -> bool {
        self.end(chat, through, true, success, now)
    }

    fn begin(&mut self, chat: &str, position: i64, read: bool, now: Instant) -> bool {
        if !self.ready(now) {
            return false;
        }
        self.in_flight = Some((chat.to_owned(), position, read));
        true
    }

    fn end(&mut self, chat: &str, position: i64, read: bool, success: bool, now: Instant) -> bool {
        if !self
            .in_flight
            .as_ref()
            .is_some_and(|(active, at, kind)| active == chat && *at == position && *kind == read)
        {
            return false;
        }
        self.in_flight = None;
        if success {
            self.failures = 0;
            self.retry_at = None;
        } else {
            self.failures = self.failures.saturating_add(1);
            let seconds = (30 * (1_u64 << (self.failures - 1).min(5))).min(15 * 60);
            self.retry_at = Some(now + Duration::from_secs(seconds));
            tracing::warn!("read-state sync paused; retrying in {seconds} seconds");
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_single_flight_and_capped_backoff() {
        let mut sync = ReadSync::default();
        let mut now = Instant::now();
        for delay in [30, 60, 120, 240, 480, 900, 900] {
            assert!(sync.start("c1", 100, now));
            assert!(!sync.start("c2", 200, now + Duration::from_secs(3600)));
            assert!(sync.finish("c1", 100, false, now));
            let deadline = now + Duration::from_secs(delay);
            assert!(!sync.ready(deadline - Duration::from_nanos(1)));
            assert!(sync.ready(deadline));
            now = deadline;
        }
        assert!(sync.start("c2", 200, now));
        assert!(sync.finish("c2", 200, true, now));
        assert!(sync.ready(now));
    }
}
