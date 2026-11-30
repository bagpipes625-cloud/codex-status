use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const WEEK_MINUTES: u64 = 7 * 24 * 60;
pub const SESSION_MINUTES: u64 = 5 * 60;

pub fn is_five_hour_window(window_minutes: u64) -> bool {
    ((4 * 60)..=(6 * 60)).contains(&window_minutes)
}

pub fn is_weekly_window(window_minutes: u64) -> bool {
    ((6 * 24 * 60)..=(8 * 24 * 60)).contains(&window_minutes)
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ProviderKind {
    #[default]
    Codex,
    Gemini,
}

impl ProviderKind {
    pub fn other(self) -> Self {
        match self {
            Self::Codex => Self::Gemini,
            Self::Gemini => Self::Codex,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum QuotaKind {
    #[default]
    FiveHour,
    Weekly,
}

impl QuotaKind {
    pub fn other(self) -> Self {
        match self {
            Self::FiveHour => Self::Weekly,
            Self::Weekly => Self::FiveHour,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaAvailability {
    None,
    Single(QuotaKind),
    Both,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QuotaWindow {
    pub used_percent: f64,
    pub remaining_percent: f64,
    pub window_minutes: u64,
    pub resets_at: Option<i64>,
}

impl QuotaWindow {
    pub fn display_percent(&self) -> u8 {
        self.remaining_percent.round().clamp(0.0, 100.0) as u8
    }

    pub fn is_unused(&self, now: i64) -> bool {
        (is_five_hour_window(self.window_minutes) || is_weekly_window(self.window_minutes))
            && self.used_percent <= 0.0
            && self.remaining_percent >= 100.0
            && self.resets_at.is_none_or(|reset| reset <= now)
    }

    pub fn is_cache_valid(&self, now: i64, fetched_at: i64) -> bool {
        self.is_display_valid(now, fetched_at, false)
    }

    pub fn is_display_valid(&self, now: i64, fetched_at: i64, is_live: bool) -> bool {
        if self.is_unused(now) {
            return is_live || now.saturating_sub(fetched_at) < 15 * 60;
        }
        match self.resets_at {
            Some(reset) => reset > now,
            None => is_live || now.saturating_sub(fetched_at) < 15 * 60,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SecondaryQuotas {
    pub five_hour: Option<QuotaWindow>,
    pub weekly: Option<QuotaWindow>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AccountSummary {
    pub plan_type: Option<String>,
    #[serde(default)]
    pub credit_balance: Option<CreditBalance>,
    pub reset_credits: Option<u64>,
    pub reset_credit_expires_at: Option<i64>,
    #[serde(default)]
    pub reset_credit_details: Option<Vec<ResetCredit>>,
    #[serde(default)]
    pub claude_quotas: Option<SecondaryQuotas>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum CreditBalance {
    Amount(String),
    Unlimited,
}

pub fn parse_credit_balance(value: &Value) -> Option<CreditBalance> {
    if value.get("unlimited").and_then(Value::as_bool) == Some(true) {
        return Some(CreditBalance::Unlimited);
    }
    let raw = value.get("balance")?;
    let number;
    let text = if let Some(text) = raw.as_str() {
        text
    } else if raw.is_number() {
        number = raw.to_string();
        &number
    } else {
        return None;
    };
    if text.is_empty() || text.len() > 32 {
        return None;
    }
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    if whole.is_empty()
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || !fraction.bytes().all(|b| b.is_ascii_digit())
        || (text.contains('.') && fraction.is_empty())
    {
        return None;
    }
    let whole = whole.trim_start_matches('0');
    let whole = if whole.is_empty() { "0" } else { whole };
    let fraction = fraction.trim_end_matches('0');
    Some(CreditBalance::Amount(if fraction.is_empty() {
        whole.to_owned()
    } else {
        format!("{whole}.{fraction}")
    }))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResetCredit {
    pub id: Option<String>,
    pub expires_at: Option<i64>,
}

pub fn parse_reset_credits(value: &Value) -> Option<Vec<ResetCredit>> {
    let entries = value.pointer("/rateLimitResetCredits/credits")?.as_array()?;
    let mut seen = std::collections::HashSet::new();
    let mut credits: Vec<_> = entries
        .iter()
        .take(256)
        .filter(|entry| {
            entry
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|status| status.eq_ignore_ascii_case("available"))
        })
        .filter_map(|entry| {
            let id = entry
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty() && id.len() <= 512)
                .map(str::to_owned);
            if id.as_ref().is_some_and(|id| !seen.insert(id.clone())) {
                return None;
            }
            Some(ResetCredit {
                id,
                expires_at: entry.get("expiresAt").and_then(Value::as_i64).filter(|time| *time > 0),
            })
        })
        .collect();
    credits.sort_by_key(|credit| credit.expires_at.unwrap_or(i64::MAX));
    Some(credits)
}

#[cfg(test)]
mod reset_credit_tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn missing_empty_partial_and_sorted_credit_details() {
        assert!(parse_reset_credits(&json!({})).is_none());
        assert_eq!(
            parse_reset_credits(&json!({"rateLimitResetCredits":{"credits":[]}})),
            Some(vec![])
        );
        let parsed = parse_reset_credits(&json!({"rateLimitResetCredits":{"credits":[
            {"id":"b","status":"available","expiresAt":200},
            {"id":"a","status":"available","expiresAt":100},
            {"id":"a","status":"available","expiresAt":100},
            {"id":"spent","status":"redeemed","expiresAt":50},
            {"status":"available"}
        ]}}))
        .unwrap();
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].id.as_deref(), Some("a"));
        assert_eq!(parsed[1].id.as_deref(), Some("b"));
        assert_eq!(parsed[2].id, None);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QuotaSnapshot {
    pub weekly: Option<QuotaWindow>,
    pub session: Option<QuotaWindow>,
    pub account: AccountSummary,
    pub fetched_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DailyTokenUsage {
    pub start_date: String,
    pub tokens: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsageSnapshot {
    pub daily_buckets: Vec<DailyTokenUsage>,
}

impl QuotaSnapshot {
    pub fn is_cache_valid(&self, now: i64) -> bool {
        [self.weekly.as_ref(), self.session.as_ref()]
            .into_iter()
            .flatten()
            .any(|window| window.is_cache_valid(now, self.fetched_at))
    }

    pub fn quota_window(&self, kind: QuotaKind) -> Option<&QuotaWindow> {
        match kind {
            QuotaKind::FiveHour => self.session.as_ref(),
            QuotaKind::Weekly => self.weekly.as_ref(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshState {
    Loading,
    Live,
    Cached,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeminiHostPresence {
    Online,
    Starting,
    Offline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GeminiHeaderStatus {
    pub presence: GeminiHostPresence,
    pub last_updated_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct DisplayState {
    pub snapshot: Option<QuotaSnapshot>,
    pub refresh_state: RefreshState,
    pub error: Option<String>,
}

impl DisplayState {
    pub fn loading(snapshot: Option<QuotaSnapshot>) -> Self {
        let refresh_state =
            if snapshot.is_some() { RefreshState::Cached } else { RefreshState::Loading };
        Self { snapshot, refresh_state, error: None }
    }

    pub fn quota_window(&self, kind: QuotaKind) -> Option<&QuotaWindow> {
        let snapshot = self.snapshot.as_ref()?;
        let window = snapshot.quota_window(kind)?;
        let is_live = self.refresh_state == RefreshState::Live;
        window
            .is_display_valid(Utc::now().timestamp(), snapshot.fetched_at, is_live)
            .then_some(window)
    }

    pub fn quota_percent(&self, kind: QuotaKind) -> Option<u8> {
        self.quota_window(kind).map(QuotaWindow::display_percent)
    }

    pub fn quota_availability(&self) -> QuotaAvailability {
        match (
            self.quota_window(QuotaKind::FiveHour).is_some(),
            self.quota_window(QuotaKind::Weekly).is_some(),
        ) {
            (false, false) => QuotaAvailability::None,
            (true, false) => QuotaAvailability::Single(QuotaKind::FiveHour),
            (false, true) => QuotaAvailability::Single(QuotaKind::Weekly),
            (true, true) => QuotaAvailability::Both,
        }
    }

    pub fn resolved_quota_kind(&self, preferred: QuotaKind) -> QuotaKind {
        match self.quota_availability() {
            QuotaAvailability::Single(kind) => kind,
            QuotaAvailability::None | QuotaAvailability::Both => preferred,
        }
    }

    pub fn live(snapshot: QuotaSnapshot) -> Self {
        Self { snapshot: Some(snapshot), refresh_state: RefreshState::Live, error: None }
    }

    pub fn after_error(snapshot: Option<QuotaSnapshot>, error: String, now: i64) -> Self {
        let snapshot = snapshot.filter(|value| value.is_cache_valid(now));
        Self {
            refresh_state: if snapshot.is_some() {
                RefreshState::Cached
            } else {
                RefreshState::Unavailable
            },
            snapshot,
            error: Some(error),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("Codex did not return a rate-limit bucket")]
    MissingBucket,
    #[error("Codex returned malformed rate-limit data: {0}")]
    InvalidData(String),
}

pub fn parse_snapshot(
    account_result: &Value,
    rate_result: &Value,
    fetched_at: i64,
) -> Result<QuotaSnapshot, ParseError> {
    let bucket = select_codex_bucket(rate_result).ok_or(ParseError::MissingBucket)?;
    let mut windows = Vec::with_capacity(2);
    for field in ["primary", "secondary"] {
        if let Some(raw) = bucket.get(field).filter(|value| !value.is_null()) {
            if let Some(window) = parse_window(raw)? {
                windows.push(window);
            }
        }
    }

    let weekly_index = windows
        .iter()
        .position(|window| window.window_minutes == WEEK_MINUTES)
        .or_else(|| windows.iter().position(|window| is_weekly_window(window.window_minutes)));
    let weekly = weekly_index.map(|index| windows[index].clone());

    let session = windows
        .iter()
        .enumerate()
        .filter(|(index, _)| Some(*index) != weekly_index)
        .find(|(_, window)| window.window_minutes == SESSION_MINUTES)
        .or_else(|| {
            windows
                .iter()
                .enumerate()
                .filter(|(index, _)| Some(*index) != weekly_index)
                .find(|(_, window)| is_five_hour_window(window.window_minutes))
        })
        .map(|(_, window)| window.clone());

    let plan_type = bucket
        .get("planType")
        .and_then(Value::as_str)
        .or_else(|| account_result.pointer("/account/planType").and_then(Value::as_str))
        .map(str::to_owned);
    let reset_credits =
        rate_result.pointer("/rateLimitResetCredits/availableCount").and_then(Value::as_u64);
    let reset_credit_expires_at = rate_result
        .pointer("/rateLimitResetCredits/credits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|credit| {
            credit
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|status| status.eq_ignore_ascii_case("available"))
        })
        .filter_map(|credit| credit.get("expiresAt").and_then(Value::as_i64))
        .filter(|expires_at| *expires_at > 0)
        .min();

    Ok(QuotaSnapshot {
        weekly,
        session,
        account: AccountSummary {
            plan_type,
            credit_balance: bucket.get("credits").and_then(parse_credit_balance),
            reset_credits,
            reset_credit_expires_at,
            reset_credit_details: parse_reset_credits(rate_result),
            claude_quotas: None,
        },
        fetched_at,
    })
}

pub fn parse_token_usage(value: &Value) -> TokenUsageSnapshot {
    const MAX_DAILY_BUCKETS: usize = 730;
    let mut daily_buckets: Vec<_> = value
        .get("dailyUsageBuckets")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|bucket| {
            let start_date = bucket.get("startDate")?.as_str()?;
            let tokens = bucket.get("tokens")?.as_u64()?;
            is_iso_date(start_date)
                .then(|| DailyTokenUsage { start_date: start_date.to_owned(), tokens })
        })
        .collect();
    daily_buckets.sort_by(|left, right| left.start_date.cmp(&right.start_date));
    if daily_buckets.len() > MAX_DAILY_BUCKETS {
        daily_buckets.drain(..daily_buckets.len() - MAX_DAILY_BUCKETS);
    }
    TokenUsageSnapshot { daily_buckets }
}

fn is_iso_date(value: &str) -> bool {
    chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok()
}

fn select_codex_bucket(rate_result: &Value) -> Option<&Value> {
    if let Some(map) = rate_result.get("rateLimitsByLimitId").and_then(Value::as_object) {
        if let Some(bucket) = map.get("codex") {
            return Some(bucket);
        }
        if let Some(bucket) = map.values().find(|bucket| {
            bucket.get("limitId").and_then(Value::as_str).is_some_and(|id| id == "codex")
        }) {
            return Some(bucket);
        }
    }
    rate_result.get("rateLimits").filter(|value| value.is_object())
}

fn parse_window(value: &Value) -> Result<Option<QuotaWindow>, ParseError> {
    let Some(used_percent) = value.get("usedPercent").and_then(Value::as_f64) else {
        return Ok(None);
    };
    if !used_percent.is_finite() {
        return Err(ParseError::InvalidData("usedPercent is not finite".to_owned()));
    }
    let Some(window_minutes) = value.get("windowDurationMins").and_then(Value::as_u64) else {
        return Ok(None);
    };
    let remaining_percent = (100.0 - used_percent).clamp(0.0, 100.0);
    let resets_at = value.get("resetsAt").and_then(Value::as_i64).filter(|value| *value > 0);
    Ok(Some(QuotaWindow { used_percent, remaining_percent, window_minutes, resets_at }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn credit_balances_keep_zero_missing_unlimited_and_decimal_precision_distinct() {
        assert_eq!(
            parse_credit_balance(&json!({"balance":"0001200.2500"})),
            Some(CreditBalance::Amount("1200.25".into()))
        );
        assert_eq!(
            parse_credit_balance(&json!({"balance":"0.00"})),
            Some(CreditBalance::Amount("0".into()))
        );
        assert_eq!(
            parse_credit_balance(&json!({"balance":0})),
            Some(CreditBalance::Amount("0".into()))
        );
        assert_eq!(
            parse_credit_balance(&json!({"unlimited":true})),
            Some(CreditBalance::Unlimited)
        );
        for raw in [
            "",
            "-1",
            "NaN",
            "Infinity",
            "1e4",
            "1.2.3",
            "1.",
            ".3",
            " 12",
            "１２",
            "12345678901234567890123456789012345",
        ] {
            assert!(parse_credit_balance(&json!({"balance":raw})).is_none(), "{raw}");
        }
        assert!(parse_credit_balance(&json!({"hasCredits":false})).is_none());
        let state=parse_snapshot(&account(),&json!({"rateLimits":{"credits":{"balance":"42.75"},"primary":{"usedPercent":5,"windowDurationMins":300}}}),1).unwrap();
        assert_eq!(state.account.credit_balance, Some(CreditBalance::Amount("42.75".into())));
    }

    fn account() -> Value {
        json!({"account": {"type": "chatgpt", "planType": "plus"}})
    }

    #[test]
    fn parses_token_usage_and_ignores_malformed_daily_buckets() {
        let usage = parse_token_usage(&json!({
            "summary": {"lifetimeTokens": 1_234_567},
            "dailyUsageBuckets": [
                {"startDate": "2026-08-05", "tokens": 12_345},
                {"startDate": "not-a-date", "tokens": 7},
                {"startDate": "2026-08-04", "tokens": -1}
            ]
        }));

        assert_eq!(
            usage.daily_buckets,
            vec![DailyTokenUsage { start_date: "2026-08-05".to_owned(), tokens: 12_345 }]
        );
    }

    #[test]
    fn token_usage_keeps_only_the_most_recent_bounded_daily_buckets() {
        let start = chrono::NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let buckets: Vec<_> = (0..735)
            .map(|offset| {
                json!({
                    "startDate": (start + chrono::Duration::days(offset)).format("%Y-%m-%d").to_string(),
                    "tokens": offset
                })
            })
            .collect();
        let usage = parse_token_usage(&json!({"dailyUsageBuckets": buckets}));
        assert_eq!(usage.daily_buckets.len(), 730);
        assert_eq!(usage.daily_buckets.first().unwrap().start_date, "2024-01-06");
    }

    #[test]
    fn parses_weekly_only_bucket() {
        let rate = json!({
            "rateLimits": {
                "limitId": "codex",
                "primary": {"usedPercent": 12.4, "windowDurationMins": 10080, "resetsAt": 2_000_000_000},
                "secondary": null
            }
        });
        let snapshot = parse_snapshot(&account(), &rate, 1_900_000_000).unwrap();
        assert_eq!(snapshot.weekly.unwrap().display_percent(), 88);
        assert!(snapshot.session.is_none());
        assert_eq!(snapshot.account.plan_type.as_deref(), Some("plus"));
    }

    #[test]
    fn finds_weekly_when_primary_and_secondary_are_swapped() {
        let rate = json!({
            "rateLimitsByLimitId": {
                "codex_other": {"limitId": "codex_other", "primary": {"usedPercent": 99, "windowDurationMins": 10080}},
                "codex": {
                    "limitId": "codex",
                    "primary": {"usedPercent": 40, "windowDurationMins": 300},
                    "secondary": {"usedPercent": 25, "windowDurationMins": 10080}
                }
            },
            "rateLimitResetCredits": {"availableCount": 2}
        });
        let snapshot = parse_snapshot(&account(), &rate, 100).unwrap();
        assert_eq!(snapshot.weekly.unwrap().display_percent(), 75);
        assert_eq!(snapshot.session.unwrap().display_percent(), 60);
        assert_eq!(snapshot.account.reset_credits, Some(2));
        assert_eq!(snapshot.account.reset_credit_expires_at, None);
    }

    #[test]
    fn selects_the_earliest_available_reset_credit_expiration() {
        let rate = json!({
            "rateLimits": {
                "limitId": "codex",
                "primary": {"usedPercent": 25, "windowDurationMins": 10080}
            },
            "rateLimitResetCredits": {
                "availableCount": 2,
                "credits": [
                    {"status": "used", "expiresAt": 100},
                    {"status": "available", "expiresAt": 300},
                    {"status": "AVAILABLE", "expiresAt": 200},
                    {"status": "available", "expiresAt": -1},
                    {"status": "expired", "expiresAt": 50}
                ]
            }
        });
        let snapshot = parse_snapshot(&account(), &rate, 100).unwrap();
        assert_eq!(snapshot.account.reset_credits, Some(2));
        assert_eq!(snapshot.account.reset_credit_expires_at, Some(200));
    }

    #[test]
    fn keeps_old_cached_account_summaries_compatible() {
        let summary: AccountSummary =
            serde_json::from_value(json!({"planType": "pro", "resetCredits": 2})).unwrap();
        assert_eq!(summary.reset_credits, Some(2));
        assert_eq!(summary.reset_credit_expires_at, None);
    }

    #[test]
    fn prefers_quota_plan_when_it_differs_from_the_account_token() {
        let rate = json!({
            "rateLimits": {
                "limitId": "codex",
                "planType": "prolite",
                "primary": {"usedPercent": 12, "windowDurationMins": 10080}
            }
        });
        let snapshot = parse_snapshot(&account(), &rate, 100).unwrap();
        assert_eq!(snapshot.account.plan_type.as_deref(), Some("prolite"));
    }

    #[test]
    fn does_not_mislabel_short_window_as_weekly() {
        let rate = json!({"rateLimits": {
            "primary": {"usedPercent": 5, "windowDurationMins": 60},
            "secondary": {"usedPercent": 10, "windowDurationMins": 300}
        }});
        let snapshot = parse_snapshot(&account(), &rate, 100).unwrap();
        assert!(snapshot.weekly.is_none());
        assert_eq!(snapshot.session.unwrap().display_percent(), 90);
    }

    #[test]
    fn five_hour_preference_falls_back_to_weekly_without_changing_the_preference() {
        let snapshot = QuotaSnapshot {
            weekly: Some(QuotaWindow {
                used_percent: 25.0,
                remaining_percent: 75.0,
                window_minutes: WEEK_MINUTES,
                resets_at: Some(i64::MAX),
            }),
            session: None,
            account: AccountSummary::default(),
            fetched_at: 0,
        };
        let state = DisplayState::live(snapshot);

        assert_eq!(state.resolved_quota_kind(QuotaKind::FiveHour), QuotaKind::Weekly);
        assert_eq!(state.quota_availability(), QuotaAvailability::Single(QuotaKind::Weekly));
        assert_eq!(state.quota_percent(QuotaKind::Weekly), Some(75));
        assert_eq!(state.quota_percent(QuotaKind::FiveHour), None);
    }

    #[test]
    fn weekly_preference_falls_back_to_five_hour_without_changing_the_preference() {
        let snapshot = QuotaSnapshot {
            weekly: None,
            session: Some(QuotaWindow {
                used_percent: 60.0,
                remaining_percent: 40.0,
                window_minutes: SESSION_MINUTES,
                resets_at: Some(i64::MAX),
            }),
            account: AccountSummary::default(),
            fetched_at: 0,
        };
        let state = DisplayState::live(snapshot);

        assert_eq!(state.resolved_quota_kind(QuotaKind::Weekly), QuotaKind::FiveHour);
        assert_eq!(state.quota_availability(), QuotaAvailability::Single(QuotaKind::FiveHour));
        assert_eq!(state.quota_percent(QuotaKind::FiveHour), Some(40));
        assert_eq!(state.quota_percent(QuotaKind::Weekly), None);
    }

    #[test]
    fn expired_five_hour_window_is_unavailable_and_falls_back_to_weekly() {
        let now = Utc::now().timestamp();
        let snapshot = QuotaSnapshot {
            weekly: Some(QuotaWindow {
                used_percent: 25.0,
                remaining_percent: 75.0,
                window_minutes: WEEK_MINUTES,
                resets_at: Some(now + 3_600),
            }),
            session: Some(QuotaWindow {
                used_percent: 60.0,
                remaining_percent: 40.0,
                window_minutes: SESSION_MINUTES,
                resets_at: Some(now - 1),
            }),
            account: AccountSummary::default(),
            fetched_at: now - 60,
        };
        let state = DisplayState::live(snapshot);

        assert_eq!(state.resolved_quota_kind(QuotaKind::FiveHour), QuotaKind::Weekly);
        assert_eq!(state.quota_percent(QuotaKind::FiveHour), None);
    }

    #[test]
    fn weekly_preference_keeps_weekly_as_the_primary_quota() {
        let snapshot = QuotaSnapshot {
            weekly: Some(QuotaWindow {
                used_percent: 25.0,
                remaining_percent: 75.0,
                window_minutes: WEEK_MINUTES,
                resets_at: Some(i64::MAX),
            }),
            session: Some(QuotaWindow {
                used_percent: 60.0,
                remaining_percent: 40.0,
                window_minutes: SESSION_MINUTES,
                resets_at: Some(i64::MAX),
            }),
            account: AccountSummary::default(),
            fetched_at: 0,
        };
        let state = DisplayState::live(snapshot);

        assert_eq!(state.resolved_quota_kind(QuotaKind::Weekly), QuotaKind::Weekly);
        assert_eq!(state.quota_availability(), QuotaAvailability::Both);
        assert_eq!(state.quota_percent(QuotaKind::Weekly), Some(75));
        assert_eq!(state.quota_percent(QuotaKind::FiveHour), Some(40));
    }

    #[test]
    fn clamps_out_of_range_usage() {
        let high =
            json!({"rateLimits": {"primary": {"usedPercent": 140, "windowDurationMins": 10080}}});
        let low =
            json!({"rateLimits": {"primary": {"usedPercent": -10, "windowDurationMins": 10080}}});
        assert_eq!(
            parse_snapshot(&account(), &high, 0).unwrap().weekly.unwrap().display_percent(),
            0
        );
        assert_eq!(
            parse_snapshot(&account(), &low, 0).unwrap().weekly.unwrap().display_percent(),
            100
        );
    }

    #[test]
    fn invalidates_cached_snapshot_after_reset() {
        let window = QuotaWindow {
            used_percent: 20.0,
            remaining_percent: 80.0,
            window_minutes: WEEK_MINUTES,
            resets_at: Some(500),
        };
        assert!(window.is_cache_valid(499, 100));
        assert!(!window.is_cache_valid(500, 100));
    }

    #[test]
    fn offline_state_keeps_only_unexpired_cache() {
        let snapshot = QuotaSnapshot {
            weekly: Some(QuotaWindow {
                used_percent: 20.0,
                remaining_percent: 80.0,
                window_minutes: WEEK_MINUTES,
                resets_at: Some(500),
            }),
            session: None,
            account: AccountSummary::default(),
            fetched_at: 100,
        };
        let cached = DisplayState::after_error(Some(snapshot.clone()), "offline".to_owned(), 499);
        assert_eq!(cached.refresh_state, RefreshState::Cached);
        let expired = DisplayState::after_error(Some(snapshot), "offline".to_owned(), 500);
        assert_eq!(expired.refresh_state, RefreshState::Unavailable);
        assert!(expired.snapshot.is_none());
    }

    #[test]
    fn tolerates_missing_window_fields_without_inventing_quota() {
        let rate = json!({"rateLimits": {
            "primary": {"windowDurationMins": 10080},
            "secondary": {"usedPercent": 10}
        }});
        let snapshot = parse_snapshot(&account(), &rate, 100).unwrap();
        assert!(snapshot.weekly.is_none());
        assert!(snapshot.session.is_none());
    }

    #[test]
    fn unused_five_hour_window_stays_visible_even_when_old_reset_passed() {
        let unused = QuotaWindow {
            used_percent: 0.0,
            remaining_percent: 100.0,
            window_minutes: SESSION_MINUTES,
            resets_at: Some(100),
        };
        assert!(unused.is_unused(200));
        assert!(unused.is_cache_valid(200, 150));
        assert!(!unused.is_cache_valid(2000, 150));

        let consumed = QuotaWindow {
            used_percent: 10.0,
            remaining_percent: 90.0,
            window_minutes: SESSION_MINUTES,
            resets_at: Some(100),
        };
        assert!(!consumed.is_unused(200));
        assert!(!consumed.is_cache_valid(200, 150));
    }

    #[test]
    fn unused_weekly_window_stays_visible_with_none_or_legacy_zero_reset() {
        for resets_at in [None, Some(0)] {
            let unused = QuotaWindow {
                used_percent: 0.0,
                remaining_percent: 100.0,
                window_minutes: WEEK_MINUTES,
                resets_at,
            };
            assert!(unused.is_unused(200));
            assert!(unused.is_cache_valid(200, 150));
            assert!(!unused.is_cache_valid(2000, 150));
        }

        let consumed = QuotaWindow {
            used_percent: 10.0,
            remaining_percent: 90.0,
            window_minutes: WEEK_MINUTES,
            resets_at: Some(0),
        };
        assert!(!consumed.is_unused(200));
        assert!(!consumed.is_cache_valid(200, 150));
    }

    #[test]
    fn slightly_used_window_is_not_misclassified_as_unused() {
        let slightly_used = QuotaWindow {
            used_percent: 0.3,
            remaining_percent: 99.7,
            window_minutes: WEEK_MINUTES,
            resets_at: Some(100),
        };
        assert_eq!(slightly_used.display_percent(), 100);
        assert!(!slightly_used.is_unused(200));
        assert!(!slightly_used.is_cache_valid(200, 150));
    }

    #[test]
    fn unused_check_accepts_fallback_five_hour_and_weekly_window_durations() {
        for window_minutes in [4 * 60, 6 * 60, 6 * 24 * 60, WEEK_MINUTES + 1, 8 * 24 * 60] {
            let window = QuotaWindow {
                used_percent: 0.0,
                remaining_percent: 100.0,
                window_minutes,
                resets_at: None,
            };
            assert!(window.is_unused(200), "expected {window_minutes} to be recognized");
        }
        let short = QuotaWindow {
            used_percent: 0.0,
            remaining_percent: 100.0,
            window_minutes: 60,
            resets_at: None,
        };
        assert!(!short.is_unused(200));
    }

    #[test]
    fn live_unused_windows_remain_visible_across_multi_hour_idle() {
        let fetched_at = 1_000;
        let hours_later = fetched_at + 6 * 3600;
        for window_minutes in [SESSION_MINUTES, WEEK_MINUTES] {
            let unused = QuotaWindow {
                used_percent: 0.0,
                remaining_percent: 100.0,
                window_minutes,
                resets_at: None,
            };
            assert!(unused.is_display_valid(hours_later, fetched_at, true));
            assert!(!unused.is_display_valid(hours_later, fetched_at, false));
        }

        let live_state = DisplayState::live(QuotaSnapshot {
            weekly: Some(QuotaWindow {
                used_percent: 0.0,
                remaining_percent: 100.0,
                window_minutes: WEEK_MINUTES,
                resets_at: None,
            }),
            session: Some(QuotaWindow {
                used_percent: 0.0,
                remaining_percent: 100.0,
                window_minutes: SESSION_MINUTES,
                resets_at: None,
            }),
            account: AccountSummary::default(),
            fetched_at: 1,
        });
        assert_eq!(live_state.quota_percent(QuotaKind::FiveHour), Some(100));
        assert_eq!(live_state.quota_percent(QuotaKind::Weekly), Some(100));
    }
}
