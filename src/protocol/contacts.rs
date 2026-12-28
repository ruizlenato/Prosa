use std::collections::HashMap;

use whatsapp_rust::{Client, Jid};

use super::early_events::EarlyEvents;
use super::store::Store;

pub fn is_lid_jid(jid: &str) -> bool {
    jid.ends_with("@lid") || jid.ends_with("@hosted.lid")
}

pub fn is_pn_jid(jid: &str) -> bool {
    jid.ends_with("@s.whatsapp.net") || jid.ends_with("@c.us")
}

pub fn normalize_bare_jid(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some((user_part, server_part)) = trimmed.split_once('@') else {
        return trimmed.to_string();
    };
    let bare_user = user_part.split(':').next().unwrap_or(user_part);
    format!("{bare_user}@{}", server_part.to_ascii_lowercase())
}

pub fn phone_digits_from_jid(jid: &str) -> Option<String> {
    if !is_pn_jid(jid) {
        return None;
    }
    let user = jid.split('@').next().unwrap_or("");
    let bare_user = user.split(':').next().unwrap_or(user);
    let digits: String = bare_user.chars().filter(|c| c.is_ascii_digit()).collect();
    (!digits.is_empty()).then_some(digits)
}

#[derive(Default)]
pub struct LidDirectory {
    lid_to_pn: HashMap<String, String>,
}

impl LidDirectory {
    pub fn load(store: &Store) -> Self {
        Self {
            lid_to_pn: store.load_lid_mappings(),
        }
    }

    pub fn canonical_str(&self, raw: &str) -> String {
        let bare = normalize_bare_jid(raw);
        if is_lid_jid(&bare) {
            if let Some(pn) = self.lid_to_pn.get(&bare) {
                return pn.clone();
            }
        }
        bare
    }

    pub fn lid_for_pn(&self, pn: &str) -> Option<&str> {
        let bare = normalize_bare_jid(pn);
        self.lid_to_pn
            .iter()
            .find_map(|(lid, mapped_pn)| (mapped_pn == &bare).then_some(lid.as_str()))
    }

    pub fn learn_pair(
        &mut self,
        store: &Store,
        early_events: &mut EarlyEvents,
        raw_lid: &str,
        raw_pn: &str,
    ) -> Option<(String, String)> {
        let lid = normalize_bare_jid(raw_lid);
        let pn = normalize_bare_jid(raw_pn);
        if !is_lid_jid(&lid) || !is_pn_jid(&pn) {
            return None;
        }
        if self.lid_to_pn.get(&lid).is_some_and(|existing| existing == &pn) {
            return None;
        }
        if store.upsert_lid_mapping(&lid, &pn).is_err() {
            tracing::warn!("failed to persist lid mapping");
            return None;
        }
        if store.reconcile_lid_to_pn(&lid, &pn).is_err() {
            tracing::warn!("failed to reconcile lid to pn");
        }
        early_events.rekey(&lid, &pn);
        self.lid_to_pn.insert(lid.clone(), pn.clone());
        Some((lid, pn))
    }

    pub fn fast_resolve(
        &mut self,
        store: &Store,
        early_events: &mut EarlyEvents,
        jid: &Jid,
        alt: Option<&Jid>,
    ) -> Result<String, Jid> {
        let non_ad = jid.to_non_ad();
        let bare = normalize_bare_jid(&non_ad.to_string());
        if !is_lid_jid(&bare) {
            return Ok(bare);
        }
        if let Some(alt_jid) = alt {
            let alt_bare = normalize_bare_jid(&alt_jid.to_non_ad().to_string());
            if is_pn_jid(&alt_bare) {
                self.learn_pair(store, early_events, &bare, &alt_bare);
                return Ok(alt_bare);
            }
        }
        if let Some(pn) = self.lid_to_pn.get(&bare) {
            return Ok(pn.clone());
        }
        Err(non_ad)
    }
}

pub async fn lookup_lid_pn(client: &Client, lid_jid: &Jid) -> Option<(String, String)> {
    let entry = client.get_lid_pn_entry(lid_jid).await.ok().flatten()?;
    let lid = normalize_bare_jid(&lid_jid.to_non_ad().to_string());
    let pn = format!("{}@s.whatsapp.net", entry.phone_number);
    Some((lid, pn))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_and_normalizes_jids() {
        assert!(is_lid_jid("1234567890@lid"));
        assert!(is_lid_jid("1234567890@hosted.lid"));
        assert!(!is_lid_jid("5511999887766@s.whatsapp.net"));

        assert!(is_pn_jid("5511999887766@s.whatsapp.net"));
        assert!(is_pn_jid("5511999887766@c.us"));
        assert!(!is_pn_jid("1234567890@lid"));
        assert!(!is_pn_jid("120363000000000000@g.us"));

        assert_eq!(
            normalize_bare_jid(" 5511999887766:12@S.WHATSAPP.NET "),
            "5511999887766@s.whatsapp.net"
        );
        assert_eq!(normalize_bare_jid("99887766:3@lid"), "99887766@lid");
    }

    #[test]
    fn lid_never_yields_phone_digits() {
        assert_eq!(phone_digits_from_jid("12345678901234@lid"), None);
        assert_eq!(phone_digits_from_jid("12345678901234@hosted.lid"), None);
        assert_eq!(phone_digits_from_jid("120363000000000000@g.us"), None);
        assert_eq!(
            phone_digits_from_jid("5511999887766:4@s.whatsapp.net"),
            Some("5511999887766".to_string())
        );
    }
}
