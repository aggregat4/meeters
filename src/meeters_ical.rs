use crate::calendar_timezone::{
    compile_timezones, parse_tzid, resolve_wall_time, CalendarTimeZones,
};
use crate::ical_util::unescape_string;
use crate::recurrence;
use ical::parser::ical::component::{IcalCalendar, IcalEvent};
use ical::property::Property;
use jiff::{
    civil::{Date, DateTime},
    tz::TimeZone,
    Span, Timestamp, ZonedDateTime,
};
use regex::Regex;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;

use crate::domain::*;
use crate::ical_util::{
    find_param, find_property, find_property_value, is_ical_date, properties_to_string,
};

fn calendar_error(msg: impl Into<String>) -> CalendarError {
    CalendarError { msg: msg.into() }
}

fn property_value<'a>(prop: &'a Property, property_name: &str) -> Result<&'a str, CalendarError> {
    prop.value
        .as_deref()
        .ok_or_else(|| calendar_error(format!("missing value for {} property", property_name)))
}

fn first_param_value<'a>(prop: &'a Property, param_name: &str) -> Option<&'a str> {
    prop.params
        .as_ref()
        .and_then(|params| find_param(params, param_name))
        .and_then(|values| values.first())
        .map(String::as_str)
}

fn local_midnight(
    date: Date,
    tz: &TimeZone,
    context: &str,
) -> Result<ZonedDateTime, CalendarError> {
    tz.to_ambiguous_zoned_datetime(date.at(0, 0, 0, 0))
        .unambiguous()
        .map_err(|error| {
            calendar_error(format!(
                "cannot resolve local midnight for {context}: {error}"
            ))
        })
}

/// Parses datetimes of the format 'YYYYMMDDTHHMMSS'
///
/// See <https://tools.ietf.org/html/rfc5545#section-3.3.5>
fn parse_ical_datetime(
    datetime: &str,
    tz: &TimeZone,
    context: &str,
) -> Result<ZonedDateTime, CalendarError> {
    let local = DateTime::strptime("%Y%m%dT%H%M%S", datetime).map_err(|_| {
        calendar_error(format!(
            "Can't parse datetime string for {context}: {datetime}"
        ))
    })?;
    resolve_wall_time(tz, local, &format!("{context} datetime {datetime}"))
        .map(|instant| instant.to_zoned_datetime(tz.clone()))
}

/// If a property is a timestamp it can have 3 forms:
/// - a timestamp with an explicit timezone identifier (e.g. 20201102T235401 + "Europe/Berlin")
/// - a timestamp with no timezone specified (e.g. 20201102T235401)
/// - a timestamp in zulu time (UTC) (e.g. 20201102T235401Z)
///
/// See <https://tools.ietf.org/html/rfc5545#section-3.3.5>
fn extract_ical_source_datetime(
    prop: &Property,
    calendar_timezones: &CalendarTimeZones,
    local_tz: &TimeZone,
) -> Result<ZonedDateTime, CalendarError> {
    let date_time_str = property_value(prop, &prop.name)?;
    if let Some(tzid_value) = first_param_value(prop, "TZID") {
        // timestamp with an explicit timezone: YYYYMMDDTHHMMSS
        // We are assuming there is only one value in the TZID param
        let tzid = unescape_string(tzid_value);
        match parse_tzid(&tzid, calendar_timezones) {
            Ok(timezone) => parse_ical_datetime(date_time_str, &timezone, &prop.name),
            Err(e) => Err(calendar_error(format!(
                "error parsing TZID '{}' on {} property: {}",
                tzid, prop.name, e.msg
            ))),
        }
    } else if let Some(utc_datetime) = date_time_str.strip_suffix('Z') {
        parse_ical_datetime(utc_datetime, &TimeZone::UTC, &prop.name)
    } else {
        parse_ical_datetime(date_time_str, local_tz, &prop.name)
    }
}

fn extract_ical_datetime(
    prop: &Property,
    calendar_timezones: &CalendarTimeZones,
    local_tz: &TimeZone,
) -> Result<ZonedDateTime, CalendarError> {
    extract_ical_source_datetime(prop, calendar_timezones, local_tz)
        .map(|datetime| datetime.with_time_zone(local_tz.clone()))
}

/// Parses an ical date of the form YYYYMMDD with no timezone information into a datetime
/// with the provided timezone.
///
/// See <https://tools.ietf.org/html/rfc5545#section-3.3.4>
fn parse_ical_date_notz(date: &str, tz: &TimeZone) -> Result<ZonedDateTime, CalendarError> {
    let date = Date::strptime("%Y%m%d", date)
        .map_err(|error| calendar_error(format!("can't parse date {date:?}: {error}")))?;
    local_midnight(date, tz, "all-day event")
}

