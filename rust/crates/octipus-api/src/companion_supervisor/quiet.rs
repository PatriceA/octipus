//! Quiet hours in the owner's timezone (`companionQuietHours`,
//! `feedback.ts`). The hour arithmetic is [`crate::cron::heartbeat::within_quiet_hours`].

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgPool;

/// The owner's Companion options that decide when to speak (`companionSettingsSchema` defaults).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Quiet {
    pub start: i64,
    pub end: i64,
    pub timezone: String,
}

impl Quiet {
    pub(crate) fn of(options: &Value) -> Self {
        let hour = |k, d| options.get(k).and_then(Value::as_i64).unwrap_or(d);
        Self {
            start: hour("quietHoursStart", 22),
            end: hour("quietHoursEnd", 7),
            timezone: options
                .get("timezone")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .unwrap_or("UTC")
                .to_owned(),
        }
    }

    /// `companionQuietHours`: is `now` inside the owner's quiet hours?
    pub(crate) async fn active(&self, db: &PgPool, now: DateTime<Utc>) -> bool {
        crate::cron::heartbeat::within_quiet_hours(
            self.start,
            self.end,
            hour_in(db, &self.timezone, now).await,
        )
    }
}

/// `ownerHour(timezone)(at)`: 0–23 in `timezone`.
// ponytail: an unknown zone reads as UTC (Node's Intl would throw); settings validate the name on save.
async fn hour_in(db: &PgPool, timezone: &str, at: DateTime<Utc>) -> i64 {
    sqlx::query_scalar::<_, i32>("SELECT extract(hour FROM ($1::timestamptz AT TIME ZONE $2))::int")
        .bind(at.to_rfc3339())
        .bind(timezone)
        .fetch_one(db)
        .await
        .map_or_else(|_| i64::from(chrono::Timelike::hour(&at)), i64::from)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::Quiet;

    #[test]
    fn options_default_like_the_schema() {
        let q = Quiet::of(&json!({}));
        assert_eq!((q.start, q.end, q.timezone.as_str()), (22, 7, "UTC"));
        let q = Quiet::of(
            &json!({"quietHoursStart": 1, "quietHoursEnd": 2, "timezone": "Europe/Berlin"}),
        );
        assert_eq!(
            (q.start, q.end, q.timezone.as_str()),
            (1, 2, "Europe/Berlin")
        );
    }
}
