//! A log of what a program does while it runs: events of the consumer's own types, each one row
//! of JSON in a SQLite database. The counterpart of the `Recorder` of InfrastructureSystems.jl,
//! which writes a file of JSON lines.
//!
//! A recorder has a database of its own. It is not part of a [`crate::Store`], and needs none.

use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, params};
use serde::{Serialize, de::DeserializeOwned};

use crate::error::{Result, TimeSeriesError};
use crate::metadata::open_read_only;

// `timestamp` is RFC 3339 in UTC, always with microseconds, so it sorts as text and SQLite's
// date functions read it.
const DDL: &str = "
CREATE TABLE events (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    timestamp TEXT NOT NULL,
    payload TEXT NOT NULL CHECK (json_valid(payload))
);
CREATE INDEX idx_events_name ON events (name);
";

/// Something to record. Its fields become the JSON payload.
///
/// JSON has no NaN or infinity: `serde_json` writes both as `null`. Make a number that can be
/// either an `Option<f64>`, or the event cannot be read back.
pub trait Event: Serialize {
    /// What the events of this type are filed under.
    const NAME: &'static str;
}

/// An event that was read back, and when it was recorded.
#[derive(Debug, Clone, PartialEq)]
pub struct Recorded<E> {
    pub timestamp: DateTime<Utc>,
    pub event: E,
}

/// Writes events to a SQLite database, or reads them from one.
///
/// Every event is committed on its own, so another process can follow a run, and a run that
/// crashes keeps what it recorded. Only a crash of the machine can lose the last events.
pub struct Recorder {
    conn: Connection,
}

impl Recorder {
    /// Make a new database. An existing file is an error, not replaced.
    pub fn create(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        // SQLite would open an existing file. It takes an empty one as a new database.
        std::fs::File::create_new(path)?;
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        // With a write-ahead log, a reader never blocks the writer, and `NORMAL` does not wait
        // for the disk at each commit.
        conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(DDL)?;
        Ok(Self { conn })
    }

    /// Open a database to read it, also while another recorder writes to it.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let conn = open_read_only(path.as_ref())?;
        conn.busy_timeout(Duration::from_secs(5))?;
        Ok(Self { conn })
    }

    pub fn record<E: Event>(&self, event: &E) -> Result<()> {
        let timestamp = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true);
        let payload = serde_json::to_string(event)?;
        self.conn
            .prepare_cached("INSERT INTO events (name, timestamp, payload) VALUES (?1, ?2, ?3)")?
            .execute(params![E::NAME, timestamp, payload])?;
        Ok(())
    }

    /// All events of one type, in the order in which they were recorded.
    pub fn events<E: Event + DeserializeOwned>(&self) -> Result<Vec<Recorded<E>>> {
        let mut select = self
            .conn
            .prepare_cached("SELECT timestamp, payload FROM events WHERE name = ?1 ORDER BY id")?;
        let mut rows = select.query([E::NAME])?;
        let mut events = vec![];
        while let Some(row) = rows.next()? {
            let timestamp: String = row.get(0)?;
            let timestamp = DateTime::parse_from_rfc3339(&timestamp).map_err(|e| {
                TimeSeriesError::IntegrityError(format!("bad timestamp '{timestamp}': {e}"))
            })?;
            events.push(Recorded {
                timestamp: timestamp.to_utc(),
                event: serde_json::from_str(row.get_ref(1)?.as_str().map_err(|e| {
                    TimeSeriesError::IntegrityError(format!("bad event payload: {e}"))
                })?)?,
            });
        }
        Ok(events)
    }
}
