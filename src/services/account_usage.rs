//! The quota windows each account reported alongside its own replies.
//!
//! claude.ai ends every completion with a `message_limit` event carrying the
//! utilization and reset time of the account's 5-hour and 7-day windows. For a
//! Free account that event is the only place those numbers exist: the usage
//! endpoints answer such accounts with nothing. This module keeps the latest
//! event per account, so reporting usage never costs a request.
//!
//! Observations are kept apart from [`CookieStatus`](crate::config::CookieStatus)
//! on purpose. Requests hold clones of that struct and write them back whole,
//! which would let a slow request overwrite a newer observation. Nothing here
//! can be used to sign in: accounts and cookies are stored as fingerprints and
//! the email address only in masked form.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use chrono::{DateTime, Local, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tracing::{error, warn};

use crate::{
    config::{CLEWDR_CONFIG, CONFIG_PATH, ClewdrCookie, Reason, write_then_rename},
    services::cookie_pool::CookieStatusInfo,
};

/// Lives next to the config file.
const FILE_NAME: &str = "account-usage.json";
/// Name of the upstream event that carries the quota windows
const LIMIT_EVENT: &str = "message_limit";

/// One quota window as the account last reported it
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct QuotaWindow {
    /// Share of the window that is used up, where 1.0 is the limit
    utilization: f64,
    /// Epoch seconds
    resets_at: Option<i64>,
    /// Epoch seconds
    observed_at: i64,
}

