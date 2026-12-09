//! Timezone resolution shared by calendar sources and the display.

use crate::domain::CalendarError;
use crate::timezones::{parse_standard_tz, TransitionTable};
use jiff::{civil, tz::TimeZone, Timestamp, ZonedDateTime};
use std::collections::HashMap;

pub(crate) type CalendarTimeZones = HashMap<String, TimeZone>;

/// Embedded VTIMEZONE definitions take precedence over named zones.
pub(crate) fn parse_tzid(
    tzid: &str,
    embedded: &CalendarTimeZones,
) -> Result<TimeZone, CalendarError> {
    if let Some(zone) = embedded.get(tzid) {
        return Ok(zone.clone());
    }
    parse_standard_tz(tzid).map_err(|msg| CalendarError { msg })
}

pub(crate) fn compile_timezones(
    zones: HashMap<String, TransitionTable>,
) -> Result<CalendarTimeZones, CalendarError> {
    zones
        .into_iter()
        .map(|(name, zone)| compile_timezone(&name, &zone).map(|timezone| (name, timezone)))
        .collect()
}

/// Choose the first occurrence in a fold and the prior offset in a gap.
pub(crate) fn resolve_wall_time(
    zone: &TimeZone,
    local: civil::DateTime,
    context: &str,
) -> Result<Timestamp, CalendarError> {
    zone.to_ambiguous_timestamp(local)
        .compatible()
        .map_err(|error| CalendarError {
            msg: format!("cannot resolve local datetime: {context}: {error}"),
        })
}

pub(crate) fn rfc3339(time: &ZonedDateTime) -> String {
    time.timestamp()
        .display_with_offset(time.offset())
        .to_string()
}

/// Jiff accepts custom transitions as TZif. Meeters' VTIMEZONE compiler has
/// already chosen the retained onsets and the preceding offset. The initial
/// and final offsets extend beyond that finite table.
pub(crate) fn compile_timezone(
    name: &str,
    table: &TransitionTable,
) -> Result<TimeZone, CalendarError> {
    let error = |message: &str| CalendarError {
        msg: format!("cannot compile calendar time zone {name}: {message}"),
    };
    let initial = table.initial_offset;
    let transitions = &table.transitions;
    if transitions.windows(2).any(|pair| pair[0].0 >= pair[1].0) {
        return Err(error("transition instants must be strictly increasing"));
    }

    let mut offsets = vec![initial];
    let mut types = HashMap::from([(initial, 0)]);
    let mut indices = Vec::with_capacity(transitions.len());
    for &(_, seconds) in transitions {
        let index = match types.get(&seconds) {
            Some(&index) => index,
            None => {
                let index = u8::try_from(offsets.len())
                    .map_err(|_| error("more than 256 distinct offsets"))?;
                offsets.push(seconds);
                types.insert(seconds, index);
                index
            }
        };
        indices.push(index);
    }

    let count = u32::try_from(transitions.len()).map_err(|_| error("too many transitions"))?;
    let mut bytes = Vec::new();
    // The compatibility block is a fixed offset. Jiff reads the 64-bit block.
    write_header(&mut bytes, 0, 1);
    write_type(&mut bytes, initial);
    bytes.extend(b"FIX\0");
    write_header(&mut bytes, count, offsets.len() as u32);
    for (timestamp, _) in transitions {
        bytes.extend(timestamp.to_be_bytes());
    }
    bytes.extend(indices);
    for seconds in offsets {
        write_type(&mut bytes, seconds);
    }
    bytes.extend(b"FIX\0\n\n");

    TimeZone::tzif(name, &bytes).map_err(|cause| error(&cause.to_string()))
}

fn write_header(bytes: &mut Vec<u8>, transitions: u32, types: u32) {
    bytes.extend(b"TZif2");
    bytes.extend([0; 15]);
    for count in [0_u32, 0, 0, transitions, types, 4] {
        bytes.extend(count.to_be_bytes());
    }
}

fn write_type(bytes: &mut Vec<u8>, offset: i32) {
    bytes.extend(offset.to_be_bytes());
    // Only the total offset is used by the adapter. Type 0 is the initial one.
    bytes.extend([0, 0]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_zone_reuses_offset_types_and_keeps_64_bit_transitions() {
        let start = 2_208_988_800; // 2040-01-01
        let interval = 86_400;
        let zone = compile_timezone(
            "Fixture",
            &TransitionTable {
                initial_offset: -1800,
                transitions: (0..300)
                    .map(|n| (start + n * interval, if n % 2 == 0 { 1800 } else { -1800 }))
                    .collect(),
            },
        )
        .unwrap();

        for (second, expected) in [
            (start - 1, -1800),
            (start, 1800),
            (start + 299 * interval, -1800),
            (start + 400 * interval, -1800),
        ] {
            assert_eq!(
                zone.to_offset(Timestamp::from_second(second).unwrap())
                    .seconds(),
                expected
            );
        }
    }

    #[test]
    fn wall_time_preserves_fractional_instants_before_the_epoch() {
        let datetime = Timestamp::new(-1, 500_000_000).unwrap();
        assert_eq!(
            resolve_wall_time(
                &TimeZone::UTC,
                TimeZone::UTC.to_datetime(datetime),
                "fixture"
            )
            .unwrap(),
            datetime
        );
    }
}
