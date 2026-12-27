// Bounded in-memory queue for receipts arriving before their message, adapted from ZapFast (MIT License).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

const MAX_AGE: Duration = Duration::from_secs(60 * 60);
const MAX_WAITING: usize = 512;

struct WaitingReceipt {
    chat: String,
    id: String,
    delivered: bool,
    read: bool,
    queued: Instant,
}

struct WaitingHdUpgrade {
    chat: String,
    parent_id: String,
    raw_proto: Vec<u8>,
    caption: Option<String>,
    queued: Instant,
}

#[derive(Default)]
pub struct EarlyEvents {
    receipts: VecDeque<WaitingReceipt>,
    hd_upgrades: VecDeque<WaitingHdUpgrade>,
}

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

    pub fn wait_hd_upgrade(
        &mut self,
        chat: &str,
        parent_id: &str,
        raw_proto: Vec<u8>,
        caption: Option<String>,
    ) {
        let now = Instant::now();
        self.prune(now);
        if let Some(entry) = self
            .hd_upgrades
            .iter_mut()
            .find(|u| u.chat == chat && u.parent_id == parent_id)
        {
            entry.raw_proto = raw_proto;
            if caption.is_some() {
                entry.caption = caption;
            }
            entry.queued = now;
            return;
        }
        if self.hd_upgrades.len() >= MAX_WAITING {
            self.hd_upgrades.pop_front();
        }
        self.hd_upgrades.push_back(WaitingHdUpgrade {
            chat: chat.to_owned(),
            parent_id: parent_id.to_owned(),
            raw_proto,
            caption,
            queued: now,
        });
    }

    pub fn take_hd_upgrade(
        &mut self,
        chat: &str,
        parent_id: &str,
    ) -> Option<(Vec<u8>, Option<String>)> {
        let pos = self
            .hd_upgrades
            .iter()
            .position(|u| u.chat == chat && u.parent_id == parent_id)?;
        let item = self.hd_upgrades.remove(pos)?;
        Some((item.raw_proto, item.caption))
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
        for item in &mut self.hd_upgrades {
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
        while let Some(front) = self.hd_upgrades.front() {
            if now.saturating_duration_since(front.queued) > MAX_AGE {
                self.hd_upgrades.pop_front();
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

    #[test]
    fn buffers_rekeys_and_takes_early_hd_upgrades() {
        let mut events = EarlyEvents::default();
        events.wait_hd_upgrade(
            "123@lid",
            "parent_1",
            vec![1, 2, 3],
            Some("caption".to_string()),
        );
        events.rekey("123@lid", "5511@s.whatsapp.net");
        assert_eq!(
            events.take_hd_upgrade("5511@s.whatsapp.net", "parent_1"),
            Some((vec![1, 2, 3], Some("caption".to_string())))
        );
        assert_eq!(
            events.take_hd_upgrade("5511@s.whatsapp.net", "parent_1"),
            None
        );
    }
}
