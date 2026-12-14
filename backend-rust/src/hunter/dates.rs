//! Date window and date preference rules, ported from
//! `backend/src/services/visaApi/dateSelector.js` and the candidate ordering in
//! `backend/main/api-worker.js`.

use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};

/// Parses the leading `YYYY-MM-DD` of a platform date string.
pub fn parse_date(value: &str) -> Option<NaiveDate> {
    let head = value.get(0..10)?;
    NaiveDate::parse_from_str(head, "%Y-%m-%d").ok()
}

pub fn fmt_date(date: NaiveDate) -> String {
    date.format("%Y-%m-%d").to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Pending,
    Reschedule,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ExactFallback {
    #[default]
    ExactOnly,
    NextAvailable,
    NotifyOnly,
    EarliestAcceptable,
}

/// One user's date rules, as computed by the worker from the admin settings.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Preferences {
    #[serde(default, deserialize_with = "de_opt_date")]
    pub min_date: Option<NaiveDate>,
    #[serde(default, deserialize_with = "de_opt_date")]
    pub max_date: Option<NaiveDate>,
    #[serde(default, deserialize_with = "de_opt_date")]
    pub exact_date: Option<NaiveDate>,
    #[serde(default)]
    pub exact_date_fallback: ExactFallback,
    #[serde(default)]
    pub allow_same_date_reschedule: bool,
}

fn de_opt_date<'de, D>(d: D) -> Result<Option<NaiveDate>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw: Option<String> = Option::deserialize(d)?;
    Ok(raw.as_deref().and_then(parse_date))
}

impl Preferences {
    pub fn inside_window(&self, date: NaiveDate) -> bool {
        self.min_date.map_or(true, |m| date >= m) && self.max_date.map_or(true, |m| date <= m)
    }

