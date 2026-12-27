//! `events`: what an `infrastore_core::Recorder` wrote, also while it still writes.

use std::path::Path;
use std::time::Duration;

use infrastore_core::{AnyEvent, Recorder};

use crate::output::{self, Format};

/// The seconds of `--interval`. Zero would keep a processor busy.
pub fn parse_interval(seconds: &str) -> Result<Duration, String> {
    let seconds: f64 = seconds.parse().map_err(|e| format!("{e}"))?;
    match Duration::try_from_secs_f64(seconds) {
        Ok(interval) if !interval.is_zero() => Ok(interval),
        _ => Err("must be a number of seconds above 0".into()),
    }
}

/// `format` is `None` unless it was given: the default here is `jsonl`.
pub fn run(
    path: &Path,
    names: &[String],
    last: Option<usize>,
    follow: bool,
    interval: Duration,
    format: Option<Format>,
) -> Result<(), String> {
    let format = format.unwrap_or(Format::Jsonl);
    if follow && format != Format::Jsonl {
        return Err(format!(
            "--follow writes one line for each event, so it needs -f jsonl, not {format}"
        ));
    }
    let mut seen = 0;
    let mut events = read(path, names, &mut seen)?;
    if let Some(last) = last {
        events.drain(..events.len().saturating_sub(last));
    }
    if format.is_json() {
        output::print_items(format, &events)?;
    } else {
        let headers = ["Timestamp", "Name", "Event"].map(String::from);
        let rows: Vec<Vec<String>> = events
            .into_iter()
            .map(|e| {
                let payload = serde_json::Value::Object(e.payload);
                vec![e.timestamp.to_rfc3339(), e.name, payload.to_string()]
            })
            .collect();
        output::print_rows(format, &headers, &rows)?;
    }
    if !follow {
        return Ok(());
    }
    loop {
        std::thread::sleep(interval);
        output::print_items(format, &read(path, names, &mut seen)?)?;
    }
}

/// The events since `seen`, which moves on. Opens the file each time: a reader that kept it open
/// would stop the recorder from tidying it up at the end.
fn read(path: &Path, names: &[String], seen: &mut i64) -> Result<Vec<AnyEvent>, String> {
    if !path.exists() {
        return Err(format!("events not found: {}", path.display()));
    }
    let mut events = Recorder::open(path)
        .and_then(|recorder| recorder.events_after(*seen))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if let Some(event) = events.last() {
        *seen = event.id;
    }
    events.retain(|e| names.is_empty() || names.contains(&e.name));
    Ok(events)
}
