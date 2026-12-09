# Deterministic calendar compatibility suite

Run the contracts with:

```sh
cargo test --locked calendar_compatibility
cargo test --locked calendar_timezone::tests
cargo test --locked timezones::tests
```

Most `.ics` files are synthetic. `exchange_sanitized.ics` is a user-reviewed,
sanitized real Exchange export; see its provenance below. Assertions
live in `src/calendar_compatibility_tests.rs`. They exercise calendar parsing,
timezone lookup/construction, recurrence expansion, exclusions and overrides
through `extract_events_for_year`, with a fixed evaluation year of **2024**.
Production still uses the current local year, captured once at entry.
Event expansion retains the existing 2023–2025 window; timezone construction
uses 2022–2025, retaining the latest earlier onset from each observance.

Expected UTC instants are handwritten.
Every event fixture checks count, ordered starts, ends, display timezone,
all-day status and summary. The New York/Berlin fixture also asserts displayed
wall times while the two regions change DST on different dates.

## Contracts covered

- Weekly local meetings across spring and autumn DST changes.
- Inclusive UTC UNTIL for a local recurrence crossing DST.
- COUNT, local EXDATE, UTC EXDATE and a moved RECURRENCE-ID instance.
- Last Wednesday of the month, December BYMONTH and evaluation-window bounds.
- All-day dates in a positive fractional-offset display timezone across New Year.
- Unknown Exchange-style TZID with a fixed offset and embedded definitions
  taking precedence over recognized IANA names.
- Exchange-style recurring observances, for meetings away from the transition.
- A directly constructed custom timezone: exact UTC transition boundaries and
  local gaps/folds, including the ordering of ambiguous instants.

CI reruns all three groups in separate processes under UTC, Europe/Berlin,
America/New_York and Asia/Kolkata. Tests do not change process-global TZ.
`cargo test --locked` retains the committed dependency and bundled Jiff
data versions. Review changes to expected instants when updating those versions.

## Fixed timezone regressions

These regressions run normally in CI:

| Test | Contract |
| --- | --- |
| `negative_fractional_offset` | `-0330` is minus 3 hours 30 minutes, so 09:00 local is 12:30 UTC |
| `exchange_transition_instant` | Onsets use TZOFFSETFROM; exact spring and autumn boundaries resolve correctly |

The transition fixture tests the parsed zone directly to isolate construction
from event recurrence. Timezone unit tests also cover signed minutes/seconds,
invalid offsets, non-recurring observances, and inclusive UTC UNTIL bounds with
positive and negative pre-transition offsets. Construction uses local onset
fields minus TZOFFSETFROM, independently of the viewer and host timezones.

## Additional edge-case contracts

- Missing local times use the pre-transition offset; repeated times choose the
  first instant. This applies to explicit datetimes and generated recurrences,
  following RFC 5545 section 3.3.5 and verified erratum 4271:
  https://www.rfc-editor.org/errata/eid4271
- IANA and custom European gaps/folds and a 30-minute Lord Howe gap are covered.
- Any nonzero number of observances is supported; an empty zone returns an error.
  A three-observance history verifies that ended DST rules stay ended.
- Observance RDATE lists and repeated RDATE properties supply transitions across
  multiple years. DTSTART and the last pre-window onset are retained as needed.
- All EXDATE properties and comma-separated values are resolved in their own
  timezone and matched by instant, after recurrence expansion. Tests distinguish
  the two instants in a fold, and exclude every occurrence without resurrecting
  the master event.
- Floating recurrences use the configured display timezone. A weekly meeting
  keeps its wall time across DST, including when a floating exception or
  override refers to one of its occurrences.
- Event RDATE values add timed or all-day occurrences, with or without RRULE.
  Duplicate starts merge, EXDATE removes added dates, and RECURRENCE-ID can
  move them. A PERIOD can set an explicit end or duration for an occurrence.

## Further coverage

The suite can be extended with anonymized real Exchange calendars and contracts for:

- End-to-end southern hemisphere recurrences and date-line changes.
- Broader malformed-input coverage and bounded expansion of unending rules.

## Sanitized real Exchange export

`exchange_sanitized.ics` was added with the owner's approval after review.
It contains 231 VEVENT components, 175 distinct synthetic UIDs, 50 event RRULEs,
57 RECURRENCE-ID components and one embedded timezone. Titles and identifiers
were replaced, and descriptions, locations and nonessential metadata removed.
Dates, recurrence patterns and offsets are retained intentionally. No original
calendar, source URL or identifier mapping is included.

The full fixture runs through `extract_events_for_year` with evaluation year 2026.
Tests independently enumerate a monthly timed series spanning DST, verify a moved
instance and all-day exclusions/overrides, and compare all normalized outputs
across four display timezones. This is not an independently verified snapshot of
every occurrence; it complements the small exact-output synthetic contracts.
The test lives in `calendar_compatibility`, so the host-timezone CI matrix also
runs it. Production does not read the fixture.

This export exposed Exchange all-day EXDATE and RECURRENCE-ID values encoded as
TZID-qualified local midnight. These now match the nominal calendar date instead
of an instant in the display timezone. `all_day_exchange_exceptions.ics` isolates
the fix; its test also checks standard VALUE=DATE references.

## Comparing recurrence engines

The end-to-end helpers now run each calendar with the test-only fork and production upstream
0.14.0, compare complete event outputs, then apply the existing handwritten
assertions. Direct timezone fixtures compare the transition tables too.
See [RRULE_COMPARISON.md](RRULE_COMPARISON.md) for adapter decisions, the discovered
malformed-BYDAY error-handling difference, and limits of the migration evidence.
