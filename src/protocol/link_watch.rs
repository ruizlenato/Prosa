// Connection health watchdog adapted from ZapFast (MIT License).

use std::time::{Duration, Instant, SystemTime};

pub const SLEEP_GAP: Duration = Duration::from_secs(30);
pub const SILENCE_LIMIT: Duration = Duration::from_secs(120);
pub const CHECK_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Healthy,
    Slept(Duration),
    Silent(Duration),
    SocketLost,
}

pub struct LinkWatch {
    clock_check: bool,
    last_tick: Option<(Instant, SystemTime)>,
    frames: Option<(u64, Instant)>,
}

impl Default for LinkWatch {
    fn default() -> Self {
        Self {
            clock_check: !cfg!(any(target_os = "linux", target_os = "windows")),
            last_tick: None,
            frames: None,
        }
    }
}

impl LinkWatch {
    pub fn check(
        &mut self,
        now: Instant,
        wall: SystemTime,
        frames_received: Option<u64>,
        socket_connected: bool,
    ) -> Verdict {
        let slept = self
            .last_tick
            .replace((now, wall))
            .and_then(|(then, then_wall)| {
                let awake = now.saturating_duration_since(then);
                let passed = wall.duration_since(then_wall).unwrap_or_default();
                passed.checked_sub(awake).filter(|gap| *gap >= SLEEP_GAP)
            })
            .filter(|_| self.clock_check);

        let Some(frames) = frames_received else {
            self.frames = None;
            return Verdict::Healthy;
        };
        if !socket_connected {
            self.frames = Some((frames, now));
            return Verdict::SocketLost;
        }
        if let Some(gap) = slept {
            self.frames = Some((frames, now));
            return Verdict::Slept(gap);
        }
        match self.frames {
            Some((seen, since)) if seen == frames => {
                let quiet = now.saturating_duration_since(since);
                if quiet >= SILENCE_LIMIT {
                    self.frames = Some((frames, now));
                    return Verdict::Silent(quiet);
                }
            }
            _ => self.frames = Some((frames, now)),
        }
        Verdict::Healthy
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_socket_loss_and_silence() {
        let mut watch = LinkWatch::default();
        let start = Instant::now();
        let wall = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);

        assert_eq!(watch.check(start, wall, Some(10), false), Verdict::SocketLost);
        assert_eq!(watch.check(start, wall, Some(10), true), Verdict::Healthy);

        let after_limit = start + SILENCE_LIMIT;
        let wall_after = wall + SILENCE_LIMIT;
        assert_eq!(
            watch.check(after_limit, wall_after, Some(10), true),
            Verdict::Silent(SILENCE_LIMIT)
        );
    }

    #[test]
    fn detects_sleep_when_clock_check_enabled() {
        let mut watch = LinkWatch {
            clock_check: true,
            ..LinkWatch::default()
        };
        let t0 = Instant::now();
        let w0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        assert_eq!(watch.check(t0, w0, Some(1), true), Verdict::Healthy);

        let t1 = t0 + CHECK_INTERVAL;
        let w1 = w0 + CHECK_INTERVAL + SLEEP_GAP;
        assert_eq!(watch.check(t1, w1, Some(1), true), Verdict::Slept(SLEEP_GAP));
    }
}