fn extract_ical_date(prop: &Property, local_tz: &TimeZone) -> Result<ZonedDateTime, CalendarError> {
    parse_ical_date_notz(property_value(prop, &prop.name)?, local_tz)
}

/// This encapsulates the logic for parsing DTSTART and DTEND ical properties.
/// It will detect whether an event is an all day event or not and it will convert the datetime to
/// the local timezone.
fn extract_start_end_time(
    ical_event: &IcalEvent,
    calendar_timezones: &CalendarTimeZones,
    local_tz: &TimeZone,
) -> Result<(ZonedDateTime, ZonedDateTime, bool), CalendarError> {
    // we assume that DTSTART is mandatory, the spec sort of says that but also mentions something called
    // a "METHOD", ignoring that
    let start_property = find_property(&ical_event.properties, "DTSTART")
        .ok_or_else(|| calendar_error("missing DTSTART property for event"))?;
    let end_property = find_property(&ical_event.properties, "DTEND");
    match first_param_value(start_property, "VALUE") {
        Some("DATE") => {
            let start_time = extract_ical_date(start_property, local_tz)?;
            match end_property {
                Some(p) => {
                    extract_ical_date(p, local_tz).map(|end_time| (start_time, end_time, true))
                }
                None => Ok((start_time.clone(), start_time, true)),
            }
        }
        None | Some("DATE-TIME") => {
            let end_property =
                end_property.ok_or_else(|| calendar_error("missing end time for an event"))?;
            let start_time = extract_ical_datetime(start_property, calendar_timezones, local_tz)?;
            let end_time = extract_ical_datetime(end_property, calendar_timezones, local_tz)?;
            Ok((start_time, end_time, false))
        }
        Some(value) => Err(calendar_error(format!(
            "invalid DTSTART VALUE parameter {value:?}"
        ))),
    }
}

pub(crate) fn parse_zoom_url(text: &str) -> Option<String> {
    static ZOOM_URL_REGEX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"https?://[^\s]*zoom.us/(j|my)/[^\s\n\r<>]+").unwrap());
    ZOOM_URL_REGEX
        .find(text)
        .map(|mat| mat.as_str().to_string())
}

pub fn convert_to_zoommtg(url: &str) -> Option<String> {
    static ZOOM_URL_CONVERT_REGEX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"https?://(?:(?P<company>[^.]+)\.)?zoom\.us/j/(?P<id>\d+)(?:\?pwd=(?P<pwd>[^&]+))?",
        )
        .unwrap()
    });
    ZOOM_URL_CONVERT_REGEX.captures(url).map(|caps| {
        let id = caps
            .name("id")
            .expect("zoom conversion regex must include an id capture")
            .as_str();
        let pwd = caps.name("pwd").map(|m| m.as_str()).unwrap_or("");
        if pwd.is_empty() {
            format!("zoommtg://zoom.us/join?confno={}", id)
        } else {
            format!("zoommtg://zoom.us/join?confno={}&pwd={}", id, pwd)
        }
    })
}

// See https://tools.ietf.org/html/rfc5545#section-3.6.1
fn parse_event(
    ical_event: &IcalEvent,
    calendar_timezones: &CalendarTimeZones,
    local_tz: &TimeZone,
    use_zoommtg: bool,
) -> Result<Event, CalendarError> {
    let summary = unescape_string(
        &find_property_value(&ical_event.properties, "SUMMARY").unwrap_or_default(),
    );
    let description = unescape_string(
        &find_property_value(&ical_event.properties, "DESCRIPTION").unwrap_or_default(),
    );
    let location = unescape_string(
        &find_property_value(&ical_event.properties, "LOCATION").unwrap_or_default(),
    );
    let (start_timestamp, end_timestamp, all_day) =
        extract_start_end_time(ical_event, calendar_timezones, local_tz)?; // ? short circuits the error
    let mut meeturl = parse_zoom_url(&location)
        .or_else(|| parse_zoom_url(&summary))
        .or_else(|| parse_zoom_url(&description));

    if use_zoommtg {
        if let Some(url) = meeturl {
            meeturl = Some(convert_to_zoommtg(&url).unwrap_or(url));
        }
    }

    Ok(Event {
        summary,
        description,
        location,
        meeturl,
        metadata: EventMetadata::empty(),
        all_day,
        start_timestamp,
        end_timestamp,
    })
}

/// Exchange may reference an all-day instance using a timezone-qualified
/// midnight rather than VALUE=DATE. Match its nominal date, not its instant.
fn all_day_reference_date(prop: &Property) -> Result<Date, CalendarError> {
    let value = property_value(prop, &prop.name)?;
    let date = if is_ical_date(prop) {
        value
    } else {
        value.strip_suffix("T000000").ok_or_else(|| {
            calendar_error(format!(
                "expected a date or local midnight for all-day {}",
                prop.name
            ))
        })?
    };
    Date::strptime("%Y%m%d", date)
        .map_err(|e| calendar_error(format!("invalid all-day {}: {e}", prop.name)))
}

