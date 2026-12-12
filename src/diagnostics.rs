// Allowlist-based protocol diagnostics adapted from ZapFast (MIT License).

use std::borrow::Cow;

pub fn protocol_summary(message: &str) -> Cow<'static, str> {
    if message.contains("signature-mismatch") {
        "pairing signature verification failed".into()
    } else if message.contains("rate-overlimit") {
        "WhatsApp rate limit reached".into()
    } else if let Some(summary) = connect_summary(&message.to_ascii_lowercase()) {
        summary
    } else if let Some(summary) = app_state_summary(message) {
        summary
    } else if let Some(summary) = receive_summary(message) {
        summary
    } else {
        "protocol diagnostic (private details omitted)".into()
    }
}

fn connect_summary(lower: &str) -> Option<Cow<'static, str>> {
    if lower.contains("logged out") || lower.contains("401") || lower.contains("unauthorized") {
        Some("session unauthorized or logged out".into())
    } else if lower.contains("stream replaced") || lower.contains("conflict") {
        Some("session replaced by another connection".into())
    } else if lower.contains("timed out") || lower.contains("timeout") {
        Some("connection timed out".into())
    } else if lower.contains("dns") || lower.contains("resolve") {
        Some("network name resolution failed".into())
    } else if lower.contains("connection refused") || lower.contains("unreachable") {
        Some("network connection unreachable".into())
    } else if lower.contains("tls") || lower.contains("handshake") || lower.contains("certificate") {
        Some("secure transport handshake failed".into())
    } else {
        None
    }
}

fn app_state_summary(message: &str) -> Option<Cow<'static, str>> {
    for (wire, kind) in [
        ("regular_low", "RegularLow"),
        ("regular_high", "RegularHigh"),
        ("regular", "Regular"),
        ("critical_block", "CriticalBlock"),
        ("critical_unblock_low", "CriticalUnblockLow"),
    ] {
        let snapshot = message.starts_with(&format!("Snapshot {wire} v"));
        let stage = if snapshot && message.contains(" MAC mismatch over ") {
            "snapshot MAC mismatch"
        } else if snapshot
            && message.contains(" carries no MAC; refusing it rather than accepting unverified records")
        {
            "snapshot MAC missing"
        } else if snapshot
            && message
                .contains(" carries no key id; refusing it rather than accepting unverified records")
        {
            "snapshot key id missing"
        } else if message.starts_with(&format!("Asking the primary device to send back {kind}:")) {
            "recovery request attempted"
        } else if message.starts_with(&format!("Could not ask the primary to rebuild {kind}:")) {
            "recovery request failed"
        } else if message.starts_with(&format!(
            "Recovered the {wire} collection from the primary device:"
        )) {
            "recovery reply applied by library"
        } else if message.starts_with(&format!(
            "Failed to apply the snapshot recovery for {wire}:"
        )) {
            "recovery apply failed"
        } else {
            continue;
        };
        return Some(format!("app-state {wire} {stage}").into());
    }
    None
}

fn receive_summary(message: &str) -> Option<Cow<'static, str>> {
    if let Some(rest) = message.strip_prefix("Transport disconnected: ") {
        let kind = if rest.starts_with("server close frame") {
            "server close frame"
        } else if rest.starts_with("stream ended") {
            "stream ended"
        } else if rest.starts_with("read error") {
            "read error"
        } else {
            "unknown"
        };
        return Some(format!("transport disconnected ({kind}); reconnecting").into());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::protocol_summary;

    #[test]
    fn redacts_jids_phones_keys_and_payloads() {
        let leaked = "failed for 5511999887766@s.whatsapp.net body='secret message' key=deadbeef";
        let summary = protocol_summary(leaked);
        assert!(!summary.contains("5511999887766"));
        assert!(!summary.contains("secret message"));
        assert!(!summary.contains("deadbeef"));
    }

    #[test]
    fn preserves_allowlisted_categories_without_payload() {
        assert_eq!(
            protocol_summary("Transport disconnected: stream ended: 123456@s.whatsapp.net"),
            "transport disconnected (stream ended); reconnecting"
        );
        assert_eq!(
            protocol_summary("Snapshot critical_block v4 MAC mismatch over +5511999999999"),
            "app-state critical_block snapshot MAC mismatch"
        );
    }
}
