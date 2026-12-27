//! Public 1.8.21 rollout contract. Legacy requirements are informational:
//! this Native build is not one of the four legacy update channels.
use serde::Deserialize;
use std::{collections::BTreeMap, io::Read, time::Duration};

#[derive(Deserialize)]
pub struct Announcement {
    pub id: String,
    pub title: String,
    pub text: String,
}

#[derive(Deserialize)]
pub struct Policy {
    schema: u32,
    required: BTreeMap<String, String>,
    pub announcement: Option<Announcement>,
}

pub(crate) fn stable(version: &str) -> Option<[u64; 3]> {
    let mut parts = version.split('.');
    let mut result = [0; 3];
    for number in &mut result {
        let part = parts.next()?;
        if part.len() > 1 && part.starts_with('0') || !part.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        *number = part.parse().ok()?;
        if *number > 9_007_199_254_740_991 {
            return None;
        }
    }
    parts.next().is_none().then_some(result)
}

impl Policy {
    pub fn legacy_update(&self, channel: &str, installed: &str) -> Option<&str> {
        let target = self.required.get(channel)?;
        (stable(installed)? < stable(target)?).then_some(target.as_str())
    }

    fn parse(bytes: &[u8]) -> Option<Self> {
        let policy: Self = serde_json::from_slice(bytes).ok()?;
        if policy.schema != 1 {
            return None;
        }
        for (channel, target) in &policy.required {
            if !matches!(
                channel.as_str(),
                "electron" | "android" | "android-legacy" | "ios"
            ) || stable(target)?[0] < 2
            {
                return None;
            }
        }
        if let Some(a) = &policy.announcement {
            if !(1..=80).contains(&a.id.len())
                || !a
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                || a.title.encode_utf16().count() > 100
                || a.text.encode_utf16().count() > 500
            {
                return None;
            }
        }
        Some(policy)
    }
}

pub fn fetch() -> Option<Policy> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(8))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?;
    let response = client
        .get(format!("{}/v1/client-policy", crate::account::LEGACY_API))
        .send()
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut bytes = Vec::new();
    response.take(16385).read_to_end(&mut bytes).ok()?;
    if bytes.len() > 16384 {
        return None;
    }
    Policy::parse(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_explicit_legacy_channels_have_a_stable_upgrade_target() {
        let p = Policy::parse(br#"{"schema":1,"required":{"electron":"2.0.0"}}"#).unwrap();
        assert_eq!(p.legacy_update("electron", "1.8.21"), Some("2.0.0"));
        assert_eq!(p.legacy_update("electron", "2.0.0"), None);
        assert_eq!(p.legacy_update("native", "0.0.0"), None);
        assert_eq!(p.legacy_update("android-legacy", "1.8.21"), None);
        for v in [
            "1.9.9",
            "2.00.0",
            "2.0.0-beta",
            "2.0.0.1",
            "2.0.+1",
            "9007199254740992.0.0",
        ] {
            let raw = serde_json::json!({"schema":1, "required":{"ios":v}});
            assert!(Policy::parse(raw.to_string().as_bytes()).is_none());
        }
    }

    #[test]
    fn malformed_policy_or_oversized_announcement_is_ignored() {
        for raw in [
            r#"{"schema":2,"required":{}}"#,
            r#"{"schema":1,"required":[]}"#,
            r#"{"schema":1,"required":{"native":"2.0.0"}}"#,
        ] {
            assert!(Policy::parse(raw.as_bytes()).is_none());
        }
        let parse = |id: &str, text: String| {
            let raw = serde_json::json!({"schema":1,"required":{},
                "announcement":{"id":id,"title":"Oryva","text":text}});
            Policy::parse(raw.to_string().as_bytes())
        };
        assert!(parse("../outside", "note".into()).is_none());
        assert!(parse("update-1", "🎵".repeat(251)).is_none());
        assert!(parse("update-1", "🎵".repeat(250)).is_some());
    }
}