/// The ordered starts and any end times explicitly set by an RDATE period.
type Occurrences = BTreeMap<ZonedDateTime, Option<ZonedDateTime>>;

fn rdate_occurrence(
    prop: &Property,
    value: &str,
    all_day: bool,
    calendar_timezones: &CalendarTimeZones,
    local_tz: &TimeZone,
) -> Result<(ZonedDateTime, Option<ZonedDateTime>), CalendarError> {
    let mut single = prop.clone();
    single.value = Some(value.into());
    match (first_param_value(prop, "VALUE"), all_day) {
        (Some("DATE"), true) => extract_ical_date(&single, local_tz).map(|start| (start, None)),
        (None | Some("DATE-TIME"), false) => {
            extract_ical_datetime(&single, calendar_timezones, local_tz).map(|start| (start, None))
        }
        (Some("PERIOD"), false) => {
            let (start, end) = value.split_once('/').ok_or_else(|| {
                calendar_error("RDATE period requires a start and an end or duration")
            })?;
            single.value = Some(start.into());
            let start = extract_ical_source_datetime(&single, calendar_timezones, local_tz)?;
            let end = if end.starts_with(['P', 'p', '+', '-']) {
                let duration: Span = end.parse().map_err(|error| {
                    calendar_error(format!("invalid RDATE period duration: {error}"))
                })?;
                if !duration.is_positive()
                    || duration.get_years() != 0
                    || duration.get_months() != 0
                {
                    return Err(calendar_error(
                        "RDATE period requires a positive duration in weeks, days, or time units",
                    ));
                }
                // Calendar days in a duration follow the occurrence's source timezone.
                start.checked_add(duration).map_err(|error| {
                    calendar_error(format!("RDATE period end out of range: {error}"))
                })?
            } else {
                single.value = Some(end.into());
                extract_ical_source_datetime(&single, calendar_timezones, local_tz)?
            };
            if end <= start {
                return Err(calendar_error("RDATE period end must be after its start"));
            }
            Ok((
                start.with_time_zone(local_tz.clone()),
                Some(end.with_time_zone(local_tz.clone())),
            ))
        }
        _ => Err(calendar_error(
            "RDATE value type must match the event's start",
        )),
    }
}

fn recurrence_year_in_window(value: &str, current_year: i16) -> bool {
    value
        .get(..4)
        .and_then(|year| year.parse::<i16>().ok())
        .is_some_and(|year| (current_year - 1..=current_year + 1).contains(&year))
}

/// Expand DTSTART, RRULE, RDATE and EXDATE within the evaluation year +/- one year.
/// DATE values retain their calendar date in the display timezone; UTC values
/// represent instants. Floating recurring datetimes use the display timezone.
/// For TZID values, expand wall-clock fields with TZID stripped and UNTIL
/// converted to the source timezone, then resolve each occurrence through the
/// original timezone. This preserves meeting wall times across DST changes.
fn parse_occurrences(
    properties: &[Property],
    parsed_event: &Event,
    custom_timezones: &CalendarTimeZones,
    local_tz: &TimeZone,
    current_year: i16,
) -> Result<Option<Occurrences>, CalendarError> {
    let has_rule = find_property(properties, "RRULE").is_some();
    let mut dates = properties
        .iter()
        .filter(|prop| prop.name == "RDATE")
        .peekable();
    let has_dates = dates.peek().is_some();
    let mut occurrences: Occurrences =
        expand_occurrences(properties, custom_timezones, local_tz, current_year)?
            .into_iter()
            .map(|datetime| (datetime, None))
            .collect();
    if !has_rule && has_dates {
        let start = find_property(properties, "DTSTART")
            .ok_or_else(|| calendar_error("missing DTSTART for recurring event"))?;
        if recurrence_year_in_window(property_value(start, "DTSTART")?, current_year) {
            occurrences.insert(parsed_event.start_timestamp.clone(), None);
        }
    }
    let all_day = parsed_event.all_day;
    for prop in dates {
        for value in property_value(prop, "RDATE")?.split(',') {
            let (start, end) = rdate_occurrence(prop, value, all_day, custom_timezones, local_tz)?;
            if recurrence_year_in_window(value, current_year) {
                // An explicit period supplies the duration for an existing start.
                let existing_end = occurrences.entry(start).or_default();
                if existing_end.is_none() {
                    *existing_end = end;
                }
            }
        }
    }
    let mut excluded_dates = HashSet::new();
    let mut exclusions = HashSet::new();
    for prop in properties.iter().filter(|p| p.name == "EXDATE") {
        for value in property_value(prop, "EXDATE")?.split(',') {
            let mut single = prop.clone();
            single.value = Some(value.into());
            if all_day {
                excluded_dates.insert(all_day_reference_date(&single)?);
                continue;
            }
            let date = if is_ical_date(&single) {
                extract_ical_date(&single, local_tz)?
            } else {
                extract_ical_datetime(&single, custom_timezones, local_tz)?
            };
            exclusions.insert(date.timestamp());
        }
    }
    occurrences.retain(|date, _| {
        !exclusions.contains(&date.timestamp()) && !excluded_dates.contains(&date.date())
    });
    Ok((has_rule || has_dates).then_some(occurrences))
}

