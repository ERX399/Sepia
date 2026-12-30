use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use subtle::ConstantTimeEq;

const DEFAULT_SESSION_TTL_SECS: i64 = 86_400;
const MIN_TTL_SECS: i64 = 60;
const MAX_TTL_SECS: i64 = 604_800;
const INVALID_TTL: &str = "session_invalid_ttl";

fn parse_ttl(value: Option<&Value>) -> Result<TimeDelta, &'static str> {
    let seconds = match value {
        None => DEFAULT_SESSION_TTL_SECS,
        Some(value) => value.as_i64().ok_or(INVALID_TTL)?,
    };
    if !(MIN_TTL_SECS..=MAX_TTL_SECS).contains(&seconds) {
        return Err(INVALID_TTL);
    }
    Ok(TimeDelta::seconds(seconds))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SessionLeaseV1 {
    version: u8,
    issued_at: DateTime<Utc>,
    pub(super) expires_at: DateTime<Utc>,
    digest: String,
}

impl SessionLeaseV1 {
    pub(super) fn issue(
        now: DateTime<Utc>,
        ttl: Option<&Value>,
        token: &str,
    ) -> Result<Self, &'static str> {
        let expires_at = now.checked_add_signed(parse_ttl(ttl)?).ok_or(INVALID_TTL)?;
        Ok(Self {
            version: 1,
            issued_at: now,
            expires_at,
            digest: crate::crypto::token_hash(token),
        })
    }

    pub(super) fn decode(saved: &str) -> Option<Self> {
        // A legacy digest has no trustworthy issuance time. Never renew it on read.
        let lease: Self = serde_json::from_str(saved).ok()?;
        let ttl = lease.expires_at - lease.issued_at;
        if lease.version != 1
            || !super::is_hex(&lease.digest, 64)
            || !(TimeDelta::seconds(MIN_TTL_SECS)..=TimeDelta::seconds(MAX_TTL_SECS)).contains(&ttl)
            || ttl.subsec_nanos() != 0
        {
            return None;
        }
        Some(lease)
    }

    pub(super) fn is_current(&self, now: DateTime<Utc>) -> bool {
        self.issued_at <= now && now < self.expires_at
    }

    pub(super) fn matches(&self, token: &str) -> bool {
        self.digest
            .as_bytes()
            .ct_eq(crate::crypto::token_hash(token).as_bytes())
            .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ttl_requires_bounded_integer_seconds() {
        assert_eq!(parse_ttl(None).unwrap(), TimeDelta::days(1));
        for seconds in [60, 604_800] {
            assert_eq!(
                parse_ttl(Some(&json!(seconds))).unwrap(),
                TimeDelta::seconds(seconds)
            );
        }
        for value in [
            json!(null),
            json!(false),
            json!(-1),
            json!(0),
            json!(59),
            json!(60.0),
            json!("60"),
            json!(604_801),
            json!(u64::MAX),
        ] {
            assert_eq!(parse_ttl(Some(&value)), Err(INVALID_TTL));
        }
    }

    #[test]
    fn lease_has_an_absolute_half_open_window_and_fails_closed_on_invalid_records() {
        let input = uuid::Uuid::new_v4().to_string();
        let now = DateTime::UNIX_EPOCH;
        assert!(SessionLeaseV1::issue(DateTime::<Utc>::MAX_UTC, None, &input).is_err());
        let mut lease = SessionLeaseV1::issue(now, None, &input).unwrap();
        let decode =
            |lease: &SessionLeaseV1| SessionLeaseV1::decode(&serde_json::to_string(lease).unwrap());
        let saved = decode(&lease).unwrap();
        assert!(saved.matches(&input));
        assert!(!saved.is_current(now - TimeDelta::seconds(1)));
        assert!(saved.is_current(now));
        assert!(saved.is_current(now + TimeDelta::seconds(86_399)));
        assert!(!saved.is_current(now + TimeDelta::days(1)));
        assert!(SessionLeaseV1::decode(&lease.digest).is_none());
        assert!(SessionLeaseV1::decode("{}").is_none());
        lease.version += 1;
        assert!(decode(&lease).is_none());
        lease.version = 1;
        for seconds in [-1, 0, 59, 604_801] {
            lease.expires_at = now + TimeDelta::seconds(seconds);
            assert!(decode(&lease).is_none());
        }
    }
}