impl QuotaWindow {
    /// Whether the reading still describes the window that is running at `now`.
    ///
    /// Once a window has rolled over, its old reading says nothing about the
    /// new one. That is unknown usage, not zero: the account may be in use
    /// elsewhere. A window without a reset time gets its nominal length.
    fn is_current(&self, name: &str, now: i64) -> bool {
        let hours = if name == "5h" { 5 } else { 7 * 24 };
        now < self.resets_at.unwrap_or(self.observed_at + hours * 3600)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Account {
    /// Masked email address
    label: String,
    free: bool,
    /// Fingerprints of the cookies that signed in to this account
    cookies: BTreeSet<String>,
    #[serde(default)]
    windows: BTreeMap<String, QuotaWindow>,
}

/// Whether the pool can currently use an account
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Availability {
    Ready,
    /// Out of quota or restricted until the given epoch second
    Limited(i64),
    Rejected(&'static str),
}

/// Shared handle to the recorded usage. Cheap to clone.
#[derive(Debug, Clone, Default)]
pub struct AccountUsageStore {
    accounts: Arc<Mutex<BTreeMap<String, Account>>>,
    /// `None` keeps everything in memory.
    path: Option<Arc<PathBuf>>,
    /// Serializes writers; each one writes the state it finds once it is its
    /// turn, so an older state can never land on top of a newer one.
    saving: Arc<tokio::sync::Mutex<()>>,
}

impl AccountUsageStore {
    /// Loads what earlier runs recorded. A missing or unreadable file only
    /// means that nothing is known yet.
    #[must_use]
    pub fn load() -> Self {
        if CLEWDR_CONFIG.load().no_fs {
            return Self::default();
        }
        Self::at(CONFIG_PATH.with_file_name(FILE_NAME))
    }

    fn at(path: PathBuf) -> Self {
        let accounts = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
                warn!("Ignoring unreadable {}: {e}", path.display());
                BTreeMap::new()
            }),
            Err(_) => BTreeMap::new(),
        };
        Self {
            accounts: Arc::new(Mutex::new(accounts)),
            path: Some(Arc::new(path)),
            saving: Arc::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, Account>> {
        self.accounts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn save(&self) {
        let Some(path) = self.path.clone() else {
            return;
        };
        let this = self.clone();
        tokio::spawn(async move {
            let _guard = this.saving.lock().await;
            let data = match serde_json::to_vec_pretty(&*this.lock()) {
                Ok(data) => data,
                Err(e) => {
                    error!("Failed to serialize account usage: {e}");
                    return;
                }
            };
            let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
            if let Err(e) = write_then_rename(&tmp, &path, &data).await {
                error!("Failed to save account usage: {e}");
                drop(tokio::fs::remove_file(&tmp).await);
            }
        });
    }

    /// Records which account a cookie signs in to.
    ///
    /// The organization identifies the account, so its readings survive a
    /// renewed cookie, and two cookies of one account share one set of
    /// readings instead of being counted twice.
    pub fn identify(&self, cookie: &ClewdrCookie, org_uuid: &str, email: &str, free: bool) {
        let cookie = fingerprint(cookie);
        let changed = {
            let mut accounts = self.lock();
            let before = accounts.clone();
            for account in accounts.values_mut() {
                account.cookies.remove(&cookie);
            }
            let account = accounts.entry(fingerprint(org_uuid)).or_default();
            account.label = mask_email(email);
            account.free = free;
            account.cookies.insert(cookie);
            *accounts != before
        };
        if changed {
            self.save();
        }
    }

    /// Records the quota windows of one upstream event, if it carries any.
    ///
    /// A window the event leaves out keeps its previous reading and age.
    pub fn observe(&self, cookie: &ClewdrCookie, event: &str, data: &str) {
        if event != LIMIT_EVENT {
            return;
        }
        let windows = parse_windows(data, Utc::now().timestamp());
        if windows.is_empty() {
            return;
        }
        let cookie = fingerprint(cookie);
        {
            let mut accounts = self.lock();
            let Some(account) = accounts.values_mut().find(|a| a.cookies.contains(&cookie)) else {
                return;
            };
            account.windows.extend(windows);
        }
        self.save();
    }

    /// Usage of the pool's Free accounts in the format of sub2api's
    /// `GET /v1/usage`, which usage monitors already understand.
    ///
    /// Paid accounts are only counted: their allowance is shared with Claude
    /// Code, which reports it itself.
    #[must_use]
    pub fn report(&self, pool: &CookieStatusInfo) -> UsageReport {
        self.report_at(pool, Utc::now().timestamp())
    }

    fn report_at(&self, pool: &CookieStatusInfo, now: i64) -> UsageReport {
        let cookies = availability(pool, now);
        let accounts = self.lock().clone();
        let known = accounts
            .values()
            .flat_map(|a| &a.cookies)
            .collect::<BTreeSet<_>>();
        let unknown = cookies.keys().filter(|c| !known.contains(c)).count();

        // An account is as available as its best cookie.
        let in_pool = accounts
            .iter()
            .filter_map(|(id, account)| {
                let best = account
                    .cookies
                    .iter()
                    .filter_map(|c| cookies.get(c).copied())
                    .min_by_key(|a| match a {
                        Availability::Ready => (0, 0),
                        Availability::Limited(until) => (1, *until),
                        Availability::Rejected(_) => (2, 0),
                    })?;
                Some((id, account, best))
            })
            .collect::<Vec<_>>();
        let paid = in_pool.iter().filter(|(_, a, _)| !a.free).count();
        let free = in_pool
            .iter()
            .filter(|(_, a, _)| a.free)
            .collect::<Vec<_>>();

        let mut rate_limits = Vec::new();
        let mut status = Vec::new();
        // Usage of the account with the most left, the one that decides
        // whether another request can be served.
        let mut best_used: Option<f64> = None;
        for (id, account, available) in &free {
            let ambiguous = free.iter().filter(|(_, a, _)| a.label == account.label);
            let label = if ambiguous.count() > 1 {
                format!("{} #{}", account.label, &id[..4])
            } else {
                account.label.clone()
            };
            status.push(format!(
                "{label}: {}",
                describe(&account.windows, *available, now)
            ));

            if matches!(available, Availability::Rejected(_)) {
                continue;
            }
            let current = account
                .windows
                .iter()
                .filter(|(name, w)| w.is_current(name, now))
                .collect::<Vec<_>>();
            rate_limits.extend(current.iter().map(|(name, w)| {
                let used = percent(w.utilization);
                RateLimit {
                    window: format!("{label} {name}"),
                    amount: Amount::of(used),
                    reset_at: w.resets_at.and_then(rfc3339),
                }
            }));
            let used = if matches!(available, Availability::Limited(_)) {
                Some(100.0)
            } else {
                current
                    .iter()
                    .map(|(_, w)| percent(w.utilization))
                    .reduce(f64::max)
            };
            best_used = match (best_used, used) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
        }
        if unknown > 0 {
            status.push(format!("{unknown} not used yet"));
        }
        if paid > 0 {
            status.push(format!("{paid} paid not shown"));
        }
        if status.is_empty() {
            status.push("no account".to_owned());
        }

        UsageReport {
            is_valid: cookies
                .values()
                .any(|a| !matches!(a, Availability::Rejected(_))),
            plan_name: format!("Claude Free · {}", status.join(" · ")),
            unit: "%",
            quota: best_used.map(Amount::of),
            rate_limits,
        }
    }
}

/// Response body of `GET /v1/usage`. Anything unknown is left out rather than
/// reported as zero.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsageReport {
    /// False when no cookie in the pool is accepted upstream any more
    #[serde(rename = "isValid")]
    is_valid: bool,
    #[serde(rename = "planName")]
    plan_name: String,
    unit: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    quota: Option<Amount>,
    rate_limits: Vec<RateLimit>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct RateLimit {
    window: String,
    #[serde(flatten)]
    amount: Amount,
    reset_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct Amount {
    limit: f64,
    used: f64,
    remaining: f64,
}

impl Amount {
    fn of(used: f64) -> Self {
        Self {
            limit: 100.0,
            used,
            remaining: 100.0 - used,
        }
    }
}

/// How the pool currently treats each cookie, by fingerprint
fn availability(pool: &CookieStatusInfo, now: i64) -> BTreeMap<String, Availability> {
    let rejected = pool.invalid.iter().map(|c| {
        let reason = match c.reason {
            Reason::Banned => "banned",
            Reason::Disabled => "disabled",
            _ => "sign in again",
        };
        (fingerprint(&c.cookie), Availability::Rejected(reason))
    });
    // The pool un-parks cookies on a timer, so a cooldown can be over before
    // the cookie has moved back.
    let parked = pool.exhausted.iter().map(|c| {
        let state = c
            .reset_time
            .filter(|until| *until > now)
            .map_or(Availability::Ready, Availability::Limited);
        (fingerprint(&c.cookie), state)
    });
    let ready = pool
        .valid
        .iter()
        .map(|c| (fingerprint(&c.cookie), Availability::Ready));
    rejected.chain(parked).chain(ready).collect()
}

/// One account's state in words: availability, then the age of its readings
fn describe(windows: &BTreeMap<String, QuotaWindow>, available: Availability, now: i64) -> String {
    let mut parts = Vec::new();
    match available {
        Availability::Ready => {}
        Availability::Limited(until) => parts.push(format!("limited until {}", clock(until, now))),
        Availability::Rejected(reason) => parts.push(reason.to_owned()),
    }
    // The oldest reading is the honest one to quote for the whole account.
    match windows.values().map(|w| w.observed_at).min() {
        Some(seen) => parts.push(format!("seen {}", clock(seen, now))),
        None => parts.push("no data yet".to_owned()),
    }
    let stale = windows
        .iter()
        .filter(|(name, w)| !w.is_current(name, now))
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>();
    if !stale.is_empty() {
        parts.push(format!("{} has reset since", stale.join(" and ")));
    }
    parts.join(", ")
}

/// Local wall-clock time, with the date unless it is today
fn clock(at: i64, now: i64) -> String {
    let local = |ts| DateTime::from_timestamp(ts, 0).map(|t| t.with_timezone(&Local));
    match (local(at), local(now)) {
        (Some(at), Some(now)) if at.date_naive() == now.date_naive() => {
            at.format("%H:%M").to_string()
        }
        (Some(at), _) => at.format("%d %b %H:%M").to_string(),
        (None, _) => "unknown".to_owned(),
    }
}

fn rfc3339(ts: i64) -> Option<String> {
    Some(DateTime::from_timestamp(ts, 0)?.to_rfc3339_opts(SecondsFormat::Secs, true))
}

/// Percent with one decimal, capped at the limit
fn percent(utilization: f64) -> f64 {
    ((utilization * 1000.0).round() / 10.0).clamp(0.0, 100.0)
}

/// The windows of a `message_limit` event that carry a usable reading
fn parse_windows(data: &str, now: i64) -> BTreeMap<String, QuotaWindow> {
    let Ok(event) = serde_json::from_str::<Value>(data) else {
        return BTreeMap::new();
    };
    let Some(windows) = event[LIMIT_EVENT]["windows"].as_object() else {
        return BTreeMap::new();
    };
    windows
        .iter()
        .filter_map(|(name, window)| {
            let reading = QuotaWindow {
                utilization: window["utilization"].as_f64().filter(|u| *u >= 0.0)?,
                resets_at: window["resets_at"].as_i64(),
                observed_at: now,
            };
            Some((name.clone(), reading))
        })
        .collect()
}

/// A stable stand-in for a value that must not be stored or shown
fn fingerprint(value: &str) -> String {
    hex::encode(&Sha256::digest(value.as_bytes())[..16])
}

/// `someone@example.com` becomes `som…@example.com`
fn mask_email(email: &str) -> String {
    match email.split_once('@') {
        Some((name, domain)) => {
            format!("{}…@{domain}", name.chars().take(3).collect::<String>())
        }
        None => "account".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CookieStatus, UselessCookie};

    const NOW: i64 = 1_800_000_000;

    fn cookie(tag: char) -> CookieStatus {
        let raw = format!("sk-ant-sid01-{}-bbbbbbAA", tag.to_string().repeat(86));
        CookieStatus::new(&raw, None).expect("valid test cookie")
    }

    fn pool(valid: &str) -> CookieStatusInfo {
        CookieStatusInfo {
            valid: valid.chars().map(cookie).collect(),
            exhausted: vec![],
            invalid: vec![],
        }
    }

    fn event(five_hours: f64, seven_days: f64) -> String {
        let now = Utc::now().timestamp();
        serde_json::json!({"type": "message_limit", "message_limit": {
            "type": "within_limit",
            "windows": {
                "5h": {"status": "within_limit", "utilization": five_hours, "resets_at": now + 3600},
                "7d": {"status": "within_limit", "utilization": seven_days, "resets_at": now + 86400},
            },
        }})
        .to_string()
    }

    fn sign_in(store: &AccountUsageStore, tag: char, email: &str) {
        store.identify(&cookie(tag).cookie, &format!("org-{tag}"), email, true);
    }

    fn used(report: &UsageReport) -> Vec<(&str, f64)> {
        report
            .rate_limits
            .iter()
            .map(|r| (r.window.as_str(), r.amount.used))
            .collect()
    }

    fn set(store: &AccountUsageStore, tag: char, name: &str, utilization: f64, resets_at: i64) {
        store
            .lock()
            .get_mut(&fingerprint(&format!("org-{tag}")))
            .expect("known account")
            .windows
            .insert(
                name.to_owned(),
                QuotaWindow {
                    utilization,
                    resets_at: Some(resets_at),
                    observed_at: NOW - 60,
                },
            );
    }

    #[test]
    fn accounts_keep_their_own_readings() {
        let store = AccountUsageStore::default();
        sign_in(&store, 'a', "alice@example.com");
        sign_in(&store, 'b', "bob@example.com");
        store.observe(&cookie('a').cookie, "message_limit", &event(0.42, 0.105));
        store.observe(&cookie('b').cookie, "message_limit", &event(0.9, 0.3));

        let report = store.report(&pool("ab"));

        let mut rows = used(&report);
        rows.sort_by(|a, b| a.0.cmp(b.0));
        assert_eq!(
            rows,
            [
                ("ali…@example.com 5h", 42.0),
                ("ali…@example.com 7d", 10.5),
                ("bob…@example.com 5h", 90.0),
                ("bob…@example.com 7d", 30.0),
            ]
        );
        // The pool can still serve what its least used account can.
        assert_eq!(report.quota, Some(Amount::of(42.0)));
        assert!(report.is_valid);
    }

    #[test]
    fn missing_readings_are_left_out_instead_of_zero() {
        let store = AccountUsageStore::default();
        sign_in(&store, 'a', "alice@example.com");
        for data in [
            "not json",
            "{}",
            r#"{"message_limit":{"type":"within_limit"}}"#,
            r#"{"message_limit":{"windows":null}}"#,
            r#"{"message_limit":{"windows":{"5h":null,"7d":{"utilization":null}}}}"#,
        ] {
            store.observe(&cookie('a').cookie, "message_limit", data);
        }

        let report = store.report(&pool("a"));

        assert_eq!(report.quota, None);
        assert_eq!(report.rate_limits.len(), 0);
        assert!(report.plan_name.ends_with("no data yet"));
        let json = serde_json::to_value(&report).unwrap();
        assert!(json.get("quota").is_none());
    }

    #[test]
    fn a_reported_zero_is_a_reading() {
        let store = AccountUsageStore::default();
        sign_in(&store, 'a', "alice@example.com");
        store.observe(&cookie('a').cookie, "message_limit", &event(0.0, 0.0));

        assert_eq!(store.report(&pool("a")).quota, Some(Amount::of(0.0)));
    }

    /// The reply text is the caller's, so it may mention the event by name.
    #[test]
    fn only_the_limit_event_is_read() {
        let store = AccountUsageStore::default();
        sign_in(&store, 'a', "alice@example.com");
        store.observe(&cookie('a').cookie, "completion", &event(0.5, 0.5));

        assert_eq!(store.report(&pool("a")).rate_limits.len(), 0);
    }

    #[test]
    fn a_window_that_rolled_over_becomes_unknown() {
        let store = AccountUsageStore::default();
        sign_in(&store, 'a', "alice@example.com");
        set(&store, 'a', "5h", 0.8, NOW - 1);
        set(&store, 'a', "7d", 0.2, NOW + 1);

        let report = store.report_at(&pool("a"), NOW);

        assert_eq!(used(&report), [("ali…@example.com 7d", 20.0)]);
        assert!(report.plan_name.contains("5h has reset since"));
    }

    #[test]
    fn a_window_without_a_reset_time_expires_after_its_length() {
        let window = QuotaWindow {
            utilization: 0.1,
            resets_at: None,
            observed_at: NOW,
        };
        assert!(window.is_current("5h", NOW + 5 * 3600 - 1));
        assert!(!window.is_current("5h", NOW + 5 * 3600));
        assert!(window.is_current("7d", NOW + 5 * 3600));
    }

    #[test]
    fn a_rejected_account_asks_for_a_new_sign_in() {
        let store = AccountUsageStore::default();
        sign_in(&store, 'a', "alice@example.com");
        sign_in(&store, 'b', "bob@example.com");
        set(&store, 'a', "7d", 0.2, NOW + 10);
        set(&store, 'b', "7d", 0.6, NOW + 10);
        let mut status = pool("b");
        status
            .invalid
            .push(UselessCookie::new(cookie('a').cookie, Reason::Null));

        let report = store.report_at(&status, NOW);
        assert_eq!(used(&report), [("bob…@example.com 7d", 60.0)]);
        assert!(report.plan_name.contains("ali…@example.com: sign in again"));
        assert!(report.is_valid);

        status.valid.clear();
        assert!(!store.report_at(&status, NOW).is_valid);
        assert!(!store.report_at(&pool(""), NOW).is_valid);
    }

    #[test]
    fn a_limited_account_has_nothing_left_until_it_resets() {
        let store = AccountUsageStore::default();
        sign_in(&store, 'a', "alice@example.com");
        set(&store, 'a', "5h", 0.97, NOW + 10);
        let mut parked = cookie('a');
        parked.reset_time = Some(NOW + 10);
        let mut status = pool("");
        status.exhausted.push(parked);

        let report = store.report_at(&status, NOW);
        assert_eq!(report.quota, Some(Amount::of(100.0)));
        assert_eq!(used(&report), [("ali…@example.com 5h", 97.0)]);
        assert!(report.plan_name.contains("limited until"));
        assert!(report.is_valid);

        // The cooldown is over even if the pool has not noticed yet.
        let later = store.report_at(&status, NOW + 10);
        assert!(!later.plan_name.contains("limited until"));
        assert_eq!(later.quota, None);
    }

    #[test]
    fn a_renewed_cookie_continues_the_same_account() {
        let store = AccountUsageStore::default();
        sign_in(&store, 'a', "alice@example.com");
        set(&store, 'a', "7d", 0.2, NOW + 10);
        store.identify(&cookie('c').cookie, "org-a", "alice@example.com", true);
        let mut status = pool("c");
        status
            .invalid
            .push(UselessCookie::new(cookie('a').cookie, Reason::Null));

        let report = store.report_at(&status, NOW);
        assert_eq!(used(&report), [("ali…@example.com 7d", 20.0)]);
        assert!(!report.plan_name.contains("sign in again"));

        // Both cookies working at once is still one allowance.
        assert_eq!(store.report_at(&pool("ac"), NOW).rate_limits.len(), 1);
    }

    #[test]
    fn lookalike_labels_are_told_apart() {
        let store = AccountUsageStore::default();
        sign_in(&store, 'a', "alice@example.com");
        sign_in(&store, 'b', "alina@example.com");
        set(&store, 'a', "7d", 0.2, NOW + 10);
        set(&store, 'b', "7d", 0.3, NOW + 10);

        let report = store.report_at(&pool("ab"), NOW);
        let names = used(&report)
            .iter()
            .map(|r| r.0.to_owned())
            .collect::<BTreeSet<_>>();
        assert_eq!(names.len(), 2, "{names:?}");
    }

    #[test]
    fn paid_and_unused_accounts_are_only_counted() {
        let store = AccountUsageStore::default();
        store.identify(&cookie('p').cookie, "org-p", "paid@example.com", false);
        set(&store, 'p', "5h", 0.5, NOW + 10);

        let report = store.report_at(&pool("pn"), NOW);

        assert_eq!(report.rate_limits.len(), 0);
        assert_eq!(report.quota, None);
        assert!(report.plan_name.contains("1 not used yet"));
        assert!(report.plan_name.contains("1 paid not shown"));
    }

    #[tokio::test]
    async fn readings_survive_a_restart_without_exposing_the_account() {
        let dir = tempfile_dir();
        let path = dir.join(FILE_NAME);
        let store = AccountUsageStore::at(path.clone());
        sign_in(&store, 'a', "alice@example.com");
        store.observe(&cookie('a').cookie, "message_limit", &event(0.42, 0.1));
        // Saves run in the background; wait for the one with the readings.
        let mut text = String::new();
        for _ in 0..200 {
            text = std::fs::read_to_string(&path).unwrap_or_default();
            if text.contains("0.42") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        for secret in ["alice@", "org-a", "aaaaaaaa", "sk-ant"] {
            assert!(!text.contains(secret), "{secret} was stored");
        }
        let restarted = AccountUsageStore::at(path);
        assert_eq!(*restarted.lock(), *store.lock());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_unreadable_file_means_nothing_is_known() {
        let dir = tempfile_dir();
        let path = dir.join(FILE_NAME);
        std::fs::write(&path, "{ truncated").unwrap();

        assert!(AccountUsageStore::at(path).lock().is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn tempfile_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("clewdr-usage-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