fn expand_occurrences(
    properties: &[Property],
    custom_timezones: &CalendarTimeZones,
    local_tz: &TimeZone,
    current_year: i16,
) -> Result<Vec<ZonedDateTime>, CalendarError> {
    let (Some(dtstart), Some(rule)) = (
        find_property(properties, "DTSTART"),
        find_property(properties, "RRULE"),
    ) else {
        return Ok(vec![]);
    };
    let start_value = property_value(dtstart, "DTSTART")?;
    let source_tz = dtstart
        .params
        .as_ref()
        .and_then(|params| find_param(params, "TZID"))
        .map(|values| {
            let tzid = values
                .first()
                .ok_or_else(|| calendar_error("TZID parameter on DTSTART has no value"))?;
            parse_tzid(&unescape_string(tzid), custom_timezones).map_err(|error| {
                calendar_error(format!("error in timezone string parsing: {}", error.msg))
            })
        })
        .transpose()?;
    let all_day = is_ical_date(dtstart);
    let mut rule = rule.clone();
    let source_tz = if all_day || start_value.ends_with('Z') {
        TimeZone::UTC
    } else {
        let source = source_tz.unwrap_or_else(|| local_tz.clone());
        let value = property_value(&rule, "RRULE")?;
        rule.value = Some(
            value
                .split(';')
                .map(|part| {
                    let Some(until) = part
                        .strip_prefix("UNTIL=")
                        .and_then(|value| value.strip_suffix('Z'))
                    else {
                        return Ok(part.to_string());
                    };
                    let instant = DateTime::strptime("%Y%m%dT%H%M%S", until)
                        .and_then(|date| TimeZone::UTC.to_timestamp(date))
                        .map_err(|error| calendar_error(format!("invalid RRULE UNTIL: {error}")))?;
                    let local = source.to_datetime(instant);
                    Ok(format!("UNTIL={}", local.strftime("%Y%m%dT%H%M%S")))
                })
                .collect::<Result<Vec<_>, CalendarError>>()?
                .join(";"),
        );
        source
    };

    // Occur receives the civil fields after the source TZID is resolved.
    let dtstart = Property {
        params: None,
        ..dtstart.clone()
    };
    recurrence::expand(&properties_to_string(&[dtstart, rule]), current_year + 2)?
        .into_iter()
        .filter(|date| date.year() >= current_year - 1)
        .map(|date| {
            if all_day {
                local_midnight(date.date(), local_tz, "all-day RRULE occurrence")
            } else {
                resolve_wall_time(&source_tz, date, "RRULE occurrence")
                    .map(|instant| instant.to_zoned_datetime(local_tz.clone()))
            }
        })
        .collect()
}

type EventOverrides = HashMap<String, Vec<(IcalEvent, Event)>>;

