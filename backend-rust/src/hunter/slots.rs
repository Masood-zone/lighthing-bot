//! Slot filtering, appointment payloads and booking verification, ported from
//! `slotSelector.js`, `payloadBuilder.js` and `bookingVerifier.js`.

use chrono::{DateTime, NaiveDate, NaiveDateTime, Timelike, Utc};
use serde_json::{json, Map, Value};

use super::dates::{fmt_date, parse_date, Mode};

fn parse_start(value: &str) -> Option<DateTime<Utc>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(value) {
        return Some(dt.with_timezone(&Utc));
    }
    // Platform values such as "2026-12-16T09:30:00" carry no offset; JS
    // `new Date()` reads those as local time, but the platform uses UTC.
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M:%S"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(value, fmt) {
            return Some(naive.and_utc());
        }
    }
    None
}

/// "9:30 AM" from a slot `startTime`, using UTC like the Node worker.
pub fn format_appointment_time(start_time: &str) -> Option<String> {
    let dt = parse_start(start_time)?;
    let (pm, hour12) = dt.hour12();
    Some(format!("{}:{:02} {}", hour12, dt.minute(), if pm { "PM" } else { "AM" }))
}

#[derive(Debug, Clone)]
pub struct Slot {
    pub slot_id: String,
    pub start_time: String,
    pub raw: Value,
    start: DateTime<Utc>,
}

impl Slot {
    pub fn appointment_time(&self) -> String {
        format_appointment_time(&self.start_time).unwrap_or_default()
    }
}

