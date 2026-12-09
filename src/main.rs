use std::collections::HashSet;
use std::thread;

use gtk::prelude::*;
use jiff::{tz::TimeZone, Span, Timestamp, ZonedDateTime};

use crate::calendar_source::CalendarSource;
use crate::config::Config;
use crate::domain::{CalendarError, Event, RefreshState};
use crate::CalendarMessages::{DayEvents, EventNotification, RefreshStateChanged};
use std::time::{SystemTime, UNIX_EPOCH};

mod calendar_source;
mod calendar_timezone;
mod cli;
mod config;
mod domain;
mod ews;
mod gui;
mod ical_util;
mod logging;
mod meeters_ical;
mod recurrence;
mod secrets;
mod timezones;
mod windows_timezones;

use std::sync::Arc;

fn get_events_for_interval(
    events: &[Event],
    start_time: &ZonedDateTime,
    end_time: &ZonedDateTime,
) -> Vec<Event> {
    let mut filtered_events = events
        .iter()
        .filter(|e| {
            if e.all_day && e.start_timestamp == e.end_timestamp {
                &e.start_timestamp >= start_time && &e.start_timestamp < end_time
            } else {
                &e.start_timestamp < end_time && &e.end_timestamp > start_time
            }
        })
        .cloned()
        .collect::<Vec<_>>();
    filtered_events.sort_by(|a, b| Ord::cmp(&a.start_timestamp, &b.start_timestamp));
    filtered_events
}

/// Number of refresh attempts kept in the in-memory tray log
const REFRESH_LOG_CAPACITY: usize = 100;

enum CalendarMessages {
    DayEvents(Vec<Vec<Event>>), // Vector of events for each day
    EventNotification(Event),
    RefreshStateChanged,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct EventNotificationKey {
    summary: String,
    meeturl: Option<String>,
    start_timestamp: Timestamp,
    end_timestamp: Timestamp,
}

fn event_notification_key(event: &Event) -> EventNotificationKey {
    EventNotificationKey {
        summary: event.summary.clone(),
        meeturl: event.meeturl.clone(),
        start_timestamp: event.start_timestamp.timestamp(),
        end_timestamp: event.end_timestamp.timestamp(),
    }
}

fn send_calendar_message(
    sender: &async_channel::Sender<CalendarMessages>,
    message: CalendarMessages,
) -> bool {
    if let Err(e) = sender.send_blocking(message) {
        log::error!("could not dispatch calendar message to GUI thread: {}", e);
        false
    } else {
        true
    }
}

fn events_to_notify<'a>(
    events: &'a [Event],
    now: Timestamp,
    warning_time_seconds: i64,
    notified_event_keys: &HashSet<EventNotificationKey>,
) -> Vec<&'a Event> {
    events
        .iter()
        .filter(|event| {
            let time_distance_from_now = event.start_timestamp.timestamp().duration_since(now);
            time_distance_from_now.as_secs() > 0
                && time_distance_from_now.as_secs() <= warning_time_seconds
                && !notified_event_keys.contains(&event_notification_key(event))
        })
        .collect()
}