/// Partitions the events into those that are modifying (i.e. they modify event instances of
/// recurring events) and non modifying events which are the base events we need to process without
/// all the modifying events.
fn partition_modifying_events(
    events: &[(IcalEvent, Event)],
    calendar_timezones: &CalendarTimeZones,
    local_tz: &TimeZone,
) -> Result<(EventOverrides, Vec<(IcalEvent, Event)>), CalendarError> {
    // Create a map of all modifying events so we can correct recurring occurrences later
    let mut modifying_events = EventOverrides::new();
    let mut non_modifying_events: Vec<(IcalEvent, Event)> = Vec::new();
    let mut non_modifying_event_uids = HashSet::new();
    // find_property_value(&ical_event.properties, "UID").unwrap();
    for (ical_event, event) in events {
        // presence of a RECURRENCE-ID property is the trigger to know this is a modifying event
        if let Some(recurrence_id_property) = find_property(&ical_event.properties, "RECURRENCE-ID")
        {
            if is_ical_date(recurrence_id_property) {
                extract_ical_date(recurrence_id_property, local_tz)?;
            } else {
                extract_ical_datetime(recurrence_id_property, calendar_timezones, local_tz)?;
            }
            let uid = find_property_value(&ical_event.properties, "UID").ok_or_else(|| {
                calendar_error(format!(
                    "missing UID for modifying event '{}'",
                    event.summary
                ))
            })?;
            modifying_events
                .entry(uid)
                .or_default()
                .push((ical_event.clone(), event.clone()));
        } else {
            let uid = find_property_value(&ical_event.properties, "UID").ok_or_else(|| {
                calendar_error(format!("missing UID for event '{}'", event.summary))
            })?;
            non_modifying_event_uids.insert(uid);
            non_modifying_events.push((ical_event.clone(), event.clone()));
        }
    }
    // We make sure that we only retain modifying events that actually modify a non-modifying event
    // if this is not the case then we assume that the modifying event is a full event on its own
    // and add it back to the modifying events collection.
    // This is something that can happen when someone gets forwarded a modified occurrence of an event
    // and _just_ that modified occurrence.
    for (modifying_uid, events) in &modifying_events {
        if !non_modifying_event_uids.contains(modifying_uid) {
            non_modifying_events.append(&mut events.clone())
        }
    }
    modifying_events
        .retain(|modifying_uid, _value| non_modifying_event_uids.contains(modifying_uid));
    Ok((modifying_events, non_modifying_events))
}

fn parse_calendar(text: &str) -> Result<Option<IcalCalendar>, CalendarError> {
    let mut reader = ical::IcalParser::new(text.as_bytes());
    match reader.next() {
        Some(result) => match result {
            Ok(calendar) => Ok(Some(calendar)),
            Err(e) => Err(CalendarError {
                msg: format!("error in ical parsing: {:?}", e),
            }),
        },
        None => Ok(None),
    }
}

fn parse_events(
    calendar: IcalCalendar,
    calendar_timezones: &CalendarTimeZones,
    local_tz: &TimeZone,
    use_zoommtg: bool,
) -> Result<Vec<(IcalEvent, Event)>, CalendarError> {
    calendar
        .events
        .into_iter()
        .map(
            |event| match parse_event(&event, calendar_timezones, local_tz, use_zoommtg) {
                Ok(parsed_event) => Ok((event, parsed_event)),
                Err(e) => Err(e),
            },
        )
        .collect::<Result<Vec<(IcalEvent, Event)>, CalendarError>>() // will fail on the first parse error and return an error
}

fn calculate_occurrences(
    ical_event: &IcalEvent,
    parsed_event: &Event,
    occurrences: Occurrences,
    modifying_events: &EventOverrides,
    calendar_timezones: &CalendarTimeZones,
    local_tz: &TimeZone,
) -> Result<Vec<Event>, CalendarError> {
    occurrences
        .into_iter()
        .map(|(datetime, explicit_end)| {
            // We need to figure out whether the occurrence can be used as such or whether it was changed by a modifying event
            // We assume that each ical_event that is a recurring event has a UID, otherwise the unwrap will fail here.
            // Needs more error handling?
            let occurrence_uid =
                find_property_value(&ical_event.properties, "UID").ok_or_else(|| {
                    calendar_error(format!(
                        "missing UID while calculating occurrences for '{}'",
                        parsed_event.summary
                    ))
                })?;
            if let Some(modifications) = modifying_events.get(&occurrence_uid) {
                for (modifying_ical_event, modifying_event) in modifications {
                    // since these modifying events are constructed before and are assumed to have a recurrence-id we just unwrap here
                    let recurrence_id_property =
                        find_property(&modifying_ical_event.properties, "RECURRENCE-ID")
                            .ok_or_else(|| {
                                calendar_error(format!(
                                    "missing RECURRENCE-ID for modifying event '{}'",
                                    modifying_event.summary
                                ))
                            })?;
                    let matches = if parsed_event.all_day {
                        datetime.date() == all_day_reference_date(recurrence_id_property)?
                    } else {
                        datetime
                            == extract_ical_datetime(
                                recurrence_id_property,
                                calendar_timezones,
                                local_tz,
                            )?
                    };
                    if matches {
                        // the modifying event has the same UID as our event and it has the same timestamp, so we return the modification instead
                        return Ok(modifying_event.clone());
                    }
                }
            }
            let end_time = if let Some(end) = explicit_end {
                end
            } else if parsed_event.all_day {
                let days = parsed_event.end_timestamp.date() - parsed_event.start_timestamp.date();
                let end_date = datetime.date().checked_add(days).map_err(|error| {
                    calendar_error(format!("all-day occurrence end out of range: {error}"))
                })?;
                local_midnight(end_date, local_tz, "all-day occurrence end")?
            } else {
                let duration = parsed_event
                    .end_timestamp
                    .duration_since(&parsed_event.start_timestamp);
                datetime.checked_add(duration).map_err(|error| {
                    calendar_error(format!("occurrence end out of range: {error}"))
                })?
            };
            Ok(Event {
                summary: parsed_event.summary.to_string(),
                description: parsed_event.description.to_string(),
                location: parsed_event.location.to_string(),
                meeturl: parsed_event.meeturl.clone(),
                metadata: parsed_event.metadata.clone(),
                all_day: parsed_event.all_day,
                start_timestamp: datetime,
                end_timestamp: end_time,
            })
        })
        .collect()
}