    /// Every acceptable date, in the order this user's rules prefer them.
    /// Mirrors `orderDateCandidates` + `selectAvailableDate`.
    pub fn order_candidates(
        &self,
        dates: &[NaiveDate],
        mode: Mode,
        current_appointment: Option<NaiveDate>,
    ) -> Vec<NaiveDate> {
        let mut candidates: Vec<NaiveDate> =
            dates.iter().copied().filter(|d| self.inside_window(*d)).collect();
        candidates.sort();
        candidates.dedup();
        if mode == Mode::Reschedule && !self.allow_same_date_reschedule {
            if let Some(current) = current_appointment {
                candidates.retain(|d| *d != current);
            }
        }

        let Some(exact) = self.exact_date else {
            return candidates;
        };
        let exact_hit = candidates.contains(&exact);
        match self.exact_date_fallback {
            // EXACT_ONLY / NOTIFY_ONLY: only the exact date is ever booked.
            ExactFallback::ExactOnly | ExactFallback::NotifyOnly => {
                if exact_hit {
                    vec![exact]
                } else {
                    vec![]
                }
            }
            // NEXT_AVAILABLE: the exact date, then later dates in order.
            ExactFallback::NextAvailable => {
                let mut out = Vec::new();
                if exact_hit {
                    out.push(exact);
                }
                out.extend(candidates.iter().copied().filter(|d| *d > exact));
                out
            }
            // EARLIEST_ACCEPTABLE: the exact date first, then the rest.
            ExactFallback::EarliestAcceptable => {
                let mut out = Vec::new();
                if exact_hit {
                    out.push(exact);
                }
                out.extend(candidates.iter().copied().filter(|d| *d != exact));
                out
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonthRange {
    pub from: NaiveDate,
    pub to: NaiveDate,
}

pub fn month_range_for(date: NaiveDate) -> MonthRange {
    let from = date.with_day(1).expect("day 1 exists");
    let next = if from.month() == 12 {
        NaiveDate::from_ymd_opt(from.year() + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(from.year(), from.month() + 1, 1)
    }
    .expect("valid month");
    MonthRange { from, to: next.pred_opt().expect("valid day") }
}

/// Month ranges to query, starting at the platform's first available month and
/// clipped to the window. With no max date only the first month is scanned.
/// Mirrors `buildMonthScanPlan`.
pub fn build_month_scan_plan(
    first_available: NaiveDate,
    min_date: Option<NaiveDate>,
    max_date: Option<NaiveDate>,
) -> Vec<MonthRange> {
    let platform_month = month_range_for(first_available);
    let start = match min_date {
        Some(m) if m > platform_month.from => m,
        _ => platform_month.from,
    };
    let first_range = month_range_for(start);
    let end = max_date.unwrap_or(first_range.to);
    if start > end {
        return vec![];
    }
    let mut plan = Vec::new();
    let mut cursor = first_range.from;
    while cursor <= end {
        let range = month_range_for(cursor);
        let from = range.from.max(start);
        let to = range.to.min(end);
        if from <= to {
            plan.push(MonthRange { from, to });
        }
        cursor = range.to.succ_opt().expect("valid day");
    }
    plan
}

/// The widest window covering every user: a missing bound on any user leaves
/// the shared bound open.
pub fn union_window(prefs: &[&Preferences]) -> (Option<NaiveDate>, Option<NaiveDate>) {
    if prefs.is_empty() {
        return (None, None);
    }
    let min = if prefs.iter().all(|p| p.min_date.is_some()) {
        prefs.iter().filter_map(|p| p.min_date).min()
    } else {
        None
    };
    let max = if prefs.iter().all(|p| p.max_date.is_some()) {
        prefs.iter().filter_map(|p| p.max_date).max()
    } else {
        None
    };
    (min, max)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        parse_date(s).unwrap()
    }

    #[test]
    fn parses_platform_dates() {
        assert_eq!(parse_date("2026-12-15T00:00:00.000+00:00"), Some(d("2026-12-15")));
        assert_eq!(parse_date("nope"), None);
    }

    #[test]
    fn scan_plan_spans_months_and_clips() {
        let plan = build_month_scan_plan(d("2026-12-03"), Some(d("2026-12-15")), Some(d("2027-01-05")));
        assert_eq!(
            plan,
            vec![
                MonthRange { from: d("2026-12-15"), to: d("2026-12-31") },
                MonthRange { from: d("2027-01-01"), to: d("2027-01-05") },
            ]
        );
    }

    #[test]
    fn scan_plan_empty_when_first_month_after_window() {
        assert!(build_month_scan_plan(d("2027-03-01"), None, Some(d("2027-01-05"))).is_empty());
    }

    #[test]
    fn scan_plan_without_max_is_first_month_only() {
        let plan = build_month_scan_plan(d("2027-02-10"), None, None);
        assert_eq!(plan, vec![MonthRange { from: d("2027-02-01"), to: d("2027-02-28") }]);
    }

    #[test]
    fn candidates_respect_window_and_reschedule_rules() {
        let prefs = Preferences {
            min_date: Some(d("2026-12-15")),
            max_date: Some(d("2027-01-05")),
            ..Default::default()
        };
        let dates = [d("2026-12-10"), d("2026-12-20"), d("2026-12-16"), d("2027-01-09")];
        assert_eq!(
            prefs.order_candidates(&dates, Mode::Pending, None),
            vec![d("2026-12-16"), d("2026-12-20")]
        );
        assert_eq!(
            prefs.order_candidates(&dates, Mode::Reschedule, Some(d("2026-12-16"))),
            vec![d("2026-12-20")]
        );
    }

    #[test]
    fn exact_date_strategies() {
        let dates = [d("2026-12-16"), d("2026-12-20"), d("2026-12-28")];
        let mut prefs = Preferences { exact_date: Some(d("2026-12-18")), ..Default::default() };
        assert!(prefs.order_candidates(&dates, Mode::Pending, None).is_empty());
        prefs.exact_date_fallback = ExactFallback::NextAvailable;
        assert_eq!(
            prefs.order_candidates(&dates, Mode::Pending, None),
            vec![d("2026-12-20"), d("2026-12-28")]
        );
        prefs.exact_date = Some(d("2026-12-20"));
        prefs.exact_date_fallback = ExactFallback::ExactOnly;
        assert_eq!(prefs.order_candidates(&dates, Mode::Pending, None), vec![d("2026-12-20")]);
    }

    #[test]
    fn union_window_opens_when_any_bound_missing() {
        let a = Preferences { min_date: Some(d("2026-12-15")), max_date: Some(d("2027-01-05")), ..Default::default() };
        let b = Preferences { min_date: Some(d("2026-12-20")), max_date: Some(d("2027-02-01")), ..Default::default() };
        assert_eq!(union_window(&[&a, &b]), (Some(d("2026-12-15")), Some(d("2027-02-01"))));
        let c = Preferences::default();
        assert_eq!(union_window(&[&a, &c]), (None, None));
    }
}
