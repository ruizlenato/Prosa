// Bounded in-memory queue for receipts arriving before their message, adapted from ZapFast (MIT License).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[allow(dead_code)]
const MAX_AGE: Duration = Duration::from_secs(60 * 60);
#[allow(dead_code)]
const MAX_WAITING: usize = 512;

#[allow(dead_code)]
struct WaitingReceipt {
    chat: String,
    id: String,
    delivered: bool,
    read: bool,
    queued: Instant,
}

#[derive(Default)]
pub struct EarlyEvents {
    receipts: VecDeque<WaitingReceipt>,
}

#[allow(dead_code)]
impl EarlyEvents {
    pub fn wait_receipt(&mut self, chat: &str, id: &str, delivered: bool, read: bool) {
        let now = Instant::now();
        self.prune(now);
        if let Some(entry) = self
            .receipts
            .iter_mut()
            .find(|r| r.chat == chat && r.id == id)
        {
            entry.delivered |= delivered;
            entry.read |= read;
            return;
        }
        if self.receipts.len() >= MAX_WAITING {
            self.receipts.pop_front();
        }
        self.receipts.push_back(WaitingReceipt {
            chat: chat.to_owned(),
            id: id.to_owned(),
            delivered,
            read,
            queued: now,
        });
    }

    pub fn take_receipt(&mut self, chat: &str, id: &str) -> Option<(bool, bool)> {
        let mut found: Option<(bool, bool)> = None;
        self.receipts.retain(|r| {
            if r.chat == chat && r.id == id {
                let prev = found.unwrap_or((false, false));
                found = Some((prev.0 || r.delivered, prev.1 || r.read));
                false
            } else {
                true
            }
        });
        found
    }

    pub fn rekey(&mut self, from: &str, to: &str) {
        if from == to {
            return;
        }
        for item in &mut self.receipts {
            if item.chat == from {
                item.chat = to.to_owned();
            }
        }
    }

    fn prune(&mut self, now: Instant) {
        while let Some(front) = self.receipts.front() {
            if now.saturating_duration_since(front.queued) > MAX_AGE {
                self.receipts.pop_front();
            } else {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_and_takes_early_receipts() {
        let mut events = EarlyEvents::default();
        events.wait_receipt("chat1", "msg1", true, false);
        events.wait_receipt("chat1", "msg1", false, true);
        assert_eq!(events.take_receipt("chat1", "msg1"), Some((true, true)));
        assert_eq!(events.take_receipt("chat1", "msg1"), None);
    }

    #[test]
    fn rekeys_and_enforces_cap() {
        let mut events = EarlyEvents::default();
        events.wait_receipt("123@lid", "m1", true, false);
        events.rekey("123@lid", "5511@s.whatsapp.net");
        assert_eq!(
            events.take_receipt("5511@s.whatsapp.net", "m1"),
            Some((true, false))
        );

        for i in 0..(MAX_WAITING + 10) {
            events.wait_receipt("chat", &format!("id-{i}"), true, false);
        }
        assert_eq!(events.take_receipt("chat", "id-0"), None);
        assert_eq!(
            events.take_receipt("chat", &format!("id-{}", MAX_WAITING + 9)),
            Some((true, false))
        );
    }
}