pub fn extract_events(
    text: &str,
    local_tz: &TimeZone,
    use_zoommtg: bool,
) -> Result<Vec<Event>, CalendarError> {
    extract_events_for_year(
        text,
        local_tz,
        use_zoommtg,
        local_tz.to_datetime(Timestamp::now()).year(),
    )
}

/// Use one evaluation year for both event expansion (year - 1 through year + 1)
/// and timezone transitions (year - 2 through year + 1). Keeping the clock at
/// the public entry point makes historical calendar fixtures reproducible.
fn extract_events_for_year(
    text: &str,
    local_tz: &TimeZone,
    use_zoommtg: bool,
    evaluation_year: i16,
) -> Result<Vec<Event>, CalendarError> {
    match parse_calendar(text)? {
        Some(calendar) => {
            let calendar_timezones = compile_timezones(crate::timezones::parse_ical_timezones(
                &calendar,
                evaluation_year,
            )?)?;
            let event_tuples = parse_events(calendar, &calendar_timezones, local_tz, use_zoommtg)?;
            // Events are either normal events (potentially recurring) or they are modifying events
            // that defines exceptions to recurrences of other events. We need to split these types out
            let (modifying_events, non_modifying_events) =
                partition_modifying_events(&event_tuples, &calendar_timezones, local_tz)?;
            // Calculate occurrences for recurring events
            non_modifying_events
                .into_iter()
                .map(|(ical_event, parsed_event)| {
                    let Some(occurrences) = parse_occurrences(
                        &ical_event.properties,
                        &parsed_event,
                        &calendar_timezones,
                        local_tz,
                        evaluation_year,
                    )?
                    else {
                        return Ok(vec![parsed_event]);
                    };
                    calculate_occurrences(
                        &ical_event,
                        &parsed_event,
                        occurrences,
                        &modifying_events,
                        &calendar_timezones,
                        local_tz,
                    )
                })
                // we now have replaced each event with a list of its occurrences
                .collect::<Result<Vec<Vec<Event>>, CalendarError>>()
                .map(|event_instances| {
                    event_instances.into_iter().flatten().collect() // flatmap that shit
                })
        }
        None => Ok(vec![]),
    }
}

#[cfg(test)]
#[path = "calendar_compatibility_tests.rs"]
mod calendar_compatibility;

#[cfg(test)]
mod tests {
    use super::*;

    // Historical recurrence regressions are covered through the production
    // adapter in recurrence::tests.

    #[test]
    fn test_zoom_url_conversion() {
        let url = "https://company.zoom.us/j/123456789?pwd=abcde";
        let converted = convert_to_zoommtg(url);
        assert_eq!(
            converted,
            Some("zoommtg://zoom.us/join?confno=123456789&pwd=abcde".to_string())
        );

        let url_no_pwd = "https://zoom.us/j/987654321";
        let converted_no_pwd = convert_to_zoommtg(url_no_pwd);
        assert_eq!(
            converted_no_pwd,
            Some("zoommtg://zoom.us/join?confno=987654321".to_string())
        );

        let non_zoom_url = "https://google.com";
        let converted_none = convert_to_zoommtg(non_zoom_url);
        assert_eq!(converted_none, None);
    }

    #[test]
    fn malformed_event_without_dtstart_returns_error() {
        let calendar = "BEGIN:VCALENDAR\n\
VERSION:2.0\n\
BEGIN:VEVENT\n\
UID:missing-dtstart\n\
SUMMARY:Missing DTSTART\n\
DTEND;TZID=Europe/Berlin:20260427T100000\n\
END:VEVENT\n\
END:VCALENDAR";

        let error =
            extract_events(calendar, &TimeZone::get("Europe/Berlin").unwrap(), false).unwrap_err();
        assert!(error.msg.contains("missing DTSTART"));
    }

    #[test]
    fn malformed_event_without_uid_returns_error() {
        let calendar = "BEGIN:VCALENDAR\n\
VERSION:2.0\n\
BEGIN:VEVENT\n\
SUMMARY:Missing UID\n\
DTSTART;TZID=Europe/Berlin:20260427T090000\n\
DTEND;TZID=Europe/Berlin:20260427T100000\n\
END:VEVENT\n\
END:VCALENDAR";

        let error =
            extract_events(calendar, &TimeZone::get("Europe/Berlin").unwrap(), false).unwrap_err();
        assert!(error.msg.contains("missing UID"));
    }

