//! Events go into a SQLite database as JSON, and come back as they were.

use infrastore_core::{Event, Recorder, TimeSeriesError};
use serde::{Deserialize, Serialize};

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Solved {
    model: String,
    objective: Option<f64>,
}

impl Event for Solved {
    const NAME: &'static str = "Solved";
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Moved {
    step: usize,
}

impl Event for Moved {
    const NAME: &'static str = "Moved";
}

fn solved(objective: f64) -> Solved {
    Solved {
        model: "UC".into(),
        objective: Some(objective),
    }
}

#[test]
fn events_are_there_for_a_reader_while_the_recorder_is_open() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("events.sqlite");
    let recorder = Recorder::create(&path).unwrap();
    recorder.record(&solved(0.1)).unwrap();
    recorder.record(&Moved { step: 3 }).unwrap();
    let reader = Recorder::open(&path).unwrap();
    assert_eq!(reader.events::<Solved>().unwrap().len(), 1);
    recorder.record(&solved(f64::NAN)).unwrap();

    let events = reader.events::<Solved>().unwrap();
    assert!(events[0].timestamp <= events[1].timestamp);
    let events: Vec<_> = events.into_iter().map(|e| e.event).collect();
    let nothing = Solved {
        model: "UC".into(),
        objective: None,
    };
    assert_eq!(events, [solved(0.1), nothing]);
    assert_eq!(
        reader.events::<Moved>().unwrap()[0].event,
        Moved { step: 3 }
    );
    // Opened to read.
    assert!(reader.record(&Moved { step: 4 }).is_err());
}

#[test]
fn the_payload_can_be_queried_with_sql() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("events.sqlite");
    let recorder = Recorder::create(&path).unwrap();
    recorder.record(&solved(2.0)).unwrap();
    recorder.record(&solved(5.0)).unwrap();
    drop(recorder);
    let conn = rusqlite::Connection::open(&path).unwrap();
    let sql = "SELECT sum(payload ->> 'objective'), min(julianday(timestamp)) FROM events
               WHERE name = 'Solved'";
    let (sum, day): (f64, f64) = conn
        .query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap();
    assert_eq!(sum, 7.0);
    assert!(day > 2_460_000.0);
}

#[test]
fn it_does_not_replace_a_file() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("events.sqlite");
    assert!(Recorder::open(&path).is_err());
    Recorder::create(&path)
        .unwrap()
        .record(&solved(1.0))
        .unwrap();
    assert!(matches!(
        Recorder::create(&path),
        Err(TimeSeriesError::Io(_))
    ));
    let events = Recorder::open(&path).unwrap().events::<Solved>().unwrap();
    assert_eq!(events.len(), 1);
}
