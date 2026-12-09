#![allow(dead_code)]
#[path = "../../../src/calendar_timezone.rs"]
mod calendar_timezone;
#[path = "../../../src/domain.rs"]
mod domain;
#[path = "../../../src/ical_util.rs"]
mod ical_util;
#[path = "../../../src/recurrence.rs"]
mod recurrence;
#[path = "../../../src/timezones.rs"]
mod timezones;
#[path = "../../../src/windows_timezones.rs"]
mod windows_timezones;

use jiff::{
    tz::{AmbiguousOffset, TimeZone},
    Timestamp,
};
use std::collections::BTreeSet;
use timezones::TransitionTable;

fn offset_at(table: &TransitionTable, second: i64) -> i32 {
    table
        .transitions
        .iter()
        .rev()
        .find(|&&(onset, _)| onset <= second)
        .map_or(table.initial_offset, |&(_, offset)| offset)
}

fn timestamp(second: i64) -> Timestamp {
    Timestamp::from_second(second).unwrap()
}

fn check_zone(name: &str, table: &TransitionTable) -> (usize, usize) {
    let zone = calendar_timezone::compile_timezone(name, table).unwrap();
    let mut utc_samples = BTreeSet::from([0, 2_208_988_800]);
    let mut wall_samples = utc_samples.clone();
    let mut offsets = BTreeSet::from([table.initial_offset]);
    let mut before = table.initial_offset;
    for &(onset, after) in &table.transitions {
        utc_samples.extend([onset - 1, onset, onset + 1]);
        let first = onset + i64::from(before.min(after));
        let end = onset + i64::from(before.max(after));
        wall_samples.extend([first - 1, first, first + (end - first) / 2, end - 1, end]);
        offsets.insert(after);
        before = after;
    }

    for &second in &utc_samples {
        assert_eq!(
            zone.to_offset(timestamp(second)).seconds(),
            offset_at(table, second),
            "{name}: UTC second {second}",
        );
    }

    for &second in &wall_samples {
        let local = TimeZone::UTC.to_datetime(timestamp(second));
        let expected: Vec<_> = offsets
            .iter()
            .rev()
            .map(|&offset| second - i64::from(offset))
            .filter(|&instant| instant + i64::from(offset_at(table, instant)) == second)
            .collect();
        let ambiguous = zone.to_ambiguous_timestamp(local);
        let actual = match ambiguous.offset() {
            AmbiguousOffset::Unambiguous { .. } => {
                vec![ambiguous.unambiguous().unwrap().as_second()]
            }
            AmbiguousOffset::Gap { before, .. } => {
                let chosen = ambiguous.compatible().unwrap().as_second();
                assert_eq!(
                    chosen,
                    second - i64::from(before.seconds()),
                    "{name}: pre-transition offset at {local}",
                );
                vec![]
            }
            AmbiguousOffset::Fold { .. } => vec![
                ambiguous.earlier().unwrap().as_second(),
                ambiguous.later().unwrap().as_second(),
            ],
        };
        assert_eq!(actual, expected, "{name}: local time {local}");
    }

    (utc_samples.len(), wall_samples.len())
}

fn main() {
    let root =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/calendars");
    let mut zones = 0;
    let mut utc_samples = 0;
    let mut wall_samples = 0;
    let mut check = |name: &str, table: &TransitionTable| {
        let (utc, wall) = check_zone(name, table);
        zones += 1;
        utc_samples += utc;
        wall_samples += wall;
    };

    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|ext| ext != "ics") {
            continue;
        }
        let year = if path.file_name().unwrap() == "exchange_sanitized.ics" {
            2026
        } else {
            2024
        };
        let text = std::fs::read(&path).unwrap();
        let calendar = ical::IcalParser::new(text.as_slice())
            .next()
            .unwrap()
            .unwrap();
        for (name, table) in timezones::parse_ical_timezones(&calendar, year).unwrap() {
            check(&name, &table);
        }
    }

    check(
        "Synthetic half-hour transitions",
        &TransitionTable {
            initial_offset: -12600,
            transitions: vec![(1_700_000_000, -10800), (1_710_000_000, -12600)],
        },
    );
    println!("Passed: {zones} zones, {utc_samples} UTC samples, {wall_samples} local samples");
}