    #[test]
    fn malformed_event_with_unknown_tzid_returns_error() {
        let calendar = "BEGIN:VCALENDAR\n\
VERSION:2.0\n\
BEGIN:VEVENT\n\
UID:unknown-tzid\n\
SUMMARY:Unknown TZID\n\
DTSTART;TZID=Unknown/Timezone:20260427T090000\n\
DTEND;TZID=Unknown/Timezone:20260427T100000\n\
END:VEVENT\n\
END:VCALENDAR";

        let error =
            extract_events(calendar, &TimeZone::get("Europe/Berlin").unwrap(), false).unwrap_err();
        assert!(error.msg.contains("error parsing TZID"));
        assert!(error.msg.contains("Unknown/Timezone"));
    }

    #[test]
    fn malformed_event_with_invalid_dtstart_value_returns_error() {
        let calendar = "BEGIN:VCALENDAR\n\
VERSION:2.0\n\
BEGIN:VEVENT\n\
UID:invalid-dtstart\n\
SUMMARY:Invalid DTSTART\n\
DTSTART;TZID=Europe/Berlin:not-a-date\n\
DTEND;TZID=Europe/Berlin:20260427T100000\n\
END:VEVENT\n\
END:VCALENDAR";

        let error =
            extract_events(calendar, &TimeZone::get("Europe/Berlin").unwrap(), false).unwrap_err();
        assert!(error.msg.contains("Can't parse datetime"));
        assert!(error.msg.contains("DTSTART"));
    }

    #[test]
    fn malformed_timed_event_without_dtend_returns_error() {
        let calendar = "BEGIN:VCALENDAR\n\
VERSION:2.0\n\
BEGIN:VEVENT\n\
UID:missing-dtend\n\
SUMMARY:Missing DTEND\n\
DTSTART;TZID=Europe/Berlin:20260427T090000\n\
END:VEVENT\n\
END:VCALENDAR";

        let error =
            extract_events(calendar, &TimeZone::get("Europe/Berlin").unwrap(), false).unwrap_err();
        assert!(error.msg.contains("missing end time"));
    }

    #[test]
    fn malformed_event_with_invalid_value_parameter_returns_error() {
        let calendar = "BEGIN:VCALENDAR\n\
VERSION:2.0\n\
BEGIN:VEVENT\n\
UID:invalid-value\n\
SUMMARY:Invalid VALUE\n\
DTSTART;VALUE=DATETIME:20260427\n\
DTEND;VALUE=DATE:20260428\n\
END:VEVENT\n\
END:VCALENDAR";

        let error =
            extract_events(calendar, &TimeZone::get("Europe/Berlin").unwrap(), false).unwrap_err();
        assert!(error.msg.contains("VALUE parameter"));
        assert!(error.msg.contains("DATETIME"));
    }