fn calendar_day_boundaries(
    now: Timestamp,
    local_tz: &TimeZone,
    future_days: i32,
) -> Result<Vec<ZonedDateTime>, CalendarError> {
    let today = local_tz.to_datetime(now).date();
    let boundary = |offset| {
        let days = Span::new().try_days(offset)?;
        let date = today.checked_add(days)?;
        local_tz.to_zoned_datetime(date.at(0, 0, 0, 0))
    };
    let last_offset = i64::from(future_days) + 1;
    // Validate the far endpoint before walking the intervening days.
    let make_error = |error| CalendarError {
        msg: format!("calendar day window out of range: {error}"),
    };
    let end = boundary(last_offset).map_err(make_error)?;
    let mut boundaries = (0..last_offset)
        .map(boundary)
        .collect::<Result<Vec<_>, _>>()
        .map_err(make_error)?;
    boundaries.push(end);
    Ok(boundaries)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    match cli::parse_args(&std::env::args().skip(1).collect::<Vec<_>>()) {
        Ok(cli::Mode::Gui) => {}
        Ok(cli::Mode::Help) => {
            println!("{}", cli::HELP);
            return Ok(());
        }
        mode => {
            let result = match mode {
                Ok(cli::Mode::Calendar(date)) => cli::run(date),
                Err(error) => Err(error),
                _ => unreachable!(),
            };
            match result {
                Ok(json) => {
                    println!("{}", json);
                    return Ok(());
                }
                Err(error) => {
                    eprintln!("meeters: {}", error);
                    std::process::exit(1);
                }
            }
        }
    }
    logging::init_from_env();

    // Keep the existing public net.aggregat4.Meeters D-Bus service separate
    // from GApplication's single-instance registration.
    let application = gtk::Application::builder()
        .application_id("net.aggregat4.Meeters.Application")
        .build();
    application.register(None::<&gtk::gio::Cancellable>)?;
    if application.is_remote() {
        application.activate();
        return Ok(());
    }

    let config = Config::load()?;
    log::info!("local timezone configured as {}", config.local_tz_iana);

    let local_tz = config.local_tz;
    let calendar_source_config = config.calendar_source.clone();
    let show_event_notification = config.show_event_notification;
    let use_zoommtg = config.use_zoommtg;
    let polling_interval_ms = config.polling_interval_ms;
    let event_warning_time_seconds = config.event_warning_time_seconds;
    let future_days = config.future_days;
    let calendar_source_label = calendar_source_config.display_label();

    let refresh_state = Arc::new(std::sync::Mutex::new(RefreshState::new(
        REFRESH_LOG_CAPACITY,
        calendar_source_label,
    )));

    // Initialize GUI components
    let (indicator, window_manager, dbus_receiver) = gui::initialize_gui(
        &application,
        config.start_hour,
        config.end_hour,
        config.future_days,
        local_tz.clone(),
        Arc::clone(&refresh_state),
    )?;

    // Create a message passing channel so we can communicate safely with the main GUI thread from our worker thread
    let (events_sender, events_receiver) = async_channel::bounded::<CalendarMessages>(10);
    let (password_prompt_sender, password_prompt_receiver) =
        async_channel::bounded::<calendar_source::EwsPasswordPrompt>(1);
    let window_manager_clone = std::rc::Rc::clone(&window_manager);

    glib::MainContext::default().spawn_local(async move {
        while let Ok(event_message) = events_receiver.recv().await {
            match event_message {
                DayEvents(day_events) => {
                    // Update window manager with new events
                    {
                        let mut wm = window_manager_clone.borrow_mut();
                        wm.update_events(day_events.clone());
                    }

                    // Only show today's events in the indicator menu
                    let empty_events = Vec::new();
                    let today_events = day_events.first().unwrap_or(&empty_events);
                    gui::create_indicator_menu(
                        today_events,
                        &indicator,
                        &window_manager_clone.borrow().refresh_state_snapshot(),
                    );
                }
                EventNotification(event) => {
                    if show_event_notification {
                        gui::show_event_notification(event);
                    }
                }
                RefreshStateChanged => {
                    let today_events = {
                        let wm = window_manager_clone.borrow();
                        wm.today_events()
                    };
                    gui::create_indicator_menu(
                        &today_events,
                        &indicator,
                        &window_manager_clone.borrow().refresh_state_snapshot(),
                    );
                }
            }
        }
        log::warn!("calendar GUI message channel closed");
    });

    let window_manager_clone = std::rc::Rc::clone(&window_manager);
    let prompt_application = application.clone();
    glib::MainContext::default().spawn_local(async move {
        while let Ok(prompt) = password_prompt_receiver.recv().await {
            let parent = {
                let wm = window_manager_clone.borrow();
                wm.current_window.clone()
            };
            let password = gui::show_ews_password_dialog(
                &prompt_application,
                parent.as_ref(),
                &prompt.endpoint,
                &prompt.user,
                prompt.replacing_existing_password,
            )
            .await;
            if let Err(e) = prompt.response_sender.send(password) {
                log::warn!("could not return EWS password prompt result: {}", e);
            }
        }
        log::warn!("EWS password prompt channel closed");
    });

    // Handle D-Bus requests in the main GTK thread
    let window_manager_clone = std::rc::Rc::clone(&window_manager);

    glib::MainContext::default().spawn_local(async move {
        while let Ok((action, _)) = dbus_receiver.recv().await {
            let mut wm = window_manager_clone.borrow_mut();
            match action.as_str() {
                "show" => wm.show_window(),
                "close" => {
                    if let Some(window) = &wm.current_window {
                        window.hide();
                    }
                }
                "toggle" => wm.toggle_window(),
                _ => (),
            }
        }
        log::warn!("D-Bus GUI message channel closed");
    });

    // start the background thread for calendar work
    thread::spawn(move || {
        let calendar_source = CalendarSource::new(calendar_source_config, password_prompt_sender);
        let mut last_download_time = 0;
        let mut last_events: Vec<Event> = vec![];
        let mut notified_event_keys: HashSet<EventNotificationKey> = HashSet::new();
        loop {
            let current_time = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("Time must flow")
                .as_millis();
            if last_download_time == 0 || current_time - last_download_time > polling_interval_ms {
                last_download_time = current_time;
                let result = calendar_day_boundaries(Timestamp::now(), &local_tz, future_days)
                    .and_then(|boundaries| {
                        let events = calendar_source.fetch_events(
                            &local_tz,
                            use_zoommtg,
                            &boundaries[0],
                            boundaries
                                .last()
                                .expect("calendar has a final day boundary"),
                        )?;
                        Ok((events, boundaries))
                    });
                match result {
                    Ok((events, boundaries)) => {
                        {
                            let mut state = refresh_state.lock().unwrap();
                            state.record_success(events.len());
                        }
                        log::info!("successfully got {} events", events.len());

                        let day_events: Vec<_> = boundaries
                            .windows(2)
                            .map(|ends| get_events_for_interval(&events, &ends[0], &ends[1]))
                            .collect();

                        // Store today's events for notifications
                        last_events = day_events[0].clone();
                        let todays_event_keys = last_events
                            .iter()
                            .map(event_notification_key)
                            .collect::<HashSet<_>>();
                        notified_event_keys.retain(|key| todays_event_keys.contains(key));

                        if !send_calendar_message(&events_sender, DayEvents(day_events)) {
                            break;
                        }
                    }
                    Err(e) => {
                        {
                            let mut state = refresh_state.lock().unwrap();
                            state.record_failure(e.msg.clone());
                        }
                        if !send_calendar_message(&events_sender, RefreshStateChanged) {
                            break;
                        }
                        log::error!("error getting events: {}", e.msg);
                    }
                }
            }
            // Notify once for each event that starts within the configured warning window.
            let now = Timestamp::now();
            let immediate_upcoming_events = events_to_notify(
                &last_events,
                now,
                event_warning_time_seconds,
                &notified_event_keys,
            );
            for immediate_upcoming_event in immediate_upcoming_events {
                if !send_calendar_message(
                    &events_sender,
                    EventNotification(immediate_upcoming_event.clone()),
                ) {
                    return;
                }
                notified_event_keys.insert(event_notification_key(immediate_upcoming_event));
            }
            thread::sleep(std::time::Duration::from_secs(5));
        }
    });

    // Run the GUI main loop
    gui::run_gui_main_loop(&application);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn berlin_datetime(year: i16, month: i8, day: i8, hour: i8, minute: i8) -> ZonedDateTime {
        TimeZone::get("Europe/Berlin")
            .unwrap()
            .to_zoned_datetime(jiff::civil::date(year, month, day).at(hour, minute, 0, 0))
            .unwrap()
    }

    fn event(summary: &str, start_timestamp: ZonedDateTime, end_timestamp: ZonedDateTime) -> Event {
        Event {
            summary: summary.to_string(),
            description: String::new(),
            location: String::new(),
            meeturl: None,
            metadata: domain::EventMetadata::empty(),
            all_day: false,
            start_timestamp,
            end_timestamp,
        }
    }

    fn all_day_event(
        summary: &str,
        start_timestamp: ZonedDateTime,
        end_timestamp: ZonedDateTime,
    ) -> Event {
        Event {
            all_day: true,
            ..event(summary, start_timestamp, end_timestamp)
        }
    }

    fn filter_summaries(events: Vec<Event>) -> Vec<String> {
        let start = berlin_datetime(2026, 4, 27, 0, 0);
        let end = berlin_datetime(2026, 4, 28, 0, 0);

        get_events_for_interval(&events, &start, &end)
            .into_iter()
            .map(|event| event.summary)
            .collect()
    }

    #[test]
    fn calendar_day_window_uses_the_configured_date_and_civil_midnights() {
        let now = "2024-03-10T07:30:00Z".parse().unwrap();
        let zone = TimeZone::get("America/Vancouver").unwrap();
        let boundaries = calendar_day_boundaries(now, &zone, 1).unwrap();
        let utc: Vec<_> = boundaries.iter().map(|day| day.timestamp()).collect();
        assert_eq!(
            utc,
            [
                "2024-03-09T08:00:00Z".parse::<Timestamp>().unwrap(),
                "2024-03-10T08:00:00Z".parse().unwrap(),
                "2024-03-11T07:00:00Z".parse().unwrap(),
            ]
        );
    }

    #[test]
    fn interval_filter_includes_events_starting_at_interval_start() {
        let summaries = filter_summaries(vec![event(
            "starts at boundary",
            berlin_datetime(2026, 4, 27, 0, 0),
            berlin_datetime(2026, 4, 27, 1, 0),
        )]);

        assert_eq!(summaries, vec!["starts at boundary"]);
    }

    #[test]
    fn interval_filter_excludes_events_ending_at_interval_start() {
        let summaries = filter_summaries(vec![event(
            "ends at boundary",
            berlin_datetime(2026, 4, 26, 23, 0),
            berlin_datetime(2026, 4, 27, 0, 0),
        )]);

        assert!(summaries.is_empty());
    }

    #[test]
    fn interval_filter_excludes_events_starting_at_interval_end() {
        let summaries = filter_summaries(vec![event(
            "starts after day",
            berlin_datetime(2026, 4, 28, 0, 0),
            berlin_datetime(2026, 4, 28, 1, 0),
        )]);

        assert!(summaries.is_empty());
    }

    #[test]
    fn interval_filter_includes_events_crossing_midnight_into_interval() {
        let summaries = filter_summaries(vec![event(
            "crosses midnight",
            berlin_datetime(2026, 4, 26, 23, 30),
            berlin_datetime(2026, 4, 27, 0, 30),
        )]);

        assert_eq!(summaries, vec!["crosses midnight"]);
    }

    #[test]
    fn interval_filter_includes_events_crossing_midnight_out_of_interval() {
        let summaries = filter_summaries(vec![event(
            "crosses out",
            berlin_datetime(2026, 4, 27, 23, 30),
            berlin_datetime(2026, 4, 28, 0, 30),
        )]);

        assert_eq!(summaries, vec!["crosses out"]);
    }

    #[test]
    fn interval_filter_includes_single_day_zero_duration_all_day_events() {
        let summaries = filter_summaries(vec![all_day_event(
            "all day",
            berlin_datetime(2026, 4, 27, 0, 0),
            berlin_datetime(2026, 4, 27, 0, 0),
        )]);

        assert_eq!(summaries, vec!["all day"]);
    }

    #[test]
    fn interval_filter_excludes_all_day_events_at_the_next_day_boundary() {
        let midnight = berlin_datetime(2026, 4, 28, 0, 0);
        let summaries =
            filter_summaries(vec![all_day_event("tomorrow", midnight.clone(), midnight)]);

        assert!(summaries.is_empty());
    }

    #[test]
    fn interval_filter_sorts_events_by_start_time() {
        let summaries = filter_summaries(vec![
            event(
                "later",
                berlin_datetime(2026, 4, 27, 11, 0),
                berlin_datetime(2026, 4, 27, 12, 0),
            ),
            event(
                "earlier",
                berlin_datetime(2026, 4, 27, 9, 0),
                berlin_datetime(2026, 4, 27, 10, 0),
            ),
        ]);

        assert_eq!(summaries, vec!["earlier", "later"]);
    }

    #[test]
    fn notification_candidate_selects_next_event_inside_warning_window() {
        let now = berlin_datetime(2026, 4, 27, 9, 0).timestamp();
        let candidate = event(
            "candidate",
            berlin_datetime(2026, 4, 27, 9, 0)
                .checked_add(jiff::SignedDuration::from_secs(30))
                .unwrap(),
            berlin_datetime(2026, 4, 27, 9, 30),
        );
        let too_late = event(
            "too late",
            berlin_datetime(2026, 4, 27, 9, 2),
            berlin_datetime(2026, 4, 27, 9, 30),
        );

        let events = vec![candidate, too_late];
        let notified_event_keys = HashSet::new();
        let selected = events_to_notify(&events, now, 60, &notified_event_keys);

        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].summary, "candidate");
    }

    #[test]
    fn notification_candidates_include_same_start_time_events() {
        let now = berlin_datetime(2026, 4, 27, 9, 0).timestamp();
        let first = event(
            "first",
            berlin_datetime(2026, 4, 27, 9, 0)
                .checked_add(jiff::SignedDuration::from_secs(30))
                .unwrap(),
            berlin_datetime(2026, 4, 27, 9, 30),
        );
        let second = event(
            "second",
            berlin_datetime(2026, 4, 27, 9, 0)
                .checked_add(jiff::SignedDuration::from_secs(30))
                .unwrap(),
            berlin_datetime(2026, 4, 27, 10, 0),
        );
        let events = vec![first, second];
        let notified_event_keys = HashSet::new();

        let selected = events_to_notify(&events, now, 60, &notified_event_keys);
        let summaries = selected
            .into_iter()
            .map(|event| event.summary.as_str())
            .collect::<Vec<_>>();

        assert_eq!(summaries, vec!["first", "second"]);
    }

    #[test]
    fn notification_candidates_skip_already_notified_event() {
        let now = berlin_datetime(2026, 4, 27, 9, 0).timestamp();
        let already_notified = event(
            "already notified",
            berlin_datetime(2026, 4, 27, 9, 0)
                .checked_add(jiff::SignedDuration::from_secs(30))
                .unwrap(),
            berlin_datetime(2026, 4, 27, 9, 30),
        );
        let notified_event_keys = HashSet::from([event_notification_key(&already_notified)]);
        let events = vec![already_notified];

        let selected = events_to_notify(&events, now, 60, &notified_event_keys);

        assert!(selected.is_empty());
    }
}