fn str_field(value: &Value, key: &str) -> Option<String> {
    match value.get(key)? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Usable slots (`UNBOOKED`, status `A`, valid start), earliest first.
pub fn list_usable_slots(slots: &[Value]) -> Vec<Slot> {
    let mut usable: Vec<Slot> = slots
        .iter()
        .filter_map(|raw| {
            if raw.get("slotStatus")?.as_str()? != "UNBOOKED" {
                return None;
            }
            if raw.get("status")?.as_str()? != "A" {
                return None;
            }
            let slot_id = str_field(raw, "slotId")?;
            let start_time = raw.get("startTime")?.as_str()?.to_string();
            let start = parse_start(&start_time)?;
            Some(Slot { slot_id, start_time, raw: raw.clone(), start })
        })
        .collect();
    usable.sort_by_key(|s| s.start);
    usable
}

pub fn platform_date_time(date: NaiveDate) -> String {
    format!("{}T00:00:00.000+00:00", fmt_date(date))
}

/// Builds the single appointment object sent in the final PUT body.
pub fn build_appointment_payload(
    appointment: &Value,
    date: NaiveDate,
    slot: &Slot,
    mode: Mode,
) -> Result<Value, String> {
    let required = |key: &str| -> Result<Value, String> {
        match appointment.get(key) {
            None | Some(Value::Null) => Err(format!("Missing required booking field: {key}")),
            Some(Value::String(s)) if s.is_empty() => Err(format!("Missing required booking field: {key}")),
            Some(v) => Ok(v.clone()),
        }
    };
    let time = format_appointment_time(&slot.start_time)
        .ok_or_else(|| "Selected slot startTime is invalid".to_string())?;
    let mut payload = Map::new();
    payload.insert("applicantId".into(), required("applicantId")?);
    payload.insert(
        "applicantUUID".into(),
        appointment.get("applicantUUID").cloned().unwrap_or(Value::Null),
    );
    payload.insert("applicationId".into(), required("applicationId")?);
    payload.insert("appointmentDt".into(), json!(platform_date_time(date)));
    payload.insert("appointmentId".into(), required("appointmentId")?);
    let location = required("appointmentLocationType")?;
    payload.insert("appointmentLocationType".into(), location.clone());
    payload.insert("appointmentStatus".into(), json!("SCHEDULED"));
    payload.insert("appointmentTime".into(), json!(time));
    payload.insert("postUserId".into(), required("postUserId")?);
    payload.insert("slotId".into(), slot.raw.get("slotId").cloned().unwrap_or(json!(slot.slot_id)));
    if mode == Mode::Reschedule {
        payload.insert("rescheduleType".into(), location);
    }
    Ok(Value::Object(payload))
}

fn loose_eq(a: Option<&Value>, b: Option<&Value>) -> bool {
    let text = |v: Option<&Value>| match v {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    };
    text(a) == text(b)
}

/// True when a returned appointment record is the one we submitted.
pub fn appointment_matches_submission(appointment: &Value, payload: &Value, mode: Mode) -> bool {
    let reschedule = mode == Mode::Reschedule;
    let date = |v: &Value| v.get("appointmentDt").and_then(Value::as_str).and_then(parse_date);
    let expected_status = if reschedule { "RESCHEDULED" } else { "SCHEDULED" };
    loose_eq(appointment.get("applicationId"), payload.get("applicationId"))
        && loose_eq(appointment.get("applicantId"), payload.get("applicantId"))
        && (reschedule || loose_eq(appointment.get("appointmentId"), payload.get("appointmentId")))
        && appointment.get("appointmentStatus").and_then(Value::as_str) == Some(expected_status)
        && date(appointment).is_some()
        && date(appointment) == date(payload)
        && loose_eq(appointment.get("appointmentTime"), payload.get("appointmentTime"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(id: i64, start: &str) -> Value {
        json!({"slotId": id, "startTime": start, "slotStatus": "UNBOOKED", "status": "A"})
    }

    #[test]
    fn formats_times_in_utc() {
        assert_eq!(format_appointment_time("2026-12-16T09:30:00.000+00:00").unwrap(), "9:30 AM");
        assert_eq!(format_appointment_time("2026-12-16T13:05:00Z").unwrap(), "1:05 PM");
        assert_eq!(format_appointment_time("2026-12-16T00:00:00").unwrap(), "12:00 AM");
    }

    #[test]
    fn filters_and_sorts_usable_slots() {
        let slots = vec![
            slot(2, "2026-12-16T10:00:00Z"),
            json!({"slotId": 3, "startTime": "2026-12-16T08:00:00Z", "slotStatus": "BOOKED", "status": "A"}),
            slot(1, "2026-12-16T09:00:00Z"),
        ];
        let usable = list_usable_slots(&slots);
        assert_eq!(usable.iter().map(|s| s.slot_id.as_str()).collect::<Vec<_>>(), vec!["1", "2"]);
    }

    #[test]
    fn builds_payload_and_matches_response() {
        let appointment = json!({
            "applicantId": 11, "applicantUUID": "u", "applicationId": "A1",
            "appointmentId": 7, "appointmentLocationType": "POST", "postUserId": "483"
        });
        let s = &list_usable_slots(&[slot(5, "2026-12-16T09:30:00Z")])[0];
        let date = parse_date("2026-12-16").unwrap();
        let payload = build_appointment_payload(&appointment, date, s, Mode::Reschedule).unwrap();
        assert_eq!(payload["slotId"], json!(5));
        assert_eq!(payload["rescheduleType"], json!("POST"));
        assert_eq!(payload["appointmentTime"], json!("9:30 AM"));
        let record = json!({
            "applicantId": "11", "applicationId": "A1", "appointmentId": 99,
            "appointmentStatus": "RESCHEDULED", "appointmentDt": "2026-12-16T00:00:00.000+00:00",
            "appointmentTime": "9:30 AM"
        });
        assert!(appointment_matches_submission(&record, &payload, Mode::Reschedule));
        assert!(!appointment_matches_submission(&record, &payload, Mode::Pending));
    }

    #[test]
    fn payload_requires_context_fields() {
        let s = &list_usable_slots(&[slot(5, "2026-12-16T09:30:00Z")])[0];
        let err = build_appointment_payload(&json!({}), parse_date("2026-12-16").unwrap(), s, Mode::Pending)
            .unwrap_err();
        assert!(err.contains("applicantId"));
    }
}