    #[test]
    fn all_day_event_without_dtend_is_reported_for_that_day() {
        let calendar = "BEGIN:VCALENDAR\n\
VERSION:2.0\n\
BEGIN:VEVENT\n\
UID:single-day-all-day\n\
SUMMARY:Single day all-day\n\
DTSTART;VALUE=DATE:20260427\n\
END:VEVENT\n\
END:VCALENDAR";

        let events =
            extract_events(calendar, &TimeZone::get("Europe/Berlin").unwrap(), false).unwrap();

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].summary, "Single day all-day");
        assert!(events[0].all_day);
        assert_eq!(events[0].start_timestamp, events[0].end_timestamp);
    }

    #[test]
    fn malformed_recurrence_id_returns_error() {
        let calendar = "BEGIN:VCALENDAR\n\
VERSION:2.0\n\
BEGIN:VEVENT\n\
UID:recurring-event\n\
SUMMARY:Recurring event\n\
DTSTART;TZID=Europe/Berlin:20260427T090000\n\
DTEND;TZID=Europe/Berlin:20260427T100000\n\
RRULE:FREQ=DAILY;COUNT=2\n\
END:VEVENT\n\
BEGIN:VEVENT\n\
UID:recurring-event\n\
RECURRENCE-ID;TZID=Europe/Berlin:not-a-date\n\
SUMMARY:Broken modified occurrence\n\
DTSTART;TZID=Europe/Berlin:20260428T093000\n\
DTEND;TZID=Europe/Berlin:20260428T103000\n\
END:VEVENT\n\
END:VCALENDAR";

        let error =
            extract_events(calendar, &TimeZone::get("Europe/Berlin").unwrap(), false).unwrap_err();
        assert!(error.msg.contains("Can't parse datetime"));
    }

    // TODO: create a test case for this apple event in outlook custom timezone example:
    /*

    BEGIN:VCALENDAR
    METHOD:PUBLISH
    PRODID:Microsoft Exchange Server 2010
    VERSION:2.0
    X-WR-CALNAME:Calendar

    BEGIN:VTIMEZONE
    TZID:W. Europe Standard Time
    BEGIN:STANDARD
    DTSTART:16010101T030000
    TZOFFSETFROM:+0200
    TZOFFSETTO:+0100
    RRULE:FREQ=YEARLY;INTERVAL=1;BYDAY=-1SU;BYMONTH=10
    END:STANDARD
    BEGIN:DAYLIGHT
    DTSTART:16010101T020000
    TZOFFSETFROM:+0100
    TZOFFSETTO:+0200
    RRULE:FREQ=YEARLY;INTERVAL=1;BYDAY=-1SU;BYMONTH=3
    END:DAYLIGHT
    END:VTIMEZONE

    BEGIN:VTIMEZONE
    TZID:(UTC) Coordinated Universal Time
    BEGIN:STANDARD
    DTSTART:16010101T000000
    TZOFFSETFROM:+0000
    TZOFFSETTO:+0000
    END:STANDARD
    BEGIN:DAYLIGHT
    DTSTART:16010101T000000
    TZOFFSETFROM:+0000
    TZOFFSETTO:+0000
    END:DAYLIGHT
    END:VTIMEZONE

    BEGIN:VTIMEZONE
    TZID:Customized Time Zone
    BEGIN:STANDARD
    DTSTART:16010101T020000
    TZOFFSETFROM:-0700
    TZOFFSETTO:-0800
    RRULE:FREQ=YEARLY;INTERVAL=1;BYDAY=1SU;BYMONTH=11
    END:STANDARD
    BEGIN:DAYLIGHT
    DTSTART:16010101T020000
    TZOFFSETFROM:-0800
    TZOFFSETTO:-0700
    RRULE:FREQ=YEARLY;INTERVAL=1;BYDAY=2SU;BYMONTH=3
    END:DAYLIGHT
    END:VTIMEZONE

    BEGIN:VEVENT
    DESCRIPTION:Join us for the WWDC21 Apple Keynote broadcasting from Apple Pa
        rk. Watch it online at apple.com.
    UID:040000008200E00074C5B7101A82E0080000000043FB88505C5BD701000000000000000
        01000000041F5952E4CF15A44A138CAFC4CA230AC
    SUMMARY:WWDC21 Apple Keynote
    DTSTART;TZID=Customized Time Zone:20210607T100000
    DTEND;TZID=Customized Time Zone:20210607T120000
    CLASS:PUBLIC
    PRIORITY:5
    DTSTAMP:20210607T064729Z
    TRANSP:OPAQUE
    STATUS:CONFIRMED
    SEQUENCE:0
    LOCATION:apple.com/apple-events/event-stream/
    X-MICROSOFT-CDO-APPT-SEQUENCE:0
    X-MICROSOFT-CDO-BUSYSTATUS:BUSY
    X-MICROSOFT-CDO-INTENDEDSTATUS:BUSY
    X-MICROSOFT-CDO-ALLDAYEVENT:FALSE
    X-MICROSOFT-CDO-IMPORTANCE:1
    X-MICROSOFT-CDO-INSTTYPE:0
    X-MICROSOFT-DONOTFORWARDMEETING:FALSE
    X-MICROSOFT-DISALLOW-COUNTER:FALSE
    END:VEVENT
    END:VCALENDAR

        */

    /*
            Outlook timezone definition example

    BEGIN:VTIMEZONE
    TZID:W. Europe Standard Time
    BEGIN:STANDARD
    DTSTART:16010101T030000
    TZOFFSETFROM:+0200
    TZOFFSETTO:+0100
    RRULE:FREQ=YEARLY;INTERVAL=1;BYDAY=-1SU;BYMONTH=10
    END:STANDARD
    BEGIN:DAYLIGHT
    DTSTART:16010101T020000
    TZOFFSETFROM:+0100
    TZOFFSETTO:+0200
    RRULE:FREQ=YEARLY;INTERVAL=1;BYDAY=-1SU;BYMONTH=3
    END:DAYLIGHT
    END:VTIMEZONE
    BEGIN:VTIMEZONE
    TZID:UTC
    BEGIN:STANDARD
    DTSTART:16010101T000000
    TZOFFSETFROM:+0000
    TZOFFSETTO:+0000
    END:STANDARD
    BEGIN:DAYLIGHT
    DTSTART:16010101T000000
    TZOFFSETFROM:+0000
    TZOFFSETTO:+0000
    END:DAYLIGHT
    END:VTIMEZONE

        */
}
