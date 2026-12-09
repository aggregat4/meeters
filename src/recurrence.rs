//! Occur expands civil fields. Meeters resolves time zones, exclusions and overrides.
use crate::domain::CalendarError;
use jiff::{civil, tz::TimeZone, Timestamp};

pub(crate) fn expand(input: &str, end_year: i16) -> Result<Vec<civil::DateTime>, CalendarError> {
    let error = |message| CalendarError {
        msg: format!("error in RRULE parsing: {message}"),
    };
    let input = utc_carrier_input(input)?;
    let set = occur::sets::RecurrenceSet::parse(&input).map_err(|e| error(e.to_string()))?;
    let start = set
        .dtstart()
        .to_occurrence()
        .map_err(|e| error(e.to_string()))?
        .key();
    let end = civil::DateTime::new(end_year, 1, 1, 0, 0, 0, 0)
        .and_then(|date| TimeZone::UTC.to_timestamp(date))
        .map_err(|e| error(e.to_string()))?
        .as_second();
    set.between_keys(start, end)
        .map_err(|e| error(e.to_string()))?
        .into_iter()
        .map(|occurrence| {
            Timestamp::from_second(occurrence.key())
                .map(|time| TimeZone::UTC.to_datetime(time))
                .map_err(|e| error(e.to_string()))
        })
        .collect()
}

/// Normalize date and date-time inputs to one recurrence frame. UTC here
/// carries source civil fields. DATE values use midnight.
fn utc_carrier_input(input: &str) -> Result<String, CalendarError> {
    fn stamp(value: &str) -> String {
        if value.len() == 8 {
            format!("{value}T000000Z")
        } else if value.ends_with('Z') {
            value.into()
        } else {
            format!("{value}Z")
        }
    }
    let mut start = None;
    let mut rules = Vec::new();
    for line in input.lines() {
        let (head, value) = line.split_once(':').ok_or_else(|| CalendarError {
            msg: "Invalid recurrence content line".into(),
        })?;
        match head.split(';').next().unwrap() {
            "DTSTART" => start = Some(format!("DTSTART:{}", stamp(value))),
            "RRULE" => rules.push(format!(
                "RRULE:{}",
                value
                    .split(';')
                    .map(|part| {
                        if let Some(until) = part.strip_prefix("UNTIL=") {
                            format!("UNTIL={}", stamp(until))
                        } else {
                            part.into()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(";")
            )),
            _ => {
                return Err(CalendarError {
                    msg: "Unexpected property in recurrence adapter".into(),
                })
            }
        }
    }
    let start = start.ok_or_else(|| CalendarError {
        msg: "Missing recurrence DTSTART".into(),
    })?;
    Ok(std::iter::once(start)
        .chain(rules)
        .collect::<Vec<_>>()
        .join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_compatibility_legacy_regressions() {
        for (input, count, first, last) in [
            ("DTSTART;VALUE=DATE:20200812\nRRULE:FREQ=WEEKLY;UNTIL=20210511T220000Z;INTERVAL=1;BYDAY=WE;WKST=MO", 39, "2020-08-12T00:00:00+00:00", "2021-05-05T00:00:00+00:00"),
            ("DTSTART;VALUE=DATE:20200701\nRRULE:FREQ=MONTHLY;UNTIL=20210303T090000Z;INTERVAL=1;BYDAY=1WE", 9, "2020-07-01T00:00:00+00:00", "2021-03-03T00:00:00+00:00"),
            ("DTSTART;VALUE=DATE:20201230T130000\nRRULE:FREQ=MONTHLY;UNTIL=20210825T120000Z;INTERVAL=1;BYDAY=-1WE", 8, "2020-12-30T13:00:00+00:00", "2021-07-28T13:00:00+00:00"),
            ("DTSTART:20210316T093000Z\nRRULE:FREQ=WEEKLY;UNTIL=20210511T093000Z;INTERVAL=1;BYDAY=TU;WKST=MO", 9, "2021-03-16T09:30:00+00:00", "2021-05-11T09:30:00+00:00"),
            ("DTSTART;VALUE=DATE:20211206\nRRULE:FREQ=YEARLY;UNTIL=20221205T230000Z;INTERVAL=1;BYMONTHDAY=6;BYMONTH=12", 1, "2021-12-06T00:00:00+00:00", "2021-12-06T00:00:00+00:00"),
        ] {
            let dates = expand(input, 2024).unwrap();
            assert_eq!(dates.len(), count, "{input}");
            assert_eq!(dates.first().unwrap().strftime("%Y-%m-%dT%H:%M:%S+00:00").to_string(), first, "{input}");
            assert_eq!(dates.last().unwrap().strftime("%Y-%m-%dT%H:%M:%S+00:00").to_string(), last, "{input}");
        }
    }

    #[test]
    fn calendar_compatibility_unending_rule_stops_at_window() {
        let dates = expand("DTSTART:20240101T090000Z\nRRULE:FREQ=YEARLY", 2027).unwrap();
        let dates: Vec<_> = dates.iter().map(|date| date.to_string()).collect();
        assert_eq!(
            dates,
            [
                "2024-01-01T09:00:00",
                "2025-01-01T09:00:00",
                "2026-01-01T09:00:00"
            ]
        );
    }

    #[test]
    fn calendar_compatibility_invalid_rules_are_rejected() {
        for input in [
            "DTSTART:20240101T090000Z\nRRULE:FREQ=INVALID",
            "DTSTART:invalid\nRRULE:FREQ=DAILY;COUNT=2",
            "DTSTART:20240101T090000Z\nRRULE:FREQ=WEEKLY;BYDAY=INVALID;COUNT=2",
        ] {
            assert!(expand(input, 2027).is_err(), "accepted {input}");
        }
    }

    #[test]
    fn calendar_compatibility_mismatched_dtstart_counts_as_first_occurrence() {
        // RFC 5545 leaves a mismatched DTSTART undefined. Accept it using
        // Occur's policy: include the start and let it consume one COUNT slot.
        let input = "DTSTART:20240102T090000Z\nRRULE:FREQ=WEEKLY;BYDAY=MO;COUNT=3";
        let days: Vec<_> = expand(input, 2025)
            .unwrap()
            .iter()
            .map(|date| date.day())
            .collect();
        assert_eq!(days, [2, 8, 15]);
    }
}
