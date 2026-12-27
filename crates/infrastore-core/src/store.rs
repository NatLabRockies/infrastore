//! High-level `Store` composing the storage backend and metadata store.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use sha2::{Digest, Sha256};

use crate::error::{Result, TimeSeriesError};
use crate::hash::array_hash;
use crate::metadata::{
    AssociationIdentity, Endpoint, MetadataFilter, MetadataStore, NullablePeriodIdentity, Owner,
    PARENT_CHILD_TABLE, ParentChildAssociation, ParentChildFilter, SUPPLEMENTAL_ATTRIBUTE_TABLE,
    SeriesFamily, SharedSetCache, SupplementalAttributeAssociation, SupplementalAttributeFilter,
    SupplementalAttributeSummaryRow, TypeMatch, hash_is_referenced_in_tx,
};
use crate::reader::{ForecastReader, StaticReader};
use crate::storage::common::element_block_bytes;
use crate::storage::{
    ArrayLayout, ArrayLocation, CompactionReport, Compression, Hdf5Backend, IntegrityReport,
    MemoryBackend, PackGroup, StorageBackend, check_dtype, slice_axis, write_window_block,
};
use crate::types::array::{Dtype, TypedArray};
use crate::types::element_type::ElementType;
use crate::types::id::TimeSeriesId;
use crate::types::key::KeyIdentity;
use crate::types::metadata::{Features, OwnerCategory, TimeSeriesMetadata, validate_features};
use crate::types::period::Period;
use crate::types::time_reference::{TimeRange, TimeReference};
use crate::types::time_series::{
    Descriptors, Deterministic, NonSequentialTimeSeries, PersistentTimeSeries, Probabilistic,
    Scenarios, SingleTimeSeries, TimeSeriesData, TimeSeriesType, compute_h,
};
use crate::write_buffer::{PoolKey, WriteBuffer, pool_key, put_block};

#[derive(Debug, Clone, Default)]
pub struct ListFilter {
    pub owner_id: Option<i64>,
    pub owner_category: Option<OwnerCategory>,
    pub owner_type: Option<String>,
    /// Type filter, interpreted by [`TimeSeriesType::accepts`]: `Deterministic`
    /// spans both of its concrete storage forms (so a transformed
    /// `DeterministicSingleTimeSeries` is included), every other type matches
    /// only itself. Rows keep their stored type in
    /// [`TimeSeriesMetadata::time_series_type`], so a caller that cares which
    /// form it got can still tell.
    pub time_series_type: Option<TimeSeriesType>,
    pub name: Option<String>,
    /// SQLite `GLOB` pattern on the name (case-sensitive; `*` and `?`
    /// wildcards). Applied in addition to `name` when both are set.
    pub name_glob: Option<String>,
    /// Exact, case-sensitive match on [`TimeSeriesMetadata::component_field`] —
    /// "every series that varies this field", across owners or scoped to one.
    ///
    /// It is a descriptor, not part of a series' identity, so this narrows a
    /// listing but never addresses a single row on its own: one component may
    /// carry several series for one field, distinguished by name or features.
    /// A row that declares no `component_field` matches no value at all, so
    /// this cannot be used to find the rows that left it unset.
    pub component_field: Option<String>,
    /// Coherence predicate on the timestamp spelling: `Some(true)` keeps only
    /// the [`TimeReference::Zoneless`] series, `Some(false)` keeps everything
    /// that accepts a zoned query bound — the three zoned spellings *and* the
    /// rows that left the reference unset.
    ///
    /// This is the constructive half of the mixed-selection rules. A selection
    /// that spans both groups has no single valid time bound and no single
    /// spelling for a shared timestamp axis, so [`Store::read_by_ids_range`],
    /// a [`Store::read_by_ids`] whose window names a start, and
    /// [`Store::build_static_reader`] reject it; this is how a caller builds a
    /// coherent one instead. It is deliberately a binary predicate rather than
    /// an exact match on a reference: the unset rows are part of the zoned
    /// group, and an exact match cannot express that (see
    /// [`Self::component_field`] for the same trap).
    pub zoneless: Option<bool>,
    pub resolution: Option<Period>,
    /// Exact match on a static series' own `initial_timestamp`.
    ///
    /// With [`Self::resolution`] and [`Self::length`] this completes the grid
    /// triple, which is what makes it possible to *select* a coherent cohort
    /// rather than only to be refused a divergent one. Two `SingleTimeSeries`
    /// on different owners may share a name and a resolution and still start at
    /// different instants — perfectly legal, since the catalog files them under
    /// distinct owners — and a [`StaticReader`] over both cannot be built. This
    /// is the constructive remedy, in the same role
    /// [`Self::zoneless`](Self::zoneless) plays for the spelling rule.
    ///
    /// Distinct from [`Store::build_static_reader_over`]'s window, which the
    /// two answer different questions: a window sweeps a named span across
    /// whatever matched, letting each column read at an offset of its own; this
    /// matches only the series that already begin here. Use the window when the
    /// ragged series should all take part, the filter when they should not.
    ///
    /// Matched on the instant, so the spelling a row was written in does not
    /// affect it. Rows with no `initial_timestamp` — the two irregular types —
    /// match no value at all, the same SQL-equality trap
    /// [`Self::component_field`] documents.
    pub initial_timestamp: Option<chrono::DateTime<chrono::Utc>>,
    /// Exact match on the stored array's first axis. For a static series that is
    /// its step count, the third of the grid triple; see
    /// [`Self::initial_timestamp`]. For a forecast it is *not* the window count:
    /// horizon steps for `Deterministic`, percentiles for `Probabilistic`,
    /// scenarios for `Scenarios`, and the source series' step count for
    /// `DeterministicSingleTimeSeries`. [`Store::build_forecast_reader`] refuses
    /// it for that reason.
    pub length: Option<usize>,
    pub interval: Option<Period>,
    pub features: Option<Features>,
    /// Whether `features` names the series' *whole* feature set rather than a
    /// subset it must contain.
    ///
    /// A listing matches features as a subset — the useful default for "every
    /// series tagged `scenario=high`". An existence check posed against a
    /// complete identity wants the other rule, or a series carrying an extra
    /// feature would answer yes to a question about a series that does not
    /// exist. Exact matching is a hash equality on an indexed column, so it is
    /// the cheaper of the two.
    pub features_exact: bool,
}

impl ListFilter {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn owner_id(mut self, id: i64) -> Self {
        self.owner_id = Some(id);
        self
    }
    pub fn owner_category(mut self, c: OwnerCategory) -> Self {
        self.owner_category = Some(c);
        self
    }
    pub fn owner_type(mut self, t: impl Into<String>) -> Self {
        self.owner_type = Some(t.into());
        self
    }
    pub fn time_series_type(mut self, t: TimeSeriesType) -> Self {
        self.time_series_type = Some(t);
        self
    }
    pub fn name(mut self, n: impl Into<String>) -> Self {
        self.name = Some(n.into());
        self
    }
    pub fn name_glob(mut self, pattern: impl Into<String>) -> Self {
        self.name_glob = Some(pattern.into());
        self
    }
    pub fn component_field(mut self, field: impl Into<String>) -> Self {
        self.component_field = Some(field.into());
        self
    }
    /// Keep only the series whose grid starts at `initial_timestamp`. See
    /// [`Self::initial_timestamp`].
    pub fn initial_timestamp(mut self, initial_timestamp: chrono::DateTime<chrono::Utc>) -> Self {
        self.initial_timestamp = Some(initial_timestamp);
        self
    }
    /// Keep only the series of exactly `length` timesteps. See
    /// [`Self::initial_timestamp`].
    pub fn length(mut self, length: usize) -> Self {
        self.length = Some(length);
        self
    }
    /// Keep only the zoneless series (`true`) or only those that accept a zoned
    /// bound (`false`). See [`Self::zoneless`].
    pub fn zoneless(mut self, zoneless: bool) -> Self {
        self.zoneless = Some(zoneless);
        self
    }
    pub fn resolution(mut self, r: impl Into<Period>) -> Self {
        self.resolution = Some(r.into());
        self
    }
    pub fn interval(mut self, i: impl Into<Period>) -> Self {
        self.interval = Some(i.into());
        self
    }
    /// Match `features` as the series' *whole* feature set rather than a
    /// subset it must contain. See [`Self::features_exact`] on the struct for
    /// when each rule is the right one.
    pub fn exact_features(mut self, f: Features) -> Self {
        self.features = Some(f);
        self.features_exact = true;
        self
    }
    pub fn features(mut self, f: Features) -> Self {
        self.features = Some(f);
        self
    }
}

impl From<ListFilter> for MetadataFilter {
    fn from(value: ListFilter) -> Self {
        MetadataFilter {
            owner_id: value.owner_id,
            owner_category: value.owner_category,
            owner_type: value.owner_type,
            time_series_type: value.time_series_type.map(TypeMatch::Requested),
            name: value.name,
            name_glob: value.name_glob,
            component_field: value.component_field,
            zoneless: value.zoneless,
            resolution: value.resolution,
            resolution_identity: None,
            initial_timestamp: value.initial_timestamp,
            length: value.length,
            interval: value.interval,
            interval_identity: None,
            features_hash: if value.features_exact {
                Some(crate::hash::features_hash(
                    value.features.as_ref().unwrap_or(&Features::new()),
                ))
            } else {
                None
            },
            features: if value.features_exact {
                None
            } else {
                value.features
            },
            // `ListFilter` has no id predicate by design; by-id reads are point
            // lookups with their own entry points.
            ids: None,
        }
    }
}

/// The slice of one association a read asks for, in the terms its caller thinks
/// in: where to start, and how much to take from there.
/// [`Store::read_by_id`] resolves it against the row's own grid.
///
/// `len` counts timesteps and belongs to the static types; `count` counts
/// windows and belongs to the forecasts. Neither means anything for the other
/// family, so supplying the wrong one is an error rather than an argument the
/// store quietly drops. Every field unset reads the whole series.
///
/// A window is *checked* where a [`TimeRange`] is clamped, and that is the
/// reason it exists. A range says "whatever lies between these bounds", so a
/// bound past the end of the series is a smaller answer; a window says "these
/// exact steps", so it is a mistake. A caller that asked for 24 steps and
/// silently got 3 has a bug the store can see and the caller cannot. Checking it
/// here also spares every binding its own copy of this arithmetic, off a row it
/// would have to fetch first.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReadWindow {
    /// First timestamp to read; the series' own start when unset. For a
    /// forecast this is a window boundary, `initial_timestamp + k·interval`.
    pub start: Option<chrono::DateTime<chrono::Utc>>,
    /// Whether `start` was written without a zone, exactly as on
    /// [`TimeRange`]: the bound has to be spelled the way the series is.
    pub zoneless: bool,
    /// Timesteps to read from `start` (static types); to the end when unset.
    pub len: Option<usize>,
    /// Forecast windows to read from `start`; to the end when unset.
    pub count: Option<usize>,
}

impl ReadWindow {
    /// The whole series — what a read with no slicing asks for.
    pub fn full() -> Self {
        Self::default()
    }

    /// A zoned start, the native Rust spelling. Chain [`Self::with_len`] or
    /// [`Self::with_count`].
    pub fn from(start: chrono::DateTime<chrono::Utc>) -> Self {
        Self {
            start: Some(start),
            ..Self::default()
        }
    }

    /// Take `len` timesteps (a static series).
    pub fn with_len(mut self, len: usize) -> Self {
        self.len = Some(len);
        self
    }

    /// Take `count` windows (a forecast).
    pub fn with_count(mut self, count: usize) -> Self {
        self.count = Some(count);
        self
    }

    /// Whether this asks for the whole series, in which case the read skips the
    /// grid arithmetic entirely and hands the array back whole.
    fn is_full(&self) -> bool {
        self.start.is_none() && self.len.is_none() && self.count.is_none()
    }

    /// The [`TimeRange`] this window names on `meta`'s grid, or `None` for a
    /// whole-series read. Errors — rather than clamping — when the start is off
    /// the grid or the requested extent runs past the end.
    fn resolve(&self, meta: &TimeSeriesMetadata) -> Result<Option<TimeRange>> {
        if self.is_full() {
            return Ok(None);
        }
        let range = match meta.time_series_type {
            TimeSeriesType::SingleTimeSeries => self.resolve_single(meta),
            TimeSeriesType::NonSequentialTimeSeries | TimeSeriesType::PersistentTimeSeries => {
                self.resolve_non_sequential(meta)
            }
            TimeSeriesType::Deterministic
            | TimeSeriesType::DeterministicSingleTimeSeries
            | TimeSeriesType::Probabilistic
            | TimeSeriesType::Scenarios => self.resolve_forecast(meta),
        };
        range
            .map(Some)
            .map_err(|error| contextualize_read_window_error(error, meta))
    }

    /// Reject the extent argument belonging to the other family, naming the one
    /// that applies. A silently ignored argument is a wrong answer the caller
    /// cannot see.
    fn reject_count(&self, label: &str) -> Result<()> {
        match self.count {
            None => Ok(()),
            Some(_) => Err(TimeSeriesError::InvalidParameter(format!(
                "count selects forecast windows and does not apply to {label}; use len"
            ))),
        }
    }

    fn reject_len(&self, label: &str) -> Result<()> {
        match self.len {
            None => Ok(()),
            Some(_) => Err(TimeSeriesError::InvalidParameter(format!(
                "len selects timesteps and does not apply to {label}, whose windows are \
                 selected by count"
            ))),
        }
    }

    /// The extent to take from `start_idx`, defaulting to the rest of `total`.
    /// Zero is refused: an empty read is a caller error, not a smaller answer.
    fn extent(
        requested: Option<usize>,
        start_idx: usize,
        total: usize,
        unit: &str,
    ) -> Result<usize> {
        // Every caller resolves `start_idx` against `total` before asking, so
        // the remainder cannot underflow -- and comparing against it, rather
        // than adding `n` to `start_idx`, keeps the check itself from
        // overflowing on an extent a caller is free to make arbitrarily large.
        let remaining = total - start_idx;
        let n = requested.unwrap_or(remaining);
        if n == 0 {
            return Err(TimeSeriesError::InvalidParameter(format!(
                "requested 0 {unit}; a read selects at least one"
            )));
        }
        if n > remaining {
            return Err(TimeSeriesError::InvalidParameter(format!(
                "requested {n} {unit} from index {start_idx}, past the end of the {total} \
                 stored"
            )));
        }
        Ok(n)
    }

    /// The resolved bounds, spelled the way the read has to be for `meta` to
    /// answer it.
    ///
    /// A caller who named a start is held to their own spelling — that bound is
    /// theirs, and a mismatch with the series is the category error
    /// [`TimeRange::check_against`] refuses. A caller who named none did not
    /// choose a spelling: the bound is the series' own first timestamp, so it is
    /// spelled the way the series is. Otherwise `read_by_id(id,
    /// ReadWindow::full().with_len(2))` — a request with no timestamp anywhere in
    /// it — would fail against a zoneless series for a bound the caller never
    /// wrote.
    fn range(
        &self,
        meta: &TimeSeriesMetadata,
        start: chrono::DateTime<chrono::Utc>,
        end: chrono::DateTime<chrono::Utc>,
    ) -> TimeRange {
        let zoneless = match self.start {
            Some(_) => self.zoneless,
            None => !TimeReference::accepts_zoned_bound(meta.time_reference.as_ref()),
        };
        TimeRange::spelled(start, end, zoneless)
    }

    fn resolve_single(&self, meta: &TimeSeriesMetadata) -> Result<TimeRange> {
        self.reject_count("a SingleTimeSeries")?;
        let initial = required(
            meta.initial_timestamp,
            "SingleTimeSeries",
            "initial_timestamp",
        )?;
        let resolution = required(meta.resolution, "SingleTimeSeries", "resolution")?;
        let length = required(meta.length, "SingleTimeSeries", "length")?;
        let start = self.start.unwrap_or(initial);
        // `steps_between` is the strict counterpart of the `floor_steps` a raw
        // range would use: a start between two steps is off the grid, not the
        // step below it.
        let start_idx = resolution.steps_between(initial, start)?;
        if start_idx >= length {
            return Err(TimeSeriesError::InvalidParameter(format!(
                "start_time is past the last timestep (resolves to index {start_idx}, but \
                 only {length} step(s) are stored)"
            )));
        }
        let n = Self::extent(self.len, start_idx, length, "timesteps")?;
        let end = resolution.add_to(start, n as i64).ok_or_else(|| {
            TimeSeriesError::IntegrityError("window end timestamp overflow".into())
        })?;
        Ok(self.range(meta, start, end))
    }

    /// Both irregular static types, which share a shape: a stored vector of
    /// instants and one value each, so a window is a run of stored rows.
    ///
    /// A `PersistentTimeSeries` still has to *start* on a stored breakpoint
    /// here. The carried-forward rule that lets a step function answer at an
    /// arbitrary instant needs a bound to hold back to, and a `ReadWindow`
    /// names a row count rather than a bound — a window silently rewound to an
    /// earlier breakpoint would return `len` rows the caller did not ask for.
    /// Reading from an arbitrary instant is what the range form is for, and the
    /// error says so.
    fn resolve_non_sequential(&self, meta: &TimeSeriesMetadata) -> Result<TimeRange> {
        let ts_type = meta.time_series_type;
        let persistent = ts_type == TimeSeriesType::PersistentTimeSeries;
        let label = ts_type.as_str();
        // "breakpoints" is the persistent type's own word for its vector; the
        // two are the same stored thing, and a message that used the other
        // type's word would send a reader looking for a second concept.
        let vector = if persistent {
            "breakpoints"
        } else {
            "timestamps"
        };
        self.reject_count(&format!("a {label}"))?;
        let timestamps = required(meta.timestamps.as_ref(), label, vector)?;
        let total = timestamps.len();
        if total == 0 {
            return Err(TimeSeriesError::InvalidParameter(format!(
                "cannot select a window of an empty {label}"
            )));
        }
        let start = self.start.unwrap_or(timestamps[0]);
        // An irregular series has no grid to round onto, so the start has to be
        // one of its own timestamps. Answering with the next one along would be
        // a different series than the caller named.
        let start_idx = timestamps.partition_point(|t| *t < start);
        if start_idx >= total || timestamps[start_idx] != start {
            let remedy = if persistent {
                ". Read it by time range to begin at the breakpoint in force at an arbitrary \
                 instant"
            } else {
                ""
            };
            return Err(TimeSeriesError::InvalidParameter(format!(
                "start_time {start} is not one of this {label}' {vector}{remedy}"
            )));
        }
        let n = Self::extent(self.len, start_idx, total, vector)?;
        // The bound is exclusive, so it is the timestamp after the last one
        // selected — or just past the final timestamp when the window runs to
        // the end. One millisecond is the catalog's own timestamp resolution.
        let end = if start_idx + n < total {
            timestamps[start_idx + n]
        } else {
            timestamps[total - 1]
                .checked_add_signed(chrono::Duration::milliseconds(1))
                .ok_or_else(|| {
                    TimeSeriesError::IntegrityError("window end timestamp overflow".into())
                })?
        };
        Ok(self.range(meta, start, end))
    }

    fn resolve_forecast(&self, meta: &TimeSeriesMetadata) -> Result<TimeRange> {
        let label = format!("a {:?}", meta.time_series_type);
        self.reject_len(&label)?;
        let initial = required(meta.initial_timestamp, &label, "initial_timestamp")?;
        let interval = required(meta.interval, &label, "interval")?;
        let stored = required(meta.count, &label, "count")?;
        let start = self.start.unwrap_or(initial);
        // A single-window forecast carries a zero interval — there is no second
        // window to step to — so its only valid start is `initial`.
        let start_idx = if interval.is_zero() {
            if start != initial {
                return Err(TimeSeriesError::InvalidParameter(
                    "forecast start_time must align to a window boundary \
                     (initial_timestamp + k·interval)"
                        .into(),
                ));
            }
            0
        } else {
            interval.steps_between(initial, start)?
        };
        if start_idx >= stored {
            return Err(TimeSeriesError::InvalidParameter(format!(
                "start_time is past the last window (resolves to window index {start_idx}, \
                 but only {stored} window(s) are stored)"
            )));
        }
        let n = Self::extent(self.count, start_idx, stored, "windows")?;
        // With a zero interval the arithmetic below would put `end` on `start`,
        // selecting nothing; the one window starts at `start`, so any bound past
        // it selects exactly that window.
        let end = if interval.is_zero() {
            start
                .checked_add_signed(chrono::Duration::milliseconds(1))
                .ok_or_else(|| {
                    TimeSeriesError::IntegrityError("window end timestamp overflow".into())
                })?
        } else {
            interval.add_to(start, n as i64).ok_or_else(|| {
                TimeSeriesError::IntegrityError("window end timestamp overflow".into())
            })?
        };
        Ok(self.range(meta, start, end))
    }
}

fn contextualize_read_window_error(
    error: TimeSeriesError,
    meta: &TimeSeriesMetadata,
) -> TimeSeriesError {
    let association = match meta.id {
        Some(id) => format!("association {}", id.get()),
        None => "association with unknown id".into(),
    };
    let context = format!("{association} ({:?}, owner {})", meta.name, meta.owner_id);
    match error {
        TimeSeriesError::InvalidParameter(message) => {
            TimeSeriesError::InvalidParameter(format!("{context}: {message}"))
        }
        TimeSeriesError::IntegrityError(message) => {
            TimeSeriesError::IntegrityError(format!("{context}: {message}"))
        }
        other => other,
    }
}

/// Single item in a bulk add.
///
/// A request names no catalog id. Every add — this one, the wide positional
/// forms, and the association catalogs' — lets the catalog assign, and the id
/// it chose comes back as a [`TimeSeriesId`]. The one place a caller supplies
/// ids is [`Store::import_association_rows`], where the document being replayed
/// already recorded them and the references have to survive; see
/// [`TimeSeriesMetadata::id`].
#[derive(Debug, Clone)]
pub struct AddRequest {
    pub owner_id: i64,
    pub owner_type: String,
    pub owner_category: OwnerCategory,
    pub data: TimeSeriesData,
    pub features: Features,
}

impl AddRequest {
    /// Start a request with empty features. Chain [`Self::with_features`] to
    /// set them.
    ///
    /// A series' descriptive attributes — `element_type`, `units`, `quantity_kind`,
    /// `unit_system`, `component_field`, and `application_data` —
    /// live on the [`TimeSeriesData`] itself, not here: they describe the data,
    /// so they travel with it and come back on a read. Set them with the
    /// `with_element_type` / `with_units` / `with_application_data` builders on the concrete
    /// series type before wrapping it in a request.
    pub fn new(
        owner_id: i64,
        owner_type: impl Into<String>,
        owner_category: OwnerCategory,
        data: TimeSeriesData,
    ) -> Self {
        Self {
            owner_id,
            owner_type: owner_type.into(),
            owner_category,
            data,
            features: Features::new(),
        }
    }

    /// Set the feature set.
    pub fn with_features(mut self, features: Features) -> Self {
        self.features = features;
        self
    }
}

#[derive(Debug, Default, Clone)]
pub struct TimeSeriesCounts {
    pub components_with_time_series: i64,
    pub static_time_series: i64,
    pub forecasts: i64,
}

/// Owner- and array-oriented counts (distinct owners per category, distinct
/// stored arrays per kind). Unlike [`TimeSeriesCounts`] the time-series counts
/// here are de-duplicated by array content, and owners are split by category.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeSeriesCountsDetailed {
    pub components_with_time_series: i64,
    pub supplemental_attributes_with_time_series: i64,
    pub static_time_series_count: i64,
    pub forecast_count: i64,
}

/// One resolution's shared static grid, as reported by
/// [`Store::check_static_consistency`]: every `SingleTimeSeries` at
/// `resolution` shares this `(initial_timestamp, length)`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticConsistency {
    pub resolution: Period,
    pub initial_timestamp: chrono::DateTime<chrono::Utc>,
    pub length: usize,
}

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct ForecastParameters {
    pub horizon: Option<Period>,
    pub interval: Option<Period>,
    pub count: Option<usize>,
    pub resolution: Option<Period>,
    pub initial_timestamp: Option<chrono::DateTime<chrono::Utc>>,
}

/// How a caller wants [`Store::transform_single_time_series`] to run: the rules
/// it applies on top of the eligibility checks everyone gets, plus whether to
/// commit.
///
/// The two rules encode a *client's* contract rather than a storage invariant:
/// the store itself is happy to hold forecasts on more than one grid, and both
/// single-window interval encodings are legal. InfrastructureSystems.jl is
/// stricter on both counts, so it opts in. `Default` is the permissive,
/// committing behavior.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TransformPolicy {
    /// Run every check and report what *would* happen, writing nothing. The
    /// returned [`TransformOutcome::transformed`] is the count a committing run
    /// would produce. This is how a caller answers "would this transform
    /// succeed?" without a trial-and-rollback.
    pub dry_run: bool,
    /// Store a single-window request (an interval equal to a horizon that spans
    /// the whole series) as the zero interval rather than verbatim. The
    /// interval is part of the association identity, so this decides which form
    /// later lookups must use.
    pub normalize_single_window: bool,
    /// Require the derived grid to match any forecast already stored at the
    /// same `(resolution, interval)`, and require every resolution in scope to
    /// derive the same `count` and `initial_timestamp` — i.e. one system, one
    /// forecast grid.
    pub require_uniform_forecast_grid: bool,
}

/// Outcome of [`Store::transform_single_time_series`].
///
/// `interval` is the interval actually stored, which differs from the
/// requested one when a single-window request was normalized (see
/// `interval_normalized`). Bindings that surface a warning for that case read
/// it off this struct rather than re-deriving the condition.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TransformOutcome {
    /// `DeterministicSingleTimeSeries` rows written.
    pub transformed: usize,
    /// `SingleTimeSeries` the filter matched, before idempotent skips. Zero
    /// means there was nothing to transform.
    pub sources: usize,
    /// The stored interval, after single-window normalization.
    pub interval: Period,
    /// True when the requested `interval` equaled the horizon and that horizon
    /// spanned the whole series, so the interval was normalized to zero.
    pub interval_normalized: bool,
    /// The views this call wrote, in the order they were written — the catalog
    /// id each was filed under, so a caller can reference a view it just derived
    /// without listing the store to find it again.
    ///
    /// Empty for a dry run, which writes nothing: [`Self::transformed`] still
    /// reports what *would* have been written, and is the field to read there.
    /// Also empty, with `transformed` zero, when every eligible series already
    /// had its view — the sweep is idempotent, and a series it skipped was not
    /// written by this call.
    pub written: Vec<TimeSeriesId>,
}

/// The window parameters `transform_single_time_series` will write, derived
/// once per resolution from the catalog's distinct static grids.
///
/// This is the entirety of the transform's parameter validation. It is built
/// from one `DISTINCT` query, so its cost scales with the number of distinct
/// resolutions in the store — not the number of series — which is what lets the
/// transform validate a 100,000-series store without listing it.
struct TransformPlan {
    /// What to write for each resolution in scope. Sources are looked up here
    /// instead of recomputing, and under a permissive policy resolutions may
    /// legitimately differ.
    by_resolution: HashMap<Period, GridPlan>,
    /// The first resolution's parameters — the representative used for the
    /// outcome and, under `require_uniform_forecast_grid`, the values every
    /// other resolution was checked against.
    interval: Period,
    count: usize,
    interval_normalized: bool,
    horizon: Period,
    initial_timestamp: chrono::DateTime<chrono::Utc>,
}

/// One resolution's derived window parameters.
#[derive(Debug, Clone, Copy)]
struct GridPlan {
    interval: Period,
    count: usize,
}

impl TransformPlan {
    /// Derive the plan, or `None` when no `SingleTimeSeries` is in scope.
    ///
    /// `horizon` and `interval` are the requested values and are already known
    /// to be regular periods.
    fn derive(
        grids: &[StaticConsistency],
        horizon: Period,
        requested_interval: Period,
        policy: TransformPolicy,
    ) -> Result<Option<Self>> {
        let Some(first) = grids.first() else {
            return Ok(None);
        };

        let mut by_resolution = HashMap::with_capacity(grids.len());
        let mut agreed: Option<(Period, usize)> = None;
        let mut interval_normalized = false;

        for grid in grids {
            // The wording is the one InfrastructureSystems.jl users already know
            // for this condition; `compute_h`'s own message is not appended, as
            // it restates the same two periods.
            let h = compute_h(horizon, grid.resolution).map_err(|_| {
                TimeSeriesError::InvalidParameter(format!(
                    "horizon {} is not evenly divisible by resolution {}",
                    horizon.to_iso8601(),
                    grid.resolution.to_iso8601()
                ))
            })?;
            if h > grid.length {
                return Err(TimeSeriesError::InvalidParameter(format!(
                    "horizon {} ({h} steps) exceeds the SingleTimeSeries length ({}) \
                     at resolution {}",
                    horizon.to_iso8601(),
                    grid.length,
                    grid.resolution.to_iso8601()
                )));
            }

            // A horizon that spans the whole series leaves no room for a second
            // window, so a request to step by exactly one horizon means "one
            // window". Both encodings are legal and the caller chose one; the
            // case is reported either way so callers can warn.
            let single_window = grid.length == h && requested_interval == horizon;
            let (interval, normalized) = if single_window {
                let stored = if policy.normalize_single_window {
                    Period::zero()
                } else {
                    requested_interval
                };
                (stored, true)
            } else {
                // Mixed period kinds have no ordering; `divide_into` below
                // rejects them with a message naming the real problem.
                if requested_interval.same_kind(&horizon)
                    && period_ms(requested_interval) > period_ms(horizon)
                {
                    return Err(TimeSeriesError::InvalidParameter(format!(
                        "interval {} is longer than the horizon {}, which would leave \
                         gaps between windows",
                        requested_interval.to_iso8601(),
                        horizon.to_iso8601()
                    )));
                }
                (requested_interval, false)
            };
            interval_normalized |= normalized;

            let (count, interval_steps) = if interval.is_zero() {
                // A zero interval is the explicit single-window request (the
                // encoding InfrastructureSystems.jl writes for directly-added
                // single-window forecasts): the one window must cover the whole
                // series. Normalization above only produces a zero interval when
                // it already does, so this only rejects an explicit request.
                if h != grid.length {
                    return Err(TimeSeriesError::InvalidParameter(format!(
                        "a zero interval derives a single window covering the whole \
                         series, but horizon {} ({h} steps) does not span the \
                         SingleTimeSeries length ({}) at resolution {}",
                        horizon.to_iso8601(),
                        grid.length,
                        grid.resolution.to_iso8601()
                    )));
                }
                (1, 1)
            } else {
                let interval_steps = grid.resolution.divide_into(&interval).map_err(|_| {
                    TimeSeriesError::InvalidParameter(format!(
                        "interval {} must be zero or a positive integer multiple of \
                         resolution {}",
                        interval.to_iso8601(),
                        grid.resolution.to_iso8601()
                    ))
                })?;
                ((grid.length - h) / interval_steps + 1, interval_steps)
            };

            // Every window of the derived view is a run of the source's own
            // steps, described by that run's first instant plus `resolution` --
            // so the view inherits the re-anchoring rule that governs a sliced
            // read (see `require_anchorable_slice`). A calendar resolution
            // whose grid clamps onto a shorter month cannot describe those runs
            // that way, and unlike a slice this is a *write*: the row would be
            // stored mislabelling steps it never touches again. Refused here,
            // before anything is written, rather than at every later read.
            if grid.resolution.is_irregular()
                && let Some(k) = (0..count).find(|k| {
                    !grid.resolution.sub_grid_is_anchorable(
                        grid.initial_timestamp,
                        k * interval_steps,
                        h,
                    )
                })
            {
                return Err(TimeSeriesError::InvalidParameter(format!(
                    "cannot derive DeterministicSingleTimeSeries at resolution {}: the source \
                     grid steps from {}, whose day of month is clamped by shorter months, so \
                     window {k} could not describe the source's own timestamps -- it would \
                     carry their values under different dates. Anchor the series on a day \
                     every month has, or store its instants explicitly with \
                     NonSequentialTimeSeries.",
                    grid.resolution.to_iso8601(),
                    grid.initial_timestamp,
                )));
            }

            // Under `require_uniform_forecast_grid` one transform produces one
            // forecast grid, so resolutions deriving different window counts or
            // starts are rejected rather than silently written. Without it the
            // store is happy to hold both, and each resolution keeps its own.
            match agreed {
                None => agreed = Some((interval, count)),
                Some((agreed_interval, agreed_count)) if policy.require_uniform_forecast_grid => {
                    if agreed_interval != interval || agreed_count != count {
                        return Err(TimeSeriesError::InvalidParameter(format!(
                            "transform would produce forecasts with different window \
                             parameters per resolution: {} gives count {} at interval {}, \
                             {} gives count {} at interval {}",
                            first.resolution.to_iso8601(),
                            agreed_count,
                            agreed_interval.to_iso8601(),
                            grid.resolution.to_iso8601(),
                            count,
                            interval.to_iso8601(),
                        )));
                    }
                    if grid.initial_timestamp != first.initial_timestamp {
                        return Err(TimeSeriesError::InvalidParameter(format!(
                            "transform is not supported when SingleTimeSeries have \
                             different initial timestamps: {} at resolution {} vs {} at \
                             resolution {}",
                            first.initial_timestamp,
                            first.resolution.to_iso8601(),
                            grid.initial_timestamp,
                            grid.resolution.to_iso8601(),
                        )));
                    }
                }
                Some(_) => {}
            }
            by_resolution.insert(grid.resolution, GridPlan { interval, count });
        }

        let (interval, count) = agreed.expect("grids is non-empty");
        Ok(Some(TransformPlan {
            by_resolution,
            interval,
            count,
            interval_normalized,
            horizon,
            initial_timestamp: first.initial_timestamp,
        }))
    }

    /// The derived parameters for a source's resolution.
    fn for_resolution(&self, resolution: Period) -> Result<GridPlan> {
        self.by_resolution.get(&resolution).copied().ok_or_else(|| {
            // The grid query and the source listing use the same filters, so a
            // miss means the catalog changed underneath the transform.
            TimeSeriesError::IntegrityError(format!(
                "no static grid was derived for resolution {}",
                resolution.to_iso8601()
            ))
        })
    }

    /// Reject a plan that disagrees with a forecast already in the store. A
    /// default (all-`None`) `ForecastParameters` means nothing is stored at this
    /// `(resolution, interval)`, so there is nothing to disagree with.
    fn check_compatible_with(&self, existing: &ForecastParameters) -> Result<()> {
        let Some(existing_count) = existing.count else {
            return Ok(());
        };
        if existing_count != self.count {
            return Err(TimeSeriesError::InvalidParameter(format!(
                "derived forecast count {} does not match the stored forecast count {}",
                self.count, existing_count
            )));
        }
        if let Some(ts) = existing.initial_timestamp
            && ts != self.initial_timestamp
        {
            return Err(TimeSeriesError::InvalidParameter(format!(
                "derived forecast initial_timestamp {} does not match the stored \
                 forecast initial_timestamp {ts}",
                self.initial_timestamp
            )));
        }
        if let Some(h) = existing.horizon
            && h != self.horizon
        {
            return Err(TimeSeriesError::InvalidParameter(format!(
                "derived forecast horizon {} does not match the stored forecast \
                 horizon {}",
                self.horizon.to_iso8601(),
                h.to_iso8601()
            )));
        }
        Ok(())
    }
}

/// Milliseconds in a regular period. `Months` has no fixed millisecond span, so
/// it maps to its month count — callers compare only same-kind periods, having
/// rejected irregular ones up front.
fn period_ms(p: Period) -> i64 {
    match p {
        Period::Fixed(d) => d.num_milliseconds(),
        Period::Months(m) => m as i64,
    }
}

/// Bookkeeping for an open cross-operation transaction (see
/// [`Store::begin_transaction`]).
///
/// The SQLite half rolls back on its own; this tracks the HDF5 half, which has
/// no transaction of its own to enlist. The trick is that the array store is
/// content-addressed, so it can be made **append-only for the transaction's
/// duration**: writes are recorded here and undone on rollback, and frees are
/// deferred here and applied only once the outermost commit succeeds. Together
/// those make both halves of the artifact roll back in step.
///
/// Empty — no marks — when no transaction is open.
#[derive(Debug, Default)]
struct OpenTxn {
    /// One mark per open nesting level, so its length is the depth. Each is how
    /// much of `written` the enclosing levels owned when that level opened, so a
    /// rollback can tell which writes belong to the level it is unwinding.
    /// Without it an inner rollback would unwind the catalog but leave its
    /// writes in the file: the outer commit only consults `pending_free`, so
    /// the bytes would stay with no row referencing them — invisible to
    /// `verify_integrity`, which walks only catalog-referenced objects, and
    /// reclaimable only by `compact`.
    marks: Vec<Mark>,
    /// What this transaction physically wrote, in write order. Removed on
    /// rollback — unreachable once the catalog rolls back, and leaving it would
    /// orphan bytes no association references.
    written: FileObjects,
    /// What removals inside this transaction left unreferenced. The free is
    /// deferred to the outermost commit: while the transaction is open the
    /// bytes must survive, because a rollback restores the catalog rows that
    /// point at them.
    pending_free: FileObjects,
    /// The shared sets — feature sets and timestamp vectors — this transaction
    /// has already written, so a run of adds interns each one once rather than
    /// once per call. A batch deduplicated them within itself; holding the cache
    /// here extends that across the span, which is what a client whose single
    /// add is a one-item batch needs to get the same catalog traffic a bulk add
    /// produces.
    ///
    /// Correctness rests entirely on emptying it whenever the writes it
    /// remembers might be gone: any rollback, and any operation that deletes
    /// shared rows wholesale. A stale entry is not a slow path but a wrong one —
    /// the add would skip interning a set and leave an association row naming a
    /// row that is not there. See [`Store::invalidate_shared_sets`].
    shared_sets: SharedSetCache,
}

/// A set of objects in the array file — arrays and explicit time axes — named
/// by content hash. The type carries no role of its own; the binding that
/// holds one does: `staged` is what one write call physically put there,
/// `written` what a transaction has, `pending_free` and `garbage` what a
/// removal left unreferenced.
///
/// The two kinds are kept apart because liveness is a different question for
/// each: an array is referenced through `data_hash`, an axis through
/// `timestamps_hash`.
///
/// For a write, only what the call *wrote* is recorded. Content addressing
/// means a put of a hash the store already held is a no-op, and unwinding one
/// of those would delete data the call did not create — so both backends
/// report whether a put was a write, and only those land here.
#[derive(Debug, Default)]
struct FileObjects {
    arrays: Vec<[u8; 32]>,
    timestamps: Vec<[u8; 32]>,
}

impl FileObjects {
    fn is_empty(&self) -> bool {
        self.arrays.is_empty() && self.timestamps.is_empty()
    }

    fn mark(&self) -> Mark {
        Mark {
            arrays: self.arrays.len(),
            timestamps: self.timestamps.len(),
        }
    }

    /// Everything recorded since `mark`, taken out of `self`.
    fn split_off(&mut self, mark: Mark) -> FileObjects {
        FileObjects {
            arrays: self.arrays.split_off(mark.arrays),
            timestamps: self.timestamps.split_off(mark.timestamps),
        }
    }

    fn append(&mut self, other: FileObjects) {
        self.arrays.extend(other.arrays);
        self.timestamps.extend(other.timestamps);
    }
}

/// How much of each [`FileObjects`] list belonged to the enclosing nesting
/// level. See [`OpenTxn::marks`].
#[derive(Debug, Clone, Copy)]
struct Mark {
    arrays: usize,
    timestamps: usize,
}

/// The distinct hashes in `candidates` that no catalog row references through
/// `column`, probed inside the caller's savepoint. An array is referenced
/// through `data_hash`, an explicit time axis through `timestamps_hash`.
fn unreferenced_in(
    tx: &rusqlite::Connection,
    candidates: &[[u8; 32]],
    column: &str,
) -> Result<Vec<[u8; 32]>> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for hash in candidates {
        if seen.insert(*hash) && !hash_is_referenced_in_tx(tx, column, hash)? {
            out.push(*hash);
        }
    }
    Ok(out)
}

/// The part of `candidates` the catalog no longer references, both kinds
/// counted in one savepoint against the catalog as the caller has just left it.
fn unreferenced(metadata: &mut MetadataStore, candidates: &FileObjects) -> Result<FileObjects> {
    if candidates.is_empty() {
        return Ok(FileObjects::default());
    }
    let tx = metadata.savepoint()?;
    let out = FileObjects {
        arrays: unreferenced_in(&tx, &candidates.arrays, "data_hash")?,
        timestamps: unreferenced_in(&tx, &candidates.timestamps, "timestamps_hash")?,
    };
    tx.commit()?;
    Ok(out)
}

/// Where a store's SQLite catalog lives, independent of where its arrays live.
///
/// The two axes are orthogonal: arrays can sit in an HDF5 file while the
/// catalog sits in RAM. That combination is the point of [`Self::InMemory`] —
/// see its docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CatalogMode {
    /// The catalog *is* the `<store>.sqlite` file: WAL journaling, and every
    /// committed mutation is durable as soon as the OS writes it back. Other
    /// processes holding the same artifact see those commits.
    ///
    /// The default, and what a long-lived on-disk store wants — the CLI mutates
    /// one command per process and relies on each one landing.
    #[default]
    Attached,
    /// The catalog is held in `:memory:`, loaded from `<store>.sqlite` on open
    /// and written back only by [`Store::persist_to`] or
    /// [`Store::persist_catalog`]. Mutations pay no journaling and no fsync,
    /// and **nothing survives a crash**.
    ///
    /// For a consumer that builds a store in a scratch directory beside its own
    /// in-RAM state and only cares about durability at an explicit save: a crash
    /// loses that state regardless, so journaling the scratch catalog buys
    /// nothing. Arrays still stream to the HDF5 file, so this does not require
    /// the data to fit in memory.
    InMemory,
}

/// The catalog placement an `in_memory` flag implies, for the constructors that
/// take the flag rather than a [`CatalogMode`]: an in-memory store holds its
/// catalog in RAM, and an on-disk one keeps it in `<path>.sqlite`.
fn default_catalog(in_memory: bool) -> CatalogMode {
    if in_memory {
        CatalogMode::InMemory
    } else {
        CatalogMode::Attached
    }
}

/// Mint a fresh generation stamp for an artifact pair — see
/// [`GENERATION_ATTR`](crate::storage::hdf5::GENERATION_ATTR) and the
/// `catalog_identity` DDL.
///
/// This only has to be unlikely to repeat across saves on one machine, not
/// globally unique, so it is a hash of wall clock, pid, and a per-process
/// counter rather than a real UUID — which keeps `uuid` and `rand` out of the
/// dependency graph (and out of `deny.toml`'s license review). The counter
/// carries the case two saves land inside one clock tick.
fn mint_generation() -> String {
    use std::fmt::Write as _;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut hasher = Sha256::new();
    hasher.update(nanos.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    hasher.finalize()[..16]
        .iter()
        .fold(String::with_capacity(32), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// Artifact paths a `Store` in this process currently holds open. See
/// [`TimeSeriesError::StoreInUse`] for why a second handle is refused.
static OPEN_ARTIFACTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Registration of one artifact path in [`OPEN_ARTIFACTS`], released on drop.
///
/// Taken before anything else an open or create does, so an attempt that fails
/// part-way releases the path with the error, and dropped after the store's
/// backend (field order), so the file is closed before the path is free again.
struct OpenGuard(PathBuf);

impl OpenGuard {
    fn acquire(path: &Path) -> Result<Self> {
        let key = artifact_key(path);
        let mut open = OPEN_ARTIFACTS.lock().unwrap_or_else(|e| e.into_inner());
        if open.contains(&key) {
            return Err(TimeSeriesError::StoreInUse {
                path: path.display().to_string(),
            });
        }
        open.push(key.clone());
        Ok(Self(key))
    }
}

impl Drop for OpenGuard {
    fn drop(&mut self) {
        let mut open = OPEN_ARTIFACTS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = open.iter().position(|p| *p == self.0) {
            open.swap_remove(i);
        }
    }
}

/// The key an artifact is registered under: the path canonicalized, so two
/// spellings of one file -- a relative and an absolute form, or a symlink and
/// its target -- collide. A file that does not exist yet (a create registers
/// before writing) is keyed by its directory canonicalized plus the file name,
/// and a path whose directory cannot be resolved either is keyed as written;
/// the open that follows reports why.
fn artifact_key(path: &Path) -> PathBuf {
    if let Ok(real) = path.canonicalize() {
        return real;
    }
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.canonicalize(),
        _ => std::env::current_dir(),
    };
    match (dir, path.file_name()) {
        (Ok(dir), Some(name)) => dir.join(name),
        _ => path.to_path_buf(),
    }
}

pub struct Store {
    backend: Box<dyn StorageBackend>,
    metadata: MetadataStore,
    read_only: bool,
    /// Filesystem path for the HDF5 array file (None if `in_memory`).
    file_path: Option<PathBuf>,
    /// Where the catalog lives. Decides whether mutations are durable on commit
    /// or only at [`Self::persist_to`], and which half of `persist_to` runs.
    catalog: CatalogMode,
    /// The open cross-operation transaction's bookkeeping; empty when none is.
    txn: OpenTxn,
    /// The packed arrays an open transaction has accepted and not yet written.
    /// Empty outside a transaction; its byte budget outlives any one span.
    write_buffer: WriteBuffer,
    /// Holds `file_path` in [`OPEN_ARTIFACTS`] for this store's lifetime. Last
    /// field on purpose: it drops after `backend` has closed the file.
    _open_guard: Option<OpenGuard>,
}

impl Store {
    /// Assemble a store from its opened halves, with no transaction open.
    fn from_parts(
        backend: Box<dyn StorageBackend>,
        metadata: MetadataStore,
        read_only: bool,
        file_path: Option<&Path>,
        catalog: CatalogMode,
        open_guard: Option<OpenGuard>,
    ) -> Self {
        Self {
            backend,
            metadata,
            read_only,
            file_path: file_path.map(Path::to_path_buf),
            catalog,
            txn: OpenTxn::default(),
            write_buffer: WriteBuffer::new(),
            _open_guard: open_guard,
        }
    }

    /// Create a new store. With `in_memory=true`, no filesystem I/O occurs;
    /// otherwise an HDF5 file is created at `path` and a catalog SQLite
    /// file at `<path>.sqlite` holds metadata.
    ///
    /// Uses the default compression policy ([`Compression::default`]). Use
    /// [`Self::create_with_catalog`] to choose a different filter.
    pub fn create(path: Option<&Path>, in_memory: bool) -> Result<Self> {
        Self::create_with_catalog(
            path,
            in_memory,
            Compression::default(),
            default_catalog(in_memory),
        )
    }

    /// Like [`Self::create`], but applies `compression` to HDF5 data variables
    /// and places the catalog explicitly. See [`CatalogMode`]. The compression
    /// setting is persisted with the store so later appends reuse it; it is
    /// ignored for `in_memory` stores, which never touch disk.
    ///
    /// `in_memory=true` admits only [`CatalogMode::InMemory`]: there is no
    /// artifact on disk for a catalog file to sit beside.
    ///
    /// With `in_memory=false` and [`CatalogMode::InMemory`] no `<path>.sqlite`
    /// is created at all — arrays stream to the HDF5 file while the catalog
    /// stays in RAM until [`Self::persist_to`] writes the pair. Such a
    /// half-artifact reopened with [`CatalogMode::Attached`] fails the paired
    /// generation check rather than reading as an empty store: the HDF5 half is
    /// stamped and the freshly created catalog is not. See [`Self::open_with_catalog`].
    ///
    /// # Refuses an existing artifact
    ///
    /// Creating a store where one already lives fails with
    /// [`TimeSeriesError::StoreExists`], checking *both* halves — the HDF5 file
    /// and `<path>.sqlite` — because either one alone is enough to poison the
    /// result. Use [`Self::create_replacing`] to discard the destination on
    /// purpose, or [`Self::open`] to keep it.
    pub fn create_with_catalog(
        path: Option<&Path>,
        in_memory: bool,
        compression: Compression,
        catalog: CatalogMode,
    ) -> Result<Self> {
        compression.validate()?;
        if in_memory {
            if catalog == CatalogMode::Attached {
                return Err(TimeSeriesError::InvalidParameter(
                    "an in-memory store has no file for CatalogMode::Attached to sit beside".into(),
                ));
            }
            return Ok(Self::from_parts(
                Box::new(MemoryBackend::new()),
                MetadataStore::open_in_memory()?,
                false,
                None,
                catalog,
                None,
            ));
        }
        let file_path = path.ok_or_else(|| {
            TimeSeriesError::InvalidParameter("path is required when in_memory=false".into())
        })?;
        let open_guard = OpenGuard::acquire(file_path)?;
        reject_existing_artifact(file_path)?;
        let metadata = match catalog {
            CatalogMode::Attached => {
                MetadataStore::open_path(&catalog_sqlite_path(file_path), false)?
            }
            CatalogMode::InMemory => MetadataStore::open_in_memory()?,
        };
        let mut backend = Hdf5Backend::create(file_path, compression)?;
        // Stamp the pair at birth, so a later mismatch — one half swapped for a
        // copy from a different save — is detectable even for a store that never
        // goes through `persist_to`.
        let generation = mint_generation();
        backend.set_generation(&generation)?;
        metadata.set_generation(&generation)?;
        Ok(Self::from_parts(
            Box::new(backend),
            metadata,
            false,
            Some(file_path),
            catalog,
            Some(open_guard),
        ))
    }

    /// Like [`Self::create_with_catalog`], but discards any artifact already at
    /// `path` instead of refusing it.
    ///
    /// Both halves go — the HDF5 file, `<path>.sqlite`, and the catalog's
    /// `-wal`/`-shm` sidecars. Removing the catalog is the whole point: leaving
    /// it would pair a fresh, empty array file with the old catalog's rows,
    /// which is precisely the state [`Self::create_with_catalog`] refuses to
    /// produce.
    ///
    /// This is destructive and **not** atomic — the old artifact is gone before
    /// the new one exists, so an interrupted call can leave neither. It is for
    /// callers whose explicit intent is to discard the destination; anything
    /// else wants [`Self::create_with_catalog`] (refuses) or [`Self::open`]
    /// (keeps).
    ///
    /// There is no in-memory form: an in-memory store has no artifact to
    /// replace.
    pub fn create_replacing(
        path: &Path,
        compression: Compression,
        catalog: CatalogMode,
    ) -> Result<Self> {
        // Taken before anything is deleted: the files about to go may be the
        // ones another handle in this process is reading and writing. Held
        // across the removals and released just before the create below takes
        // its own.
        let guard = OpenGuard::acquire(path)?;
        let sqlite = catalog_sqlite_path(path);
        // Sidecars before the database they belong to: a `-wal` outliving its
        // database is the one ordering SQLite would try to recover from.
        remove_if_exists(&append_to_file_name(&sqlite, "-wal"))?;
        remove_if_exists(&append_to_file_name(&sqlite, "-shm"))?;
        remove_if_exists(&sqlite)?;
        remove_if_exists(path)?;
        drop(guard);
        Self::create_with_catalog(Some(path), false, compression, catalog)
    }

    pub fn open(path: &Path, read_only: bool) -> Result<Self> {
        Self::open_with_catalog(path, read_only, CatalogMode::Attached)
    }

    /// Copy the artifact at `src` to `dest` and open the copy read-write.
    ///
    /// Both halves are copied — the HDF5 file and `<src>.sqlite` — so `dest` is
    /// a complete, independent store. `src` is never opened for writing and is
    /// left byte-for-byte alone.
    ///
    /// This is the safe way to load a store someone cares about and then change
    /// it. Opening the original read-write puts every subsequent mutation
    /// directly into their file, and HDF5 has no journal and no repair tool: an
    /// interrupted write there is unrecoverable, whereas working on a copy and
    /// calling [`Self::persist_to`] back over the original leaves it intact
    /// until a single atomic rename replaces it. Both shipped consumers
    /// (infrasys, InfrastructureSystems.jl) already do this by hand; this is the
    /// same thing with the failure modes handled in one place.
    ///
    /// `dest` must not already hold either half of a store, for the same reason
    /// [`Self::create_with_catalog`] refuses one. Nothing is left at `dest` if
    /// this call fails, whether the copy or the open of the copy is what failed
    /// — otherwise the next attempt would refuse a path the caller never
    /// successfully wrote to.
    ///
    /// This copies what is *on disk*. A caller that also holds `src` open in
    /// this process must [`Self::flush`] it first — and on Windows must close it
    /// outright, because HDF5 keeps a byte-range lock on an open file and the
    /// copy fails with `ERROR_LOCK_VIOLATION`. Neither is a real constraint: the
    /// point of this call is that nothing needs to hold `src` open at all.
    ///
    /// Copying a source whose writer crashed reproduces the state that writer
    /// left, which can include catalog rows whose arrays never reached the HDF5
    /// file; [`Self::verify_integrity`] reports those as dangling.
    pub fn open_copy(src: &Path, dest: &Path, catalog: CatalogMode) -> Result<Self> {
        reject_existing_artifact(dest)?;
        let dest_sqlite = catalog_sqlite_path(dest);
        let copied = (|| -> Result<()> {
            std::fs::copy(src, dest)?;
            // A source with no catalog is the half-artifact a
            // `CatalogMode::InMemory` store leaves before its first save. Copying
            // nothing keeps the copy honest about that; opening it then fails the
            // paired-stamp check instead of quietly presenting an empty store.
            let src_sqlite = catalog_sqlite_path(src);
            if src_sqlite.exists() {
                // Deliberately not `fs::copy`. A catalog whose writer crashed
                // still holds committed rows in its `-wal`, and copying the main
                // database alone drops them — silently, because the copy then
                // opens fine and simply lists fewer series. `VACUUM INTO` reads
                // through committed WAL content, the same way `persist_to`'s
                // catalog half does, and writes one self-contained file that
                // needs no sidecar of its own. The source is opened read-only,
                // so this still never writes to it — and it is opened *without*
                // the schema-revision check, because a stale catalog is a
                // reason to take a writable copy, not a reason to refuse one.
                MetadataStore::copy_file_to(&src_sqlite, &dest_sqlite)?;
            }
            Ok(())
        })();
        // The open is inside the cleanup, not after it. A destination left
        // behind is the state `reject_existing_artifact` refuses next time,
        // stranding the caller on a path they never successfully wrote — and
        // that is just as true when the copy succeeded and the *open* failed,
        // which is what a half-artifact source (arrays with no catalog) does
        // every time.
        copied
            .and_then(|()| Self::open_with_catalog(dest, false, catalog))
            .inspect_err(|_| {
                let _ = std::fs::remove_file(dest);
                let _ = std::fs::remove_file(&dest_sqlite);
            })
    }

    /// Like [`Self::open`], but places the catalog explicitly. See
    /// [`CatalogMode`].
    ///
    /// With [`CatalogMode::InMemory`] the `<path>.sqlite` file is read into RAM
    /// and then left alone; mutations never reach it, and only
    /// [`Self::persist_to`] or [`Self::persist_catalog`] writes them back.
    /// Opening this way requires the catalog file to exist — unlike
    /// [`CatalogMode::Attached`], which creates an empty one when it is missing.
    ///
    /// Caution: with `read_only=false` this does **not** copy the HDF5 half, so
    /// mutations land in `path` itself and an interrupted write damages the
    /// caller's own file — HDF5 offers neither journaling nor a repair tool. A
    /// caller that means to leave the original untouched until an explicit save
    /// wants [`Self::open_copy`].
    ///
    /// # Paired generation stamps
    ///
    /// The two halves must agree: either both carry the same stamp, or neither
    /// carries one (an artifact written before stamping existed). One stamped
    /// and the other not is [`TimeSeriesError::MismatchedArtifact`] as surely as
    /// two different stamps, because every path that writes a stamp writes both
    /// halves together. A lone stamp therefore means one half was replaced,
    /// copied, or created without its partner — including a `persist_to`
    /// interrupted between its two renames onto a destination that predates
    /// stamping.
    pub fn open_with_catalog(path: &Path, read_only: bool, catalog: CatalogMode) -> Result<Self> {
        // One handle per artifact per process, read-only ones included: a
        // reader's column index is as stale as a writer's -- see `StoreInUse`.
        let open_guard = OpenGuard::acquire(path)?;
        let sqlite_path = catalog_sqlite_path(path);
        // Three steps, in this order, and each one is load-bearing.
        //
        // 1. Open the HDF5 half. This is where `data_format_version` is
        //    evaluated (see [`crate::version`]), and it has to come first: a
        //    store too old to migrate at all should report `IncompatibleFormat`
        //    rather than a raw SQLite error from inside a later query, and a
        //    bad path should not leave a freshly created empty `.sqlite`
        //    behind. An *upgradable* stamp is noted, not yet rewritten.
        // 2. Open the catalog, which is where the migration ladder runs
        //    (`crate::metadata::migrate`).
        // 3. Only if (2) succeeded, and only for a writable open, re-stamp the
        //    HDF5 half to the current version.
        //
        // Catalog-first is the safe order because the two stamps cannot be
        // written atomically together. If step 3 fails, the catalog is at the
        // current revision while the array file still claims the older
        // version; an older build then opens the store and simply never writes
        // a row of a type it does not know, which is harmless. The reverse
        // order would leave a store *claiming* the new format over an
        // un-migrated catalog — the exact failure the ladder exists to
        // eliminate.
        //
        // A read-only store opens both halves read-only: the HDF5 side needs
        // no write permission (works on read-only media, shared HDF5 lock) and
        // its write paths error with `ReadOnlyStore` as a backstop behind the
        // `Store::add_*` / `remove_*` guards. Such an open never re-stamps
        // anything; a stale catalog reports `CatalogMigrationRequired` from
        // step 2, which is the error that tells the caller what to do.
        let mut backend = open_backend(path, read_only)?;

        // Whether these two files are halves of the same save is settled
        // *before* either of them is written to. Opening the catalog runs the
        // ladder, and a rebuild plus a re-stamp is a lot to do to an artifact
        // that is then refused -- it mutates two of a user's files in order to
        // report that they never belonged together. `read_generation_at` reads
        // the stamp off a raw read-only connection, running no DDL.
        //
        // Only when the catalog file is actually there. A *missing* half is not
        // a stamp disagreement, and reporting "catalog: none" would bury the
        // one fact that helps -- which file is not where it should be. That
        // case belongs to the open below, which names it. The post-open check
        // still catches a catalog that opened but carries no stamp.
        if sqlite_path.exists() {
            check_generation_pair(
                backend.generation(),
                MetadataStore::read_generation_at(&sqlite_path)?,
            )?;
        }

        let metadata = match catalog {
            CatalogMode::Attached => MetadataStore::open_path(&sqlite_path, read_only)?,
            CatalogMode::InMemory => MetadataStore::open_path_into_memory(&sqlite_path, read_only)?,
        };
        if backend.pending_format_upgrade() {
            // `CatalogMode::InMemory` migrated a *copy*: the catalog on disk is
            // untouched until it is persisted, so re-stamping the array file here
            // would break the pair the next open sees. Only an attached
            // catalog has actually been upgraded in place.
            if catalog == CatalogMode::Attached {
                backend.finish_format_upgrade()?;
            }
        }
        // Re-checked against the opened catalog, which is the connection the
        // rest of the session actually uses. The preflight above reads a
        // separate handle, so this closes the gap between the two. A migration
        // cannot change the generation (migrating is not a save), so on any
        // ordinary path the two agree and this is free.
        check_generation_pair(backend.generation(), metadata.generation()?)?;
        Ok(Self::from_parts(
            backend,
            metadata,
            read_only,
            Some(path),
            catalog,
            Some(open_guard),
        ))
    }

    /// Open the array half of an artifact whose catalog is **absent**, minting
    /// an empty one, and hand back a writable store holding every array and no
    /// rows.
    ///
    /// This is the way in to an artifact shipped as arrays plus a document: a
    /// consumer that already carries the association rows in JSON of its own
    /// (`system.json` beside a `time_series.h5`) has no reason to move the
    /// `.sqlite` around as well. Replay the rows into the returned store —
    /// [`Self::import_time_series_associations_openapi`] and its
    /// supplemental-attribute counterpart — and the artifact is whole again,
    /// ids included.
    ///
    /// Without this there is no such way in. [`Self::open`] refuses the pair
    /// with [`TimeSeriesError::MismatchedArtifact`], because the arrays carry a
    /// generation stamp and a catalog created on the spot does not, and that
    /// refusal is right for every case but this one: a lone stamp normally means
    /// a half-finished save.
    ///
    /// # What it refuses
    ///
    /// A catalog that is already there ([`TimeSeriesError::StoreExists`], naming
    /// it). Minting over one would discard its rows, which is
    /// [`Self::create_replacing`]'s job and nobody else's — and an existing
    /// catalog means [`Self::open`] is the call that was wanted. Delete it first
    /// to rebuild deliberately.
    ///
    /// # The stamp
    ///
    /// The fresh catalog takes the array file's *own* generation rather than a
    /// newly minted one, so the halves are paired and every later [`Self::open`]
    /// behaves normally. An unstamped array file leaves the catalog unstamped
    /// too — the "both unstamped" pairing an artifact predating the stamp has.
    ///
    /// Never read-only: writing the rows back is the entire purpose.
    pub fn open_without_catalog(path: &Path, catalog: CatalogMode) -> Result<Self> {
        // One handle per artifact per process, exactly as `open_with_catalog`:
        // the arrays are opened in place, so a second handle on them would be
        // the same stale-index hazard `StoreInUse` refuses everywhere else.
        let open_guard = OpenGuard::acquire(path)?;
        let sqlite_path = catalog_sqlite_path(path);
        if sqlite_path.exists() {
            return Err(TimeSeriesError::StoreExists {
                path: sqlite_path.display().to_string(),
            });
        }
        let mut backend = open_backend(path, false)?;
        let metadata = match catalog {
            CatalogMode::Attached => MetadataStore::open_path(&sqlite_path, false)?,
            CatalogMode::InMemory => MetadataStore::open_in_memory()?,
        };
        // A catalog born from the current DDL is at the current revision, so
        // there is no ladder to climb — but an array file at an older, still
        // upgradable format stamp is waiting on exactly that, and the catalog
        // beside it now *is* current. Discharge it on the same terms
        // `open_with_catalog` does: only an attached catalog has actually
        // landed on disk.
        if backend.pending_format_upgrade() && catalog == CatalogMode::Attached {
            backend.finish_format_upgrade()?;
        }
        if let Some(generation) = backend.generation() {
            metadata.set_generation(&generation)?;
        }
        Ok(Self::from_parts(
            backend,
            metadata,
            false,
            Some(path),
            catalog,
            Some(open_guard),
        ))
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// Where this store's catalog lives. See [`CatalogMode`].
    pub fn catalog_mode(&self) -> CatalogMode {
        self.catalog
    }

    /// The `data_format_version` the array file actually carries.
    ///
    /// Not the same thing as [`crate::DATA_FORMAT_VERSION`], which is what this
    /// *build* writes. An upgradable stamp is left in place until the catalog
    /// migration succeeds, and a read-only open never re-stamps at all, so a
    /// store can legitimately be open and readable while its file says
    /// something older. Report this, not the constant.
    ///
    /// `None` for a backend with no version stamp -- an in-memory store.
    pub fn data_format_version(&self) -> Option<String> {
        self.backend.stored_format_version()
    }

    /// The catalog's schema revision, the SQLite half's counterpart to
    /// [`Self::data_format_version`].
    ///
    /// A writable open brings this to
    /// [`CATALOG_SCHEMA_REVISION`](crate::metadata::migrate::CATALOG_SCHEMA_REVISION)
    /// before returning, so on a store opened for writing this always reports
    /// the current revision. See [`crate::metadata::migrate`].
    pub fn catalog_schema_revision(&self) -> Result<i64> {
        self.metadata.schema_revision()
    }

    /// The SQLite savepoint scoping transaction nesting level `depth`.
    fn txn_savepoint(depth: usize) -> String {
        format!("infrastore_txn_{depth}")
    }

    /// True while a cross-operation transaction is open.
    pub fn in_transaction(&self) -> bool {
        !self.txn.marks.is_empty()
    }

    /// Forget the shared sets this transaction remembers writing.
    ///
    /// Called wherever those writes may no longer be there: a rollback at any
    /// level, and the two operations that delete shared rows in bulk
    /// (`clear_time_series`, which empties `feature_sets` outright, and
    /// `compact`, which sweeps the orphans). Cheap and conservative — the cost
    /// of clearing when we did not have to is re-interning a set the next add
    /// touches, which `INSERT OR IGNORE` absorbs.
    fn invalidate_shared_sets(&mut self) {
        self.txn.shared_sets = SharedSetCache::default();
    }

    /// Begin a transaction spanning any number of subsequent operations, so that
    /// adds, removals, and transforms either all take effect or none do.
    ///
    /// Every mutating entry point is already atomic on its own; this composes
    /// several of them into one unit. Open a transaction when you need several
    /// *operations* to be atomic together — and, as the cost section below says,
    /// when a run of single adds should be written the way a batch is.
    /// [`Self::bulk_add`] is still the direct spelling when the whole cohort is
    /// in hand as a list, and it is still what dedups feature sets across a
    /// batch.
    ///
    /// Both halves of the artifact roll back, by different means. SQLite rolls
    /// back its own statements. The HDF5 side, which has no transaction to
    /// enlist, is instead made append-only for the duration: arrays written here
    /// are removed on rollback, and arrays that removals leave unreferenced are
    /// not freed until the outermost commit — so a rollback restores catalog rows
    /// whose data is still there. Removals are therefore fully reversible, which
    /// they are not outside a transaction.
    ///
    /// Reads inside the transaction see its uncommitted writes, because they go
    /// through the same connection. Callers need no staging overlay of their own.
    ///
    /// Calls nest: an inner [`Self::begin_transaction`] opens a nested savepoint,
    /// and only the outermost commit makes anything durable.
    ///
    /// # Abandoning one
    ///
    /// Dropping the store with a transaction open rolls the catalog back
    /// (SQLite does that when the connection closes) and discards the arrays
    /// the write buffer was holding, whose rows go with the catalog. What the
    /// span had already written to the file stays as orphans for
    /// [`Self::compact`] to reclaim. Nothing it did becomes visible.
    ///
    /// SQLite can also end a transaction on its own: a statement failing with
    /// `SQLITE_FULL`, `SQLITE_IOERR`, `SQLITE_NOMEM`, `SQLITE_BUSY`, or
    /// `SQLITE_INTERRUPT` may roll the whole transaction back, every nesting
    /// level included. The failing call reports its error as usual, and from
    /// then on every write and [`Self::commit_transaction`] refuse with
    /// [`TimeSeriesError::InvalidParameter`] until [`Self::rollback_transaction`]
    /// is called, which discards the dead transaction whole — an enclosing
    /// level's own rollback then finds no transaction open.
    ///
    /// # Cost
    ///
    /// A transaction is how a caller adding many series amortizes the per-add
    /// HDF5 flush (see `flush_before_commit`): the flush happens once for
    /// the span instead of once per call.
    ///
    /// It also changes *how* those adds are written. Nothing a transaction wrote
    /// is durable until its outermost commit, so a packed single add inside one
    /// owes the file nothing yet: instead of filling one slot of a
    /// thousand-column growth pool — a read-modify-write of every timestamp-row
    /// chunk in the pool, for one column — it joins a block per pool in the
    /// store's write buffer, and the block is written with the same block
    /// writer a bulk add uses. The result is the dataset a single
    /// [`Self::add_time_series_bulk`] of the same items would have produced:
    /// same names, same widths, same chunking. A block is written out at the
    /// outermost commit, when a read needs a physical position for one of its
    /// arrays ([`Self::locate_array`], or an explicit [`Self::flush`] — an
    /// ordinary value read is served from the block), and when it hits either
    /// of the bounds below.
    ///
    /// Measured on 19 hourly `f64` `SingleTimeSeries` of 30,500 steps added one
    /// at a time inside one transaction, against an on-disk store through the
    /// Python binding, release build: ~0.17 s and a 3.3 MB file, against
    /// ~10.2 s and 6.0 MB when each add fills a growth-pool slot instead — the
    /// single 19-column dataset the bulk add writes, against one 1000-column
    /// pool.
    ///
    /// **A transaction around a single packed add is not this.** A block of one
    /// fills a growth-pool slot instead, exactly as the same add outside a
    /// transaction does, for the reason [`Self::add_time_series_bulk`] refuses
    /// to size a dataset to a batch of one. Two or more is a block, and is what
    /// the bulk add of those items writes.
    ///
    /// The price is memory: a pool's buffered block holds its not-yet-written
    /// arrays, which is the same memory the block writer allocates for the
    /// equivalent bulk add. It is bounded twice — per pool at the width the
    /// block writer spills a batch at (one chunk row: 131,072 columns of scalar
    /// `f64`, fewer for wider elements or when that many columns would not fit
    /// the byte ceiling), and across every pool at a byte ceiling that defaults
    /// to 128 MiB. Crossing either writes blocks out early,
    /// which costs an extra dataset and nothing else. A span far larger than
    /// the ceiling therefore stays bounded, at the price of spilling — but the
    /// arrays a caller has not yet handed over are not the store's memory, so
    /// the honest way to ingest more than that is still a bulk add per cohort.
    ///
    /// 128 MiB is the default, not a law: [`Self::set_write_buffer_bytes`]
    /// moves the cross-pool ceiling, and with it how wide a dataset this span
    /// can write.
    ///
    /// # Concurrency
    ///
    /// This holds the SQLite write lock until the outermost commit or rollback.
    /// Another writer on the same artifact — a CLI invocation, another process —
    /// will block and then fail once its `busy_timeout` expires. Keep
    /// transactions to the span that actually needs atomicity rather than
    /// wrapping a whole session in one.
    ///
    /// # Errors
    ///
    /// [`TimeSeriesError::ReadOnlyStore`] if the store is read-only.
    pub fn begin_transaction(&mut self) -> Result<()> {
        self.check_transaction_alive()?;
        let depth = self.txn.marks.len();
        // Refuses a read-only store.
        self.metadata
            .execute_txn_stmt(&format!("SAVEPOINT {};", Self::txn_savepoint(depth)))?;
        self.txn.marks.push(self.txn.written.mark());
        tracing::debug!(depth = depth + 1, "transaction begun");
        Ok(())
    }

    /// Commit the innermost open transaction. Committing the outermost one makes
    /// the whole span durable and applies the array frees deferred by any
    /// removals it performed.
    ///
    /// Once the outermost commit has landed it reports success: a deferred free
    /// that then fails leaves an orphan for [`Self::compact`] to reclaim, not a
    /// transaction the caller could retry or roll back.
    ///
    /// # Errors
    ///
    /// [`TimeSeriesError::InvalidParameter`] if no transaction is open, or if
    /// SQLite has already rolled the open one back (see
    /// [`Self::begin_transaction`]); the latter is cleared by
    /// [`Self::rollback_transaction`].
    pub fn commit_transaction(&mut self) -> Result<()> {
        let level = self.innermost_level()?;
        self.check_transaction_alive()?;
        if level > 0 {
            // The level's writes survive into the enclosing one, so its mark is
            // simply dropped rather than acted on.
            self.metadata
                .execute_txn_stmt(&format!("RELEASE {};", Self::txn_savepoint(level)))?;
            self.txn.marks.pop();
            return Ok(());
        }
        // The outermost release is the durable commit; see
        // `flush_before_commit`, which deferred to here. Everything up to the
        // release leaves the bookkeeping in place, so a failure there leaves a
        // transaction the caller can commit again or roll back.
        //
        // What to free is decided first: against the transaction's view of the
        // catalog, which is the one the release is about to make permanent,
        // and before the flush, so an array the span both wrote and orphaned
        // is not written out only to be removed again.
        let garbage = unreferenced(&mut self.metadata, &self.txn.pending_free)?;
        // A span that wrote nothing to the file — catalog work only, or adds
        // of arrays the store already held — owes it no flush. The buffer only
        // ever holds a subset of `written`, so it is empty then too.
        if !self.txn.written.is_empty() {
            // The garbage stays buffered rather than being dropped: until the
            // release lands the transaction can still fail and be rolled back,
            // which restores the rows that name it.
            let skip: HashSet<[u8; 32]> = garbage.arrays.iter().copied().collect();
            self.write_buffer
                .write_all_except(&skip, &mut *self.backend)?;
            self.backend.flush()?;
        }
        self.metadata
            .execute_txn_stmt(&format!("RELEASE {};", Self::txn_savepoint(level)))?;
        self.txn = OpenTxn::default();
        self.remove_writes(&garbage);
        debug_assert!(
            self.write_buffer.is_empty(),
            "the write buffer belongs to the transaction and must not outlive it"
        );
        tracing::debug!(
            freed = garbage.arrays.len(),
            axes_freed = garbage.timestamps.len(),
            "transaction committed"
        );
        Ok(())
    }

    /// Roll back the innermost open transaction, undoing every operation it
    /// covered. Rolling back the outermost one also removes the arrays it wrote
    /// and abandons its deferred frees, leaving both halves of the artifact as
    /// they were when it began.
    ///
    /// Once the catalog has unwound, the level is gone and this reports success
    /// even if removing what it wrote fails: reporting an error would invite a
    /// retry, which would roll back the *enclosing* level. The leftovers are
    /// orphans [`Self::compact`] reclaims.
    ///
    /// A transaction SQLite has already rolled back on its own (see
    /// [`Self::begin_transaction`]) is discarded whole here, every level at
    /// once, since none of it exists any more; this is the one call that
    /// clears that state.
    ///
    /// # Errors
    ///
    /// [`TimeSeriesError::InvalidParameter`] if no transaction is open — or,
    /// for an inner level, if the reference counts run after its unwind were
    /// what made SQLite roll the enclosing transaction back; the level is gone
    /// either way, and a second call then discards the rest.
    pub fn rollback_transaction(&mut self) -> Result<()> {
        let level = self.innermost_level()?;
        if self.transaction_was_forced_back() {
            let txn = std::mem::take(&mut self.txn);
            tracing::warn!(
                levels = txn.marks.len(),
                "transaction had been rolled back by SQLite; discarding it"
            );
            self.unwind_written(txn.written);
            return Ok(());
        }
        let name = Self::txn_savepoint(level);
        // ROLLBACK TO rewinds to the savepoint but leaves it on the stack, so it
        // must be released to actually pop this nesting level.
        self.metadata
            .execute_txn_stmt(&format!("ROLLBACK TO {name}; RELEASE {name};"))?;
        // Whatever this level interned is gone with it. `written` is unwound per
        // level via its mark, but the cache carries no level information, so it
        // goes wholesale rather than risk remembering a set the ROLLBACK TO just
        // removed.
        self.invalidate_shared_sets();
        let mark = self.txn.marks.pop().expect("one mark per open level");
        let written = self.txn.written.split_off(mark);
        if level == 0 {
            // Deferred frees are abandoned: rollback restored the rows pointing
            // at those arrays, so the data must stay.
            self.txn = OpenTxn::default();
        }
        // The catalog has unwound this level, so what it wrote is unreachable
        // and must go now: an outer commit only ever looks at `pending_free`
        // and would strand it in the file.
        self.unwind_written(written);
        // The counts in there ran on the caller's connection. Had one of them
        // been the statement that made SQLite roll the enclosing transaction
        // back, this level is gone either way, but the caller must hear that
        // the rest of the span went with it rather than read success.
        self.check_transaction_alive()?;
        tracing::debug!(level, "transaction rolled back");
        Ok(())
    }

    /// Remove what a rolled-back level wrote from the array file and the write
    /// buffer.
    ///
    /// Nothing older than the level can name any of it: a hash lands in a
    /// level's `written` only if neither the buffer nor the file held it when
    /// the level put it, and every row inserted since is one the rollback has
    /// just unwound. The buffered arrays go on that argument alone — and must,
    /// because one left behind outlives the transaction, and a later add of
    /// the same hash would take it as stored, skip the flush, and commit a row
    /// whose bytes exist only in RAM. The ones already in the file are counted
    /// against the catalog first anyway: deleting is irreversible and the count
    /// is a few indexed lookups. A count that cannot be had leaves them in the
    /// file as orphans for `compact`.
    fn unwind_written(&mut self, mut written: FileObjects) {
        written
            .arrays
            .retain(|hash| !self.write_buffer.remove(hash));
        match unreferenced(&mut self.metadata, &written) {
            Ok(garbage) => self.remove_writes(&garbage),
            Err(e) => tracing::warn!(
                error = %e,
                "could not decide which of a rolled-back transaction's writes to remove; \
                 left in the file for compaction"
            ),
        }
        debug_assert!(
            self.in_transaction() || self.write_buffer.is_empty(),
            "the write buffer belongs to the transaction and must not outlive it"
        );
    }

    /// Refuse `action` while a transaction is open: the file operations that
    /// read or rewrite a whole half of the artifact cannot tell committed state
    /// from what a rollback would still take back.
    fn refuse_in_transaction(&self, action: &str) -> Result<()> {
        if self.in_transaction() {
            return Err(TimeSeriesError::InvalidParameter(format!(
                "cannot {action} while a transaction is open; commit or roll back first"
            )));
        }
        Ok(())
    }

    /// Whether the open transaction is one SQLite has already rolled back on
    /// its own (see [`Self::begin_transaction`]). Nothing here sees that
    /// happen, so it is read off the connection after the fact: marks still
    /// standing while the connection is back in autocommit.
    fn transaction_was_forced_back(&self) -> bool {
        self.in_transaction() && self.metadata.in_autocommit()
    }

    /// Refuse to open a transaction or write while the open transaction is one
    /// SQLite has rolled back. A write would land in an implicit transaction of
    /// its own and commit on its own, outside the span the caller believes is
    /// open; only [`Self::rollback_transaction`] clears the state.
    fn check_transaction_alive(&self) -> Result<()> {
        if self.transaction_was_forced_back() {
            return Err(TimeSeriesError::InvalidParameter(
                "the open transaction was rolled back by SQLite after a failed statement, so \
                 nothing it did remains; call rollback_transaction to discard it before \
                 writing again"
                    .into(),
            ));
        }
        Ok(())
    }

    /// The innermost open nesting level, 0 for the outermost, or an error when
    /// no transaction is open.
    fn innermost_level(&self) -> Result<usize> {
        self.txn.marks.len().checked_sub(1).ok_or_else(|| {
            TimeSeriesError::InvalidParameter("no transaction is open on this store".into())
        })
    }

    /// Close out a write call: hand its staged writes to an enclosing
    /// transaction if it succeeded, or undo them if it did not.
    ///
    /// This is what makes "all-or-nothing" hold for *every* way a write can
    /// fail, not just the metadata insert. A failing `put_array` part-way
    /// through a batch, a backend error while staging a time axis, and a
    /// `commit` that does not take all leave writes behind otherwise — the
    /// catalog rolls itself back through the savepoint's `Drop`, and the file
    /// has no transaction to enlist, so the unwinding has to be explicit and has
    /// to cover the `?` exits.
    fn settle<T>(&mut self, staged: FileObjects, result: Result<T>) -> Result<T> {
        match result {
            Ok(value) => {
                // Outside a transaction there is nothing to hand them to: the
                // call has committed them itself.
                if self.in_transaction() {
                    self.txn.written.append(staged);
                }
                Ok(value)
            }
            Err(e) => {
                self.remove_writes(&staged);
                Err(e)
            }
        }
    }

    /// Free what a removal left unreferenced, or defer the free to the
    /// outermost commit when a transaction is open — while it is, a rollback can
    /// still restore the rows that reference those bytes, so they have to
    /// survive.
    fn free_or_defer(&mut self, garbage: FileObjects) {
        if self.in_transaction() {
            self.txn.pending_free.append(garbage);
        } else {
            self.remove_writes(&garbage);
        }
    }

    /// Remove `writes` from the array file, best-effort.
    ///
    /// Every caller runs after the operation it cleans up for has been decided —
    /// a committed removal or transaction, a rolled-back level, a write call
    /// already failing with its own error — so a removal failure cannot change
    /// the outcome, and reporting it would misreport that outcome. What is left
    /// behind is an orphan, which `compact` reclaims.
    fn remove_writes(&mut self, writes: &FileObjects) {
        let failed = writes
            .arrays
            .iter()
            .filter(|hash| self.remove_array(hash).is_err())
            .count()
            + writes
                .timestamps
                .iter()
                .filter(|hash| self.backend.remove_timestamps(hash).is_err())
                .count();
        if failed > 0 {
            tracing::warn!(
                failed,
                "could not remove unreferenced objects from the array file"
            );
        }
    }

    /// Run `write` inside a catalog savepoint and commit it if it succeeds; an
    /// error drops the savepoint, rolling back everything `write` did. The
    /// whole of a catalog-only mutation, and the catalog half of a removal.
    /// Refuses a read-only store with [`TimeSeriesError::ReadOnlyStore`].
    fn write_catalog<T>(
        &mut self,
        write: impl FnOnce(&rusqlite::Connection) -> Result<T>,
    ) -> Result<T> {
        self.check_transaction_alive()?;
        let tx = self.metadata.savepoint()?;
        let out = write(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    // ---- the array store, seen through the write buffer ----------------------
    //
    // Inside a transaction a packed array is accepted into `write_buffer` and
    // reaches the backend only when its block is written, so every path that
    // asks the backend about a hash goes through one of these, which look in
    // the buffer first. Outside a transaction the buffer is empty and each is
    // the backend call it wraps.

    /// Whether `hash` is stored: in the file, or accepted by the open
    /// transaction and not yet written.
    fn holds_array(&self, hash: &[u8; 32]) -> Result<bool> {
        Ok(self.write_buffer.contains(hash) || self.backend.contains(hash)?)
    }

    /// Store an array, buffering a packed one while a transaction is open.
    /// `Ok(false)` if the store already held it (content addressing), `Ok(true)`
    /// if this call stored it — the caller stages exactly those for rollback.
    fn put_array(
        &mut self,
        hash: &[u8; 32],
        data: &TypedArray,
        group: PackGroup,
        layout: ArrayLayout,
    ) -> Result<bool> {
        if self.holds_array(hash)? {
            return Ok(false);
        }
        if layout.is_packed() && self.in_transaction() {
            // Nothing is owed the file until the outermost commit, so the array
            // joins its pool's block and is written with its neighbours — see
            // `WriteBuffer`.
            self.write_buffer
                .push(*hash, data, group, &mut *self.backend)?;
            return Ok(true);
        }
        self.backend.put_array(hash, data, group, layout)
    }

    /// Drop an array from wherever it is: the buffer if it is still there, the
    /// backend otherwise. The unwind path for a rollback and a failed write.
    fn remove_array(&mut self, hash: &[u8; 32]) -> Result<()> {
        if self.write_buffer.remove(hash) {
            return Ok(());
        }
        self.backend.remove_array(hash)
    }

    /// Write the buffer out, then flush the file: afterwards everything put so
    /// far is on disk. This is what makes the outermost commit write a span's
    /// adds as one block per pool.
    fn flush_arrays(&mut self) -> Result<()> {
        self.write_buffer.write_all(&mut *self.backend)?;
        self.backend.flush()
    }

    fn get_array(&self, hash: &[u8; 32], dtype: Dtype) -> Result<TypedArray> {
        if let Some(array) = self.write_buffer.get(hash) {
            check_dtype(hash, array.dtype, dtype)?;
            return Ok(array.clone());
        }
        self.backend.get_array(hash, dtype)
    }

    fn get_slice(&self, hash: &[u8; 32], dtype: Dtype, range: Range<usize>) -> Result<TypedArray> {
        if let Some(array) = self.write_buffer.get(hash) {
            check_dtype(hash, array.dtype, dtype)?;
            return slice_axis(array, 0, range);
        }
        self.backend.get_slice(hash, dtype, range)
    }

    fn array_shape(&self, hash: &[u8; 32]) -> Result<Vec<usize>> {
        if let Some(array) = self.write_buffer.get(hash) {
            return Ok(array.shape.clone());
        }
        self.backend.array_shape(hash)
    }

    fn read_window_block_into(
        &self,
        hash: &[u8; 32],
        dtype: Dtype,
        count_axis: usize,
        window_start: usize,
        len: usize,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        if let Some(array) = self.write_buffer.get(hash) {
            check_dtype(hash, array.dtype, dtype)?;
            out.clear();
            return write_window_block(array, count_axis, window_start, len, out);
        }
        self.backend
            .read_window_block_into(hash, dtype, count_axis, window_start, len, out)
    }

    /// Windows `w0..w1` of a dense forecast's stored array, as an array of the
    /// same rank with `count_axis` narrowed to the selection.
    ///
    /// A dense forecast is chunked in bounded blocks along its count axis
    /// (`storage::common::standalone_chunks`), so a window selection is a
    /// hyperslab the on-disk layout is already shaped for -- which is what
    /// [`ForecastReader`] has always read it as. Fetching the whole array and
    /// slicing it in memory instead made one window cost the entire forecast,
    /// which for a `Probabilistic` or `Scenarios` (`P`/`S` x `H` x `count`) is
    /// the bulk of the read.
    ///
    /// A selection covering every window *is* the whole array, so it is read as
    /// one rather than as a hyperslab over everything. An empty selection is
    /// still a zero-length block read rather than no read at all: the block
    /// read is what checks the catalog's dtype against the stored array, and a
    /// drifted row must not read back as a successful empty forecast.
    ///
    /// `shape` is the array's full logical shape and `count_axis` indexes into
    /// it; each caller has just checked that with `validate_forecast_shape`.
    fn read_forecast_windows(
        &self,
        hash: &[u8; 32],
        dtype: Dtype,
        shape: &[usize],
        count_axis: usize,
        w0: usize,
        w1: usize,
    ) -> Result<TypedArray> {
        if w0 == 0 && w1 == shape[count_axis] {
            return self.get_array(hash, dtype);
        }
        let mut out_shape = shape.to_vec();
        out_shape[count_axis] = w1 - w0;
        let mut bytes = Vec::new();
        self.read_window_block_into(hash, dtype, count_axis, w0, w1 - w0, &mut bytes)?;
        TypedArray::new(dtype, out_shape, bytes).map_err(TimeSeriesError::IntegrityError)
    }

    /// Rows `ranges[i]` of `hashes[i]` into `out` in `hashes` order, each
    /// column's run contiguous — what a forecast reader's derived entries
    /// consume. The columns the file holds go to the backend in one call; a
    /// buffered column's run is cut out of its array.
    fn read_ranges_into(
        &self,
        hashes: &[[u8; 32]],
        dtypes: &[Dtype],
        ranges: &[Range<usize>],
        out: &mut Vec<u8>,
    ) -> Result<()> {
        if self.write_buffer.is_empty() || !hashes.iter().any(|h| self.write_buffer.contains(h)) {
            return self.backend.read_ranges_into(hashes, dtypes, ranges, out);
        }
        // ponytail: one slice per column while a transaction holds some of
        // these arrays unwritten; split buffered from file columns the way
        // `read_rows_into` does if a reader is ever driven mid-transaction.
        crate::storage::read_ranges_by_slice(
            |h, d, r| self.get_slice(h, d, r),
            hashes,
            dtypes,
            ranges,
            out,
        )
    }

    /// Whole arrays, one per hash, in `hashes` order. The ones the file holds
    /// go to the backend as one batch; the buffered ones are cloned out.
    fn read_arrays(&self, hashes: &[[u8; 32]], dtypes: &[Dtype]) -> Result<Vec<TypedArray>> {
        if self.write_buffer.is_empty() || !hashes.iter().any(|h| self.write_buffer.contains(h)) {
            return self.backend.read_arrays(hashes, dtypes);
        }
        if dtypes.len() != hashes.len() {
            return Err(TimeSeriesError::InvalidParameter(format!(
                "read_arrays: {} dtypes for {} hashes",
                dtypes.len(),
                hashes.len()
            )));
        }
        let (file_hashes, file_dtypes): (Vec<[u8; 32]>, Vec<Dtype>) = hashes
            .iter()
            .zip(dtypes)
            .filter(|(h, _)| !self.write_buffer.contains(h))
            .map(|(h, d)| (*h, *d))
            .unzip();
        let mut from_file = self
            .backend
            .read_arrays(&file_hashes, &file_dtypes)?
            .into_iter();
        hashes
            .iter()
            .zip(dtypes)
            .map(|(hash, &dtype)| match self.write_buffer.get(hash) {
                Some(array) => {
                    check_dtype(hash, array.dtype, dtype)?;
                    Ok(array.clone())
                }
                None => from_file.next().ok_or_else(|| {
                    TimeSeriesError::IntegrityError(
                        "read_arrays: fewer arrays returned than hashes asked for".into(),
                    )
                }),
            })
            .collect()
    }

    /// One element block per column — row `rows.at(i)` of `hashes[i]` — into
    /// `out` in `hashes` order, which is what a static reader consumes. The
    /// columns the file holds are gathered by the backend in one call; a
    /// buffered column's block is cut out of its array.
    fn read_rows_into(
        &self,
        hashes: &[[u8; 32]],
        dtype: Dtype,
        rows: Rows<'_>,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let from_backend = |hashes: &[[u8; 32]], rows: Rows<'_>, out: &mut Vec<u8>| match rows {
            Rows::Uniform(index) => self.backend.read_index_into(hashes, dtype, index, out),
            Rows::PerColumn(indices) => self.backend.read_indices_into(hashes, dtype, indices, out),
        };
        if self.write_buffer.is_empty() || !hashes.iter().any(|h| self.write_buffer.contains(h)) {
            return from_backend(hashes, rows, out);
        }
        let mut file_hashes = Vec::new();
        let mut file_rows = Vec::new();
        let mut block = None;
        for (i, hash) in hashes.iter().enumerate() {
            match self.write_buffer.get(hash) {
                Some(array) => {
                    check_dtype(hash, array.dtype, dtype)?;
                    block.get_or_insert_with(|| {
                        array.element_shape().iter().product::<usize>().max(1) * dtype.size()
                    });
                }
                None => {
                    file_hashes.push(*hash);
                    file_rows.push(rows.at(i));
                }
            }
        }
        let block = block.expect("a buffered hash was found above");
        let mut from_file = Vec::new();
        let file_rows = match rows {
            Rows::Uniform(index) => Rows::Uniform(index),
            Rows::PerColumn(_) => Rows::PerColumn(&file_rows),
        };
        from_backend(&file_hashes, file_rows, &mut from_file)?;
        if from_file.len() != file_hashes.len() * block {
            return Err(TimeSeriesError::IntegrityError(format!(
                "read_rows: the backend returned {} bytes for {} columns of {block} bytes",
                from_file.len(),
                file_hashes.len()
            )));
        }
        out.clear();
        let mut file_blocks = from_file.chunks_exact(block);
        for (i, hash) in hashes.iter().enumerate() {
            match self.write_buffer.get(hash) {
                Some(array) => {
                    let row = rows.at(i);
                    if row >= array.length() {
                        return Err(TimeSeriesError::InvalidParameter(format!(
                            "index {row} out of bounds for length {}",
                            array.length()
                        )));
                    }
                    out.extend_from_slice(&array.bytes[row * block..(row + 1) * block]);
                }
                None => out.extend_from_slice(file_blocks.next().expect("counted above")),
            }
        }
        Ok(())
    }

    /// The compression policy applied to newly written arrays. For a store
    /// opened from disk this reflects the policy persisted at creation (restored
    /// from the file); in-memory stores report [`Compression::None`].
    pub fn compression(&self) -> Compression {
        self.backend.compression()
    }

    /// The filesystem path backing this store's HDF5 array file, or `None`
    /// for an in-memory store.
    pub fn file_path(&self) -> Option<&Path> {
        self.file_path.as_deref()
    }

    /// The byte budget an open transaction's buffered adds are held to.
    /// See [`Self::set_write_buffer_bytes`].
    pub fn write_buffer_bytes(&self) -> usize {
        self.write_buffer.max_bytes()
    }

    /// Set the byte budget an open transaction's buffered adds are held to.
    ///
    /// Inside a transaction a packed add joins a buffered block per pool rather
    /// than filling a growth-pool slot, and the block becomes one dataset at
    /// the commit (see [`Self::begin_transaction`]). This is the ceiling on
    /// what those blocks hold across every pool: cross it and the widest block
    /// is written out early, which costs an extra dataset and nothing else.
    ///
    /// It therefore decides **how wide a dataset a span of single adds can
    /// produce**, which is the one thing [`Self::add_time_series_bulk`] does
    /// differently — a batch handed over as a list is written as one block with
    /// no budget applied, because the caller is already holding it. Raise this
    /// to give a run of single adds the same dataset the equivalent bulk add
    /// would write; the memory that buys is the memory the bulk add's caller
    /// was holding anyway.
    ///
    /// The figure is a property of *this handle*, not of the artifact: nothing
    /// is persisted, and a store reopened elsewhere is back to the default.
    /// That is deliberate — it is a budget for the writing process, and a
    /// machine that cannot afford the value another machine chose should not
    /// inherit it.
    ///
    /// A per-pool block still stops at the width one chunk row holds
    /// (`MAX_CHUNK_BYTES` over one column's element block), which no budget
    /// raises: past that a dataset is spilled regardless, exactly as a bulk add
    /// that wide spills.
    ///
    /// Takes effect immediately. Lowering it below what an open transaction has
    /// already buffered writes blocks out before returning, so the new bound
    /// holds from here rather than from the next add.
    ///
    /// On an in-memory store the budget still bounds what the buffer holds, but
    /// it shapes nothing: that backend has no datasets to size.
    ///
    /// The same figure bounds a rewrite — [`Self::persist_to`],
    /// [`Self::persist_arrays_to`], [`Self::compact`] — which reads and writes
    /// each packed pool in blocks of at most this many bytes, so a pool wider
    /// than the budget lands as several datasets rather than one. A block is
    /// never narrower than one column, so a single column larger than the
    /// budget is still read and written whole.
    ///
    /// # Errors
    ///
    /// [`TimeSeriesError::InvalidParameter`] if `bytes` is zero — a pool's
    /// width cap floors at one column, so a zero budget would not mean "do not
    /// buffer" but "one dataset per array", which is the layout the block-of-one
    /// rule exists to avoid.
    pub fn set_write_buffer_bytes(&mut self, bytes: usize) -> Result<()> {
        if bytes == 0 {
            return Err(TimeSeriesError::InvalidParameter(
                "write_buffer_bytes must be greater than zero".into(),
            ));
        }
        self.write_buffer.set_max_bytes(bytes, &mut *self.backend)
    }

    /// Reopen the backend at `path`. The write buffer, and the budget the
    /// caller set on it, are this store's rather than the backend's, so a
    /// swap — [`Self::compact`] and a same-path [`Self::persist_to`] both close
    /// the file so a rename can replace it — carries both across untouched.
    fn reopen_backend(&mut self, path: &Path) -> Result<()> {
        self.backend = open_backend(path, self.read_only)?;
        Ok(())
    }

    /// Mirrors the spec's `add_time_series` signature; the public surface is
    /// intentionally wide here. Use [`AddRequest`] + [`Self::add_time_series_bulk`]
    /// for ergonomic call sites.
    ///
    /// **Adding many series one at a time outside a transaction is the slow
    /// path**, for two reasons. Each such call flushes the HDF5 file before its
    /// catalog row commits, so a row can never name bytes the file did not
    /// receive (see `flush_before_commit`), and that flush costs roughly
    /// the same whether it pushes one array or a thousand — it is a walk of
    /// libhdf5's metadata cache, not a write proportional to what changed. And
    /// each one writes a single column into a pool chunked one timestamp row at
    /// a time, so it read-modify-writes every chunk of the pool it joins.
    ///
    /// Wrap a run of adds in [`Self::begin_transaction`], or use
    /// [`Self::add_time_series_bulk`], and both costs go away: the flush happens
    /// once for the whole span, and the span's adds are written together as
    /// batch-sized blocks whose chunks are filled whole. Measured on 400 hourly
    /// week-long f64 series against an on-disk store, release build: ~2.1 s one
    /// at a time against ~61 ms inside one transaction.
    pub fn add_time_series(
        &mut self,
        owner_id: i64,
        owner_type: &str,
        owner_category: OwnerCategory,
        data: TimeSeriesData,
        features: Features,
    ) -> Result<TimeSeriesId> {
        self.add(AddRequest {
            owner_id,
            owner_type: owner_type.to_string(),
            owner_category,
            data,
            features,
        })
    }

    /// Add one time series from an [`AddRequest`]. Equivalent to
    /// [`Self::add_time_series`] — both preserve the series' `element_type`,
    /// `units`, `quantity_kind`, `unit_system`, `component_field`, and
    /// `application_data`, since those travel on the [`TimeSeriesData`] itself.
    /// Pays the same per-call flush — see [`Self::add_time_series`] on
    /// batching a run of these.
    pub fn add(&mut self, request: AddRequest) -> Result<TimeSeriesId> {
        self.add_requests(vec![request])
            .map(|mut added| added.remove(0))
    }

    /// Bulk insert. All-or-nothing: any error rolls back every association and
    /// array put performed in this call.
    ///
    /// Packed series are grouped by pool and each group is written as one or
    /// more batch-sized datasets that fill whole chunks, rather than one slow
    /// column at a time. Inside a transaction the groups join the store's write
    /// buffer instead, and are written as blocks at the commit (see
    /// [`Self::begin_transaction`]).
    ///
    /// **A pool that gets a single array from the batch is not a block**: it
    /// fills a growth-pool slot, as a lone [`Self::add_time_series`] does, rather
    /// than claiming a dataset sized to one column (see `put_block`). That
    /// covers a batch of one too — a binding whose `add_time_series` *is* a
    /// one-item batch (Julia's, through the C ABI) gets the shared pool, not
    /// one dataset per call. A lone *irregular* array is written standalone
    /// instead, unless the file already holds a pool for its time axis: an
    /// irregular pool is shared only by series on that exact axis, so a pool of
    /// one would never fill.
    #[tracing::instrument(skip(self, items), fields(count = items.len()))]
    pub fn add_time_series_bulk(&mut self, items: Vec<AddRequest>) -> Result<Vec<TimeSeriesId>> {
        self.add_requests(items)
    }

    /// Begin a buffered bulk add. Requests pushed onto the returned [`BulkAdd`]
    /// are accumulated in memory and written together by [`BulkAdd::commit`],
    /// exactly as one [`Self::add_time_series_bulk`] of them would be.
    /// Dropping the guard without committing discards the buffer (writes nothing).
    pub fn bulk_add(&mut self) -> BulkAdd<'_> {
        BulkAdd {
            store: self,
            items: Vec::new(),
            committed: false,
        }
    }

    /// The one write path every add takes: write every array — packed ones a
    /// block per pool, standalone ones individually — then insert every
    /// association in one savepoint. All-or-nothing: whatever fails, the arrays
    /// this call stored are removed again (see [`Self::settle`]).
    #[tracing::instrument(skip(self, items), fields(count = items.len()))]
    fn add_requests(&mut self, items: Vec<AddRequest>) -> Result<Vec<TimeSeriesId>> {
        let mut staged = FileObjects::default();
        let result = self.add_requests_staged(&items, &mut staged);
        self.settle(staged, result)
    }

    /// The body of [`Self::add_requests`], recording what it physically wrote
    /// into `staged`. Every exit — including the `?` ones — hands `staged` back
    /// to [`Self::settle`], which is what makes the all-or-nothing claim true
    /// for the failures that are not the metadata insert.
    fn add_requests_staged(
        &mut self,
        items: &[AddRequest],
        staged: &mut FileObjects,
    ) -> Result<Vec<TimeSeriesId>> {
        if self.read_only {
            return Err(TimeSeriesError::ReadOnlyStore);
        }
        self.check_transaction_alive()?;
        if items.is_empty() {
            return Ok(Vec::new());
        }

        // Derive (and validate) every item's parts before writing anything, so a
        // bad request part-way through the batch cannot leave an array behind.
        let parts: Vec<RequestParts> = items
            .iter()
            .map(build_request_parts)
            .collect::<Result<_>>()?;
        // Shared across the whole call: the timestamp vectors are written in the
        // loop below, the feature sets by `insert_association` further down, and
        // both are deduplicated over the same batch. The explicit time axes go
        // in before the rows that name them, for the same reason the arrays do:
        // a committed row must never name something the file does not hold.
        // Held by the transaction when one is open, so a run of adds interns each
        // shared set once for the span rather than once per call. Taken out for
        // the duration: every `?` below therefore drops it. That is conservative
        // rather than exact — an add that fails has had its savepoint (if it took
        // one) rolled back and `settle` has removed the arrays it staged, so some
        // of what the cache remembered may be gone, and re-interning costs only an
        // `INSERT OR IGNORE`.
        let in_txn = self.in_transaction();
        let mut shared_sets = if in_txn {
            std::mem::take(&mut self.txn.shared_sets)
        } else {
            SharedSetCache::default()
        };
        for part in &parts {
            stage_timestamp_vector(
                &mut *self.backend,
                part.group,
                part.meta.timestamps.as_deref(),
                &mut shared_sets,
                staged,
            )?;
        }

        if self.in_transaction() {
            // Every packed array joins its pool's block in the write buffer, in
            // arrival order, so the buffer does the grouping — which is what
            // lets a run of small batches (a binding whose single add *is* a
            // one-item batch) coalesce into the dataset one batch of them all
            // would write. Each is staged as it is accepted, so a failure
            // part-way leaves the earlier ones for `settle` to unwind.
            for (item, part) in items.iter().zip(&parts) {
                if self.put_array(&part.hash, item.data.array(), part.group, part.layout)? {
                    staged.arrays.push(part.hash);
                }
            }
        } else {
            // Group packed inputs by their pool — `(dtype, element_shape,
            // length)` plus the time axis — and write each as a block with
            // `put_block`, the block writer the buffer uses. Standalone inputs
            // (the dense forecasts) keep the per-array path.
            //
            // A hash names bytes, not a time axis, so one batch can carry the
            // same array under two pools — identical values at two
            // resolutions. Only its first request writes it, as inside a
            // transaction, where arrival order decides: otherwise the pool
            // that claims the bytes would follow the map's iteration order,
            // and the file would differ from run to run.
            let mut pools: HashMap<PoolKey, Vec<usize>> = HashMap::new();
            let mut seen: HashSet<[u8; 32]> = HashSet::new();
            for (i, (item, part)) in items.iter().zip(&parts).enumerate() {
                let array = item.data.array();
                if !seen.insert(part.hash) {
                    continue;
                }
                if part.layout.is_packed() {
                    pools
                        .entry(pool_key(array, part.group))
                        .or_default()
                        .push(i);
                } else if self.put_array(&part.hash, array, part.group, part.layout)? {
                    staged.arrays.push(part.hash);
                }
            }
            for (pool, idxs) in &pools {
                let hashes: Vec<[u8; 32]> = idxs.iter().map(|&i| parts[i].hash).collect();
                let arrays: Vec<&TypedArray> =
                    idxs.iter().map(|&i| items[i].data.array()).collect();
                let written = put_block(&mut *self.backend, &hashes, &arrays, pool.3)?;
                staged.arrays.extend(
                    hashes
                        .iter()
                        .zip(written)
                        .filter_map(|(hash, written)| written.then_some(*hash)),
                );
            }
        }

        // Inside a transaction the flush waits for the outermost commit.
        let flush = !self.in_transaction();
        // The savepoint is what makes a *multi*-statement write all-or-nothing:
        // it is the point the inserts rewind to when a later one fails, and the
        // point the array flush must land before. A call issuing exactly one
        // insert inside an already-open transaction needs neither -- there is no
        // earlier insert to rewind, and the flush is deferred to the outermost
        // commit -- so the SAVEPOINT/RELEASE pair is two SQL statements bought
        // for nothing. That is the whole per-add cost a binding pays when its
        // single add is a one-item batch, which is how every add arrives once a
        // client stops buffering them itself.
        let wrap = flush || parts.len() > 1;
        let ids = if wrap {
            let tx = self.metadata.savepoint()?;
            let ids = parts
                .iter()
                .map(|p| insert_association(&tx, &p.meta, &mut shared_sets).map(TimeSeriesId))
                .collect::<Result<Vec<_>>>()?;
            if flush {
                flush_before_commit(&mut *self.backend, staged)?;
            }
            tx.commit()?;
            ids
        } else {
            // `flush` is false here by construction, so nothing waits on a commit
            // this branch does not make.
            parts
                .iter()
                .map(|p| {
                    insert_association(self.metadata.conn(), &p.meta, &mut shared_sets)
                        .map(TimeSeriesId)
                })
                .collect::<Result<Vec<_>>>()?
        };
        if in_txn {
            self.txn.shared_sets = shared_sets;
        }
        tracing::debug!(count = ids.len(), "add committed");
        Ok(ids)
    }

    /// A `DeterministicSingleTimeSeries` is a view over a stored
    /// `SingleTimeSeries` array, so a removal must not leave a DST whose array
    /// no `SingleTimeSeries` association backs any more. Called inside the
    /// removal transaction (after the deletes) with the arrays the removed
    /// `SingleTimeSeries` rows resolved to; errors roll the transaction back.
    /// The check is on the post-removal state, so a batch that removes the DST
    /// together with its backing series passes regardless of order.
    /// Owner-scoped `clear_time_series` is deliberately exempt: it drops every
    /// association of the owner at once.
    ///
    /// The unit is the **forecast family** — `(owner, name, resolution,
    /// features)`, the tuple `transform_single_time_series` files the view under
    /// beside its source — *and* the array both halves reference. A derived view
    /// shares both with its source, and either alone admits a false match:
    /// keying on the hash would let two owners' byte-identical
    /// `SingleTimeSeries` stand in for each other, while keying on the family
    /// alone would pin a `SingleTimeSeries` that merely shares the family with a
    /// view copied there over a different array — a row
    /// [`Self::copy_time_series`] writes on purpose. See
    /// [`crate::metadata::forecast_family_conflict_on_array`].
    fn check_no_orphaned_dst(
        tx: &rusqlite::Connection,
        removed_sts: impl IntoIterator<Item = crate::metadata::DeletedRow>,
    ) -> Result<()> {
        let mut seen = HashSet::new();
        for row in removed_sts {
            let family = (
                row.owner_id,
                row.owner_category,
                row.name.clone(),
                row.resolution,
                row.features_hash,
                row.data_hash,
            );
            if !seen.insert(family) {
                continue;
            }
            let probe =
                |ts_type| crate::metadata::forecast_family_conflict_on_array(tx, &row, ts_type);
            if probe(TimeSeriesType::DeterministicSingleTimeSeries)?
                && !probe(TimeSeriesType::SingleTimeSeries)?
            {
                return Err(TimeSeriesError::InvalidParameter(format!(
                    "cannot remove SingleTimeSeries '{}' (owner {}): it backs a \
                     DeterministicSingleTimeSeries; remove the derived forecast first",
                    row.name, row.owner_id
                )));
            }
        }
        Ok(())
    }

    /// Remove every association named by its catalog `id`, in one
    /// all-or-nothing transaction, dropping each underlying array that no
    /// surviving association references. Returns the number of associations
    /// removed.
    ///
    /// The removal-direction counterpart of [`Self::read_by_ids`]: a consumer
    /// that recorded ids in its own model retires one without reconstructing
    /// the key it was filed under. An id names exactly one row, so this is also
    /// the precise removal — a removal by key would have to let a NULL interval
    /// match any interval, and could therefore sweep a whole forecast family.
    ///
    /// [`TimeSeriesError::NotFound`] if any id names no row, rolling the whole
    /// batch back — a stale reference means the caller's model disagrees with
    /// the store, and ids are never reissued, so it cannot come to name a
    /// different series later. Sift the set with [`Self::association_exists`]
    /// first when some references are expected to have gone. A repeated id is
    /// removed (and counted) once.
    #[tracing::instrument(skip(self, ids), fields(count = ids.len()))]
    pub fn remove_by_ids(&mut self, ids: &[TimeSeriesId]) -> Result<usize> {
        self.remove_by_ids_inner(ids, None)
    }

    /// [`Self::remove_by_ids`], but removing only rows that belong to `owner` —
    /// every id is confirmed against the catalog and deleted inside one
    /// transaction, and a single mismatch rolls the whole batch back with
    /// [`TimeSeriesError::OwnerMismatch`].
    ///
    /// For the consumer whose model addresses a series by id but *reasons* about
    /// it as one owner's — "retire this component's series" — where the id alone
    /// is the wrong request. Such a caller cannot assemble this out of the
    /// unguarded parts: an id survives [`Self::replace_owner`], so
    /// a `get_metadata_by_id` that confirms the owner and a `remove_by_ids` that
    /// then deletes are two calls with a window between them, and a reassignment
    /// landing in that window makes the removal retire the *new* owner's series
    /// — precisely what checking the owner was meant to prevent. Here the check
    /// and the delete are the same transaction, so there is no window.
    ///
    /// An owner is `(owner_id, owner_category)`; the category matters as well as
    /// the id, since a component and a supplemental attribute can share one.
    #[tracing::instrument(skip(self, ids), fields(count = ids.len()))]
    pub fn remove_by_ids_for_owner(
        &mut self,
        ids: &[TimeSeriesId],
        owner: (i64, OwnerCategory),
    ) -> Result<usize> {
        self.remove_by_ids_inner(ids, Some(owner))
    }

    /// The shared body of the two id-addressed removals. `expected_owner` is the
    /// guard the [`Self::remove_by_ids_for_owner`] form sets; `None` removes
    /// whatever the ids name.
    fn remove_by_ids_inner(
        &mut self,
        ids: &[TimeSeriesId],
        expected_owner: Option<(i64, OwnerCategory)>,
    ) -> Result<usize> {
        let (count, garbage) = self.write_catalog(|tx| {
            let mut removed_hashes: Vec<[u8; 32]> = Vec::with_capacity(ids.len());
            let mut removed_sts: Vec<crate::metadata::DeletedRow> = Vec::new();
            let mut seen_ids = HashSet::new();
            for &id in ids {
                if !seen_ids.insert(id) {
                    continue;
                }
                // An error rolls the batch back — an owner mismatch on the last
                // id undoes the deletes the earlier ones already did.
                let Some(row) = MetadataStore::delete_by_id(tx, id.get(), expected_owner)? else {
                    return Err(TimeSeriesError::NotFound);
                };
                removed_hashes.push(row.data_hash);
                if row.time_series_type == TimeSeriesType::SingleTimeSeries {
                    removed_sts.push(row);
                }
            }
            // Checked after all deletes, so a batch removing a DST together with
            // its backing series passes regardless of order — and the arrays
            // are counted after them too, so a hash referenced only by other
            // rows removed in the same batch is reclaimed as well.
            Self::check_no_orphaned_dst(tx, removed_sts)?;
            let garbage = FileObjects {
                arrays: unreferenced_in(tx, &removed_hashes, "data_hash")?,
                timestamps: Vec::new(),
            };
            Ok((removed_hashes.len(), garbage))
        })?;
        self.free_or_defer(garbage);
        Ok(count)
    }

    /// Remove every time series matching `filter` in one all-or-nothing
    /// transaction, dropping newly unreferenced arrays like
    /// [`Self::remove_by_ids`]. Returns the number of associations removed;
    /// an empty match is `Ok(0)`.
    ///
    /// The one removal that does not take ids, because enumerating them first
    /// is the wrong shape for "remove everything matching": the filter is the
    /// request. It resolves to ids internally and removes those, so the two
    /// removals share one path.
    pub fn remove_by_filter(&mut self, filter: ListFilter) -> Result<usize> {
        if self.read_only {
            return Err(TimeSeriesError::ReadOnlyStore);
        }
        let ids: Vec<TimeSeriesId> = self
            .list_metadata(filter)?
            .into_iter()
            .filter_map(|m| m.id)
            .collect();
        if ids.is_empty() {
            return Ok(0);
        }
        self.remove_by_ids(&ids)
    }

    /// Remove every time series for the owner `(owner_id, owner_category)`, or
    /// every time series in the store when `owner` is `None`. Returns the count
    /// removed.
    ///
    /// Unlike the targeted removals, this also reclaims the explicit time axes
    /// the clear left unreferenced: it orphans them wholesale, and a cleared
    /// store may never see the compaction that would otherwise sweep them.
    pub fn clear_time_series(&mut self, owner: Option<(i64, OwnerCategory)>) -> Result<usize> {
        // `delete_all` empties `feature_sets` outright, and the axis sweep below
        // takes the timestamp vectors, so every entry the cache holds is about to
        // stop being true. Cleared up front: were an add to follow this inside
        // the same transaction, a surviving entry would let it skip interning a
        // set and file a row naming one that is gone.
        self.invalidate_shared_sets();
        let (count, arrays) = self.write_catalog(|tx| {
            let removed = match owner {
                Some((id, category)) => MetadataStore::delete_by_owner(tx, id, category)?,
                None => MetadataStore::delete_all(tx)?,
            };
            Ok((removed.len(), unreferenced_in(tx, &removed, "data_hash")?))
        })?;
        // Clearing is the one removal that reclaims time axes eagerly, for the
        // reason the feature sets go in the same breath: it orphans them
        // wholesale, and a cleared store may never see a compaction. Every other
        // removal leaves an unreferenced axis for `compact`, because one series
        // going does not say the cohort is empty. The clear has committed, so a
        // sweep that cannot run leaves them for `compact` too.
        let timestamps = self.orphaned_timestamp_vectors().unwrap_or_else(|e| {
            tracing::warn!(error = %e, "cleared time series; time axes left for compaction");
            Vec::new()
        });
        // The sweep ran on the caller's connection. If it was the statement
        // that made SQLite roll an enclosing transaction back, the clear went
        // with it and cannot be reported as done.
        self.check_transaction_alive()?;
        self.free_or_defer(FileObjects { arrays, timestamps });
        Ok(count)
    }

    /// Reassign every time series owned by `old_owner` to `new_owner`. The
    /// underlying arrays are content-addressed and shared, so only the
    /// association rows change. Returns the number of associations updated.
    pub fn replace_owner(
        &mut self,
        old_owner: i64,
        new_owner: i64,
        owner_category: OwnerCategory,
    ) -> Result<usize> {
        self.write_catalog(|tx| {
            // Moving an owner's rows can land a `Deterministic` in a family that
            // already holds the `DeterministicSingleTimeSeries` view of the same
            // series, or the reverse — a state the rest of the code treats as
            // unreachable. Checked over the whole moved set, because the move is
            // one `UPDATE`.
            if let Some((name, moving, existing)) =
                crate::metadata::forecast_family_conflict_on_owner_move(
                    tx,
                    old_owner,
                    new_owner,
                    owner_category,
                )?
            {
                return Err(TimeSeriesError::InvalidParameter(format!(
                    "cannot move owner {old_owner} to {new_owner}: '{name}' would put a {} \
                     and a {} in the same series family; they are mutually exclusive",
                    moving.as_str(),
                    existing.as_str(),
                )));
            }
            MetadataStore::replace_owner(tx, old_owner, new_owner, owner_category)
        })
    }

    /// Copy an existing association onto another owner, optionally renaming it.
    ///
    /// Arrays are content-addressed, so this writes only a new association row
    /// pointing at the same `data_hash`: no array data is duplicated. Every
    /// descriptive column is carried over verbatim — crucially the
    /// `time_series_type`, so a `DeterministicSingleTimeSeries` stays one instead
    /// of being materialized into a dense `Deterministic` (which is what a
    /// read-then-write copy through the bindings would produce).
    ///
    /// The copy keeps the source's `owner_category`; `new_name` defaults to the
    /// source name. Fails with `DuplicateTimeSeries` if the destination already
    /// holds a series with the same identity.
    #[tracing::instrument(skip(self), fields(src_id = src.get()))]
    pub fn copy_time_series(
        &mut self,
        src: TimeSeriesId,
        dst_owner_id: i64,
        dst_owner_type: &str,
        new_name: Option<&str>,
    ) -> Result<TimeSeriesId> {
        if self.read_only {
            return Err(TimeSeriesError::ReadOnlyStore);
        }

        let mut meta = self
            .metadata
            .get_by_id(src.get(), &*self.backend)?
            .ok_or(TimeSeriesError::NotFound)?;
        meta.owner_id = dst_owner_id;
        meta.owner_type = dst_owner_type.to_string();
        if let Some(name) = new_name {
            meta.name = name.to_string();
        }
        // The copy is its own catalog row and gets its own id. `meta` came from
        // a read, so its `id` is the *source's* — carrying it over would make
        // this an explicit-id insert of an id that is by definition already
        // taken, and the primary key would reject it. Every column the copy
        // does keep is descriptive; this one describes the row.
        meta.id = None;

        let dst = KeyIdentity {
            owner_id: meta.owner_id,
            owner_category: meta.owner_category,
            time_series_type: meta.time_series_type,
            name: meta.name.clone(),
            resolution: meta.resolution,
            interval: meta.interval,
            features: meta.features.clone(),
        };
        if self.metadata.exists(&identity_filter(&dst))? {
            return Err(TimeSeriesError::DuplicateTimeSeries);
        }

        // A `DeterministicSingleTimeSeries` copies as itself, source or no
        // source at the destination (a hybrid system copies a subcomponent's
        // view under a prefixed name and never the series behind it). The copy
        // holds the array by hash like any row, so it is never dangling; what
        // it lacks is a source in its own family, which only matters to the
        // removal guard -- and that guard is per family, so the copy neither
        // pins nor is pinned by anyone else's source.
        self.write_catalog(|tx| {
            check_forecast_family_free(tx, &meta, "copy")?;
            MetadataStore::insert(tx, &meta).map(TimeSeriesId)
        })
    }

    /// Insert association rows verbatim, filing each under the `id` it carries.
    ///
    /// The write half of the OpenAPI document round trip (see
    /// [`Self::import_time_series_associations_openapi`], which owns the wire
    /// spelling and calls this). Rows only: every row must name an array the
    /// store already holds, because the document carries locators, never
    /// values. The arrays arrive with the artifact.
    ///
    /// All-or-nothing, and validated before anything is written:
    ///
    /// - Each row's `data_hash` must be present in the backend. A row naming an
    ///   array the store does not hold would be a dangling association — the
    ///   store opens cleanly, lists the series, and reads nothing — which is
    ///   the failure [`TimeSeriesError::StoreExists`] exists to prevent,
    ///   arriving by a different door.
    /// - Each row's declared geometry must be the array's. `[length,
    ///   *element_shape]` is the native shape, so it is checked against the one
    ///   the backend holds: a document naming a real array under a length or
    ///   element shape it was not hashed from would otherwise file a row whose
    ///   metadata and data disagree.
    /// - An irregular row — a `NonSequentialTimeSeries` or a
    ///   `PersistentTimeSeries` — must carry its time axis in `timestamps`, and
    ///   that axis must already be in the array file, with as many entries as
    ///   the row declares. The axis cannot be inferred from the values: arrays
    ///   are content-addressed, so two irregular series with byte-identical
    ///   values on *different* axes share one stored array — and the two types
    ///   pool with each other, so they need not even be of the same type — and
    ///   only `timestamps_hash` tells them apart. The wire form therefore
    ///   locates the axis explicitly (`timestamps_uri`), which
    ///   [`Self::import_time_series_associations_openapi`] resolves before
    ///   calling this. A `PersistentTimeSeries` reaches this rows-only entry
    ///   point only from a native caller: it is an infrastore-local extension,
    ///   outside the six types the wire contract defines, so a document
    ///   naming one is refused before it is decoded.
    /// - A `DeterministicSingleTimeSeries` is a view of a `SingleTimeSeries`,
    ///   so its source must be present — in this batch or already stored. Views
    ///   are therefore written last, after the rows they may depend on.
    ///
    /// Returns the number of rows inserted.
    pub fn import_association_rows(&mut self, rows: Vec<TimeSeriesMetadata>) -> Result<usize> {
        if self.read_only {
            return Err(TimeSeriesError::ReadOnlyStore);
        }
        // Resolved once for the batch rather than per row: a cohort of irregular
        // series shares one axis, so this is a handful of hashes however many
        // rows name them.
        let mut stored_axes: Option<HashSet<[u8; 32]>> = None;
        for meta in &rows {
            // Both irregular types sit on an explicit time axis, and neither
            // can have it inferred: arrays are content-addressed and the two
            // types pool with each other, so identical values on different axes
            // are one stored array. The row must therefore name the axis, and
            // the store must already hold it — it arrives in the array file,
            // like the arrays.
            if matches!(
                meta.time_series_type,
                TimeSeriesType::NonSequentialTimeSeries | TimeSeriesType::PersistentTimeSeries
            ) {
                let ts_type = meta.time_series_type.as_str();
                let Some(timestamps) = meta.timestamps.as_deref() else {
                    return Err(TimeSeriesError::InvalidParameter(format!(
                        "cannot import {ts_type} '{}' (owner {}): the row names no \
                         time axis, and one cannot be inferred from the values — two irregular \
                         series with identical values on different axes share one \
                         content-addressed array. A document supplies the axis as \
                         `timestamps_uri`",
                        meta.name, meta.owner_id,
                    )));
                };
                if let Some(length) = meta.length
                    && length != timestamps.len()
                {
                    return Err(TimeSeriesError::InvalidParameter(format!(
                        "cannot import {ts_type} '{}' (owner {}): it declares \
                         length {length} but names a time axis of {} timestamps",
                        meta.name,
                        meta.owner_id,
                        timestamps.len(),
                    )));
                }
                let axis = crate::hash::timestamps_hash(timestamps);
                let axes = match &stored_axes {
                    Some(axes) => axes,
                    None => stored_axes.insert(self.stored_time_axes()?),
                };
                if !axes.contains(&axis) {
                    return Err(TimeSeriesError::InvalidParameter(format!(
                        "cannot import {ts_type} '{}' (owner {}): it names time \
                         axis {}, which this store does not hold — the axis arrives with the \
                         artifact, like the arrays",
                        meta.name,
                        meta.owner_id,
                        crate::hash::hash_hex(&axis),
                    )));
                }
            }
            if !self.holds_array(&meta.data_hash)? {
                return Err(TimeSeriesError::InvalidParameter(format!(
                    "cannot import '{}' (owner {}): it names array {}, which this store does \
                     not hold. An import writes rows only — the arrays arrive with the \
                     artifact — so the row would be a dangling reference",
                    meta.name,
                    meta.owner_id,
                    crate::hash::hash_hex(&meta.data_hash),
                )));
            }
            // Holding the array is not the same as the row describing it. The
            // hash proves nothing about *this* row's columns: a document is
            // free to name a real array and declare a length or element shape
            // that is not the one it was hashed from, and the row would then
            // report a geometry the bytes do not have — a static read handing
            // back metadata and data that disagree, a forecast read failing
            // somewhere later with no mention of the import. A declared dtype
            // that lies is already refused on the read path (`check_dtype`);
            // this is the half that would otherwise be silent.
            if let Some(length) = meta.length {
                let mut declared = Vec::with_capacity(meta.element_shape.len() + 1);
                declared.push(length);
                declared.extend_from_slice(&meta.element_shape);
                let stored = self.array_shape(&meta.data_hash)?;
                if declared != stored {
                    return Err(TimeSeriesError::InvalidParameter(format!(
                        "cannot import '{}' (owner {}): it declares shape {declared:?} for \
                         array {}, which this store holds with shape {stored:?}",
                        meta.name,
                        meta.owner_id,
                        crate::hash::hash_hex(&meta.data_hash),
                    )));
                }
            }
        }

        // The same all-or-none rule as a bulk add: the schema requires
        // `association_id` on every row, so a document missing some is not one
        // this store wrote, and mixing assigned with supplied ids would make the
        // outcome depend on insertion order (which, with views deferred below,
        // is not even the document's own order).
        let explicit = rows.iter().filter(|m| m.id.is_some()).count();
        if explicit != 0 && explicit != rows.len() {
            return Err(TimeSeriesError::InvalidParameter(format!(
                "{explicit} of {} rows carry an association_id and the rest do not; a \
                 document either supplies one for every row or for none",
                rows.len()
            )));
        }

        // Views last: a `DeterministicSingleTimeSeries` is a view of a
        // `SingleTimeSeries`, and `check_forecast_family_free` reads the rows
        // already inserted, so the order within one batch is load-bearing
        // rather than cosmetic.
        let (views, plain): (Vec<_>, Vec<_>) = rows
            .into_iter()
            .partition(|m| m.time_series_type == TimeSeriesType::DeterministicSingleTimeSeries);

        self.write_catalog(|tx| {
            let ids: Vec<i64> = plain
                .iter()
                .chain(views.iter())
                .filter_map(|m| m.id.map(TimeSeriesId::get))
                .collect();
            MetadataStore::check_explicit_time_series_ids(tx, &ids)?;
            let mut shared_sets = SharedSetCache::default();
            for meta in &plain {
                insert_association(tx, meta, &mut shared_sets)?;
            }
            for meta in &views {
                // A view without its source is a state
                // `transform_single_time_series` never produces, and one a later
                // remove of the shared array's other holder would leave
                // dangling. The plain rows are already in, so one family probe
                // covers "in this document" and "already stored".
                let has_source = crate::metadata::forecast_family_conflict(
                    tx,
                    meta.owner_id,
                    meta.owner_category,
                    &meta.name,
                    meta.resolution,
                    &crate::hash::features_hash(&meta.features),
                    TimeSeriesType::SingleTimeSeries,
                )?;
                if !has_source {
                    return Err(TimeSeriesError::InvalidParameter(format!(
                        "cannot import DeterministicSingleTimeSeries '{}' (owner {}): it is a \
                         view of a SingleTimeSeries that is neither in this document nor \
                         already stored",
                        meta.name, meta.owner_id,
                    )));
                }
                insert_association(tx, meta, &mut shared_sets)?;
            }
            Ok(plain.len() + views.len())
        })
    }

    /// Reconstruct the series described by `meta`, reading its array (or the
    /// requested `time_range` slice) from the backend.
    fn materialize_time_series(
        &self,
        meta: &TimeSeriesMetadata,
        time_range: Option<TimeRange>,
    ) -> Result<TimeSeriesData> {
        self.materialize_prefetched(meta, time_range, None)
    }

    /// [`Self::materialize_time_series`] with the series' whole array already
    /// read, by a bulk read that fetched it alongside others from the same pool.
    /// Only an irregular type with no `time_range` takes one.
    fn materialize_prefetched(
        &self,
        meta: &TimeSeriesMetadata,
        time_range: Option<TimeRange>,
        prefetched: Option<TypedArray>,
    ) -> Result<TimeSeriesData> {
        // The descriptors describe the series but live on the catalog row, not
        // in the array bytes. Filling them in here — once, for every variant —
        // is what makes a read round-trip what a write declared.
        let mut data = self.materialize_array(meta, time_range, prefetched)?;
        data.set_descriptors(descriptors_of(meta));
        Ok(data)
    }

    /// The array-reconstruction half of [`Self::materialize_time_series`]: builds
    /// the variant from the stored bytes and the row's shape/time fields. The
    /// descriptive attributes are left unset for the caller to fill in.
    fn materialize_array(
        &self,
        meta: &TimeSeriesMetadata,
        time_range: Option<TimeRange>,
        prefetched: Option<TypedArray>,
    ) -> Result<TimeSeriesData> {
        tracing::debug!(ts_type = ?meta.time_series_type, "metadata loaded");
        // The bound has to be spelled the way the series is, and a mismatch is
        // refused rather than coerced. Checked once here, before any
        // arithmetic, so every type and every entry point gets the same rule.
        let time_range = match time_range {
            Some(range) => {
                range.check_against(
                    meta.time_reference.as_ref(),
                    &format!("{:?} on owner {}", meta.name, meta.owner_id),
                )?;
                Some(range.bounds())
            }
            None => None,
        };
        match meta.time_series_type {
            TimeSeriesType::SingleTimeSeries => {
                let initial = required(
                    meta.initial_timestamp,
                    "SingleTimeSeries",
                    "initial_timestamp",
                )?;
                let resolution = required(meta.resolution, "SingleTimeSeries", "resolution")?;
                let length = required(meta.length, "SingleTimeSeries", "length")?;

                let (data, sliced_initial, sliced_length) = match time_range {
                    None => {
                        let data =
                            self.get_array(&meta.data_hash, meta.element_type.physical_dtype())?;
                        (data, initial, length)
                    }
                    Some((start, end)) => {
                        if end < start {
                            return Err(TimeSeriesError::InvalidParameter("end < start".into()));
                        }
                        if !resolution.is_positive() {
                            return Err(TimeSeriesError::InvalidParameter(
                                "resolution must be positive".into(),
                            ));
                        }
                        // `start` is floored and `end` is ceil-ed onto the
                        // resolution grid (calendar-aware for monthly periods); the
                        // bounds need not be grid-aligned.
                        let start_idx = resolution.floor_steps(initial, start).min(length);
                        let end_idx = resolution
                            .ceil_steps(initial, end)
                            .min(length)
                            .max(start_idx);
                        require_anchorable_slice(
                            resolution,
                            initial,
                            start_idx,
                            end_idx - start_idx,
                            &meta.name,
                            "timestep",
                        )?;
                        let data = self.get_slice(
                            &meta.data_hash,
                            meta.element_type.physical_dtype(),
                            start_idx..end_idx,
                        )?;
                        let new_initial =
                            resolution
                                .add_to(initial, start_idx as i64)
                                .ok_or_else(|| {
                                    TimeSeriesError::IntegrityError(
                                        "sliced initial overflow".into(),
                                    )
                                })?;
                        (data, new_initial, end_idx - start_idx)
                    }
                };

                Ok(TimeSeriesData::SingleTimeSeries(SingleTimeSeries {
                    initial_timestamp: sliced_initial,
                    resolution,
                    length: sliced_length,
                    data,
                    name: meta.name.clone(),
                    // The descriptors are filled in by
                    // `materialize_time_series`; the element type is set here
                    // too because it has no "unset" spelling, and this is the
                    // value that call resolves to anyway.
                    element_type: meta.element_type,
                    units: None,
                    quantity_kind: None,
                    unit_system: None,
                    time_reference: None,
                    component_field: None,
                    per_unit_of: None,
                    application_data: None,
                }))
            }
            TimeSeriesType::NonSequentialTimeSeries => {
                let timestamps = required(
                    meta.timestamps.clone(),
                    "NonSequentialTimeSeries",
                    "timestamps",
                )?;
                let length = required(meta.length, "NonSequentialTimeSeries", "length")?;
                if timestamps.len() != length {
                    return Err(TimeSeriesError::IntegrityError(format!(
                        "NonSequentialTimeSeries has {} timestamps but length {length}",
                        timestamps.len()
                    )));
                }

                let (data, timestamps) = match time_range {
                    None => (
                        match prefetched {
                            Some(data) => data,
                            None => {
                                self.get_array(&meta.data_hash, meta.element_type.physical_dtype())?
                            }
                        },
                        timestamps,
                    ),
                    Some((start, end)) => {
                        if end < start {
                            return Err(TimeSeriesError::InvalidParameter("end < start".into()));
                        }
                        let start_idx = timestamps.partition_point(|t| *t < start);
                        let end_idx = timestamps.partition_point(|t| *t < end);
                        let data = self.get_slice(
                            &meta.data_hash,
                            meta.element_type.physical_dtype(),
                            start_idx..end_idx,
                        )?;
                        (data, timestamps[start_idx..end_idx].to_vec())
                    }
                };
                let series = NonSequentialTimeSeries::new(timestamps, data, meta.name.clone())
                    .map_err(TimeSeriesError::IntegrityError)?;
                Ok(TimeSeriesData::NonSequentialTimeSeries(series))
            }
            TimeSeriesType::PersistentTimeSeries => {
                let timestamps = required(
                    meta.timestamps.clone(),
                    "PersistentTimeSeries",
                    "breakpoints",
                )?;
                let length = required(meta.length, "PersistentTimeSeries", "length")?;
                if timestamps.len() != length {
                    return Err(TimeSeriesError::IntegrityError(format!(
                        "PersistentTimeSeries has {} breakpoints but length {length}",
                        timestamps.len()
                    )));
                }

                let (data, timestamps) = match time_range {
                    None => (
                        match prefetched {
                            Some(data) => data,
                            None => {
                                self.get_array(&meta.data_hash, meta.element_type.physical_dtype())?
                            }
                        },
                        timestamps,
                    ),
                    Some((start, end)) => {
                        if end < start {
                            return Err(TimeSeriesError::InvalidParameter("end < start".into()));
                        }
                        // Zero width is settled before anything else, because
                        // the in-force lookup below would otherwise answer a
                        // question nobody asked: `[t, t)` contains no instant,
                        // so there is none to hold a value at, and every other
                        // type returns an empty selection here. That includes
                        // `SingleTimeSeries`, which is the closest analogue —
                        // also a step function, whose "covered interval
                        // overlaps the range" rule selects nothing because an
                        // empty range cannot be overlapped. Running first also
                        // means an empty window before the first breakpoint is
                        // empty rather than an error: the undefined-before-the-
                        // first rule is about an instant the caller asked for,
                        // and this caller asked for none.
                        let (start_idx, end_idx) = if end == start {
                            let at = timestamps.partition_point(|t| *t < start);
                            (at, at)
                        } else {
                            // The one place a persistent read must diverge from
                            // the irregular one above, and the divergence is
                            // the whole point of the type.
                            //
                            // The `NonSequentialTimeSeries` arm takes the first
                            // breakpoint at or after `start`, because that is
                            // the first instant it defines a value at. A step
                            // function defines a value at `start` itself — the
                            // one carried by the breakpoint *in force* there —
                            // so the slice has to begin one earlier, or the
                            // caller's window opens on an interval the returned
                            // series says nothing about. Do not "fix" the
                            // asymmetry.
                            let start_idx = crate::timestamps::index_at(&timestamps, start)
                                .ok_or_else(|| {
                                    TimeSeriesError::InvalidParameter(format!(
                                        "PersistentTimeSeries {:?} on owner {} has no value at the \
                                     range start {start}: it is before the first breakpoint {}, \
                                     where a step function is undefined",
                                        meta.name,
                                        meta.owner_id,
                                        timestamps
                                            .first()
                                            .map(|t| t.to_string())
                                            .unwrap_or_else(|| "<none>".into()),
                                    ))
                                })?;
                            // The upper bound is unchanged: a breakpoint at or
                            // after `end` is in force only outside the window.
                            // No lower clamp is needed — every breakpoint up to
                            // and including `start_idx` is `<= start < end`, so
                            // this is already at least `start_idx + 1`.
                            (start_idx, timestamps.partition_point(|t| *t < end))
                        };
                        let data = self.get_slice(
                            &meta.data_hash,
                            meta.element_type.physical_dtype(),
                            start_idx..end_idx,
                        )?;
                        (data, timestamps[start_idx..end_idx].to_vec())
                    }
                };
                let series = PersistentTimeSeries::new(timestamps, data, meta.name.clone())
                    .map_err(TimeSeriesError::IntegrityError)?;
                Ok(TimeSeriesData::PersistentTimeSeries(series))
            }
            TimeSeriesType::Deterministic => {
                let dtype = meta.element_type.physical_dtype();
                let shape = self.array_shape(&meta.data_hash)?;
                let initial =
                    required(meta.initial_timestamp, "Deterministic", "initial_timestamp")?;
                let resolution = required(meta.resolution, "Deterministic", "resolution")?;
                let horizon = required(meta.horizon, "Deterministic", "horizon")?;
                let interval = required(meta.interval, "Deterministic", "interval")?;
                let count = required(meta.count, "Deterministic", "count")?;
                let h = compute_h(horizon, resolution).map_err(TimeSeriesError::IntegrityError)?;
                // Validate stored shape: [H, count, *E].
                validate_forecast_shape(&shape, &[h, count], "Deterministic")?;
                let (w0, w1, window_initial) = resolve_windows(
                    initial, resolution, horizon, interval, count, time_range, &meta.name,
                )?;
                let windowed =
                    self.read_forecast_windows(&meta.data_hash, dtype, &shape, 1, w0, w1)?;
                let det = Deterministic::new(
                    window_initial,
                    resolution,
                    horizon,
                    interval,
                    w1 - w0,
                    windowed,
                    meta.name.clone(),
                )
                .map_err(TimeSeriesError::IntegrityError)?;
                Ok(TimeSeriesData::Deterministic(det))
            }

            TimeSeriesType::Probabilistic => {
                let dtype = meta.element_type.physical_dtype();
                let shape = self.array_shape(&meta.data_hash)?;
                let initial =
                    required(meta.initial_timestamp, "Probabilistic", "initial_timestamp")?;
                let resolution = required(meta.resolution, "Probabilistic", "resolution")?;
                let horizon = required(meta.horizon, "Probabilistic", "horizon")?;
                let interval = required(meta.interval, "Probabilistic", "interval")?;
                let count = required(meta.count, "Probabilistic", "count")?;
                let percentiles =
                    required(meta.percentiles.clone(), "Probabilistic", "percentiles")?;
                let h = compute_h(horizon, resolution).map_err(TimeSeriesError::IntegrityError)?;
                let p = percentiles.len();
                // Validate stored shape: [P, H, count, *E].
                validate_forecast_shape(&shape, &[p, h, count], "Probabilistic")?;
                let (w0, w1, window_initial) = resolve_windows(
                    initial, resolution, horizon, interval, count, time_range, &meta.name,
                )?;
                let windowed =
                    self.read_forecast_windows(&meta.data_hash, dtype, &shape, 2, w0, w1)?;
                let prob = Probabilistic::new(
                    window_initial,
                    resolution,
                    horizon,
                    interval,
                    w1 - w0,
                    percentiles,
                    windowed,
                    meta.name.clone(),
                )
                .map_err(TimeSeriesError::IntegrityError)?;
                Ok(TimeSeriesData::Probabilistic(prob))
            }

            TimeSeriesType::Scenarios => {
                let dtype = meta.element_type.physical_dtype();
                let shape = self.array_shape(&meta.data_hash)?;
                let initial = required(meta.initial_timestamp, "Scenarios", "initial_timestamp")?;
                let resolution = required(meta.resolution, "Scenarios", "resolution")?;
                let horizon = required(meta.horizon, "Scenarios", "horizon")?;
                let interval = required(meta.interval, "Scenarios", "interval")?;
                let count = required(meta.count, "Scenarios", "count")?;
                let h = compute_h(horizon, resolution).map_err(TimeSeriesError::IntegrityError)?;
                // scenario_count = shape[0]; validate remaining dims.
                if shape.len() < 3 {
                    return Err(TimeSeriesError::IntegrityError(format!(
                        "Scenarios: stored shape {shape:?} must have at least 3 dims"
                    )));
                }
                let scenario_count = shape[0];
                validate_forecast_shape(&shape, &[scenario_count, h, count], "Scenarios")?;
                let (w0, w1, window_initial) = resolve_windows(
                    initial, resolution, horizon, interval, count, time_range, &meta.name,
                )?;
                let windowed =
                    self.read_forecast_windows(&meta.data_hash, dtype, &shape, 2, w0, w1)?;
                let scen = Scenarios::new(
                    window_initial,
                    resolution,
                    horizon,
                    interval,
                    w1 - w0,
                    scenario_count,
                    windowed,
                    meta.name.clone(),
                )
                .map_err(TimeSeriesError::IntegrityError)?;
                Ok(TimeSeriesData::Scenarios(scen))
            }

            TimeSeriesType::DeterministicSingleTimeSeries => {
                // The stored array is the underlying STS 1-D-like array, shape
                // [total_len, *E]. Synthesize a Deterministic of shape
                // [H, count, *E] by gathering windows.
                //
                // The windows are resolved *before* any data is fetched, and
                // only the rows the gather touches are read. A packed STS
                // dataset is chunked timestamp-major, so a whole-column read
                // inflates one chunk per timestep; fetching the column to hand
                // back one window made a single-window read cost a full read.
                let dtype = meta.element_type.physical_dtype();
                let full_shape = self.array_shape(&meta.data_hash)?;
                let initial = required(
                    meta.initial_timestamp,
                    "DeterministicSingleTimeSeries",
                    "initial_timestamp",
                )?;
                let resolution = required(
                    meta.resolution,
                    "DeterministicSingleTimeSeries",
                    "resolution",
                )?;
                let horizon = required(meta.horizon, "DeterministicSingleTimeSeries", "horizon")?;
                let interval =
                    required(meta.interval, "DeterministicSingleTimeSeries", "interval")?;
                let count = required(meta.count, "DeterministicSingleTimeSeries", "count")?;
                let h = compute_h(horizon, resolution).map_err(TimeSeriesError::IntegrityError)?;
                // A single-window view carries a zero interval; its one window
                // starts at index 0, so the step width is irrelevant.
                let interval_steps = if count == 1 && interval.is_zero() {
                    0
                } else {
                    resolution.divide_into(&interval).map_err(|_| {
                        TimeSeriesError::IntegrityError(format!(
                            "DeterministicSingleTimeSeries: interval ({}) is not an integer \
                             multiple of resolution ({})",
                            interval.to_iso8601(),
                            resolution.to_iso8601()
                        ))
                    })?
                };
                let total_len = full_shape.first().copied().unwrap_or(0);
                // Validate that all windows fit in the underlying array.
                let required = (count.saturating_sub(1)) * interval_steps + h;
                if required > total_len {
                    return Err(TimeSeriesError::IntegrityError(format!(
                        "DeterministicSingleTimeSeries: (count-1)*interval_steps+H = {required} \
                         exceeds total_len = {total_len}"
                    )));
                }
                // Element bytes per underlying step. An empty `elem_shape` is a
                // scalar per step (its product is 1); a zero-width element
                // dimension makes this zero, and the gather below then copies
                // nothing rather than indexing the empty buffer -- the write
                // boundary refuses such a shape, but a read must not panic on it.
                let elem_shape: Vec<usize> = full_shape.get(1..).unwrap_or(&[]).to_vec();
                let elem_factor: usize = elem_shape.iter().product::<usize>() * dtype.size();

                let (w0, w1, window_initial) = resolve_windows(
                    initial, resolution, horizon, interval, count, time_range, &meta.name,
                )?;
                let selected = w1 - w0;

                // The source rows the gather reads: from the first selected
                // window's start to the last one's end. `required <= total_len`
                // above and `w1 <= count` bound `hi`. An empty selection reads
                // nothing.
                let lo = w0 * interval_steps;
                let hi = if selected == 0 {
                    lo
                } else {
                    (w1 - 1) * interval_steps + h
                };
                let arr = self.get_slice(&meta.data_hash, dtype, lo..hi)?;

                // Build output array [H, selected, *E].
                let out_shape: Vec<usize> = std::iter::once(h)
                    .chain(std::iter::once(selected))
                    .chain(elem_shape.iter().copied())
                    .collect();
                let out_nelems: usize = out_shape.iter().product();
                let mut out_bytes = vec![0u8; out_nelems * dtype.size()];

                for j in 0..selected {
                    let k = w0 + j; // source window index
                    for s in 0..h {
                        // Source index within the fetched slice, which starts at `lo`.
                        let src_idx = k * interval_steps + s - lo;
                        let src_off = src_idx * elem_factor;
                        // Row-major offset for [s, j] in [H, selected] with elem_factor.
                        let dst_off = (s * selected + j) * elem_factor;
                        out_bytes[dst_off..dst_off + elem_factor]
                            .copy_from_slice(&arr.bytes[src_off..src_off + elem_factor]);
                    }
                }

                let out_arr = TypedArray::new(dtype, out_shape, out_bytes)
                    .map_err(TimeSeriesError::IntegrityError)?;
                let det = Deterministic::new(
                    window_initial,
                    resolution,
                    horizon,
                    interval,
                    selected,
                    out_arr,
                    meta.name.clone(),
                )
                .map_err(TimeSeriesError::IntegrityError)?;
                Ok(TimeSeriesData::Deterministic(det))
            }
        }
    }

    /// Every matching row *with* its time axis loaded.
    ///
    /// Crate-internal. The public listing is [`Self::list_metadata`], which is
    /// this query without the per-row timestamp read; the only callers that
    /// need the axis are the ones building a `NonSequentialTimeSeries` cohort
    /// (the readers) or serializing a whole store.
    pub(crate) fn list_with_timestamps(
        &self,
        filter: ListFilter,
    ) -> Result<Vec<TimeSeriesMetadata>> {
        self.metadata.list(&filter.into(), Some(&*self.backend))
    }

    /// The stored timestamp vector content-addressed by `hash`, or
    /// [`TimeSeriesError::NotFound`].
    ///
    /// The one place an axis is reachable by its own address rather than through
    /// a row that already names it: an OpenAPI document locates an irregular
    /// series' axis (`timestamps_uri`) instead of carrying it, so the import has
    /// a hash and needs the vector. See [`crate::openapi`].
    pub(crate) fn timestamps_for(
        &self,
        hash: &[u8; 32],
    ) -> Result<Vec<chrono::DateTime<chrono::Utc>>> {
        self.backend.get_timestamps(hash)
    }

    /// Every timestamp vector the array file holds, by content hash — so a
    /// batch can check the axes it names without a read per row.
    pub(crate) fn stored_time_axes(&self) -> Result<HashSet<[u8; 32]>> {
        Ok(self.backend.timestamp_hashes()?.into_iter().collect())
    }

    /// List the catalog row of every association matching `filter`, without its
    /// time axis.
    ///
    /// The listing that answers identity and description questions — which
    /// series exist, what type and grid each is, which array each resolves to
    /// (`data_hash`), and the [`TimeSeriesId`] to address it by. There is
    /// deliberately no key-shaped listing beside it (keys alone, keys with
    /// hashes or ids, array groups): each would be this one query projected
    /// differently, and the row already holds everything such a projection
    /// would. Addressing a set of known ids instead is
    /// [`Self::list_metadata_by_ids`].
    ///
    /// The rows carry no time axis: an irregular series' timestamp vector is the
    /// one part of a row that costs a read per row, and a listing almost never
    /// wants it. Read the series itself ([`Self::read_by_id`]) to get it.
    pub fn list_metadata(&self, filter: ListFilter) -> Result<Vec<TimeSeriesMetadata>> {
        self.metadata.list(&filter.into(), None)
    }

    /// The catalog rows `ids` names, in the order asked for.
    ///
    /// [`Self::list_metadata`] addressed by id instead of by attributes — the
    /// bulk companion to [`Self::get_metadata_by_id`], and what a consumer
    /// hydrating a model full of recorded ids wants: one catalog query for the
    /// whole set rather than one per reference.
    ///
    /// [`TimeSeriesError::NotFound`] if any id names no row. A listing by
    /// attributes returns what matches, but a caller naming ids is asserting
    /// they exist, and a silently short result would let a stale reference pass
    /// as an absent match. Sift the set with [`Self::association_exists`] first
    /// when some are expected to have gone. Repeats are returned once each, in
    /// place.
    ///
    /// Rows carry no time axis, exactly as in [`Self::list_metadata`].
    #[tracing::instrument(skip(self, ids), fields(count = ids.len()))]
    pub fn list_metadata_by_ids(&self, ids: &[TimeSeriesId]) -> Result<Vec<TimeSeriesMetadata>> {
        let raw: Vec<i64> = ids.iter().map(|i| i.get()).collect();
        let found = self.metadata.list_by_ids(&raw, None)?;
        let by_id: HashMap<TimeSeriesId, &TimeSeriesMetadata> = found
            .iter()
            .filter_map(|m| m.id.map(|id| (id, m)))
            .collect();
        ids.iter()
            .map(|id| {
                by_id
                    .get(id)
                    .map(|m| (*m).clone())
                    .ok_or(TimeSeriesError::NotFound)
            })
            .collect()
    }

    /// Build a [`StaticReader`] over the static series matching `filter`.
    ///
    /// Every column in a reader must share one timeline, so which type the
    /// filter names decides what has to hold:
    ///
    /// * `SingleTimeSeries` (the default): the filter must pin a resolution —
    ///   one resolution per reader — and every matched series must share one
    ///   grid (`initial_timestamp` + `length`).
    /// * `NonSequentialTimeSeries`: every matched series must lie on one
    ///   *timestamp vector*. Irregular series carry no resolution, so a
    ///   resolution filter is rejected rather than silently matching nothing.
    ///   The cohort is resolved from the catalog's interned vectors, which is
    ///   also what pools those arrays on disk — so a reader over a cohort reads
    ///   each timestamp as one packed hyperslab, exactly as for a regular grid.
    ///
    /// Divergence is an error either way, which is what lets the per-read path
    /// skip presence checks. Drive the reader with [`Self::static_read`]. See
    /// [`crate::reader`].
    ///
    /// A store whose `SingleTimeSeries` do *not* share one grid is not out of
    /// reach: name the span you want with [`Self::build_static_reader_over`].
    pub fn build_static_reader(&self, filter: ListFilter) -> Result<StaticReader> {
        self.build_static_reader_over(filter, ReadWindow::full())
    }

    /// [`Self::build_static_reader`] over a caller-named span of the timeline
    /// rather than the one the matched series happen to share.
    ///
    /// `window.start` is the reader's anchor and `window.len` its extent; with
    /// `len` unset the reader runs as far from the anchor as *every* matched
    /// series reaches. Each column then reads at an offset of its own — how many
    /// of its own steps precede the anchor — so series that begin at different
    /// instants, or run for different lengths, sweep together as long as they
    /// all cover the window. That is the point: a grid mismatch is a property of
    /// the whole series, and a simulation usually wants a span they agree on,
    /// not the whole of each.
    ///
    /// Held to the same rules as everything else that resolves a bound:
    ///
    /// * A series that does not cover the window is an **error naming it**, not
    ///   a column quietly dropped. A missing column is invisible at read time,
    ///   and the numbers that come back are a complete, plausible, wrong answer.
    /// * The anchor must lie *on* each series' own grid — at or after its start,
    ///   and on a step boundary. It is checked, never floored.
    /// * A calendar resolution (`Period::Months`) is refused where re-anchoring
    ///   would move the dates, by the same
    ///   [`Period::sub_grid_is_anchorable`] rule that governs a sliced read: a
    ///   monthly grid from Jan-31 re-anchored at its own Feb-29 reads Feb-29,
    ///   Mar-29, Apr-29 — the right values under the wrong dates.
    /// * `window.start`'s spelling must match the series', as for every other
    ///   query bound.
    ///
    /// `window.count` counts forecast windows and means nothing here;
    /// `window.len` without a `start` is refused, because a window with no
    /// anchor is exactly the ambiguity this call exists to remove. A window with
    /// no `start` at all is [`Self::build_static_reader`] — the grid comes from
    /// the series — and the two irregular types take no window: their timeline
    /// is the vector they carry, so there is nothing to re-anchor.
    pub fn build_static_reader_over(
        &self,
        mut filter: ListFilter,
        window: ReadWindow,
    ) -> Result<StaticReader> {
        let ts_type = filter
            .time_series_type
            .unwrap_or(TimeSeriesType::SingleTimeSeries);
        filter.time_series_type = Some(ts_type);
        if window.count.is_some() {
            return Err(TimeSeriesError::InvalidParameter(
                "build_static_reader_over: `count` counts forecast windows; a static reader's \
                 extent is `len`, a number of timesteps"
                    .into(),
            ));
        }
        if window.start.is_none() && window.len.is_some() {
            return Err(TimeSeriesError::InvalidParameter(
                "build_static_reader_over: a reader window needs a start. A length alone does \
                 not say where to begin, and on series that disagree about their grid there is \
                 no start to infer"
                    .into(),
            ));
        }
        let windowed = window.start.is_some();
        if windowed && ts_type != TimeSeriesType::SingleTimeSeries {
            return Err(TimeSeriesError::InvalidParameter(format!(
                "build_static_reader_over takes no window for {}: its timeline is the \
                 timestamp vector the series carry, not a grid to re-anchor. Build the reader \
                 and start the sweep where you mean to.",
                ts_type.as_str()
            )));
        }
        match ts_type {
            TimeSeriesType::SingleTimeSeries => {
                let Some(resolution) = filter.resolution else {
                    return Err(TimeSeriesError::InvalidParameter(
                        "build_static_reader requires a resolution filter for SingleTimeSeries \
                         (one resolution per reader)"
                            .into(),
                    ));
                };
                let rows = self.list_with_timestamps(filter)?;
                match window.start {
                    None => {
                        let timeline = crate::reader::regular_timeline(&rows)?;
                        crate::reader::build_groups(timeline, rows)
                    }
                    Some(anchor) => {
                        let (timeline, placed) = crate::reader::window_timeline(
                            rows,
                            resolution,
                            anchor,
                            window.zoneless,
                            window.len,
                        )?;
                        crate::reader::build_groups_windowed(timeline, placed)
                    }
                }
            }
            TimeSeriesType::NonSequentialTimeSeries => {
                if filter.resolution.is_some() {
                    return Err(TimeSeriesError::InvalidParameter(
                        "build_static_reader takes no resolution filter for \
                         NonSequentialTimeSeries: an irregular series has none, so the filter \
                         would match nothing. Its timeline is the timestamp vector its cohort \
                         shares."
                            .into(),
                    ));
                }
                // Rows without their (identical, per-row) timestamp copies, plus
                // the distinct vectors they reference: one cohort is the whole
                // requirement, and the vector itself is then decoded once.
                let (rows, cohorts) = self.metadata.list_timeline_cohorts(&filter.into())?;
                let hash = match cohorts.as_slice() {
                    [hash] => *hash,
                    [] => {
                        return Err(TimeSeriesError::InvalidParameter(
                            "build_static_reader: no NonSequentialTimeSeries match the filter"
                                .into(),
                        ));
                    }
                    many => {
                        return Err(TimeSeriesError::InvalidParameter(format!(
                            "StaticReader requires a uniform timeline; the {} matched \
                             NonSequentialTimeSeries lie on {} different timestamp vectors. \
                             Narrow the filter (by name, owner, or features) to one of them.",
                            rows.len(),
                            many.len()
                        )));
                    }
                };
                let timestamps = self.metadata.timestamps_for_hash(&hash, &*self.backend)?;
                crate::reader::build_groups(crate::reader::Timeline::Irregular { timestamps }, rows)
            }
            TimeSeriesType::PersistentTimeSeries => {
                if filter.resolution.is_some() {
                    return Err(TimeSeriesError::InvalidParameter(
                        "build_static_reader takes no resolution filter for \
                         PersistentTimeSeries: a step function has none, so the filter would \
                         match nothing. Its timeline is the union of its columns' breakpoints."
                            .into(),
                    ));
                }
                // Unlike the irregular arm above, several breakpoint vectors are
                // *not* an error here: a step function has a value at every
                // instant from its first breakpoint on, so columns need not
                // agree on where their breakpoints fall. Each row is interned
                // against the vector it names, and the reader's public axis is
                // their union.
                let (rows, vectors) = self
                    .metadata
                    .list_timeline_rows(&filter.into(), self.backend.as_ref())?;
                if rows.is_empty() {
                    return Err(TimeSeriesError::InvalidParameter(
                        "build_static_reader: no PersistentTimeSeries match the filter".into(),
                    ));
                }
                let union = merge_breakpoints(&vectors);
                crate::reader::build_groups_persistent(
                    crate::reader::Timeline::Persistent { vectors, union },
                    rows,
                )
            }
            other => Err(TimeSeriesError::InvalidParameter(format!(
                "build_static_reader handles the static types (SingleTimeSeries / \
                 NonSequentialTimeSeries / PersistentTimeSeries); got {}",
                other.as_str()
            ))),
        }
    }

    /// Read the value of every series in `reader` at timestamp `at`, filling the
    /// reader's reusable buffers in place. Afterwards walk
    /// [`StaticReader::groups`] for the columnar bytes. Errors (never clamps) if
    /// `at` is off the reader's grid.
    pub fn static_read(
        &self,
        reader: &mut StaticReader,
        at: chrono::DateTime<chrono::Utc>,
    ) -> Result<()> {
        // All-or-nothing: on success every group holds `at`, and on *any*
        // failure the reader is emptied. Both halves matter. Resolving `at`
        // fails before a group is touched, so without this every group would
        // still hold the previous read -- a full, plausible, wrong answer under
        // an `Err`. A group failing part way through is the other half: the
        // groups already filled hold `at` while the rest hold the previous
        // timestamp, and nothing distinguishes them. See
        // `StaticReader::invalidate`.
        //
        // Two backend shapes, because a `PersistentTimeSeries` reader resolves
        // a row per column rather than one for the whole reader. Which one runs
        // is the reader's decision — see [`StaticReader::read_at`].
        let result = reader.read_at(
            at,
            |hashes, dtype, index, out| {
                self.read_rows_into(hashes, dtype, Rows::Uniform(index), out)
            },
            |hashes, dtype, indices, out| {
                self.read_rows_into(hashes, dtype, Rows::PerColumn(indices), out)
            },
        );
        if result.is_err() {
            reader.invalidate();
        }
        result
    }

    /// Build a [`ForecastReader`] over the forecasts matching `filter`.
    ///
    /// The filter must name a forecast type and pin a resolution. A
    /// `Deterministic` reader spans both concrete storage forms — a transformed
    /// `DeterministicSingleTimeSeries` is read into identical `[H, *E]` windows
    /// — per [`TimeSeriesType::accepts`]; `Probabilistic` and `Scenarios` are
    /// exact. All matched forecasts must share one window timeline
    /// (`initial_timestamp` + `interval` + `count`); this is validated and
    /// errors on divergence. A filter that sets `length` is refused: it is no
    /// part of a window timeline. Drive with [`Self::forecast_read`]. See
    /// [`crate::reader`].
    pub fn build_forecast_reader(&self, mut filter: ListFilter) -> Result<ForecastReader> {
        let reported = match filter.time_series_type {
            Some(
                t @ (TimeSeriesType::Deterministic
                | TimeSeriesType::DeterministicSingleTimeSeries
                | TimeSeriesType::Probabilistic
                | TimeSeriesType::Scenarios),
            ) => t,
            Some(other) => {
                return Err(TimeSeriesError::InvalidParameter(format!(
                    "build_forecast_reader handles forecast types (Deterministic/\
                     DeterministicSingleTimeSeries/Probabilistic/Scenarios); got {}",
                    other.as_str()
                )));
            }
            None => {
                return Err(TimeSeriesError::InvalidParameter(
                    "build_forecast_reader requires a forecast time_series_type in the filter"
                        .into(),
                ));
            }
        };
        if filter.resolution.is_none() {
            return Err(TimeSeriesError::InvalidParameter(
                "build_forecast_reader requires a resolution filter (one resolution per reader)"
                    .into(),
            ));
        }
        // Refused rather than ignored: `length` is the stored array's first axis,
        // which is part of no window timeline and means something different for
        // each forecast type.
        if filter.length.is_some() {
            return Err(TimeSeriesError::InvalidParameter(
                "build_forecast_reader does not take a length filter: a forecast's timeline is \
                 its initial_timestamp, interval, and count"
                    .into(),
            ));
        }
        // No per-type expansion here: the catalog filter already widens a
        // `Deterministic` request to both storage forms.
        filter.time_series_type = Some(reported);
        let mut items = Vec::new();
        for m in self.list_with_timestamps(filter)? {
            let shape = self.array_shape(&m.data_hash)?;
            items.push((m, shape));
        }
        crate::reader::build_forecast_entries(reported, items)
    }

    /// Read the forecast window at timestamp `at` for every forecast in `reader`,
    /// filling the reader's reusable per-entry buffers in place. Afterwards walk
    /// [`ForecastReader::entries`] for the window bytes. Errors (never clamps) if
    /// `at` is off the reader's window timeline.
    pub fn forecast_read(
        &self,
        reader: &mut ForecastReader,
        at: chrono::DateTime<chrono::Utc>,
    ) -> Result<()> {
        // All-or-nothing, exactly as in `static_read`.
        self.forecast_read_into(reader, at)
            .inspect_err(|_| reader.invalidate())
    }

    /// The body of [`Self::forecast_read`], so that every `?` in it lands on
    /// one error path the caller can empty the reader from — the same shape
    /// [`Self::static_read`] gets from [`StaticReader::read_at`].
    fn forecast_read_into(
        &self,
        reader: &mut ForecastReader,
        at: chrono::DateTime<chrono::Utc>,
    ) -> Result<()> {
        let window = reader.window_index(at)?;
        // One read per *slot*: forecasts that share an array and read plan
        // (e.g. components referencing one shared forecast) collapse to a single
        // slot at build time, so the backend is hit once for all of them. Each
        // slot caches its enclosing chunk block, so stepping the timeline only
        // hits the backend when the window crosses a block boundary.
        //
        // A derived (`DeterministicSingleTimeSeries`) slot has no block of its
        // own to cache: its window is `horizon` consecutive rows of a packed
        // `SingleTimeSeries` column, and that pool is chunked one timestamp row
        // across every column. So every derived slot of the reader is read in
        // one batch — hyperslabs per packed dataset and row range, in bounded
        // strips, exactly as the static reader reads a row — instead of one backend call per slot, which
        // decompressed the same chunks once per column (#113).
        let mut derived: Vec<usize> = Vec::new();
        let mut hashes: Vec<[u8; 32]> = Vec::new();
        let mut dtypes: Vec<Dtype> = Vec::new();
        let mut ranges: Vec<Range<usize>> = Vec::new();
        for (i, slot) in reader.slots_mut().iter_mut().enumerate() {
            if let Some(rows) = slot.derived_span(window) {
                derived.push(i);
                hashes.push(*slot.hash());
                dtypes.push(slot.dtype());
                ranges.push(rows);
                continue;
            }
            // A read served from the cached block does no I/O, so it cannot
            // notice that the forecast's array was removed since the block was
            // read; it would hand back a deleted array as `Ok` where the static
            // reader, and this reader on a block boundary, say `NotFound`. An
            // index probe is what the read skipped, so ask that much. Both
            // readers are content-addressed by design: a removed *row* whose
            // array another row still holds keeps reading on every path, cached
            // or not, static or forecast -- a reader does not re-validate its
            // entries against the catalog per timestep.
            if slot.serves_from_cache(window) && !self.holds_array(slot.hash())? {
                slot.forget();
                return Err(TimeSeriesError::NotFound);
            }
            slot.read_window(window, |hash, dtype, count_axis, start, len, out| {
                self.read_window_block_into(hash, dtype, count_axis, start, len, out)
            })?;
        }
        if derived.is_empty() {
            return Ok(());
        }
        let mut bytes = Vec::new();
        self.read_ranges_into(&hashes, &dtypes, &ranges, &mut bytes)?;
        let mut rest = bytes.as_slice();
        for &i in &derived {
            let slot = &mut reader.slots_mut()[i];
            let n = slot.window_bytes();
            let (run, tail) = rest.split_at_checked(n).ok_or_else(|| {
                TimeSeriesError::IntegrityError(
                    "read_ranges_into returned fewer bytes than the derived windows need".into(),
                )
            })?;
            slot.set_window(run);
            rest = tail;
        }
        if !rest.is_empty() {
            return Err(TimeSeriesError::IntegrityError(
                "read_ranges_into returned more bytes than the derived windows need".into(),
            ));
        }
        Ok(())
    }

    /// Read every series named by its catalog `id`, in the order the ids are
    /// given.
    ///
    /// The read-direction counterpart of the id a write hands back: a consumer
    /// that recorded ids in its own model (a generator's cost function naming
    /// the series that varies it) resolves them here without keeping an
    /// id-to-key map of its own.
    ///
    /// [`TimeSeriesError::NotFound`] if any id names no row — unlike
    /// [`Self::association_exists`], which asks the question, this one is
    /// already committed to reading and a missing id means the caller's
    /// reference is stale. The error does not say *which* id dangled; a caller
    /// that needs to know sifts them with [`Self::association_exists`], which
    /// is the cheaper call for exactly that.
    ///
    /// `window` applies to every id in the set — [`ReadWindow::full()`] reads
    /// each series whole. A window is checked against each row's own grid, so a
    /// set whose series do not all carry the window is an error rather than a
    /// ragged result.
    ///
    /// One catalog query for the whole set.
    #[tracing::instrument(skip(self, ids), fields(count = ids.len()))]
    pub fn read_by_ids(
        &self,
        ids: &[TimeSeriesId],
        window: ReadWindow,
    ) -> Result<Vec<TimeSeriesData>> {
        let metas = self.rows_for_ids(ids)?;
        if window.is_full() {
            return self.bulk_read_metas(&metas);
        }
        // One window for many series, so the selection has to agree on what a
        // bound *means*; a set mixing zoneless and instant-bearing series has no
        // single valid one. That is only so when the window *names* a bound: a
        // `start`-less window (`ReadWindow::full().with_len(n)`) carries no
        // timestamp, and `ReadWindow::range` spells the bound it implies the way
        // each series is, so there is nothing for the two groups to disagree
        // about -- exactly as for an unwindowed read.
        if window.start.is_some() {
            reject_mixed_zoning(&metas, "read_by_ids")?;
        }
        metas
            .iter()
            .map(|m| {
                let range = window.resolve(m)?;
                self.materialize_time_series(m, range)
            })
            .collect()
    }

    /// The catalog rows `ids` names, in the order asked for — repeats included.
    /// One query for the whole set; [`TimeSeriesError::NotFound`] if any id names
    /// no row, because a read is already committed to acting on the reference.
    fn rows_for_ids(&self, ids: &[TimeSeriesId]) -> Result<Vec<TimeSeriesMetadata>> {
        let raw: Vec<i64> = ids.iter().map(|i| i.get()).collect();
        let found = self.metadata.list_by_ids(&raw, Some(&*self.backend))?;
        // The catalog returns each row once, in its own order; the caller asked
        // for a specific order and may have repeated an id.
        let by_id: HashMap<TimeSeriesId, &TimeSeriesMetadata> = found
            .iter()
            .filter_map(|m| m.id.map(|id| (id, m)))
            .collect();
        ids.iter()
            .map(|id| {
                by_id
                    .get(id)
                    .map(|m| (*m).clone())
                    .ok_or(TimeSeriesError::NotFound)
            })
            .collect()
    }

    /// Read the series named by `ids`, each clipped to whatever lies within
    /// `time_range`.
    ///
    /// The *bounds* read, next to [`Self::read_by_ids`]'s *window* read, and the
    /// difference is the whole reason both exist. A window says "these exact
    /// steps" and is checked; a range says "whatever falls between these
    /// instants" and clips to what is there. A caller exporting a month of a
    /// store it did not write knows the bounds it wants and not how many steps
    /// each series has in them — asking that question with a window would be
    /// asking it to fail.
    ///
    /// `start` is inclusive and `end` exclusive, applied to what each type
    /// pairs a value with:
    ///
    /// * a `SingleTimeSeries` value covers the step `[t, t + resolution)`, so a
    ///   `start` inside a step selects that step — the returned
    ///   `initial_timestamp` is floored onto the grid and can precede `start`;
    /// * a `NonSequentialTimeSeries` value is an instant, so only timestamps at
    ///   or after `start` are selected;
    /// * a forecast window is a whole array with nothing partial to return, so
    ///   `start` must *be* a window boundary at or before the last window
    ///   (`initial_timestamp + k·interval`) and is otherwise
    ///   [`TimeSeriesError::InvalidParameter`]; only `end` clips.
    ///
    /// The forecast rule is the one place a range checks rather than clips. A
    /// caller sweeping a mixed set by calendar bounds keeps the forecasts on
    /// their own boundaries, or filters them out with
    /// [`ListFilter::time_series_type`].
    ///
    /// The bound must be spelled the way the series is, and one range over a set
    /// mixing zoneless and instant-bearing series has no single valid spelling,
    /// so that is refused rather than resolved per series.
    pub fn read_by_ids_range(
        &self,
        ids: &[TimeSeriesId],
        time_range: TimeRange,
    ) -> Result<Vec<TimeSeriesData>> {
        let metas = self.rows_for_ids(ids)?;
        reject_mixed_zoning(&metas, "read_by_ids_range")?;
        metas
            .iter()
            .map(|m| self.materialize_time_series(m, Some(time_range)))
            .collect()
    }

    /// Read the series filed under `id`, or the slice of it that `window` names.
    ///
    /// The whole read, for any stored type, in one call: the id is a primary-key
    /// lookup, and the row it returns carries the grid the window resolves
    /// against — the same row the read then materializes from. A caller holding
    /// an id spends nothing to learn a series' `resolution` or `count` before
    /// asking for the second day of it.
    ///
    /// [`ReadWindow::full()`] reads everything, which is
    /// [`Self::read_by_ids`] for a single id. Otherwise the window is resolved
    /// strictly: a start off the series' grid, or an extent running past its
    /// end, is [`TimeSeriesError::InvalidParameter`] rather than the smaller
    /// answer a raw [`TimeRange`] would clamp to. That is the whole reason to
    /// take a window rather than a range — see [`ReadWindow`].
    ///
    /// [`TimeSeriesError::NotFound`] if the id names no row, following
    /// [`Self::read_by_ids`]: a call already committed to reading treats a
    /// stale reference as a failure, where [`Self::association_exists`] treats
    /// it as an answer.
    #[tracing::instrument(skip(self))]
    pub fn read_by_id(&self, id: TimeSeriesId, window: ReadWindow) -> Result<TimeSeriesData> {
        self.read_by_id_inner(id, None, window)
    }

    /// [`Self::read_by_id`], but reading only a row that belongs to `owner`,
    /// and [`TimeSeriesError::OwnerMismatch`] otherwise.
    ///
    /// The read-direction counterpart of [`Self::remove_by_ids_for_owner`], and
    /// for the same caller: one that holds an id but means "this owner's
    /// series", and would otherwise have to confirm the owner in a call of its
    /// own — a second round trip whose answer is about the row as it was, not
    /// the row being read. Here the owner comes off the very row the values are
    /// materialized from, so the two cannot disagree, and the guarded read costs
    /// exactly what the unguarded one does.
    #[tracing::instrument(skip(self))]
    pub fn read_by_id_for_owner(
        &self,
        id: TimeSeriesId,
        owner: (i64, OwnerCategory),
        window: ReadWindow,
    ) -> Result<TimeSeriesData> {
        self.read_by_id_inner(id, Some(owner), window)
    }

    /// The shared body of the two id-addressed reads.
    fn read_by_id_inner(
        &self,
        id: TimeSeriesId,
        expected_owner: Option<(i64, OwnerCategory)>,
        window: ReadWindow,
    ) -> Result<TimeSeriesData> {
        let meta = self
            .metadata
            .get_by_id(id.get(), &*self.backend)?
            .ok_or(TimeSeriesError::NotFound)?;
        if let Some((expected_id, expected_category)) = expected_owner
            && (meta.owner_id != expected_id || meta.owner_category != expected_category)
        {
            return Err(TimeSeriesError::OwnerMismatch {
                id: id.get(),
                expected_id,
                expected_category: expected_category.as_str(),
                actual_id: meta.owner_id,
                actual_category: meta.owner_category.as_str(),
            });
        }
        let time_range = window.resolve(&meta)?;
        self.materialize_time_series(&meta, time_range)
    }

    /// The whole-series body of [`Self::read_by_ids`], working from the rows it
    /// has already resolved.
    fn bulk_read_metas(&self, metas: &[TimeSeriesMetadata]) -> Result<Vec<TimeSeriesData>> {
        // Batch the reads of the packed types, so a pool is read once per call
        // rather than once per series; everything else is standalone and
        // reuses the per-key reconstruction.
        let batched = |t: TimeSeriesType| {
            matches!(
                t,
                TimeSeriesType::SingleTimeSeries
                    | TimeSeriesType::NonSequentialTimeSeries
                    | TimeSeriesType::PersistentTimeSeries
            )
        };
        let (packed_hashes, packed_dtypes): (Vec<[u8; 32]>, Vec<Dtype>) = metas
            .iter()
            .filter(|m| batched(m.time_series_type))
            .map(|m| (m.data_hash, m.element_type.physical_dtype()))
            .unzip();
        let mut packed_arrays = self
            .read_arrays(&packed_hashes, &packed_dtypes)?
            .into_iter();
        let mut next_packed = || {
            packed_arrays.next().ok_or_else(|| {
                TimeSeriesError::IntegrityError(
                    "bulk_read: fewer arrays returned than packed rows".into(),
                )
            })
        };

        let mut out = Vec::with_capacity(metas.len());
        for meta in metas {
            if meta.time_series_type == TimeSeriesType::SingleTimeSeries {
                let data = next_packed()?;
                let initial = required(
                    meta.initial_timestamp,
                    "SingleTimeSeries",
                    "initial_timestamp",
                )?;
                let resolution = required(meta.resolution, "SingleTimeSeries", "resolution")?;
                let length = required(meta.length, "SingleTimeSeries", "length")?;
                let mut series = TimeSeriesData::SingleTimeSeries(SingleTimeSeries {
                    length,
                    ..SingleTimeSeries::new(initial, resolution, data, meta.name.clone())
                });
                // This fast path bypasses `materialize_time_series`, so the
                // descriptors come straight off the row it already loaded.
                series.set_descriptors(descriptors_of(meta));
                out.push(series);
            } else if batched(meta.time_series_type) {
                out.push(self.materialize_prefetched(meta, None, Some(next_packed()?))?);
            } else {
                // Materialize from the row already in hand rather than looking
                // it up a second time: for an irregular series a second lookup
                // would also re-fetch and re-decode the row's timestamp vector,
                // so a bulk read of N of them would do 2N of both.
                out.push(self.materialize_time_series(meta, None)?);
            }
        }
        Ok(out)
    }

    /// The metadata of the association filed under `id`, or `None` if the
    /// catalog holds no such row.
    ///
    /// `None` rather than an error: a consumer validating references it
    /// persisted earlier is asking whether one still resolves, and a stale
    /// reference is an answer.
    pub fn get_metadata_by_id(&self, id: TimeSeriesId) -> Result<Option<TimeSeriesMetadata>> {
        self.metadata.get_by_id(id.get(), &*self.backend)
    }

    /// Whether an association is filed under `id`.
    ///
    /// A primary-key probe — one statement, no row fetched — so a consumer can
    /// check every reference in its model on load rather than discovering a
    /// dangling one mid-run. Use [`Self::get_metadata_by_id`] when the answer
    /// is wanted along with the row.
    pub fn association_exists(&self, id: TimeSeriesId) -> Result<bool> {
        self.metadata.exists_by_id(id.get())
    }

    /// Count `SingleTimeSeries` and `DeterministicSingleTimeSeries` associations
    /// that reference `data_hash`, across all owners, as `(sts, dst)`.
    ///
    /// A `DeterministicSingleTimeSeries` shares the underlying array of the
    /// `SingleTimeSeries` it was derived from, so a binding deciding whether a
    /// `SingleTimeSeries` can be removed without orphaning a DST needs these
    /// counts. Resolved by a single grouped catalog query rather than scanning
    /// every association in the caller.
    pub fn count_array_references(&self, data_hash: &[u8; 32]) -> Result<(usize, usize)> {
        let (sts, dst) = self.metadata.count_array_references(data_hash)?;
        Ok((sts as usize, dst as usize))
    }

    /// Fetch the full stored array for a content hash. The metadata-owning
    /// binding resolves a key to its `data_hash`, then calls this to read the
    /// underlying values.
    ///
    /// How to decode the bytes comes from the catalog, not the array file: the
    /// `element_type` of some association referencing `hash`. `NotFound` if no
    /// association does — an array nothing points at cannot be typed, and so
    /// cannot be read.
    pub fn get_array_by_hash(&self, hash: &[u8; 32]) -> Result<TypedArray> {
        let element_type = self.metadata.element_type_for_hash(hash)?;
        self.get_array(hash, element_type.physical_dtype())
    }

    /// Give back the memory reads have cached, without changing what any later
    /// read returns.
    ///
    /// The HDF5 backend keeps every packed dataset it has read open, and each
    /// open dataset holds the decompressed chunks it last touched (a few
    /// MiB, sized for a sweep's working set of one chunk per dataset) so a
    /// repeated read does not inflate them again. That is right for a
    /// simulation sweeping the same datasets every timestep and wrong for a
    /// single pass over a store with far more datasets than memory, which
    /// would end with a cache per dataset resident. A caller making such a
    /// pass -- a bulk export -- calls this between batches; the cost is that
    /// the next read of a dataset reopens it and inflates what it touches
    /// afresh. A no-op for an in-memory store.
    pub fn release_read_caches(&self) {
        self.backend.release_read_caches();
    }

    /// Where a content hash's array physically lives in the backing file.
    ///
    /// Complements [`Self::get_array_by_hash`] for the case where the caller
    /// wants to inspect the bytes with an outside HDF5 tool rather than read
    /// them through this crate. The hash on its own does not locate an array: a
    /// packed array is one column of a shared dataset, and a full packed pool
    /// spills into suffixed datasets, so neither the dataset name nor the column
    /// index is derivable from metadata.
    ///
    /// The one read that cannot be served from an open transaction's write
    /// buffer: the answer *is* a physical position, and this exists so a caller
    /// can go and look at the bytes with h5dump. A buffered array is therefore
    /// written out first, which cuts its pool's block short in exchange for an
    /// answer that is true of the file — and is why this takes `&mut self`.
    ///
    /// Errors with [`TimeSeriesError::NotFound`] if no array with that hash is
    /// stored.
    pub fn locate_array(&mut self, hash: &[u8; 32]) -> Result<ArrayLocation> {
        self.write_buffer
            .write_holding([*hash], &mut *self.backend)?;
        self.backend.locate(hash)
    }

    /// Derive `DeterministicSingleTimeSeries` forecasts from the stored
    /// `SingleTimeSeries` associations, mirroring InfrastructureSystems.jl's
    /// `transform_single_time_series!`.
    ///
    /// Every `SingleTimeSeries` in the store is re-described as a
    /// `DeterministicSingleTimeSeries` that shares the same underlying array (no
    /// data is copied); the forecast windows are synthesized on read. `horizon`
    /// and `interval` define the windowing and must be positive multiples of
    /// each series' resolution; `count` is derived from each series' length as
    /// `(length - horizon_steps) / interval_steps + 1`.
    ///
    /// All-or-nothing: if any series is too short to fit a single horizon window
    /// or has an incompatible `interval`, nothing is committed.
    ///
    /// Every eligibility rule lives here rather than in the callers. Beyond the
    /// per-series checks, the window parameters are validated once per
    /// *resolution* off the catalog's distinct static grids (see
    /// [`Store::check_static_consistency`]), which is what makes the whole
    /// validation independent of how many series are stored:
    ///
    /// - every `SingleTimeSeries` at a resolution must share one
    ///   `(initial_timestamp, length)` grid;
    /// - a requested `interval` equal to a horizon that spans the whole series
    ///   describes a single window. There are two legal encodings for that and
    ///   the interval is part of the association identity, so the caller picks:
    ///   `policy.normalize_single_window` stores it as the zero interval (what
    ///   InfrastructureSystems.jl looks up by), while `false` stores the
    ///   requested interval verbatim. Either way the case is reported via
    ///   [`TransformOutcome::interval_normalized`];
    /// - an `interval` longer than the horizon is rejected — it would leave gaps
    ///   between windows;
    /// - every resolution in scope must agree on the derived `count` and
    ///   `initial_timestamp`, so one transform yields one forecast grid;
    /// - that grid must match any forecast already in the store at the same
    ///   `(resolution, interval)`.
    pub fn transform_single_time_series(
        &mut self,
        horizon: impl Into<Period>,
        interval: impl Into<Period>,
        owner_category: Option<OwnerCategory>,
        resolution: Option<Period>,
        policy: TransformPolicy,
    ) -> Result<TransformOutcome> {
        // A dry run writes nothing, so it is legal against a read-only store —
        // which is exactly where a caller wants to ask "would this work?".
        if self.read_only && !policy.dry_run {
            return Err(TimeSeriesError::ReadOnlyStore);
        }
        let (horizon, requested_interval) = (horizon.into(), interval.into());

        // Validate the window parameters against the distinct static grids —
        // one `DISTINCT` query returning a row per resolution — instead of
        // per series. `horizon`/`interval` eligibility and the derived `count`
        // depend only on `(resolution, initial_timestamp, length)`, so this is
        // O(resolutions) no matter how many series are stored, and it doubles
        // as the per-resolution grid-uniformity check.
        let grids = self.static_grids(resolution, owner_category)?;
        let Some(plan) = TransformPlan::derive(&grids, horizon, requested_interval, policy)? else {
            // No SingleTimeSeries in scope: nothing to do, and nothing to fail.
            return Ok(TransformOutcome {
                transformed: 0,
                sources: 0,
                interval: requested_interval,
                interval_normalized: false,
                written: Vec::new(),
            });
        };
        let interval = plan.interval;

        // Under the uniform-grid policy the derived grid must also match any
        // forecast already stored at the same (resolution, interval): one
        // system holds one forecast grid, so a transform that would produce a
        // second one is rejected before any write.
        if policy.require_uniform_forecast_grid {
            for (&res, grid) in &plan.by_resolution {
                let existing_params =
                    self.get_forecast_parameters(Some(res), Some(grid.interval))?;
                plan.check_compatible_with(&existing_params)?;
            }
        }

        // Push the owner-category and resolution restrictions into SQL rather
        // than listing every SingleTimeSeries and discarding the misses: a store
        // whose components are transformed one resolution at a time should not
        // pay to hydrate the other resolutions' features on every call.
        let sources = self.metadata.list(
            &MetadataFilter {
                time_series_type: Some(TypeMatch::Exact(TimeSeriesType::SingleTimeSeries)),
                owner_category,
                resolution,
                ..Default::default()
            },
            Some(&*self.backend),
        )?;

        // Series that already have a DeterministicSingleTimeSeries view *at this
        // interval* are skipped so the transform is idempotent (e.g. re-deriving
        // one series when others were transformed earlier, as during a component
        // copy) — but only when the existing view also has this `horizon`. The
        // identity (owner_id/owner_category plus name/resolution/interval/
        // features) does not include the horizon, so a same-identity view with a
        // *different* horizon cannot coexist with the requested one; silently
        // skipping it would leave the old horizon serving reads while reporting
        // success, so that case is an error instead. Interval is part of the
        // identity, so re-deriving the same series at a different interval is a
        // distinct view.
        //
        // Both dedup sets are read via `list_identities`, which returns the
        // stored `features_hash` column directly: the identity test needs the
        // hash, not the features themselves, so this skips hydrating (and
        // re-hashing) the features of every forecast already in the store.
        let existing_dst: HashMap<AssociationIdentity, Option<Period>> = self
            .metadata
            .list_identities(TimeSeriesType::DeterministicSingleTimeSeries)?
            .into_iter()
            .collect();

        // Families that already hold a real `Deterministic` forecast. A DST is a
        // synthetic view and is mutually exclusive with a `Deterministic` for one
        // family (owner, name, resolution, features, ignoring interval), so
        // deriving a DST over such a family is rejected.
        let existing_det: HashSet<SeriesFamily> = self
            .metadata
            .list_identities(TimeSeriesType::Deterministic)?
            .into_iter()
            .map(|(identity, _horizon)| SeriesFamily::from(identity))
            .collect();

        // Build every DST metadata row up front so a single ineligible series
        // aborts the whole transform before any write.
        let mut new_metas = Vec::with_capacity(sources.len());
        for src in &sources {
            let src_features_hash = crate::hash::features_hash(&src.features);
            let src_resolution_iso = src.resolution.map(|r| r.to_iso8601());
            // Reject deriving a DST over a family that already holds a real
            // Deterministic forecast (interval-independent).
            let det_family = SeriesFamily {
                owner_id: src.owner_id,
                owner_category: src.owner_category,
                name: src.name.clone(),
                resolution: src_resolution_iso.clone(),
                features_hash: src_features_hash,
            };
            if existing_det.contains(&det_family) {
                return Err(TimeSeriesError::InvalidParameter(format!(
                    "cannot derive DeterministicSingleTimeSeries for '{}': a Deterministic \
                     forecast of the same series already exists; they are mutually exclusive",
                    src.name
                )));
            }
            // No per-series arithmetic: `TransformPlan` already validated the
            // horizon and derived the window parameters from the catalog's
            // distinct grids, which cover exactly these sources. Re-deriving
            // them here would be a `divide_into` per series for an answer
            // already known.
            let resolution =
                required(src.resolution, "transform_single_time_series", "resolution")?;
            let GridPlan { interval, count } = plan.for_resolution(resolution)?;
            // The interval is stored in whichever single-window encoding the
            // caller's policy selected — verbatim (`interval == horizon`, for
            // clients that map the empty interval to the horizon on write and
            // back on read) or the explicit zero interval
            // (InfrastructureSystems.jl's `Second(0)`). It is part of the
            // identity, so the stored form is what later lookups must use, and
            // the idempotency check below uses it too.
            let src_key = AssociationIdentity {
                owner_id: src.owner_id,
                owner_category: src.owner_category,
                name: src.name.clone(),
                resolution: src_resolution_iso,
                interval: Some(interval.to_iso8601()),
                features_hash: src_features_hash,
            };
            if let Some(existing_horizon) = existing_dst.get(&src_key) {
                if *existing_horizon == Some(horizon) {
                    // Same identity, same horizon: already derived; idempotent.
                    continue;
                }
                // Same identity but a different horizon: the two views cannot
                // coexist (horizon is not part of the identity), and silently
                // keeping the old one would misreport success.
                let describe = |h: &Option<Period>| match h {
                    Some(h) => h.to_iso8601(),
                    None => "-".to_string(),
                };
                return Err(TimeSeriesError::InvalidParameter(format!(
                    "cannot derive DeterministicSingleTimeSeries for '{}' at interval {}: \
                     a view with horizon {} already exists (requested {}); remove it first \
                     or transform at a different interval",
                    src.name,
                    interval.to_iso8601(),
                    describe(existing_horizon),
                    horizon.to_iso8601(),
                )));
            }
            new_metas.push(derived_view_row(src.clone(), horizon, interval, count));
        }

        if policy.dry_run {
            // Every check has run against the rows that would be written; the
            // caller only wanted the verdict.
            return Ok(TransformOutcome {
                transformed: new_metas.len(),
                sources: sources.len(),
                interval,
                interval_normalized: plan.interval_normalized,
                written: Vec::new(),
            });
        }

        let written = self.write_catalog(|tx| {
            // One cache for the whole batch: every derived row shares its
            // source's feature set, and sources overwhelmingly share sets with
            // each other, so the feature-set writes collapse to a handful
            // regardless of how many series are transformed.
            let mut feature_sets = SharedSetCache::default();
            new_metas
                .iter()
                .map(|meta| {
                    MetadataStore::insert_batched(tx, meta, &mut feature_sets).map(TimeSeriesId)
                })
                .collect::<Result<Vec<_>>>()
        })?;
        Ok(TransformOutcome {
            transformed: new_metas.len(),
            sources: sources.len(),
            interval,
            interval_normalized: plan.interval_normalized,
            written,
        })
    }

    /// Whether the exact [`KeyIdentity`] exists in the catalog.
    ///
    /// The key includes owner id/category, name, concrete stored type, nullable
    /// resolution and interval, and the complete feature set. A `None` period
    /// matches a stored SQL `NULL`, rather than leaving that dimension
    /// unconstrained. In particular, `Deterministic` does not match a stored
    /// `DeterministicSingleTimeSeries`.
    ///
    /// [`Self::has_any_time_series`] answers the broader filtered/family
    /// question. This exact-key query shares its predicate with duplicate
    /// checks and uses the covering unique index without hydrating a metadata
    /// row.
    pub fn has_exact_time_series(&self, identity: &KeyIdentity) -> Result<bool> {
        self.metadata.exists(&identity_filter(identity))
    }

    /// True iff at least one association matches `filter`, answering "does
    /// this component have any time series (of type T)?" without listing them.
    ///
    /// A covering-index probe (one statement, nothing hydrated), so it is safe
    /// for hot loops. A `features` filter stays on indexes too: the requested
    /// set is probed as an exact set by hash first (one covering seek when the
    /// caller passes the complete feature set), with an indexed per-feature
    /// subset fallback for partial lists.
    pub fn has_any_time_series(&self, filter: ListFilter) -> Result<bool> {
        self.metadata.exists(&filter.into())
    }

    /// Whether the store holds no persistent content of any kind — no time
    /// series, and no associations in any catalog.
    ///
    /// Short-circuited `SELECT 1 ... LIMIT 1` existence probes, one per
    /// content table, so the cost is a handful of index seeks regardless of
    /// how much the store holds. Answering the same question from outside
    /// means a conjunction over the count APIs — eight `O(rows)` aggregate
    /// scans — that also goes stale the moment the schema grows a table.
    /// This is the store's own answer: adding a table means updating one
    /// function here rather than every binding and every consumer.
    ///
    /// Note that `BulkAdd::is_empty` is an unrelated predicate over buffered
    /// requests, not over store content.
    pub fn is_empty(&self) -> Result<bool> {
        self.metadata.is_empty()
    }

    pub fn get_resolutions(&self, time_series_type: Option<TimeSeriesType>) -> Result<Vec<Period>> {
        self.metadata
            .distinct_periods("resolution", time_series_type)
    }

    /// Distinct forecast intervals, optionally scoped to one time series type.
    /// The interval analog of [`Self::get_resolutions`]; ordered lexically by
    /// ISO-8601 text (mixed period kinds have no numeric order). Non-forecast
    /// types have no interval, so they return an empty list.
    pub fn get_intervals(&self, time_series_type: Option<TimeSeriesType>) -> Result<Vec<Period>> {
        self.metadata.distinct_periods("interval", time_series_type)
    }

    /// Every distinct [`TimeReference`] the catalog holds, sorted, plus whether
    /// any row left it unspecified.
    ///
    /// The audit surface for zone names: the store never gates on a zone
    /// existing (see [`TimeReference::validate`]), so a layer that *has* a tz
    /// database uses this to report a name it does not recognize — which makes
    /// a typo findable in one command rather than at some later read in some
    /// other language. One catalog query; the column is low-cardinality by
    /// nature.
    pub fn list_time_references(&self) -> Result<(Vec<TimeReference>, bool)> {
        self.metadata.distinct_time_references()
    }

    /// Distinct series names matching `filter`, sorted. A discovery projection
    /// over the authoritative filtered listing, so every filter (including the
    /// `features` subset match) is honored.
    pub fn list_names(&self, filter: ListFilter) -> Result<Vec<String>> {
        let mut names: Vec<String> = self
            .list_with_timestamps(filter)?
            .into_iter()
            .map(|m| m.name)
            .collect();
        names.sort();
        names.dedup();
        Ok(names)
    }

    /// Distinct owner types matching `filter`, sorted. Same projection approach
    /// as [`Self::list_names`].
    pub fn list_owner_types(&self, filter: ListFilter) -> Result<Vec<String>> {
        let mut types: Vec<String> = self
            .list_with_timestamps(filter)?
            .into_iter()
            .map(|m| m.owner_type)
            .collect();
        types.sort();
        types.dedup();
        Ok(types)
    }

    /// Return the forecast parameters recorded in the store, optionally
    /// restricted to forecasts with a given `resolution` and/or `interval`.
    ///
    /// Looks for any metadata row whose type is a forecast type (and matches the
    /// filters) and returns its `horizon`, `interval`, `count`, and `resolution`.
    /// If none match, returns [`ForecastParameters::default()`]. When multiple
    /// match, returns the first one found (the answer assumes the store holds
    /// one coherent forecast configuration; callers that need per-type
    /// parameters should use [`Self::list_metadata`] directly). Both
    /// `resolution` and `interval` are pushed into the catalog query.
    pub fn get_forecast_parameters(
        &self,
        resolution: Option<Period>,
        interval: Option<Period>,
    ) -> Result<ForecastParameters> {
        use crate::metadata::MetadataFilter;
        // Check each forecast type in priority order.
        for ts_type in [
            TimeSeriesType::Deterministic,
            TimeSeriesType::DeterministicSingleTimeSeries,
            TimeSeriesType::Probabilistic,
            TimeSeriesType::Scenarios,
        ] {
            let rows = self.metadata.list(
                &MetadataFilter {
                    time_series_type: Some(TypeMatch::Exact(ts_type)),
                    resolution,
                    interval,
                    ..Default::default()
                },
                Some(&*self.backend),
            )?;
            if let Some(row) = rows.into_iter().next() {
                return Ok(ForecastParameters {
                    horizon: row.horizon,
                    interval: row.interval,
                    count: row.count,
                    resolution: row.resolution,
                    initial_timestamp: row.initial_timestamp,
                });
            }
        }
        Ok(ForecastParameters::default())
    }

    /// Verify that, per resolution, all `SingleTimeSeries` share one
    /// `(initial_timestamp, length)` grid. Series at *different* resolutions
    /// legitimately have different grids (an hourly and a 5-minute profile over
    /// one year differ in length), so consistency is only required within a
    /// resolution.
    ///
    /// Returns one [`StaticConsistency`] row per resolution present (empty when
    /// the store has no `SingleTimeSeries`), ordered by resolution. `resolution`
    /// optionally scopes the check (and the returned rows) to one grid. Errors
    /// with [`TimeSeriesError::IntegrityError`] when any single resolution holds
    /// more than one distinct `(initial_timestamp, length)` pair. One `DISTINCT`
    /// query.
    pub fn check_static_consistency(
        &self,
        resolution: Option<Period>,
    ) -> Result<Vec<StaticConsistency>> {
        self.static_grids(resolution, None)
    }

    /// [`Self::check_static_consistency`] scoped to one owner category.
    ///
    /// `transform_single_time_series` needs this: it derives forecasts for one
    /// category, so a supplemental attribute's series on a different grid must
    /// not fail a component-only transform.
    fn static_grids(
        &self,
        resolution: Option<Period>,
        owner_category: Option<OwnerCategory>,
    ) -> Result<Vec<StaticConsistency>> {
        let rows = self
            .metadata
            .distinct_single_grids(resolution, owner_category)?;
        let mut out: Vec<StaticConsistency> = Vec::with_capacity(rows.len());
        for (res, ts, len) in rows {
            // Rows arrive ordered by resolution, so a divergent grid shows up
            // as two adjacent rows with the same resolution.
            if let Some(prev) = out.last()
                && prev.resolution == res
            {
                return Err(TimeSeriesError::IntegrityError(format!(
                    "SingleTimeSeries at resolution {} have more than one \
                     (initial_timestamp, length) pair: ({}, {}) vs ({}, {})",
                    res.to_iso8601(),
                    prev.initial_timestamp,
                    prev.length,
                    ts,
                    len,
                )));
            }
            out.push(StaticConsistency {
                resolution: res,
                initial_timestamp: ts,
                length: len as usize,
            });
        }
        Ok(out)
    }

    pub fn get_time_series_counts(&self) -> Result<TimeSeriesCounts> {
        let (mut static_time_series, mut forecasts) = (0, 0);
        for (ts_type, n) in self.metadata.counts_by_type()? {
            if ts_type.is_forecast() {
                forecasts += n;
            } else {
                static_time_series += n;
            }
        }
        Ok(TimeSeriesCounts {
            components_with_time_series: self.metadata.count_distinct_owners()?,
            static_time_series,
            forecasts,
        })
    }

    /// Association count grouped by time series type, in one catalog query so
    /// no binding has to scan and group.
    pub fn counts_by_type(&self) -> Result<Vec<(TimeSeriesType, i64)>> {
        self.metadata.counts_by_type()
    }

    /// Association counts grouped by owner kind, stored type, and complete
    /// temporal axis, preserving timestamp spelling. Names and features are
    /// folded into the count. The query scans and groups the catalog, and a
    /// highly ragged store can return nearly one row per association.
    pub fn time_series_count_summary(
        &self,
    ) -> Result<Vec<crate::metadata::TimeSeriesCountSummaryRow>> {
        self.metadata.time_series_count_summary()
    }

    /// Number of distinct stored arrays (content hashes); shared series count once.
    pub fn num_distinct_arrays(&self) -> Result<i64> {
        self.metadata.count_distinct_arrays()
    }

    /// Distinct owners per category and distinct stored arrays per kind (static
    /// vs forecast), counted in the catalog so no binding has to scan every row
    /// and group owners and hashes in memory.
    pub fn time_series_counts_detailed(&self) -> Result<TimeSeriesCountsDetailed> {
        Ok(TimeSeriesCountsDetailed {
            components_with_time_series: self
                .metadata
                .count_distinct_owners_in_category(OwnerCategory::Component)?,
            supplemental_attributes_with_time_series: self
                .metadata
                .count_distinct_owners_in_category(OwnerCategory::SupplementalAttribute)?,
            static_time_series_count: self
                .metadata
                .count_distinct_arrays_for_types(TimeSeriesType::static_codes())?,
            forecast_count: self
                .metadata
                .count_distinct_arrays_for_types(TimeSeriesType::forecast_codes())?,
        })
    }

    /// Distinct owner ids of `category` that have a time series, optionally
    /// restricted by type and/or resolution.
    pub fn list_owner_ids(
        &self,
        category: OwnerCategory,
        time_series_type: Option<TimeSeriesType>,
        resolution: Option<Period>,
    ) -> Result<Vec<i64>> {
        self.metadata
            .list_owner_ids(category, time_series_type, resolution)
    }

    /// Grouped static-series summary (one row per distinct owner/name/shape
    /// combination, with the association count). The binding builds the
    /// presentation table; the core does the grouping.
    pub fn static_summary(&self) -> Result<Vec<crate::metadata::StaticSummaryRow>> {
        self.metadata.static_summary()
    }

    /// Grouped forecast summary (one row per distinct owner/name/window
    /// configuration, with the association count).
    pub fn forecast_summary(&self) -> Result<Vec<crate::metadata::ForecastSummaryRow>> {
        self.metadata.forecast_summary()
    }

    // ---- Supplemental-attribute associations ------------------------------
    //
    // Which supplemental attributes are attached to which components. The store
    // holds the relationship only: the attributes and components themselves live
    // in the consumer's object graph. Attachments are independent of time series
    // in both directions — removing a component's series leaves its attachments
    // alone, and vice versa.

    /// Attach a supplemental attribute to a component, returning the catalog id
    /// the attachment was filed under. Fails with
    /// [`TimeSeriesError::DuplicateAssociation`] if that component already
    /// carries that attribute, whatever type names are supplied.
    ///
    /// The catalog assigns the id; `assoc.id` is ignored on the way in, so a row
    /// read back from one store and attached to another is filed under a fresh
    /// id there. This table's ids are independent of the other two catalogs'.
    pub fn add_supplemental_attribute_association(
        &mut self,
        assoc: SupplementalAttributeAssociation,
    ) -> Result<i64> {
        self.write_catalog(|tx| {
            MetadataStore::insert_supplemental_attribute_association(tx, &assoc)
        })
    }

    /// Attach many in one all-or-nothing transaction, returning the id of each
    /// in input order. A duplicate anywhere in the batch rolls the whole batch
    /// back. This is the import half of the bulk round trip whose export is
    /// [`Self::list_supplemental_attribute_associations`] with a default filter.
    ///
    /// Returns ids rather than a count, which is `.len()` on the result.
    pub fn add_supplemental_attribute_associations(
        &mut self,
        assocs: Vec<SupplementalAttributeAssociation>,
    ) -> Result<Vec<i64>> {
        self.write_catalog(|tx| {
            assocs
                .iter()
                .map(|assoc| MetadataStore::insert_supplemental_attribute_association(tx, assoc))
                .collect()
        })
    }

    /// Whether any attachment matches `filter`.
    pub fn has_supplemental_attribute_association(
        &self,
        filter: &SupplementalAttributeFilter,
    ) -> Result<bool> {
        self.metadata
            .assoc_has(SUPPLEMENTAL_ATTRIBUTE_TABLE, &filter.endpoints())
    }

    /// Full attachment rows matching `filter`, in insertion order. The default
    /// filter exports the whole table.
    pub fn list_supplemental_attribute_associations(
        &self,
        filter: &SupplementalAttributeFilter,
    ) -> Result<Vec<SupplementalAttributeAssociation>> {
        Ok(self
            .metadata
            .assoc_list(SUPPLEMENTAL_ATTRIBUTE_TABLE, &filter.endpoints())?
            .into_iter()
            .map(
                |(id, component_id, component_type, attribute_id, attribute_type)| {
                    SupplementalAttributeAssociation {
                        component_id,
                        component_type,
                        attribute_id,
                        attribute_type,
                        id: Some(id),
                    }
                },
            )
            .collect())
    }

    /// Distinct attribute ids matching `filter`, ascending — the attributes
    /// attached to a component when `filter.component_id` is set.
    pub fn list_supplemental_attribute_ids(
        &self,
        filter: &SupplementalAttributeFilter,
    ) -> Result<Vec<i64>> {
        self.metadata.assoc_ids(
            SUPPLEMENTAL_ATTRIBUTE_TABLE,
            &filter.endpoints(),
            Endpoint::Right,
        )
    }

    /// Distinct component ids matching `filter`, ascending — the components
    /// carrying an attribute when `filter.attribute_id` is set.
    pub fn list_components_with_attributes(
        &self,
        filter: &SupplementalAttributeFilter,
    ) -> Result<Vec<i64>> {
        self.metadata.assoc_ids(
            SUPPLEMENTAL_ATTRIBUTE_TABLE,
            &filter.endpoints(),
            Endpoint::Left,
        )
    }

    /// Remove every attachment matching `filter`, returning the number removed.
    /// Matching nothing is `Ok(0)`: the store has no view of whether the caller
    /// expected a hit, so the count is the caller's to assert on.
    pub fn remove_supplemental_attribute_associations(
        &mut self,
        filter: &SupplementalAttributeFilter,
    ) -> Result<usize> {
        self.write_catalog(|tx| {
            MetadataStore::assoc_delete(tx, SUPPLEMENTAL_ATTRIBUTE_TABLE, &filter.endpoints())
        })
    }

    /// Move every attachment from component `old_id` to `new_id`, returning the
    /// rows updated. Fails with [`TimeSeriesError::DuplicateAssociation`] if
    /// `new_id` already carries one of the attributes being moved.
    pub fn replace_supplemental_attribute_component_id(
        &mut self,
        old_id: i64,
        new_id: i64,
    ) -> Result<usize> {
        self.write_catalog(|tx| {
            MetadataStore::replace_supplemental_attribute_component_id(tx, old_id, new_id)
        })
    }

    /// Number of attachments matching `filter`.
    pub fn count_supplemental_attribute_associations(
        &self,
        filter: &SupplementalAttributeFilter,
    ) -> Result<i64> {
        self.metadata.assoc_count(
            SUPPLEMENTAL_ATTRIBUTE_TABLE,
            &filter.endpoints(),
            "COUNT(*)",
        )
    }

    /// Number of *distinct* attributes among the attachments matching `filter`.
    pub fn count_supplemental_attributes(
        &self,
        filter: &SupplementalAttributeFilter,
    ) -> Result<i64> {
        self.metadata.assoc_count(
            SUPPLEMENTAL_ATTRIBUTE_TABLE,
            &filter.endpoints(),
            "COUNT(DISTINCT attribute_id)",
        )
    }

    /// Number of *distinct* components among the attachments matching `filter`.
    pub fn count_components_with_attributes(
        &self,
        filter: &SupplementalAttributeFilter,
    ) -> Result<i64> {
        self.metadata.assoc_count(
            SUPPLEMENTAL_ATTRIBUTE_TABLE,
            &filter.endpoints(),
            "COUNT(DISTINCT component_id)",
        )
    }

    /// Attachment counts grouped by attribute type.
    pub fn supplemental_attribute_counts_by_type(&self) -> Result<Vec<(String, i64)>> {
        self.metadata
            .assoc_counts_by_type(SUPPLEMENTAL_ATTRIBUTE_TABLE, Endpoint::Right)
    }

    /// Attachment counts grouped by both type names, ordered by attribute type
    /// then component type.
    pub fn supplemental_attribute_summary(&self) -> Result<Vec<SupplementalAttributeSummaryRow>> {
        self.metadata.supplemental_attribute_summary()
    }

    // ---- Parent/child associations ----------------------------------------
    //
    // Directed edges between components — a generator (parent) connected to a
    // bus (child), say. Same independence from time series as attachments above.

    /// Record a parent/child edge. Fails with
    /// [`TimeSeriesError::DuplicateAssociation`] if that ordered pair is already
    /// related.
    /// Record a directed edge, returning the catalog id it was filed under. As
    /// on [`Self::add_supplemental_attribute_association`], the catalog assigns
    /// it and `assoc.id` is ignored, over this table's own id stream.
    pub fn add_parent_child_association(&mut self, assoc: ParentChildAssociation) -> Result<i64> {
        self.write_catalog(|tx| MetadataStore::insert_parent_child_association(tx, &assoc))
    }

    /// Record many edges in one all-or-nothing transaction, returning the id of
    /// each in input order. The count is `.len()` on the result.
    pub fn add_parent_child_associations(
        &mut self,
        assocs: Vec<ParentChildAssociation>,
    ) -> Result<Vec<i64>> {
        self.write_catalog(|tx| {
            assocs
                .iter()
                .map(|assoc| MetadataStore::insert_parent_child_association(tx, assoc))
                .collect()
        })
    }

    /// Whether any edge matches `filter`.
    pub fn has_parent_child_association(&self, filter: &ParentChildFilter) -> Result<bool> {
        self.metadata
            .assoc_has(PARENT_CHILD_TABLE, &filter.endpoints())
    }

    /// Full edge rows matching `filter`, in insertion order.
    pub fn list_parent_child_associations(
        &self,
        filter: &ParentChildFilter,
    ) -> Result<Vec<ParentChildAssociation>> {
        Ok(self
            .metadata
            .assoc_list(PARENT_CHILD_TABLE, &filter.endpoints())?
            .into_iter()
            .map(
                |(id, parent_id, parent_type, child_id, child_type)| ParentChildAssociation {
                    parent_id,
                    parent_type,
                    child_id,
                    child_type,
                    id: Some(id),
                },
            )
            .collect())
    }

    /// Distinct child ids matching `filter`, ascending — the children of a
    /// component when `filter.parent_id` is set.
    pub fn list_children(&self, filter: &ParentChildFilter) -> Result<Vec<i64>> {
        self.metadata
            .assoc_ids(PARENT_CHILD_TABLE, &filter.endpoints(), Endpoint::Right)
    }

    /// Distinct parent ids matching `filter`, ascending — the parents of a
    /// component when `filter.child_id` is set.
    pub fn list_parents(&self, filter: &ParentChildFilter) -> Result<Vec<i64>> {
        self.metadata
            .assoc_ids(PARENT_CHILD_TABLE, &filter.endpoints(), Endpoint::Left)
    }

    /// Remove every edge matching `filter`, returning the number removed.
    /// Matching nothing is `Ok(0)`.
    pub fn remove_parent_child_associations(
        &mut self,
        filter: &ParentChildFilter,
    ) -> Result<usize> {
        self.write_catalog(|tx| {
            MetadataStore::assoc_delete(tx, PARENT_CHILD_TABLE, &filter.endpoints())
        })
    }

    /// Rewrite component `old_id` to `new_id` on both ends of every edge,
    /// returning the rows updated. Fails with
    /// [`TimeSeriesError::DuplicateAssociation`] if the rewrite would duplicate
    /// an edge `new_id` already has.
    pub fn replace_parent_child_component_id(&mut self, old_id: i64, new_id: i64) -> Result<usize> {
        self.write_catalog(|tx| {
            MetadataStore::replace_parent_child_component_id(tx, old_id, new_id)
        })
    }

    /// Number of edges matching `filter`.
    pub fn count_parent_child_associations(&self, filter: &ParentChildFilter) -> Result<i64> {
        self.metadata
            .assoc_count(PARENT_CHILD_TABLE, &filter.endpoints(), "COUNT(*)")
    }

    // ---- Owners -----------------------------------------------------------
    //
    // An optional registry of the components and supplemental attributes that
    // time series and associations name. See `crate::metadata::owners`.

    /// Make this store require owners: from now on, and in every later open,
    /// each time series and each association must name a registered owner, with
    /// its category and type, or fail with [`TimeSeriesError::UnregisteredOwner`].
    /// SQLite checks it, with foreign keys.
    ///
    /// Call it once on a new store, before anything is added. It cannot be
    /// undone. Calling it again does nothing. A store that is never told this
    /// takes any owner id, and has no registry.
    ///
    /// Fails with [`TimeSeriesError::UnregisteredOwner`] if the store already
    /// has a row whose owner is not registered, and with
    /// [`TimeSeriesError::InvalidParameter`] inside a transaction.
    pub fn require_owners(&mut self) -> Result<()> {
        self.check_transaction_alive()?;
        self.metadata.require_owners()
    }

    /// Whether [`Self::require_owners`] was called on this store.
    pub fn requires_owners(&self) -> Result<bool> {
        self.metadata.owners_required()
    }

    /// Register owners, all or none. They can refer to each other in any order.
    ///
    /// Only a store that requires owners has a registry: see
    /// [`Self::require_owners`]. Any other fails with
    /// [`TimeSeriesError::InvalidParameter`].
    ///
    /// Fails with [`TimeSeriesError::OwnerConflict`] if an id is in use, or a name
    /// is in use within a type, and with [`TimeSeriesError::UnregisteredOwner`] if
    /// a reference is to nothing.
    pub fn register_owners(&mut self, owners: &[Owner]) -> Result<()> {
        self.write_catalog(|tx| MetadataStore::insert_owners(tx, owners))
    }

    /// Replace the name and references of a registered owner. Its id, category and
    /// type say which one, and cannot change.
    pub fn update_owner(&mut self, owner: &Owner) -> Result<()> {
        self.write_catalog(|tx| MetadataStore::update_owner(tx, owner))
    }

    /// Remove an owner with its time series and associations, all or none. Fails
    /// with [`TimeSeriesError::OwnerConflict`] if another owner refers to it.
    pub fn remove_owner(&mut self, id: i64) -> Result<()> {
        let arrays = self.write_catalog(|tx| {
            let removed = MetadataStore::delete_owner(tx, id)?;
            unreferenced_in(tx, &removed, "data_hash")
        })?;
        self.free_or_defer(FileObjects {
            arrays,
            timestamps: Vec::new(),
        });
        Ok(())
    }

    /// The registered owner with this id.
    pub fn get_owner(&self, id: i64) -> Result<Option<Owner>> {
        self.metadata.get_owner(id)
    }

    /// The highest registered id, for a consumer that assigns the next one.
    pub fn max_owner_id(&self) -> Result<Option<i64>> {
        self.metadata.max_owner_id()
    }

    // ---- Store attributes -------------------------------------------------
    //
    // Key/value provenance stamped on the artifact as a whole: who built it,
    // from what source system, under which of the consumer's own schema
    // versions. The store never interprets a value, exactly as it never
    // interprets a row's `application_data`.
    //
    // "Store attribute" is the term, and every identifier here carries the
    // `store_` prefix, because a bare "attribute" already means a supplemental
    // attribute in this project and a bare "metadata" already means a
    // `TimeSeriesMetadata` row. These describe the artifact, not a row.

    /// Set `key` to `value`, replacing any value it already had. An artifact
    /// records one creator, not a history of them, so this is an upsert.
    ///
    /// Errors with [`TimeSeriesError::InvalidParameter`] for an empty key, and
    /// for any key beginning with `infrastore.` — that prefix is reserved so the
    /// store can stamp facts of its own later without colliding with a
    /// consumer's keys. Values are unconstrained: a caller wanting structure
    /// stores JSON.
    ///
    /// Takes part in the ambient transaction like every other write, and is
    /// refused on a read-only store.
    pub fn set_store_attribute(&mut self, key: &str, value: &str) -> Result<()> {
        validate_store_attribute_key(key)?;
        self.write_catalog(|tx| MetadataStore::set_store_attribute(tx, key, value))
    }

    /// The value of `key`, or `None` if it is unset.
    ///
    /// `None` rather than an error for the same reason
    /// [`Self::get_metadata_by_id`] returns one: a consumer asking whether the
    /// artifact carries a key is asking a question, not asserting an answer.
    pub fn get_store_attribute(&self, key: &str) -> Result<Option<String>> {
        self.metadata.get_store_attribute(key)
    }

    /// Every store attribute, sorted by key.
    pub fn list_store_attributes(&self) -> Result<BTreeMap<String, String>> {
        self.metadata.list_store_attributes()
    }

    /// Remove `key`, reporting whether it was there. Removing an absent key is
    /// `Ok(false)`, not an error: the caller knows whether it expected a hit.
    ///
    /// A reserved key is refused here too, so the reserved namespace reads the
    /// same from both directions rather than being reachable by deletion.
    pub fn remove_store_attribute(&mut self, key: &str) -> Result<bool> {
        validate_store_attribute_key(key)?;
        self.write_catalog(|tx| MetadataStore::remove_store_attribute(tx, key))
    }

    /// Delete every stored timestamp vector no association references any more,
    /// returning how many went. The array-file half of what
    /// [`MetadataStore::sweep_orphan_feature_sets`] does for the catalog.
    ///
    /// Vectors are shared, so removing one series can never cascade into
    /// deleting the axis its cohort still sits on; the unreachable ones
    /// accumulate until a compaction reclaims them, exactly as unreachable
    /// arrays do. [`Self::clear_time_series`] is the exception, and goes through
    /// [`Self::orphaned_timestamp_vectors`] directly so its frees can be
    /// deferred under an open transaction.
    fn sweep_orphan_timestamp_vectors(&mut self) -> Result<usize> {
        let orphans = self.orphaned_timestamp_vectors()?;
        for hash in &orphans {
            self.backend.remove_timestamps(hash)?;
        }
        Ok(orphans.len())
    }

    /// Every timestamp vector the array file holds that no catalog row sits on.
    ///
    /// Sorted, so two calls on one store agree on the order and a caller's own
    /// reporting is stable.
    fn orphaned_timestamp_vectors(&self) -> Result<Vec<[u8; 32]>> {
        let (referenced, problems) = self.metadata.referenced_timestamp_hashes()?;
        // A row whose locator cannot be read might be the one holding a vector
        // alive; sweeping against a catalog that damaged would delete data the
        // repair needs. Refuse instead, and leave the diagnosis to
        // `verify_integrity`, whose job it is.
        if let Some(problem) = problems.first() {
            return Err(TimeSeriesError::IntegrityError(format!(
                "cannot sweep timestamp vectors: {problem}"
            )));
        }
        let mut orphans: Vec<[u8; 32]> = self
            .backend
            .timestamp_hashes()?
            .into_iter()
            .filter(|hash| !referenced.contains(hash))
            .collect();
        orphans.sort_unstable();
        Ok(orphans)
    }

    /// Reclaim space in both halves of the artifact.
    ///
    /// Both content-addressed shared sets are swept first: the feature sets no
    /// association references any more, out of the catalog, and the timestamp
    /// vectors none references any more, out of the array file.
    ///
    /// On the array side, for an on-disk store, this **rewrites the HDF5 file**:
    /// every array the catalog still references is written into a fresh sibling
    /// file, which then replaces the original. HDF5 cannot return freed space to
    /// the filesystem in place, so a rewrite is the only way a deletion actually
    /// shrinks the store. What the new file leaves behind is the freed packed
    /// slots (live columns are laid out contiguously again) and any dataset
    /// nothing references — an interrupted bulk add's leftovers, or a tombstone
    /// written by a version that did not unlink on removal. The `.sqlite` half
    /// is untouched: arrays are content-addressed, so a different physical
    /// layout is invisible to it.
    ///
    /// An in-memory store has no file to rewrite; there the array side is just
    /// the backend dropping its tombstone bookkeeping.
    ///
    /// # Single writer
    ///
    /// Replacing the file assumes this process is the store's only user, which
    /// is the store's model in general. A second process holding the old file
    /// open keeps reading the old inode on Unix (it will not see the compacted
    /// data, and its handle keeps the old bytes on disk until it closes); on
    /// Windows its lock makes the replacement fail, and the error surfaces with
    /// this store still open on the original file.
    pub fn compact(&mut self) -> Result<CompactionReport> {
        if self.read_only {
            return Err(TimeSeriesError::ReadOnlyStore);
        }
        // Compaction physically reclaims slots, which a rollback could still need
        // — an open transaction keeps removed arrays alive precisely so it can be
        // undone. Reclaiming them mid-transaction would make that impossible.
        self.refuse_in_transaction("compact")?;
        // Size the file before anything this call does can change it. The flush
        // below is part of that: HDF5 does hand back the blocks a removal freed
        // *at the end of the file*, truncating on flush, so measuring after it
        // would credit the caller with nothing for space this call reclaimed.
        // What a caller observes is `stat` before the call against `stat`
        // after, and that is what the report should say.
        let bytes_before = self
            .file_path
            .as_ref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map_or(0, |m| m.len());
        // Checkpoint the catalog WAL and flush the arrays so both halves are
        // complete on disk before the rewrite reads from them.
        self.flush()?;
        // Sweep the catalog first: the rewrite's liveness scan should see the
        // post-sweep catalog.
        // The sweep deletes exactly the sets no row references — which is what a
        // cache entry with no association behind it yet would be.
        self.invalidate_shared_sets();
        let feature_sets_reclaimed =
            self.write_catalog(MetadataStore::sweep_orphan_feature_sets)?;
        // The timestamp vectors are in the array file, not the catalog, so their
        // sweep is a diff rather than a `DELETE`: whatever the backend holds and
        // no row still names. Done before the rewrite below, which copies only
        // what survives it.
        let timestamp_sets_reclaimed = self.sweep_orphan_timestamp_vectors()?;

        let Some(path) = self.file_path.clone() else {
            let mut report = self.backend.compact()?;
            report.feature_sets_reclaimed = feature_sets_reclaimed;
            report.timestamp_sets_reclaimed = timestamp_sets_reclaimed;
            return Ok(report);
        };

        let before = self.backend.stats();

        // Sibling of the original so the rename stays within one filesystem and
        // is therefore atomic, and uniquely named so a concurrent writer on a
        // filesystem where the HDF5 lock is silently unavailable cannot stage
        // through the same path — see `temp_tag`. A crash mid-rewrite leaves the
        // original intact plus this temp file, which is left for the caller to
        // remove.
        let tmp = append_to_file_name(&path, &format!(".repack-{}", temp_tag()));
        match std::fs::remove_file(&tmp) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }

        // Carry the existing stamp into the rewrite rather than minting one.
        // Compaction replaces only the HDF5 half and leaves the catalog
        // untouched, so a fresh stamp here would manufacture exactly the
        // mismatch the stamp exists to detect.
        let generation = self.backend.generation();
        let rewritten = (|| -> Result<()> {
            let mut backend = Hdf5Backend::create(&tmp, self.compression())?;
            if let Some(generation) = &generation {
                backend.set_generation(generation)?;
            }
            self.materialize_into(&mut backend)?;
            backend.flush()?;
            drop(backend);
            // The rename below replaces the only copy, so the new bytes must
            // be durable first (as `persist_to` does).
            sync_file(&tmp)
        })();
        if let Err(e) = rewritten {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }

        // HDF5 keeps a byte-range lock on an open file, so the live handle has
        // to go before the original is replaced (required on Windows, correct
        // everywhere). The placeholder backend is never observed: nothing else
        // runs between the swap and the reopen.
        drop(std::mem::replace(
            &mut self.backend,
            Box::new(MemoryBackend::new()) as Box<dyn StorageBackend>,
        ));
        let renamed = std::fs::rename(&tmp, &path);
        if renamed.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        // Reopen before surfacing a rename failure, so a failed compaction
        // leaves the store usable instead of stranded on the placeholder.
        self.reopen_backend(&path)?;
        renamed?;
        sync_parent_dir(&path)?;

        // The `stat` after, taken on the replaced file rather than on the temp
        // copy, so it pairs with `bytes_before` on the same path. Both stats
        // fall back the same way: a failure to size a file reports nothing
        // reclaimed. Defaulting this one to 0 instead would credit the caller
        // with having reclaimed the entire file.
        let bytes_after = std::fs::metadata(&path).map_or(bytes_before, |m| m.len());
        let after = self.backend.stats();
        Ok(CompactionReport {
            slots_reclaimed: before.free_packed_slots,
            datasets_dropped: before.data_datasets.saturating_sub(after.data_datasets),
            feature_sets_reclaimed,
            timestamp_sets_reclaimed,
            bytes_reclaimed: bytes_before.saturating_sub(bytes_after),
        })
    }

    /// Recompute every stored array's content hash and report the ones that
    /// disagree with the hash recorded alongside them.
    ///
    /// # Scope: the content the catalog points at
    ///
    /// A persisted store is two artifacts — the HDF5 file and its companion
    /// `<path>.sqlite` catalog. This takes the catalog as the statement of what
    /// *should* be there and checks the HDF5 half against it: it collects every
    /// array and every explicit time axis the catalog references, reads each one
    /// back, rehashes it, and compares. So it does cross-reference the two —
    /// what it never does is check the catalog against *itself*, and an empty
    /// report is not a statement that the store as a whole is sound. In
    /// particular these are invisible to it:
    ///
    /// - a catalog row whose `dtype`, `element_shape`, or `length` misdescribes
    ///   the array it points at — the hash addresses the array's own content, so
    ///   an array that matches its hash still passes while the row lies about it;
    /// - a missing catalog: an artifact predating the generation stamp, opened
    ///   read-write with its `.sqlite` half deleted, silently gets an empty one
    ///   (a stamped artifact is refused instead), and the resulting store — zero
    ///   time series, every array still on disk and now unreachable — verifies
    ///   clean, because a catalog that references nothing is a clean bill of
    ///   health here;
    /// - anything about a stored array or axis the catalog does *not* reference:
    ///   the sweep never reaches it, whatever state it is in.
    ///
    /// What it does catch is the corruption it is named for: a stored value
    /// perturbed behind its recorded hash — an array's or a time axis's alike —
    /// something the catalog names and the file does not hold (a truncated
    /// catalog, or one paired with the wrong HDF5 file, shows up this way), and
    /// a read failure on either.
    ///
    /// For catalog-side checks use the purpose-built calls instead:
    /// [`Self::check_static_consistency`] verifies that every series at a given
    /// resolution agrees on the grid, and [`Self::compact`] reports the
    /// unreachable arrays and feature sets a delete left behind (both of which
    /// are expected states, not corruption — see
    /// `docs/src/reference/file-format.md`).
    pub fn verify_integrity(&self) -> Result<IntegrityReport> {
        let (referenced, mut errors) = self.metadata.referenced_arrays()?;
        // An array an open transaction is still holding is checked where it
        // is; the backend would report it as a dangling reference.
        let mut arrays: Vec<([u8; 32], Dtype)> = Vec::with_capacity(referenced.len());
        for (hash, element_type) in referenced {
            let dtype = element_type.physical_dtype();
            match self.write_buffer.get(&hash) {
                Some(array) => {
                    let hex = crate::hash::hash_hex(&hash);
                    if let Err(e) = check_dtype(&hash, array.dtype, dtype) {
                        errors.push(format!("read error for array {hex}: {e}"));
                    } else if array_hash(array) != hash {
                        errors.push(format!(
                            "hash mismatch: stored={hex} computed={}",
                            crate::hash::hash_hex(&array_hash(array)),
                        ));
                    }
                }
                None => arrays.push((hash, dtype)),
            }
        }
        let mut report = self.backend.verify(&arrays)?;
        // Catalog-side problems lead: a row too malformed to name an array is
        // why the array-side sweep skipped it.
        errors.append(&mut report.errors);
        // The explicit time axes are in this same file and are checked the same
        // way, for the same reason: a vector content-addresses its own values,
        // so reading it back and rehashing is what catches one perturbed behind
        // an unchanged dataset name — presence alone would report such a store
        // clean while every read of that cohort silently returned the altered
        // axis. Sorted first, so a report does not depend on hash-set iteration
        // order.
        let (referenced, mut problems) = self.metadata.referenced_timestamp_hashes()?;
        errors.append(&mut problems);
        let mut referenced: Vec<[u8; 32]> = referenced.into_iter().collect();
        referenced.sort_unstable();
        for hash in referenced {
            match self.backend.get_timestamps(&hash) {
                Ok(timestamps) => {
                    let recomputed = crate::hash::timestamps_hash(&timestamps);
                    if recomputed != hash {
                        errors.push(format!(
                            "timestamp vector hash mismatch: stored={} computed={}",
                            crate::hash::hash_hex(&hash),
                            crate::hash::hash_hex(&recomputed),
                        ));
                    }
                }
                Err(TimeSeriesError::NotFound) => errors.push(format!(
                    "dangling reference: the catalog references timestamp vector {} but the \
                     array file does not hold it",
                    crate::hash::hash_hex(&hash),
                )),
                Err(e) => errors.push(format!(
                    "read error for timestamp vector {}: {e}",
                    crate::hash::hash_hex(&hash)
                )),
            }
        }
        Ok(IntegrityReport { errors })
    }

    pub fn flush(&mut self) -> Result<()> {
        // Checkpoint the catalog's WAL so the `.sqlite` file is complete on
        // its own: after a flush the two on-disk artifacts can be copied as a
        // pair (`Self::persist_to` relies on this via the `flush` it opens
        // with).
        self.metadata.checkpoint()?;
        self.flush_arrays()
    }

    /// Persist this store's data to `path` (the HDF5 arrays) and its companion
    /// `<path>.sqlite` (the catalog). Works for every combination of backend and
    /// [`CatalogMode`]: the arrays the catalog still references are written into
    /// a fresh file, wherever they live now, and the catalog is written from
    /// wherever it lives. Existing target files are replaced.
    ///
    /// The save is the **live set**, not the source file. An on-disk store
    /// carries the dead slots and unlinked datasets of every removal since its
    /// last [`Self::compact`], because HDF5 does not reclaim that space in
    /// place; a save materializes only what the catalog names, so the
    /// destination never inherits them. Because arrays are content-addressed,
    /// writing every referenced array by hash plus the full metadata database
    /// reproduces all time series — static, forecast, and non-sequential —
    /// without reconstructing per-type semantics.
    ///
    /// Saving an [`CatalogMode::Attached`] store onto its own path is a no-op:
    /// the destination already *is* this store, and the flush above made it
    /// durable. The [`CatalogMode::InMemory`] counterpart is not — there the
    /// arrays are already at `path` and the save is what writes the catalog
    /// beside them, which is the scratch-directory workflow.
    ///
    /// # Atomicity, and its limit
    ///
    /// Both halves are written to temporary siblings, fsynced, and only then
    /// renamed into place, so a crash before the first rename leaves the
    /// destination untouched. The pair is stamped with a fresh generation, so a
    /// crash *between* the two renames is caught: the halves disagree and
    /// [`Store::open`] fails with
    /// [`TimeSeriesError::MismatchedArtifact`](crate::TimeSeriesError::MismatchedArtifact)
    /// rather than reading a store that quietly contradicts itself.
    ///
    /// What this does **not** give you is a destination that survives a failed
    /// save. The renames replace the target, so a crash between them destroys
    /// whatever pair was there before. That is a deliberate trade: it converts
    /// silent corruption into loud, detectable loss. Callers must not assume the
    /// destination is intact after a failed `persist_to` — recover by saving
    /// again from this store, which is still live and unchanged.
    pub fn persist_to(&mut self, path: &Path) -> Result<()> {
        // An open transaction means the catalog holds uncommitted rows that a
        // rollback would take back. Writing them out would persist a state the
        // caller has not committed to.
        self.refuse_in_transaction("persist")?;
        // The renames below replace whatever is at `path`. Another handle in
        // this process holding it open would keep reading the file that was
        // renamed away -- the same hazard `StoreInUse` refuses at open -- so
        // the destination is held for the whole save, not just probed: an
        // open landing between a probe and the rename would be replaced under
        // all the same. This store's own path is exempt: that handle is `self`.
        let _destination = if self
            .file_path
            .as_deref()
            .is_none_or(|src| !same_file(src, path))
        {
            Some(OpenGuard::acquire(path)?)
        } else {
            None
        };
        self.flush()?;

        // Saving an attached catalog onto its own artifact is already done: the
        // `flush` above checkpointed the catalog and flushed HDF5, so both
        // halves are durable, paired, and exactly what a staged save would
        // produce. Running the staged path anyway would rename a fresh catalog
        // over the file this store's own connection still has open — which
        // orphans that connection and leaves its `-wal` to be recovered against
        // a database it does not belong to, corrupting the store.
        //
        // This is a no-op only for `Attached`. An in-memory catalog saving to
        // its own HDF5 path is the scratch-directory workflow `CatalogMode`
        // exists for, and has real work to do: the sidecar does not exist yet.
        if self.catalog == CatalogMode::Attached
            && self
                .file_path
                .as_deref()
                .is_some_and(|src| same_file(src, path))
        {
            return Ok(());
        }

        let sqlite_path = catalog_sqlite_path(path);
        // Unique per save, so a concurrent save to this same destination cannot
        // clear this one's in-flight temp out from under it — see `temp_tag`.
        let tag = temp_tag();
        let tmp_h5 = append_to_file_name(path, &format!(".persist-{tag}"));
        let tmp_sqlite = append_to_file_name(&sqlite_path, &format!(".persist-{tag}"));
        // `VACUUM INTO` refuses an existing target. With a unique tag nothing
        // should be here, so this only covers a tag that repeated against a
        // leftover.
        remove_if_exists(&tmp_h5)?;
        remove_if_exists(&tmp_sqlite)?;

        // A fresh stamp per save is what makes an interrupted save detectable.
        // Reusing the source's would leave a re-save to the same destination
        // (the modify-then-save-again flow) with matching stamps on mismatched
        // content. It is written to the temporaries only: stamping the live
        // catalog would unpair it from its own HDF5 file.
        let generation = mint_generation();

        // Read the live arrays out of the backend into a new file, whichever
        // backend that is. The catalog is the liveness source, so this writes
        // exactly the referenced set: an on-disk source's dead slots and
        // unlinked datasets stay behind, and a source still owing a format
        // re-stamp (an `InMemory` open that migrated its catalog in RAM) is
        // moot, because a freshly created file is at the current version.
        let staged = self.stage_persist_pair(&tmp_h5, &tmp_sqlite, &generation);

        // Saving an in-memory catalog onto its own array file renames the fresh
        // file over the one this handle holds open. HDF5 keeps a byte-range
        // lock on an open file, which on Windows makes that rename fail, so the
        // handle goes away for the swap and is reopened at the end — including
        // on the failure path, so a failed save leaves the store usable rather
        // than stranded on the placeholder. The placeholder is never observed:
        // nothing else runs in between.
        let own_file = self.file_path.clone().filter(|src| same_file(src, path));
        if let Some(src) = own_file {
            drop(std::mem::replace(
                &mut self.backend,
                Box::new(MemoryBackend::new()) as Box<dyn StorageBackend>,
            ));
            let swapped = staged
                .and_then(|()| Self::swap_into_place(&tmp_h5, path, &tmp_sqlite, &sqlite_path));
            self.reopen_backend(&src)?;
            return swapped.inspect_err(|_| Self::clear_temps(&tmp_h5, &tmp_sqlite));
        }

        staged
            .and_then(|()| Self::swap_into_place(&tmp_h5, path, &tmp_sqlite, &sqlite_path))
            .inspect_err(|_| Self::clear_temps(&tmp_h5, &tmp_sqlite))
    }

    /// Write only the **array half** to `path`, leaving no catalog beside it.
    ///
    /// The mirror of [`Self::persist_catalog`], which writes only the other
    /// half, and the write-side counterpart of
    /// [`Self::open_without_catalog`]: together they are how a consumer ships an
    /// artifact as arrays plus a document of its own, with the catalog's rows
    /// carried in that document rather than in a `.sqlite` nobody reads.
    /// Everything the catalog holds is already in such a document — every row's
    /// `association_id`, and its `data_hash` pointer into the file written here.
    ///
    /// Which arrays land is the live set, exactly as [`Self::persist_to`]
    /// writes it: only the arrays the catalog still references, materialized
    /// into a fresh file whichever backend they come from. An on-disk source's
    /// dead slots and unlinked datasets — what HDF5 cannot reclaim in place and
    /// [`Self::compact`] exists to drop — never reach the bundle.
    ///
    /// Atomic, unlike `persist_to`. There is one file to publish, so there is
    /// one rename, and the interrupted-between-two-renames case that the
    /// generation stamp exists to catch cannot arise. The file still carries a
    /// fresh stamp, which `open_without_catalog` copies onto the catalog it
    /// mints, so the rebuilt pair agrees.
    ///
    /// Refuses to write over an existing catalog's partner: a `<path>.sqlite`
    /// beside the destination would be paired with the file this replaces, and
    /// publishing new arrays under it produces exactly the dangling-rows
    /// artifact [`TimeSeriesError::StoreExists`] guards against elsewhere.
    pub fn persist_arrays_to(&mut self, path: &Path) -> Result<()> {
        self.refuse_in_transaction("persist")?;
        // Writing the live arrays onto the file this store is reading them from
        // would be a rename over its own open handle, and there is no catalog
        // here to make the result meaningful anyway.
        if self
            .file_path
            .as_deref()
            .is_some_and(|src| same_file(src, path))
        {
            return Err(TimeSeriesError::InvalidParameter(
                "cannot persist a store's arrays onto its own array file".into(),
            ));
        }
        // The rename below replaces whatever array file is at `path`. As in
        // `persist_to`, a handle in this process holding it open would keep
        // reading the file that was renamed away, so the destination is held
        // for the whole save rather than probed.
        let _destination = OpenGuard::acquire(path)?;
        let sqlite_path = catalog_sqlite_path(path);
        if sqlite_path.exists() {
            return Err(TimeSeriesError::StoreExists {
                path: sqlite_path.display().to_string(),
            });
        }
        self.flush()?;

        let tag = temp_tag();
        let tmp_h5 = append_to_file_name(path, &format!(".persist-{tag}"));
        remove_if_exists(&tmp_h5)?;
        let generation = mint_generation();

        let staged = (|| -> Result<()> {
            // Read the live arrays out of the backend, whichever it is: the
            // catalog is the liveness source, so this writes exactly the
            // referenced set.
            let mut backend = Hdf5Backend::create(&tmp_h5, self.compression())?;
            self.materialize_into(&mut backend)?;
            backend.flush()?;
            drop(backend);
            crate::storage::hdf5::stamp_generation(&tmp_h5, &generation)?;
            sync_file(&tmp_h5)
        })();

        staged
            .and_then(|()| {
                sync_parent_dir(path)?;
                std::fs::rename(&tmp_h5, path)?;
                sync_parent_dir(path)
            })
            .inspect_err(|_| {
                let _ = std::fs::remove_file(&tmp_h5);
            })
    }

    /// Write an in-memory catalog out to this store's *own* `<path>.sqlite`,
    /// pairing it with the HDF5 file already sitting there.
    ///
    /// [`Self::persist_to`] aimed at another path has to copy the arrays;
    /// this writes only the catalog half, because the arrays are already
    /// exactly where they belong. That is what makes [`CatalogMode::InMemory`]
    /// usable as the thing it is good for — skipping per-commit journaling
    /// during a single-process bulk load — without paying a full copy of the
    /// array file to land the result. It is also what a single command-per-
    /// process tool needs: an in-memory catalog that is never written before
    /// the process exits is not "not yet durable", it is *gone*, and the arrays
    /// it named become unreachable.
    ///
    /// The staged catalog is stamped with whatever generation the HDF5 half
    /// already carries (including none, for an artifact predating stamping), so
    /// the pair agrees. It is staged, fsynced, and renamed, like
    /// `persist_to`'s catalog half — but there is only one rename here, so
    /// unlike `persist_to` this *is* atomic.
    ///
    /// The catalog stays in memory afterwards. This is a checkpoint, not a mode
    /// switch: later mutations are again only in RAM until the next call.
    ///
    /// For a [`CatalogMode::Attached`] store the catalog already is that file,
    /// so this is [`Self::flush`]. Errors on a store with no HDF5 file, which
    /// has no half to pair a catalog with.
    pub fn persist_catalog(&mut self) -> Result<()> {
        if self.read_only {
            return Err(TimeSeriesError::ReadOnlyStore);
        }
        self.refuse_in_transaction("persist the catalog")?;
        if self.catalog == CatalogMode::Attached {
            return self.flush();
        }
        let Some(path) = self.file_path.clone() else {
            return Err(TimeSeriesError::InvalidParameter(
                "an in-memory store has no HDF5 file for a catalog to pair with; use persist_to"
                    .into(),
            ));
        };
        // The arrays have to be on disk before the catalog that names them: a
        // catalog referencing an array still sitting in a write buffer is the
        // dangling-reference state this whole pairing exists to prevent.
        self.flush_arrays()?;

        let sqlite_path = catalog_sqlite_path(&path);
        let tmp_sqlite = append_to_file_name(&sqlite_path, &format!(".persist-{}", temp_tag()));
        remove_if_exists(&tmp_sqlite)?;

        let staged = (|| -> Result<()> {
            self.metadata.backup_to(&tmp_sqlite)?;
            {
                let staged = MetadataStore::open_path(&tmp_sqlite, false)?;
                // Match the file this catalog is being paired with rather than
                // minting a stamp: nothing about the HDF5 half changed, so a
                // fresh generation would manufacture the exact mismatch the
                // stamp exists to detect.
                if let Some(generation) = self.backend.generation() {
                    staged.set_generation(&generation)?;
                }
                staged.checkpoint()?;
            }
            sync_file(&tmp_sqlite)?;
            sync_parent_dir(&sqlite_path)?;
            // Sidecars of the catalog being replaced, for the reason spelled
            // out in `swap_into_place`: SQLite would recover a stale `-wal` over
            // the database landing in its place.
            remove_if_exists(&append_to_file_name(&sqlite_path, "-wal"))?;
            remove_if_exists(&append_to_file_name(&sqlite_path, "-shm"))?;
            std::fs::rename(&tmp_sqlite, &sqlite_path)?;
            sync_parent_dir(&sqlite_path)
        })();
        staged.inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp_sqlite);
        })?;

        // The migrated catalog is now the one on disk, so the re-stamp that an
        // `InMemory` open deliberately deferred can finally be discharged. This
        // is the same three-step ordering `open_with_catalog` uses, spread over
        // a session instead of an open: the catalog lands durably first, and
        // only then does the array file claim the newer format.
        //
        // After the catalog, never before. A failure here leaves the safe
        // direction — a current catalog under an older array stamp, which an
        // older build reads without ever writing a row it does not understand.
        if self.backend.pending_format_upgrade() {
            self.backend.finish_format_upgrade()?;
        }
        Ok(())
    }

    /// Write both halves of a save: the live arrays into a fresh file at
    /// `tmp_h5`, then the catalog beside it, both stamped `generation`.
    fn stage_persist_pair(
        &mut self,
        tmp_h5: &Path,
        tmp_sqlite: &Path,
        generation: &str,
    ) -> Result<()> {
        let mut backend = Hdf5Backend::create(tmp_h5, self.compression())?;
        self.materialize_into(&mut backend)?;
        backend.flush()?;
        drop(backend);
        self.stage_persist_catalog(tmp_h5, tmp_sqlite, generation)
    }

    /// Stamp the staged HDF5 file, write the catalog beside it, stamp that too,
    /// and fsync both — everything that has to be durable before the renames.
    fn stage_persist_catalog(
        &self,
        tmp_h5: &Path,
        tmp_sqlite: &Path,
        generation: &str,
    ) -> Result<()> {
        crate::storage::hdf5::stamp_generation(tmp_h5, generation)?;
        sync_file(tmp_h5)?;

        // `VACUUM INTO` reads through to committed WAL content, so this captures
        // the catalog whether it is a file or `:memory:`. The stamp goes on
        // afterwards, into the copy, leaving the live catalog's own alone.
        self.metadata.backup_to(tmp_sqlite)?;
        {
            let staged = MetadataStore::open_path(tmp_sqlite, false)?;
            staged.set_generation(generation)?;
            staged.checkpoint()?;
        }
        sync_file(tmp_sqlite)
    }

    /// Move both staged halves into place. The window between the two renames is
    /// what the generation stamp exists to cover — see [`Self::persist_to`].
    fn swap_into_place(tmp_h5: &Path, h5: &Path, tmp_sqlite: &Path, sqlite: &Path) -> Result<()> {
        sync_parent_dir(h5)?;
        std::fs::rename(tmp_h5, h5)?;
        // A `-wal`/`-shm` pair beside the destination belongs to the catalog
        // being replaced — a writer that crashed there left one behind. SQLite
        // would recover it over the database landing in its place, resurrecting
        // the old catalog's pages, so the save silently would not take (and,
        // with the stamp, the artifact then fails to open at all). Clearing them
        // *before* the rename keeps the crash window harmless: what it can
        // interrupt is the replacement of a catalog that is already outlived by
        // the HDF5 half renamed above, and which the stamp already flags.
        remove_if_exists(&append_to_file_name(sqlite, "-wal"))?;
        remove_if_exists(&append_to_file_name(sqlite, "-shm"))?;
        std::fs::rename(tmp_sqlite, sqlite)?;
        sync_parent_dir(h5)
    }

    fn clear_temps(tmp_h5: &Path, tmp_sqlite: &Path) {
        let _ = std::fs::remove_file(tmp_h5);
        let _ = std::fs::remove_file(tmp_sqlite);
    }

    /// Write every array the catalog still references into `backend`, choosing
    /// each one's physical layout from scratch.
    ///
    /// The catalog is the liveness source: an array no association names is
    /// simply never read, so it does not make it into `backend`. That is what
    /// makes this both the materialization step of [`Self::persist_to`] for an
    /// in-memory store and the rewrite step of [`Self::compact`] for an on-disk
    /// one — in both cases the destination ends up holding the live set and
    /// nothing else.
    fn materialize_into(&mut self, backend: &mut Hdf5Backend) -> Result<()> {
        // Plan each distinct array's layout before writing: packed is only
        // valid for arrays that every referencing association reads as a
        // series along axis 0 (the static types). Dense forecasts must stay
        // standalone — the forecast window read path rejects packed arrays.
        let mut plans: HashMap<[u8; 32], ArrayPlan> = HashMap::new();
        // The time axes the irregular rows sit on, collected per *row* rather
        // than per array: a hash shared between a regular and an irregular
        // series keeps only one plan, and it may be the regular one.
        let mut axes: HashSet<[u8; 32]> = HashSet::new();
        for meta in self.list_with_timestamps(ListFilter::default())? {
            let plan = ArrayPlan {
                layout: array_layout_for(meta.time_series_type),
                pool: pool_key_of(&meta),
            };
            if let PackGroup::Irregular(hash) = plan.pool.3 {
                axes.insert(hash);
            }
            plans
                .entry(meta.data_hash)
                // A hash shared across keys must use a standalone layout if
                // any referencing key is standalone (the window read rejects
                // packed); the first non-packed layout wins and sticks.
                .and_modify(|existing| {
                    if existing.layout.is_packed() {
                        existing.layout = plan.layout;
                    }
                })
                .or_insert(plan);
        }
        // Same bet as the write path: a pool only pays once several arrays
        // share it, and here the whole store is in hand, so cohort sizes are
        // exact rather than batch-local.
        let mut pools: HashMap<PoolKey, Vec<[u8; 32]>> = HashMap::new();
        for (hash, plan) in plans.iter().filter(|(_, p)| p.layout.is_packed()) {
            pools.entry(plan.pool.clone()).or_default().push(*hash);
        }
        // The time axes travel with the rows that sit on them: they are
        // content-addressed data in this same file, and a rewrite that dropped
        // one would leave every `NonSequentialTimeSeries` on it unreadable. Only
        // the referenced ones are copied, which is what makes the rewrite a
        // sweep of the rest.
        for hash in &axes {
            backend.put_timestamps(hash, &self.backend.get_timestamps(hash)?)?;
        }
        // An irregular cohort of one is standalone, as the write path would
        // have made it. Decided here, before any array is written: a plan
        // that is not packed can still carry a pool's key (a hash shared with
        // a forecast), so dropping a pool while walking the plans would let
        // such a plan take it from the one array still packed in it.
        pools.retain(|key, cohort| !matches!(key.3, PackGroup::Irregular(_)) || cohort.len() > 1);
        for (hash, plan) in &plans {
            let layout = if plan.layout.is_packed() && !pools.contains_key(&plan.pool) {
                ArrayLayout::Standalone
            } else {
                plan.layout
            };
            if layout.is_packed() {
                continue;
            }
            let element_type = self.metadata.element_type_for_hash(hash)?;
            let array = self.get_array(hash, element_type.physical_dtype())?;
            backend.put_array(hash, &array, plan.pool.3, layout)?;
        }
        // Each pool is written in whole blocks through the block writer every
        // bulk add uses, which sizes a fresh dataset to each block and fills
        // every chunk with one interleaved write. Filling a pre-reserved pool
        // one column at a time instead touches every timestamp-row chunk per
        // column, and once the pool outgrows the chunk cache each column
        // evicts and re-reads all of them: a 96 MiB pool took minutes where a
        // 48 MiB one took a second. A block is capped at the write buffer's
        // byte budget — the one ceiling this handle already has on how much
        // of the store it holds in memory at once — so a save holds a bounded
        // slice of the store, not the whole of it. The bound floors at one
        // column: a single column larger than the budget is moved whole,
        // since a block cannot be narrower. A pool wider than the
        // budget therefore lands as several datasets, where a bulk add, which
        // is handed its whole cohort at once, splits only at the chunk budget.
        let budget = self.write_buffer.max_bytes();
        for ((dtype, element_shape, length, group), mut hashes) in pools {
            // In source-column order, so a block of an on-disk source is one
            // dense hyperslab read and each source chunk is read once per
            // block instead of once per column. An in-memory source has no
            // order to keep and sorts as it was.
            hashes.sort_by_cached_key(|hash| match self.backend.locate(hash) {
                Ok(ArrayLocation::Packed { dataset, column }) => (dataset, column),
                _ => (String::new(), 0),
            });
            let per_column = length
                .saturating_mul(element_block_bytes(dtype, &element_shape))
                .max(1);
            let width = (budget / per_column).max(1);
            for block in hashes.chunks(width) {
                let arrays = self.read_arrays(block, &vec![dtype; block.len()])?;
                let refs: Vec<&TypedArray> = arrays.iter().collect();
                backend.put_packed_block(block, &refs, group)?;
            }
            // An on-disk source keeps every dataset it read open, and with it
            // that dataset's chunk cache, until the store closes; over many
            // pools that is many caches, which the budget above never counted.
            self.backend.release_read_caches();
        }
        Ok(())
    }
}

/// A buffered bulk-add session returned by [`Store::bulk_add`]. Requests are
/// accumulated in memory via [`Self::push`] / [`Self::add`] and written together
/// by [`Self::commit`], which packs each shape group into batch-sized datasets
/// so writes fill whole chunks. Dropping the guard without calling `commit`
/// discards every buffered request and writes nothing.
pub struct BulkAdd<'a> {
    store: &'a mut Store,
    items: Vec<AddRequest>,
    committed: bool,
}

impl BulkAdd<'_> {
    /// Buffer one prebuilt request. No validation or I/O happens here; both are
    /// deferred to [`Self::commit`], which is all-or-nothing.
    pub fn push(&mut self, request: AddRequest) -> &mut Self {
        self.items.push(request);
        self
    }

    /// Buffer one request from its parts (convenience over [`Self::push`]).
    #[allow(clippy::too_many_arguments)]
    pub fn add(
        &mut self,
        owner_id: i64,
        owner_type: &str,
        owner_category: OwnerCategory,
        data: TimeSeriesData,
        features: Features,
    ) -> &mut Self {
        self.push(AddRequest {
            owner_id,
            owner_type: owner_type.to_string(),
            owner_category,
            data,
            features,
        })
    }

    /// The number of requests buffered so far.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether no requests have been buffered.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Flush the buffer: write all arrays as batch-sized blocks and insert every
    /// association in one transaction, returning the ids in push order. On any
    /// error nothing is committed and staged arrays are rolled back. Exactly
    /// [`Store::add_time_series_bulk`] of the buffered requests.
    pub fn commit(mut self) -> Result<Vec<TimeSeriesId>> {
        self.committed = true;
        let items = std::mem::take(&mut self.items);
        self.store.add_requests(items)
    }
}

impl Drop for BulkAdd<'_> {
    fn drop(&mut self) {
        if !self.committed && !self.items.is_empty() {
            tracing::debug!(
                discarded = self.items.len(),
                "BulkAdd dropped without commit; buffered requests discarded"
            );
        }
    }
}

/// The persistence inputs derived from one [`AddRequest`]: the array content
/// hash, the group that keys the packed pool, whether the array is packed
/// (vs. standalone), and the metadata row. Built by every add, in
/// [`Store::add_requests`].
struct RequestParts {
    hash: [u8; 32],
    /// The packed pool this array belongs in — its resolution for a regular
    /// series, its interned timestamp vector for an irregular one. Carried even
    /// when `layout` is standalone, where the backend ignores it.
    group: PackGroup,
    layout: ArrayLayout,
    meta: TimeSeriesMetadata,
}

/// Key prefix the store keeps for itself in [`Store::set_store_attribute`].
///
/// Nothing writes such a key today. Reserving the namespace before there is
/// anything in it is the whole point: once a consumer's store carries
/// `infrastore.something`, a built-in key of that name can no longer be
/// introduced without silently overwriting it.
pub const RESERVED_STORE_ATTRIBUTE_PREFIX: &str = "infrastore.";

/// Reject the keys [`Store::set_store_attribute`] and
/// [`Store::remove_store_attribute`] refuse. Shared so both directions agree on
/// what the reserved namespace contains — a key that cannot be written must not
/// be removable either, or "reserved" would only mean "reserved until someone
/// deletes it".
fn validate_store_attribute_key(key: &str) -> Result<()> {
    if key.is_empty() {
        return Err(TimeSeriesError::InvalidParameter(
            "store attribute key must not be empty".into(),
        ));
    }
    if key.starts_with(RESERVED_STORE_ATTRIBUTE_PREFIX) {
        return Err(TimeSeriesError::InvalidParameter(format!(
            "store attribute key '{key}' uses the reserved '{RESERVED_STORE_ATTRIBUTE_PREFIX}' \
             prefix"
        )));
    }
    Ok(())
}

/// Refuse a pair of halves whose generation stamps disagree.
///
/// Stamps that disagree mean these files came from different saves — most
/// likely a `persist_to` interrupted between its two renames. Comparing the
/// `Option`s directly makes a lone stamp a mismatch too, which is the point:
/// every path that writes a stamp writes both halves together
/// (`Store::create`, `persist_to`, and `compact`, which carries the existing
/// one across), so exactly one stamped half is a half swapped out on its own.
/// Only *both* unstamped is legitimate — an artifact that predates stamping —
/// and that compares equal.
fn check_generation_pair(h5: Option<String>, sqlite: Option<String>) -> Result<()> {
    if h5 != sqlite {
        return Err(TimeSeriesError::MismatchedArtifact {
            h5: h5.unwrap_or_else(|| UNSTAMPED.into()),
            sqlite: sqlite.unwrap_or_else(|| UNSTAMPED.into()),
        });
    }
    Ok(())
}

/// The physical storage layout for a time-series type's backing array.
///
/// Both static types pack: their arrays are read a timestamp at a time across
/// every series, which is exactly what the timestamp-major packed chunking
/// serves. They differ only in what pools them — see [`PackGroup`] — and an
/// irregular series is still written standalone when nothing shares its time
/// axis (see [`put_block`]).
///
/// The count-axis choices for dense forecasts mirror the forecast reader's
/// [`WindowRead::Dense`](crate::reader) slicing (`Deterministic` → axis 1,
/// `Probabilistic` / `Scenarios` → axis 2), so writes and reads agree on which
/// axis the windows lie along.
fn array_layout_for(ts_type: TimeSeriesType) -> ArrayLayout {
    match ts_type {
        TimeSeriesType::SingleTimeSeries | TimeSeriesType::DeterministicSingleTimeSeries => {
            ArrayLayout::Packed
        }
        // Both irregular static types pool by their explicit time axis, so both
        // pack. A `PersistentTimeSeries` and a `NonSequentialTimeSeries` on the
        // same breakpoints share one `nsts_…` dataset, which is deliberate:
        // `PackGroup` is keyed by the time axis, never by the series type.
        TimeSeriesType::NonSequentialTimeSeries | TimeSeriesType::PersistentTimeSeries => {
            ArrayLayout::Packed
        }
        TimeSeriesType::Deterministic => ArrayLayout::StandaloneWindowed { count_axis: 1 },
        TimeSeriesType::Probabilistic | TimeSeriesType::Scenarios => {
            ArrayLayout::StandaloneWindowed { count_axis: 2 }
        }
    }
}

/// Write the explicit time axis of one request into the array file, before the
/// association row that names it exists.
///
/// A no-op for every type but the two irregular ones (`NonSequentialTimeSeries`
/// and `PersistentTimeSeries`), whose [`PackGroup::Irregular`] cohort key *is*
/// the vector's content hash. `seen` collapses the repeats a cohort produces —
/// a batch of ten thousand series on one axis writes it once — and a vector the
/// store already holds is not written again. `staged` collects only what this
/// call physically wrote, so a failure downstream can undo exactly that.
fn stage_timestamp_vector(
    backend: &mut dyn StorageBackend,
    group: PackGroup,
    timestamps: Option<&[chrono::DateTime<chrono::Utc>]>,
    seen: &mut SharedSetCache,
    staged: &mut FileObjects,
) -> Result<()> {
    let (PackGroup::Irregular(hash), Some(timestamps)) = (group, timestamps) else {
        return Ok(());
    };
    if seen.note_timestamps(hash) && backend.put_timestamps(&hash, timestamps)? {
        staged.timestamps.push(hash);
    }
    Ok(())
}

/// Derive the [`RequestParts`] for one request, validating where required
/// (`NonSequentialTimeSeries` timestamps). The static types are packed; the
/// forecasts are stored standalone.
fn build_request_parts(item: &AddRequest) -> Result<RequestParts> {
    // Every write funnels through here (per-column adds and buffered bulk adds
    // alike), which makes it the one place the reserved-feature-name rule has
    // to hold.
    validate_features(&item.features)?;
    let element_type = resolve_element_type(item)?;
    validate_time_reference(&item.data)?;
    validate_data(&item.data)?;
    let data = &item.data;
    let array = data.array();
    let time_series_type = data.time_series_type();
    let hash = array_hash(array);
    // The fields every type fills the same way; each arm below adds its axis.
    let base = TimeSeriesMetadata {
        owner_id: item.owner_id,
        owner_type: item.owner_type.clone(),
        owner_category: item.owner_category,
        time_series_type,
        name: data.name().to_owned(),
        data_hash: hash,
        initial_timestamp: None,
        resolution: None,
        length: Some(array.length()),
        horizon: None,
        interval: None,
        count: None,
        timestamps: None,
        features: item.features.clone(),
        units: data.units().map(str::to_owned),
        quantity_kind: data.quantity_kind().map(str::to_owned),
        unit_system: data.unit_system(),
        time_reference: data.time_reference().cloned(),
        component_field: data.component_field().map(str::to_owned),
        per_unit_of: data.per_unit_of().map(str::to_owned),
        percentiles: None,
        element_type,
        element_shape: array.element_shape().to_vec(),
        application_data: data.application_data().map(str::to_owned),
        id: None,
    };
    // A dense forecast's geometry. Forecasts are stored as standalone arrays
    // in their native shape.
    let forecast = |initial: chrono::DateTime<chrono::Utc>,
                    resolution: Period,
                    horizon: Period,
                    interval: Period,
                    count: usize,
                    base: TimeSeriesMetadata| TimeSeriesMetadata {
        initial_timestamp: Some(initial),
        resolution: Some(resolution),
        horizon: Some(horizon),
        interval: Some(interval),
        count: Some(count),
        ..base
    };
    let (group, meta) = match data {
        TimeSeriesData::SingleTimeSeries(single) => (
            PackGroup::Regular(single.resolution),
            TimeSeriesMetadata {
                initial_timestamp: Some(single.initial_timestamp),
                resolution: Some(single.resolution),
                ..base
            },
        ),
        TimeSeriesData::NonSequentialTimeSeries(non_sequential) => (
            // An irregular series has no resolution to pool by; its cohort
            // is every series on the same explicit time axis, which the
            // catalog already content-addresses.
            PackGroup::Irregular(crate::hash::timestamps_hash(&non_sequential.timestamps)),
            TimeSeriesMetadata {
                timestamps: Some(non_sequential.timestamps.clone()),
                ..base
            },
        ),
        TimeSeriesData::PersistentTimeSeries(persistent) => (
            // The same pooling as an irregular series, and deliberately so:
            // `PackGroup` is keyed by the time axis alone, so a persistent
            // series and a non-sequential one on the same breakpoints share
            // one `nsts_…` dataset and one stored array. Nothing about the
            // storage layer knows the difference between them — the
            // difference is entirely in how a read resolves an instant.
            PackGroup::Irregular(crate::hash::timestamps_hash(&persistent.timestamps)),
            TimeSeriesMetadata {
                timestamps: Some(persistent.timestamps.clone()),
                ..base
            },
        ),
        // `DeterministicSingleTimeSeries` is not added directly; it is
        // derived from a stored `SingleTimeSeries` via
        // [`Store::transform_single_time_series`].
        TimeSeriesData::Deterministic(det) => {
            validate_deterministic(det)?;
            (
                PackGroup::Regular(det.resolution),
                forecast(
                    det.initial_timestamp,
                    det.resolution,
                    det.horizon,
                    det.interval,
                    det.count,
                    base,
                ),
            )
        }
        TimeSeriesData::Probabilistic(prob) => {
            validate_probabilistic(prob)?;
            (
                PackGroup::Regular(prob.resolution),
                forecast(
                    prob.initial_timestamp,
                    prob.resolution,
                    prob.horizon,
                    prob.interval,
                    prob.count,
                    TimeSeriesMetadata {
                        percentiles: Some(prob.percentiles.clone()),
                        ..base
                    },
                ),
            )
        }
        TimeSeriesData::Scenarios(scen) => {
            validate_scenarios(scen)?;
            (
                PackGroup::Regular(scen.resolution),
                forecast(
                    scen.initial_timestamp,
                    scen.resolution,
                    scen.horizon,
                    scen.interval,
                    scen.count,
                    base,
                ),
            )
        }
    };
    Ok(RequestParts {
        hash,
        group,
        layout: array_layout_for(time_series_type),
        meta,
    })
}

/// One distinct array's placement, as `Store::materialize_into` plans it before
/// writing the live set into a fresh file.
struct ArrayPlan {
    layout: ArrayLayout,
    pool: PoolKey,
}

/// The pool a stored row's array belongs to, read off its catalog metadata.
///
/// An irregular row is pooled by its timestamp vector and a regular one by its
/// resolution. A row with neither — a shape no static or forecast type produces
/// — takes an arbitrary resolution: it can only be standalone, where the group
/// is ignored, and reads locate arrays by content hash regardless.
fn pool_key_of(meta: &TimeSeriesMetadata) -> PoolKey {
    let group = match (&meta.timestamps, meta.resolution) {
        (Some(timestamps), _) => PackGroup::Irregular(crate::hash::timestamps_hash(timestamps)),
        (None, Some(resolution)) => PackGroup::Regular(resolution),
        (None, None) => PackGroup::Regular(Period::fixed(chrono::Duration::nanoseconds(1))),
    };
    (
        meta.element_type.physical_dtype(),
        meta.element_shape.clone(),
        meta.length.unwrap_or(0),
        group,
    )
}

/// The sorted, deduplicated union of several strictly increasing breakpoint
/// vectors: every instant at which *some* one of them changes value.
///
/// The public axis of a [`Timeline::Persistent`](crate::reader) reader. Between
/// two consecutive union instants no column changes, so a sweep that visits
/// only these instants sees every distinct combination of column values — which
/// is what makes a persistent reader's axis meaningful even though its columns
/// do not share one.
fn merge_breakpoints(
    vectors: &[Vec<chrono::DateTime<chrono::Utc>>],
) -> Vec<chrono::DateTime<chrono::Utc>> {
    // Concatenate-then-sort rather than a k-way merge: the vectors are short
    // (the type exists for sparse curves), and a k-way merge here would buy
    // nothing but a heap.
    let mut union: Vec<_> = vectors.iter().flatten().copied().collect();
    union.sort_unstable();
    union.dedup();
    union
}

/// Push the arrays a write put into the backend out of libhdf5's caches
/// before the catalog row naming them commits.
///
/// The catalog commit is durable on its own (WAL, synchronous), but the
/// HDF5 half is otherwise flushed only at [`Store::flush`], `persist_*`, or
/// `compact`. Without this, a crash between an add's commit and the next of
/// those would leave a committed row naming an array the file never
/// received -- the dangling reference `verify_integrity` reports, produced
/// by a call that had returned `Ok`. The order matters: an array with no
/// row is space `compact` reclaims, a row with no array is a series that
/// cannot be read.
///
/// Inside a cross-operation transaction the nested commit is not durable
/// either, so the caller skips this and [`Store::commit_transaction`] flushes
/// once for the whole span. The in-memory backend's flush is a no-op.
///
/// A call that staged nothing skips it. Arrays are content-addressed, so an add
/// whose hash the backend already holds returns from `put_array` before writing
/// a byte (`Ok(false)`), and its row names an array some earlier call already
/// flushed — there is no dirty buffer for this one to push. `staged` is per
/// call and lists exactly what this one put into the backend, so an empty pair
/// is precisely that case. It matters because the flush is not free: a caller
/// adding series one at a time pays an fsync-shaped cost per call, and a
/// re-add of data the store already holds would pay it for nothing. A call that
/// *did* write still flushes — that is the guarantee above, and the way to
/// amortize it across many writes is [`Store::begin_transaction`] or a bulk
/// add, both of which flush once for the whole span.
fn flush_before_commit(backend: &mut dyn StorageBackend, staged: &FileObjects) -> Result<()> {
    if staged.is_empty() {
        return Ok(());
    }
    backend.flush()
}

/// Which row each column of a static read wants: one row for every column (the
/// uniform sweep, which the backend serves with one hyperslab per dataset), or
/// a row per column (a persistent reader, whose columns sit on independent
/// breakpoint vectors).
#[derive(Clone, Copy)]
enum Rows<'a> {
    Uniform(usize),
    PerColumn(&'a [usize]),
}

impl Rows<'_> {
    fn at(&self, i: usize) -> usize {
        match self {
            Rows::Uniform(index) => *index,
            Rows::PerColumn(indices) => indices[i],
        }
    }
}

/// The catalog row for a `DeterministicSingleTimeSeries` view of `src`, as
/// [`Store::transform_single_time_series`] writes it: the source's own
/// descriptors under the forecast geometry the plan derived.
///
/// `id` is cleared rather than inherited: a view is its own row, and `..src`
/// would otherwise carry the *source's* id — `Some` on anything read back from
/// the catalog — straight into a primary-key collision.
fn derived_view_row(
    src: TimeSeriesMetadata,
    horizon: Period,
    interval: Period,
    count: usize,
) -> TimeSeriesMetadata {
    TimeSeriesMetadata {
        time_series_type: TimeSeriesType::DeterministicSingleTimeSeries,
        horizon: Some(horizon),
        interval: Some(interval),
        count: Some(count),
        id: None,
        ..src
    }
}

/// Insert one association, enforcing the Deterministic/DeterministicSingleTimeSeries
/// mutual exclusion: a DST is a synthetic view of a SingleTimeSeries, so a family
/// may hold one or the other but never both. A DST is only ever created by
/// [`Store::transform_single_time_series`], so the only overlap reachable here is
/// adding a `Deterministic` when a DST already exists.
fn insert_association(
    tx: &rusqlite::Connection,
    meta: &TimeSeriesMetadata,
    cache: &mut SharedSetCache,
) -> Result<i64> {
    check_forecast_family_free(tx, meta, "add")?;
    MetadataStore::insert_batched(tx, meta, cache)
}

/// The type that may not share an abstract-deterministic family with `ty`, or
/// `None` for a type that has no such counterpart.
fn exclusive_counterpart(ty: TimeSeriesType) -> Option<TimeSeriesType> {
    match ty {
        TimeSeriesType::Deterministic => Some(TimeSeriesType::DeterministicSingleTimeSeries),
        TimeSeriesType::DeterministicSingleTimeSeries => Some(TimeSeriesType::Deterministic),
        _ => None,
    }
}

/// Reject an association that would put both `Deterministic` and
/// `DeterministicSingleTimeSeries` in one family, whichever of the two is
/// arriving. `verb` names the operation in the error.
///
/// Every path that writes an association row has to consult this, not just the
/// add path. The catalog's unique index keys on `time_series_type` and so cannot
/// enforce the rule, and `copy_time_series` and `replace_owner` both move an
/// existing row to a *new* family identity — which is exactly the operation that
/// can put the pair together. Written straight through `MetadataStore`, either
/// would reach a state the rest of the code treats as impossible: the family is
/// ambiguous forever (both candidates share resolution *and* interval, so no
/// filter narrows it), and `transform_single_time_series` refuses to run again.
///
/// The check is bidirectional here because these paths can move *either* member
/// into the other's family, where a plain add can only ever bring the
/// `Deterministic` — a DST is only ever minted by
/// [`Store::transform_single_time_series`].
fn check_forecast_family_free(
    tx: &rusqlite::Connection,
    meta: &TimeSeriesMetadata,
    verb: &str,
) -> Result<()> {
    let Some(counterpart) = exclusive_counterpart(meta.time_series_type) else {
        return Ok(());
    };
    let conflict = crate::metadata::forecast_family_conflict(
        tx,
        meta.owner_id,
        meta.owner_category,
        &meta.name,
        meta.resolution,
        &crate::hash::features_hash(&meta.features),
        counterpart,
    )?;
    if conflict {
        return Err(TimeSeriesError::InvalidParameter(format!(
            "cannot {verb} {} '{}': a {} of the same series already exists; \
             they are mutually exclusive",
            meta.time_series_type.as_str(),
            meta.name,
            counterpart.as_str(),
        )));
    }
    Ok(())
}

/// The descriptive attributes of a stored row, as the read path hands them back
/// to a reconstructed series. One place, so a new descriptor cannot be filled in
/// on some read paths and not others.
fn descriptors_of(meta: &TimeSeriesMetadata) -> Descriptors {
    Descriptors {
        element_type: meta.element_type,
        units: meta.units.clone(),
        quantity_kind: meta.quantity_kind.clone(),
        unit_system: meta.unit_system,
        time_reference: meta.time_reference.clone(),
        component_field: meta.component_field.clone(),
        per_unit_of: meta.per_unit_of.clone(),
        application_data: meta.application_data.clone(),
    }
}

/// Refuse a selection that spans both coherence groups.
///
/// The partition is [`TimeReference::Zoneless`] versus everything else — three
/// named states, two groups, with the rows that left the reference unset in the
/// second one. Mixing `Utc`, `FixedOffset` and `Zone` in one selection is fine:
/// all three name instants, and a bound or a shared axis is instants.
fn reject_mixed_zoning(metas: &[TimeSeriesMetadata], what: &str) -> Result<()> {
    let mut zoneless: Option<&TimeSeriesMetadata> = None;
    let mut zoned: Option<&TimeSeriesMetadata> = None;
    for meta in metas {
        let slot = if matches!(meta.time_reference, Some(TimeReference::Zoneless)) {
            &mut zoneless
        } else {
            &mut zoned
        };
        slot.get_or_insert(meta);
        if let (Some(a), Some(b)) = (zoneless, zoned) {
            return Err(TimeSeriesError::InvalidParameter(format!(
                "{what}: the selection mixes zoneless series with series that record \
                 instants, and the two cannot share one time bound. {:?} on owner {} is \
                 zoneless; {:?} on owner {} is not. Split the call, or narrow it with \
                 ListFilter::zoneless.",
                a.name, a.owner_id, b.name, b.owner_id
            )));
        }
    }
    Ok(())
}

/// Validate the declared timestamp spelling, and settle what a calendar-scale
/// period may mean on a series that names a zone.
///
/// The validation is shape only — see [`TimeReference::validate`]. It runs here
/// rather than in a constructor because the native Rust path has no binding to
/// catch a hand-built reference, and this is the funnel every write passes
/// through.
///
/// # Why a calendar-scale period on a named zone is refused
///
/// The store steps a grid in **instants**, and a period of a day or more on a
/// named zone cannot mean what it looks like. `P1D` is 86,400,000 ms, so a
/// series spelled `America/Denver` and stepped daily from local midnight lands
/// on 23:00 the *previous local day* after each DST transition — silently, and
/// for the rest of the series. `Period::Months` is worse: it steps the **UTC**
/// calendar ([`Period::add_to`] via chrono's `checked_add_months`), so a monthly
/// Denver series drifts by up to a day at every month boundary.
///
/// Stepping the *local* frame instead is not the fix. It is the local → instant
/// direction the core never runs — it needs a time-zone database the core
/// deliberately does not carry, and it would make a stored series' instants
/// depend on which IANA release built the reader. It would also require the
/// storage layer to adopt a policy for wall clocks that do not exist or occur
/// twice.
///
/// So the combination is refused at the door, with two remedies:
///
/// - [`SingleTimeSeries::from_timestamps`] — hand over the timeline you have and
///   let the store infer and *prove* a period, rather than assert one it cannot
///   check;
/// - [`NonSequentialTimeSeries`] — an explicit instant per value, which is what
///   a local-clock daily or monthly grid actually is.
///
/// **Sub-daily periods stay legal**, and that is not a compromise: DST moves the
/// offset, not the length of an hour, so an hourly grid in a DST zone *is* the
/// local clock — 8784 hours in Denver in 2024, every gap exactly one hour, the
/// 23- and 25-hour days falling out of instant stepping. Refusing it would push
/// callers onto a fixed offset, which is silently wrong for half the year.
fn validate_time_reference(data: &TimeSeriesData) -> Result<()> {
    let Some(reference) = data.time_reference() else {
        return Ok(());
    };
    reference.validate()?;
    // Only a reference that can *disagree* with the UTC calendar is worth
    // warning about. `is_zoned()` is true for `Utc` too, and keying on it would
    // warn every UTC series with a monthly period about DST drift against the
    // calendar it is already stepping on -- a warning that cannot come true, on
    // the most common spelling there is, which teaches the reader to ignore the
    // ones that can. `Zoneless` is wall clocks held as if UTC, so it steps on
    // its own calendar as well.
    if !matches!(
        reference,
        TimeReference::FixedOffset(_) | TimeReference::Zone(_)
    ) {
        return Ok(());
    }
    let calendar_periods: [(&str, Option<Period>); 3] = match data {
        TimeSeriesData::SingleTimeSeries(single) => [
            ("resolution", Some(single.resolution)),
            ("", None),
            ("", None),
        ],
        // Neither irregular static type carries a calendar period: every instant
        // is explicit, so there is no grid for a spelling to disagree with.
        TimeSeriesData::NonSequentialTimeSeries(_) | TimeSeriesData::PersistentTimeSeries(_) => {
            [("", None), ("", None), ("", None)]
        }
        // `horizon` is deliberately absent. It is a window *length*, not a grid
        // step: it is only ever divided (`H = horizon / resolution`) and never
        // added to an instant, so it cannot drift against a local clock. A
        // day-ahead forecast is `horizon = P1D`, which is the canonical shape.
        TimeSeriesData::Deterministic(d) => [
            ("resolution", Some(d.resolution)),
            ("interval", Some(d.interval)),
            ("", None),
        ],
        TimeSeriesData::Probabilistic(p) => [
            ("resolution", Some(p.resolution)),
            ("interval", Some(p.interval)),
            ("", None),
        ],
        TimeSeriesData::Scenarios(sc) => [
            ("resolution", Some(sc.resolution)),
            ("interval", Some(sc.interval)),
            ("", None),
        ],
    };
    // A named zone is the only spelling that can shift under a grid: a fixed
    // offset has no DST, so a day there is exactly one local day, and `Utc` /
    // `Zoneless` step the calendar they are already on.
    let named_zone = matches!(reference, TimeReference::Zone(_));
    for (field, period) in calendar_periods {
        let Some(period) = period else { continue };
        if !is_calendar_scale(period) {
            continue;
        }
        if named_zone {
            return Err(TimeSeriesError::InvalidParameter(format!(
                "series {:?}: a {} {field} cannot be combined with the time reference {reference}. \
                 A period of a day or more is a span of instants, so on a zone that observes \
                 daylight saving it drifts away from the local clock it looks like -- a daily \
                 grid from local midnight lands an hour earlier after each transition, and a \
                 monthly one steps the UTC calendar. Either build it from the timeline you \
                 have (SingleTimeSeries::from_timestamps, which infers the period and proves \
                 the instants lie on it), or store an explicit instant per value with \
                 NonSequentialTimeSeries. Sub-daily periods are unaffected: an hourly grid in \
                 a DST zone is exactly the local clock.",
                data.name(),
                period.to_iso8601(),
            )));
        }
        if period.is_irregular() {
            // A fixed offset cannot drift, but a calendar month still steps the
            // UTC calendar rather than the offset's own, which is worth saying.
            tracing::warn!(
                series = data.name(),
                field,
                time_reference = %reference,
                "a calendar period on a series spelled at a fixed offset steps on the UTC \
                 calendar, not the offset's: the reference is a spelling, not a grid. Expect \
                 up to a day of drift at a month boundary. For a local-clock grid, use \
                 NonSequentialTimeSeries with explicit timestamps."
            );
        }
    }
    Ok(())
}

/// Whether a period spans a day or more, which is where a grid of instants and a
/// local clock can part company.
///
/// The boundary is the DST shift, which is 30 or 60 minutes in every zone that
/// observes one: below a day, an instant grid and a local grid step together
/// (and any resolution dividing the shift keeps its minute-of-hour). At a day
/// and above they do not. The core has no time-zone database to ask, so this is
/// a rule about the period alone -- deliberately, since the alternative is
/// making a stored series' meaning depend on which IANA release is installed.
fn is_calendar_scale(period: Period) -> bool {
    match period {
        Period::Months(m) => m != 0,
        Period::Fixed(d) => d.num_milliseconds().abs() >= 86_400_000,
    }
}

/// Every invariant a write must hold, for every addable type, checked at the
/// one boundary [`build_request_parts`] gives them.
///
/// A constructor is not a boundary — the fields are `pub` and the types derive
/// `Deserialize`, so a struct literal or a `serde_json::from_str` reaches the
/// store having met nothing. Trusting the dense forecasts' constructors would
/// reopen the failure mode [`validate_single`]'s comment describes for the
/// static path: a `Deterministic` whose horizon is not a whole multiple of its
/// resolution, or whose resolution is zero, would be *written* and then fail on
/// every read with an `IntegrityError` blaming the store for what the caller
/// passed.
///
/// Reads deliberately do not go through here. They re-run the same shape and
/// period checks via the constructors (which is how a genuinely corrupt row is
/// still caught, as an `IntegrityError`), but they do not apply the millisecond
/// rule, so an artifact written before it keeps reading back exactly.
fn validate_data(data: &TimeSeriesData) -> Result<()> {
    let invalid = TimeSeriesError::InvalidParameter;
    validate_array_geometry(data.array(), data.time_series_type())?;
    match data {
        TimeSeriesData::SingleTimeSeries(single) => validate_single(single),
        TimeSeriesData::NonSequentialTimeSeries(non_sequential) => {
            validate_non_sequential(non_sequential)
        }
        TimeSeriesData::PersistentTimeSeries(persistent) => validate_persistent(persistent),
        TimeSeriesData::Deterministic(det) => {
            require_ms(det.initial_timestamp, "Deterministic")?;
            det.validate().map_err(invalid)
        }
        TimeSeriesData::Probabilistic(prob) => {
            require_ms(prob.initial_timestamp, "Probabilistic")?;
            prob.validate().map_err(invalid)
        }
        TimeSeriesData::Scenarios(scen) => {
            require_ms(scen.initial_timestamp, "Scenarios")?;
            scen.validate().map_err(invalid)
        }
    }
}

/// Check that an array's buffer and shape describe the same thing, and that
/// every per-step element dimension is wider than zero.
///
/// The buffer check is [`TypedArray::check_bytes`]: `TypedArray::new` runs it,
/// but the fields are `pub` and the type derives `Deserialize`, so a
/// hand-built or deserialized array reaches the store having met nothing. Every
/// type-level check ([`validate_single`], the forecast `validate`s,
/// [`ElementType::validate_array`]) reasons about the *shape*, and every backend
/// indexes the buffer by a stride derived from it, so a buffer that disagrees
/// with its shape would be either copied as a prefix and then hashed whole — a
/// persisted row whose hash does not match its bytes — or indexed past its end.
///
/// A zero-width element dimension (`[24, 0]`) describes no bytes at all, which
/// the buffer check accepts. Nothing can be read from such a series, and a
/// `DeterministicSingleTimeSeries` derived from one would index past its empty
/// buffer. The time axis (`shape[0]`) may still be zero: an empty series is a
/// stored fact.
fn validate_array_geometry(array: &TypedArray, ts_type: TimeSeriesType) -> Result<()> {
    array
        .check_bytes()
        .map_err(|e| TimeSeriesError::InvalidParameter(format!("{}: {e}", ts_type.as_str())))?;
    // Only the per-step element dims: the layout axes in front (time; for a
    // forecast also horizon and count, then a percentile or scenario axis)
    // may be empty -- an empty series and a zero-window forecast are stored
    // facts. A shape too short to hold the layout, including the rank-0
    // scalar that `length()` would read as an empty series, is refused by
    // [`ElementType::validate_array`] before this runs.
    let element_dims = array.shape.get(ts_type.leading_dims()..).unwrap_or(&[]);
    if element_dims.contains(&0) {
        return Err(TimeSeriesError::InvalidParameter(format!(
            "{}: array shape {:?} has a zero-width element dimension; every dimension after \
             the {} layout axes must be at least 1",
            ts_type.as_str(),
            array.shape,
            ts_type.leading_dims()
        )));
    }
    Ok(())
}

/// [`crate::timestamps::require_millisecond_precision`] as a
/// [`TimeSeriesError`], labeled with the type whose `initial_timestamp` it is.
fn require_ms(t: chrono::DateTime<chrono::Utc>, label: &str) -> Result<()> {
    crate::timestamps::require_millisecond_precision(t, || format!("{label} initial_timestamp"))
        .map_err(TimeSeriesError::InvalidParameter)?;
    // The catalog stores `initial_timestamp` as RFC 3339 text, which has only
    // four year digits: chrono writes year 10000 as `+10000-…`, which it then
    // refuses to parse, and one such row fails every listing of the store.
    use chrono::Datelike;
    if !(0..=9999).contains(&t.year()) {
        return Err(TimeSeriesError::InvalidParameter(format!(
            "{label} initial_timestamp {t} is outside years 0000-9999, which the catalog \
             cannot record"
        )));
    }
    Ok(())
}

/// Check that a `SingleTimeSeries` describes its own array.
///
/// `length` is a public field that `SingleTimeSeries::new` derives from the
/// array, so the two agree at construction — but nothing keeps them agreeing
/// afterwards. Replacing `data` (or deserializing a hand-written payload, which
/// is a supported round trip) leaves a `length` that describes an array the
/// series no longer holds, and the catalog row is built from that field. Without
/// this check the store persists a row that misdescribes its own bytes: reads
/// return a series whose `length` and `data.length()` disagree, the mismatch
/// survives `flush`/`persist_to`/`compact`, and every consumer that trusts the
/// catalog — `check_static_consistency`, `transform_single_time_series`,
/// `build_static_reader` — works off the wrong grid.
///
/// [`validate_non_sequential`] enforces the equivalent rule.
fn validate_single(series: &SingleTimeSeries) -> Result<()> {
    require_ms(series.initial_timestamp, "SingleTimeSeries")?;
    if series.length != series.data.length() {
        return Err(TimeSeriesError::InvalidParameter(format!(
            "SingleTimeSeries declares length {} but its array holds {} time steps",
            series.length,
            series.data.length()
        )));
    }
    // The resolution has to be a period the store can actually represent, which
    // `Period::is_positive` defines as a whole number of milliseconds greater
    // than zero. Every forecast constructor rejects any other period, but
    // `SingleTimeSeries::new` is infallible, so this is the static path's only
    // line; without it such a series would be written and nothing could read
    // it back:
    //
    //   * a negative resolution builds a `StaticReader` whose timeline runs
    //     *backwards*, and whose every `index_at` then fails on its own
    //     timestamps;
    //   * zero repeats one instant `length` times;
    //   * a sub-millisecond resolution encodes as `PT0S` and reads back as
    //     zero, so a sliced read fails on a zero-length step.
    //
    // Writable but unusable is the worst place to draw the line. Callers
    // wanting a finer grid should scale their unit — a 500 µs series is a
    // 500-unit series with the unit recorded in `units`.
    if !series.resolution.is_positive() {
        return Err(TimeSeriesError::InvalidParameter(format!(
            "SingleTimeSeries resolution {} is not a positive whole number of milliseconds; \
             the store cannot represent it",
            series.resolution.to_iso8601()
        )));
    }
    Ok(())
}

fn validate_non_sequential(series: &NonSequentialTimeSeries) -> Result<()> {
    if series.timestamps.len() != series.data.length() || series.length != series.data.length() {
        return Err(TimeSeriesError::InvalidParameter(
            "timestamp count, length, and data length must match".into(),
        ));
    }
    if series.timestamps.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err(TimeSeriesError::InvalidParameter(
            "timestamps must be strictly increasing".into(),
        ));
    }
    // Every timestamp, not just the first: the millisecond rule is what keeps
    // this vector strictly increasing for a consumer that reads it back through
    // a millisecond boundary (the C ABI, and Julia through it). Two timestamps
    // less than a millisecond apart are distinct here and identical there.
    for (i, t) in series.timestamps.iter().enumerate() {
        crate::timestamps::require_millisecond_precision(*t, || {
            format!("NonSequentialTimeSeries timestamp {i}")
        })
        .map_err(TimeSeriesError::InvalidParameter)?;
    }
    Ok(())
}

/// Check that a `PersistentTimeSeries` describes its own array.
///
/// The rules are [`validate_non_sequential`]'s, for the same reasons: the
/// breakpoint vector, the declared `length`, and the array must agree; the
/// breakpoints must be strictly increasing (a repeated breakpoint would make
/// "the value in force" ambiguous, and an out-of-order one would break the
/// binary search every read does); and every breakpoint must land on a whole
/// millisecond, because the C ABI and Julia exchange instants as `i64` unix
/// milliseconds and a finer one is silently truncated at some binding
/// boundaries and not others.
fn validate_persistent(series: &PersistentTimeSeries) -> Result<()> {
    if series.timestamps.len() != series.data.length() || series.length != series.data.length() {
        return Err(TimeSeriesError::InvalidParameter(
            "PersistentTimeSeries breakpoint count, length, and data length must match".into(),
        ));
    }
    if series.timestamps.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err(TimeSeriesError::InvalidParameter(
            "PersistentTimeSeries breakpoints must be strictly increasing".into(),
        ));
    }
    for (i, t) in series.timestamps.iter().enumerate() {
        crate::timestamps::require_millisecond_precision(*t, || {
            format!("PersistentTimeSeries breakpoint {i}")
        })
        .map_err(TimeSeriesError::InvalidParameter)?;
    }
    Ok(())
}

/// Recast a [`validate_forecast_shape`] mismatch as an invalid parameter: at
/// the add boundary the disagreement is in caller-supplied input, not in data
/// the store already holds, so it should read the way [`validate_single`] and
/// [`validate_non_sequential`] already do rather than as an integrity error.
fn as_invalid_parameter(e: TimeSeriesError) -> TimeSeriesError {
    match e {
        TimeSeriesError::IntegrityError(msg) => TimeSeriesError::InvalidParameter(msg),
        other => other,
    }
}

/// Validate that `det.data`'s shape agrees with its declared `resolution` /
/// `horizon` / `count`: `[H, count, *E]` where `H = horizon / resolution`.
/// `Deterministic::new` already enforces this at construction, but every
/// field is `pub`, so a caller can still hand the store a struct whose `data`
/// was swapped out afterward without rebuilding it — the add path re-checks
/// rather than trusting the constructor was the one that built it.
fn validate_deterministic(det: &Deterministic) -> Result<()> {
    let h = compute_h(det.horizon, det.resolution).map_err(TimeSeriesError::InvalidParameter)?;
    validate_forecast_shape(&det.data.shape, &[h, det.count], "Deterministic")
        .map_err(as_invalid_parameter)
}

/// The [`validate_deterministic`] equivalent for `Probabilistic`: shape must
/// be `[P, H, count, *E]` where `P` is the percentile count.
fn validate_probabilistic(prob: &Probabilistic) -> Result<()> {
    let h = compute_h(prob.horizon, prob.resolution).map_err(TimeSeriesError::InvalidParameter)?;
    let p = prob.percentiles.len();
    validate_forecast_shape(&prob.data.shape, &[p, h, prob.count], "Probabilistic")
        .map_err(as_invalid_parameter)
}

/// The [`validate_deterministic`] equivalent for `Scenarios`: shape must be
/// `[scenario_count, H, count, *E]`.
fn validate_scenarios(scen: &Scenarios) -> Result<()> {
    let h = compute_h(scen.horizon, scen.resolution).map_err(TimeSeriesError::InvalidParameter)?;
    validate_forecast_shape(
        &scen.data.shape,
        &[scen.scenario_count, h, scen.count],
        "Scenarios",
    )
    .map_err(as_invalid_parameter)
}

/// The element type a request writes — the one the series carries, which a
/// constructor resolved to plain scalars of the array's dtype unless the caller
/// declared otherwise.
///
/// Always validated against the array, so the store never persists a row that
/// misdescribes its own bytes. That also catches a series whose `data` was
/// replaced after construction without updating its element type: the check
/// reports the disagreement rather than silently re-deriving one.
fn resolve_element_type(item: &AddRequest) -> Result<ElementType> {
    let declared = item.data.element_type();
    declared.validate_array(
        item.data.array(),
        item.data.time_series_type().leading_dims(),
    )?;
    Ok(declared)
}

/// Open the array backend for an existing store file. The `storage_backend`
/// root attribute identifies files written by [`Hdf5Backend`]; files without it
/// are rejected with an actionable error instead of being misread.
///
/// Reachability is checked first, and separately, so a typo'd path or an
/// unreadable directory is reported as the missing file it is rather than as a
/// store of the wrong kind. The `io::Error` kind is carried through, so a
/// missing path and a permission-denied one stay distinguishable.
///
/// Past that, the sniff is three-way rather than a boolean, because "this is
/// not one of our files" and "this file would not open" call for opposite
/// advice. The first is an HDF5 file that opens and merely lacks our attribute.
/// A file that will not open at all is something else entirely, and the most
/// common something else is a store another process is holding: HDF5 takes an
/// exclusive lock and does not set `O_CLOEXEC`, so even an unrelated forked
/// child can keep one alive. Telling that user the file is not a store would
/// be wrong about a healthy artifact, so libhdf5's own complaint is passed
/// through instead of being overwritten by a guess.
fn open_backend(path: &Path, read_only: bool) -> Result<Box<dyn StorageBackend>> {
    use crate::storage::hdf5::BackendSniff;

    if let Err(e) = std::fs::metadata(path) {
        return Err(TimeSeriesError::Io(std::io::Error::new(
            e.kind(),
            format!("cannot open store {}: {e}", path.display()),
        )));
    }
    match crate::storage::hdf5::sniff_hdf5_backend_file(path) {
        BackendSniff::Ours => {}
        BackendSniff::NotOurs => {
            return Err(TimeSeriesError::InvalidParameter(format!(
                "{} is not an infrastore hdf5 store: it is an HDF5 file without the \
                 `storage_backend` root attribute every store carries",
                path.display()
            )));
        }
        BackendSniff::Unopenable(why) => {
            return Err(TimeSeriesError::InvalidParameter(format!(
                "{} could not be opened as an HDF5 file, so whether it is an infrastore \
                 store is unknown. If another process has it open for writing, close that \
                 one first — HDF5 takes an exclusive lock on a store it is writing. \
                 libhdf5 reported: {why}",
                path.display()
            )));
        }
    }
    Ok(Box::new(Hdf5Backend::open(path, read_only)?))
}

/// The SQLite catalog path paired with an HDF5 data path: `<path>.sqlite`.
///
/// Public because the two files are one logical artifact that must be moved,
/// copied, and deleted together, so a tool that reports or manipulates store
/// paths needs the same derivation the store itself uses rather than its own
/// copy of the rule.
pub fn catalog_sqlite_path(data_path: &Path) -> PathBuf {
    append_to_file_name(data_path, ".sqlite")
}

/// `path` with `suffix` appended to its final component, extension included —
/// which is why `set_extension` is the wrong tool. A path with no final
/// component (`/`, `..`) gets `store<suffix>` as a new one.
pub(crate) fn append_to_file_name(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or("store".as_ref()).to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

/// A short, effectively-unique tag for a staged temporary file's name.
///
/// Minted the same way as a generation stamp, because the property needed is
/// the same: two stagings — in one process or in two — must not choose the same
/// path.
///
/// The obvious deterministic name (`<target>.persist`) is a corruption vector
/// rather than a convenience. Nothing holds a lock on a `persist_to`
/// *destination*, so two processes saving to one path would each clear the
/// other's in-flight temp while `stamp_generation` and the rename that follows
/// still resolve that name — publishing a partially written file as a finished
/// save, with stamps that can still agree. `compact` is nominally protected by
/// the HDF5 lock on the store it rewrites, but that lock is best-effort and
/// silently absent on the network filesystems this runs on, so it stages the
/// same way.
///
/// The cost is that a crashed staging is not swept: leftovers accumulate as
/// `<target>.persist-<tag>` / `<store>.h5.repack-<tag>` siblings. They cannot
/// be swept safely, because a temp belonging to a live concurrent save is
/// indistinguishable from an abandoned one. Callers may delete them once no
/// save is in flight.
fn temp_tag() -> String {
    let mut tag = mint_generation();
    tag.truncate(16);
    tag
}

/// Placeholder for a missing generation stamp in a
/// [`TimeSeriesError::MismatchedArtifact`] message. Not a value ever written to
/// an artifact — a stamped half always carries a hex stamp — so it cannot be
/// confused with one.
const UNSTAMPED: &str = "none";

/// Refuse to create a store where either half of an artifact already lives.
///
/// Creating truncates the HDF5 file (`H5F_ACC_TRUNC`) but *opens* the catalog
/// beside it, so a create over an existing artifact leaves an empty array file
/// paired with the old catalog's rows — and stamps both halves with one fresh
/// generation, so the pair agrees and reopens cleanly, reporting every series
/// still present while every array is a dangling reference. Nothing short of
/// [`Store::verify_integrity`] notices. It takes no crash to reach: a build
/// script re-run against a path that already holds a save is enough.
///
/// Checking both halves matters. The catalog alone is enough to poison a fresh
/// HDF5 file, and an HDF5 file alone (a `CatalogMode::InMemory` scratch store
/// abandoned before its first save) is enough to poison a fresh catalog.
fn reject_existing_artifact(path: &Path) -> Result<()> {
    let sqlite = catalog_sqlite_path(path);
    let existing = if path.exists() {
        Some(path.to_path_buf())
    } else if sqlite.exists() {
        Some(sqlite)
    } else {
        None
    };
    match existing {
        Some(p) => Err(TimeSeriesError::StoreExists {
            path: p.display().to_string(),
        }),
        None => Ok(()),
    }
}

/// Whether two paths name the same file. Falls back to comparing the paths as
/// written when either cannot be canonicalized — a destination that does not
/// exist yet is the common case, and it is by definition not the source.
fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// fsync a just-written file, so the rename that follows cannot publish a name
/// pointing at data the kernel has not committed.
///
/// The handle is opened for writing because Windows' `FlushFileBuffers` requires
/// write access and fails a read-only handle with `ERROR_ACCESS_DENIED`; on Unix
/// either would do. Both callers pass a staged temporary they just wrote, so
/// nothing else holds the file.
fn sync_file(path: &Path) -> Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .sync_all()?;
    Ok(())
}

/// fsync the directory holding `path`, so the renames themselves survive a
/// crash and not just the file contents they publish.
#[cfg(unix)]
fn sync_parent_dir(path: &Path) -> Result<()> {
    let parent = path.parent().unwrap_or(Path::new("."));
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
}

/// Windows exposes no directory handle to fsync; NTFS orders the metadata
/// operations itself, so there is nothing to force here.
#[cfg(not(unix))]
fn sync_parent_dir(_path: &Path) -> Result<()> {
    Ok(())
}

// ---------------------------------------------------------------------------
// Forecast read-path helpers
// ---------------------------------------------------------------------------

/// Refuse a slice whose instants a re-anchored grid would not reproduce.
///
/// A sliced read hands back a series of the same shape as the stored one —
/// `(initial_timestamp, period, length)` — anchored at the slice's own first
/// point. For a [`Period::Fixed`] that is exact. For a [`Period::Months`] the
/// end-of-month clamp is not associative, so from a clamped anchor the
/// re-anchored grid walks off the stored one: a monthly series from Jan-31 is
/// Jan-31, Feb-29, Mar-31, but the slice from Feb-29 would describe itself as
/// Feb-29, Mar-29, Apr-29. The values would be right and the dates wrong, with
/// nothing to signal it — so the read is refused instead.
///
/// There is no anchor that would work: the sub-grid keeps the *original*
/// anchor's day of month, and no instant in the slice carries it. Widening the
/// stored shape is the only alternative, and an irregular timeline already has
/// a type — see the remedies in the message.
///
/// `unit` names what the caller is slicing ("timestep" / "window"), so the
/// message speaks the vocabulary of the type that raised it.
fn require_anchorable_slice(
    period: Period,
    initial: chrono::DateTime<chrono::Utc>,
    offset: usize,
    len: usize,
    name: &str,
    unit: &str,
) -> Result<()> {
    if period.sub_grid_is_anchorable(initial, offset, len) {
        return Ok(());
    }
    // The first divergence is the useful thing to show: it is the {unit} whose
    // date would have moved.
    let anchor = period.add_to(initial, offset as i64);
    let divergence = (1..len).find_map(|j| {
        let stored = period.add_to(initial, (offset + j) as i64)?;
        let drifted = anchor.and_then(|a| period.add_to(a, j as i64))?;
        (stored != drifted).then_some((stored, drifted))
    });
    let detail = match (anchor, divergence) {
        (Some(anchor), Some((stored, drifted))) => format!(
            " Re-anchored at {anchor} it would report {drifted} where the series stores {stored}."
        ),
        _ => String::new(),
    };
    Err(TimeSeriesError::InvalidParameter(format!(
        "series {name:?}: a {} slice starting at {unit} {offset} cannot be expressed as a grid \
         of its own. The stored grid steps from {initial}, whose day of month is clamped by \
         shorter months, so the slice does not begin on a day that regenerates it.{detail} \
         Read the series whole and slice the materialized timestamps, or store an explicit \
         instant per value with NonSequentialTimeSeries.",
        period.to_iso8601(),
    )))
}

/// Resolve the window range `[w0, w1)` from an optional `time_range`.
///
/// Implements the IS.jl rule: `start_time` must be the first timestamp of a
/// window (`initial_timestamp + k·interval`), `end` is exclusive. Returns
/// `(w0, w1, first_window_initial_timestamp)`.
///
/// On success, `w0 <= w1 <= count`. A `start` aligned to the grid but at or
/// beyond `count` (i.e. past the last stored window) is rejected with
/// [`TimeSeriesError::InvalidParameter`] rather than returning an empty
/// selection. A zero-width range (`end == start`) over an in-range `start`
/// legitimately selects nothing and returns `(0, 0, start)`.
///
/// A `start` *before* the first window is clipped to it, not rejected. This is
/// the bounds form, and the rule it enforces — a start must be a window
/// boundary, because there is no partial window to return — has nothing to say
/// about a bound that precedes every window: there is no partial window there,
/// only no window at all. Rejecting it would make a range wider than the data
/// fail, which is exactly the range a bulk export asks for. The [`ReadWindow`]
/// form still *checks* its start, in `ReadWindow::resolve_forecast`, and never
/// reaches here with one it has not already held to a boundary.
///
/// The selected run is finally held to [`Period::sub_grid_is_anchorable`]: a
/// window range the returned forecast could not describe with its own anchor is
/// refused rather than answered with drifted issue times. See
/// [`require_anchorable_slice`].
fn resolve_windows(
    initial: chrono::DateTime<chrono::Utc>,
    _resolution: Period,
    _horizon: Period,
    interval: Period,
    count: usize,
    time_range: Option<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)>,
    name: &str,
) -> Result<(usize, usize, chrono::DateTime<chrono::Utc>)> {
    let window_start = |k: usize| -> Result<chrono::DateTime<chrono::Utc>> {
        interval
            .add_to(initial, k as i64)
            .ok_or_else(|| TimeSeriesError::IntegrityError("window timestamp overflow".into()))
    };
    match time_range {
        None => Ok((0, count, initial)),
        Some((start, end)) => {
            if end < start {
                return Err(TimeSeriesError::InvalidParameter("end < start".into()));
            }
            if !interval.is_positive() {
                // A single-window forecast may carry a zero interval (there is
                // no second window to step to); its only window starts at
                // `initial`, which is also the only valid `start`.
                if count == 1 && interval.is_zero() {
                    if start > initial {
                        return Err(TimeSeriesError::InvalidParameter(
                            "forecast start_time must align to a window boundary \
                             (initial_timestamp + k·interval)"
                                .into(),
                        ));
                    }
                    return if initial < end {
                        Ok((0, 1, initial))
                    } else {
                        Ok((0, 0, initial))
                    };
                }
                return Err(TimeSeriesError::InvalidParameter(
                    "forecast interval must be positive".into(),
                ));
            }
            // `start` must be a window boundary: `initial + k·interval`
            // (calendar-aware for monthly intervals) -- or earlier than every
            // window, which selects from the first one.
            let start_k = if start <= initial {
                0
            } else {
                interval.steps_between(initial, start).map_err(|_| {
                    TimeSeriesError::InvalidParameter(
                        "forecast start_time must align to a window boundary \
                         (initial_timestamp + k·interval)"
                            .into(),
                    )
                })?
            };

            // A start aligned to the grid but at or beyond the window count
            // refers to windows that do not exist; reject it rather than
            // silently returning an empty selection.
            if start_k >= count {
                return Err(TimeSeriesError::InvalidParameter(format!(
                    "forecast start_time is past the last window (resolves to window \
                     index {start_k}, but only {count} window(s) are stored)"
                )));
            }

            // The selection — the k in [0, count) whose window start lies in
            // [start, end) — is contiguous, because window starts increase
            // monotonically. `start` is on the grid, so `start_k` is already the
            // range's first index; all that is left is its end, the first window
            // at or past `end`. Binary search rather than a walk: `count` can be
            // a year of windows, and each step here is calendar arithmetic.
            let mut lo = start_k;
            let mut hi = count;
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                if window_start(mid)? < end {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            let w1 = lo;

            // Empty selection: report the initial timestamp at the requested start.
            if w1 <= start_k {
                return Ok((0, 0, window_start(start_k)?));
            }

            require_anchorable_slice(interval, initial, start_k, w1 - start_k, name, "window")?;
            Ok((start_k, w1, window_start(start_k)?))
        }
    }
}

/// The exact-identity `MetadataFilter` for one `KeyIdentity` — an existence
/// probe that pins the whole feature set by hash rather than matching a subset.
/// Internal: an identity is how the store files a row, not how a caller
/// addresses one.
fn identity_filter(key: &KeyIdentity) -> MetadataFilter {
    MetadataFilter {
        owner_id: Some(key.owner_id),
        owner_category: Some(key.owner_category),
        time_series_type: Some(TypeMatch::Exact(key.time_series_type)),
        name: Some(key.name.clone()),
        resolution: None,
        resolution_identity: Some(match key.resolution {
            Some(resolution) => NullablePeriodIdentity::Value(resolution),
            None => NullablePeriodIdentity::Null,
        }),
        interval: None,
        interval_identity: Some(match key.interval {
            Some(interval) => NullablePeriodIdentity::Value(interval),
            None => NullablePeriodIdentity::Null,
        }),
        features: None,
        features_hash: Some(crate::hash::features_hash(&key.features)),
        owner_type: None,
        name_glob: None,
        component_field: None,
        zoneless: None,
        // A `KeyIdentity` carries no grid: two series differing only in start or
        // length are the *same* row to the catalog, which is why an identity
        // probe must not narrow by either.
        initial_timestamp: None,
        length: None,
        ids: None,
    }
}

/// Unwrap a catalog field the row's type requires, or report the row as corrupt.
fn required<T>(value: Option<T>, label: &str, field: &str) -> Result<T> {
    value.ok_or_else(|| TimeSeriesError::IntegrityError(format!("{label} missing {field}")))
}

/// Validate that the leading shape dims of `arr` match `expected_prefix`,
/// returning an `IntegrityError` if not. Trailing element dims are allowed.
fn validate_forecast_shape(shape: &[usize], expected_prefix: &[usize], label: &str) -> Result<()> {
    if shape.len() < expected_prefix.len() {
        return Err(TimeSeriesError::IntegrityError(format!(
            "{label}: stored shape {shape:?} has fewer dims than expected prefix \
             {expected_prefix:?}"
        )));
    }
    for (i, (&got, &exp)) in shape.iter().zip(expected_prefix.iter()).enumerate() {
        if got != exp {
            return Err(TimeSeriesError::IntegrityError(format!(
                "{label}: stored shape {shape:?} mismatch at dim {i}: expected {exp}, got {got}"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod slice_axis_tests {
    use super::*;

    fn f64_arr(shape: Vec<usize>, vals: &[f64]) -> TypedArray {
        TypedArray::from_f64(shape, vals)
    }

    #[test]
    fn axis0() {
        // Shape [4]: axis 0 = leading axis, equivalent to leading-axis slicing.
        // vals = [10, 20, 30, 40] (f64).
        let arr = f64_arr(vec![4], &[10.0, 20.0, 30.0, 40.0]);
        let sliced = slice_axis(&arr, 0, 1..3).unwrap();
        assert_eq!(sliced.shape, vec![2]);
        assert_eq!(sliced.to_f64_vec().unwrap(), vec![20.0, 30.0]);
    }

    #[test]
    fn axis1_of_3d() {
        // Simulate Deterministic shape [H=2, C=4, E=1]: [2, 4, 1].
        // vals[s][w][e] = s*100 + w*10 + e
        let vals: Vec<f64> = (0..2_usize)
            .flat_map(|s| {
                (0..4_usize)
                    .flat_map(move |w| (0..1_usize).map(move |e| (s * 100 + w * 10 + e) as f64))
            })
            .collect();
        let arr = f64_arr(vec![2, 4, 1], &vals);

        // Select windows w=1..3 along axis 1.
        let sliced = slice_axis(&arr, 1, 1..3).unwrap();
        assert_eq!(sliced.shape, vec![2, 2, 1]);

        // Expected: s=0, w=1: [10.0], s=0, w=2: [20.0], s=1, w=1: [110.0], s=1, w=2: [120.0]
        let expected = vec![10.0, 20.0, 110.0, 120.0];
        assert_eq!(sliced.to_f64_vec().unwrap(), expected);
    }

    #[test]
    fn axis2_of_4d() {
        // Simulate Probabilistic/Scenarios shape [P=2, H=2, C=3]: [2, 2, 3].
        // vals[p][s][w] = p*1000 + s*100 + w*10
        let vals: Vec<f64> = (0..2_usize)
            .flat_map(|p| {
                (0..2_usize).flat_map(move |s| {
                    (0..3_usize).map(move |w| (p * 1000 + s * 100 + w * 10) as f64)
                })
            })
            .collect();
        let arr = f64_arr(vec![2, 2, 3], &vals);

        // Select windows w=0..2 (first two) along axis 2.
        let sliced = slice_axis(&arr, 2, 0..2).unwrap();
        assert_eq!(sliced.shape, vec![2, 2, 2]);

        // p=0, s=0: [0, 10]; p=0, s=1: [100, 110]; p=1, s=0: [1000, 1010]; p=1, s=1: [1100, 1110]
        let expected = vec![0.0, 10.0, 100.0, 110.0, 1000.0, 1010.0, 1100.0, 1110.0];
        assert_eq!(sliced.to_f64_vec().unwrap(), expected);
    }

    #[test]
    fn full_range_is_identity() {
        // Slicing the full range should return identical bytes.
        let vals: Vec<f64> = (0..12).map(|i| i as f64).collect();
        let arr = f64_arr(vec![3, 4], &vals);
        let sliced = slice_axis(&arr, 1, 0..4).unwrap();
        assert_eq!(sliced.shape, arr.shape);
        assert_eq!(sliced.bytes, arr.bytes);
    }

    #[test]
    fn empty_range() {
        let arr = f64_arr(vec![2, 4], &[0.0; 8]);
        let sliced = slice_axis(&arr, 1, 2..2).unwrap();
        assert_eq!(sliced.shape, vec![2, 0]);
        assert!(sliced.bytes.is_empty());
    }
}

#[cfg(test)]
mod resolve_windows_tests {
    use super::*;
    use chrono::{DateTime, Duration, TimeZone, Utc};

    // A forecast grid of 4 windows spaced 12h apart at hours 0, 12, 24, 36.
    fn t(h: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap() + Duration::hours(h)
    }

    fn rw(start_h: i64, end_h: i64) -> Result<(usize, usize, DateTime<Utc>)> {
        let interval = Period::Fixed(Duration::hours(12));
        let res = Period::Fixed(Duration::hours(1));
        let horizon = Period::Fixed(Duration::hours(6));
        resolve_windows(
            t(0),
            res,
            horizon,
            interval,
            4,
            Some((t(start_h), t(end_h))),
            "fc",
        )
    }

    #[test]
    fn full_and_partial_selection() {
        let interval = Period::Fixed(Duration::hours(12));
        let res = Period::Fixed(Duration::hours(1));
        let horizon = Period::Fixed(Duration::hours(6));
        // `None` selects every window.
        assert_eq!(
            resolve_windows(t(0), res, horizon, interval, 4, None, "fc").unwrap(),
            (0, 4, t(0))
        );
        // Middle range [12h, 36h) -> windows 1 and 2.
        assert_eq!(rw(12, 36).unwrap(), (1, 3, t(12)));
        // The exact last window (index 3) is in range.
        assert_eq!(rw(36, 48).unwrap(), (3, 4, t(36)));
    }

    #[test]
    fn zero_width_in_range_is_empty() {
        // An in-range start with `end == start` legitimately selects nothing.
        assert_eq!(rw(12, 12).unwrap(), (0, 0, t(12)));
    }

    #[test]
    fn start_past_last_window_errors() {
        // Hour 48 resolves to window index 4, but only 4 windows (0..=3) exist.
        assert!(matches!(
            rw(48, 60),
            Err(TimeSeriesError::InvalidParameter(_))
        ));
    }

    /// The reference walk over every window: the binary search has to agree
    /// with it everywhere, since the range it picks is what a caller's
    /// `time_range` read returns.
    fn linear_scan(
        window_start: impl Fn(usize) -> DateTime<Utc>,
        count: usize,
        range: (DateTime<Utc>, DateTime<Utc>),
    ) -> (usize, usize) {
        let (start, end) = range;
        let mut w0 = count;
        let mut w1 = 0usize;
        for k in 0..count {
            let ws = window_start(k);
            if ws >= start && ws < end {
                if w0 == count {
                    w0 = k;
                }
                w1 = k + 1;
            }
        }
        if w0 == count { (0, 0) } else { (w0, w1) }
    }

    #[test]
    fn fixed_interval_search_matches_the_linear_scan() {
        let res = Period::Fixed(Duration::hours(1));
        let horizon = Period::Fixed(Duration::hours(6));
        let interval = Period::Fixed(Duration::hours(12));
        let count = 7usize;
        let at = |k: usize| t(k as i64 * 12);

        for start_k in 0..count {
            let start = at(start_k);
            // Every end from the start itself to well past the last window,
            // hourly — so both on-boundary and interior ends are covered.
            for end_h in 0..=96 {
                let end = start + Duration::hours(end_h);
                let range = Some((start, end));
                let (w0, w1, first) =
                    resolve_windows(t(0), res, horizon, interval, count, range, "fc").unwrap();
                assert_eq!(
                    (w0, w1),
                    linear_scan(at, count, (start, end)),
                    "start={start_k} end=+{end_h}h"
                );
                // Aligned start, so the reported first timestamp is the start
                // itself whether or not the selection came back empty.
                assert_eq!(first, start, "start={start_k} end=+{end_h}h");
            }
        }
    }

    #[test]
    fn monthly_interval_search_matches_the_linear_scan() {
        // Calendar months are the case plain arithmetic cannot shortcut.
        let initial = Utc.with_ymd_and_hms(2024, 1, 15, 0, 0, 0).unwrap();
        let res = Period::Fixed(Duration::hours(1));
        let horizon = Period::Fixed(Duration::days(1));
        let interval = Period::Months(1);
        let count = 12usize;
        let at = |k: usize| interval.add_to(initial, k as i64).unwrap();

        for start_k in 0..count {
            let start = at(start_k);
            for end_k in start_k..=count + 1 {
                for offset in [Duration::zero(), Duration::days(1), Duration::hours(-1)] {
                    let end = at(end_k) + offset;
                    if end < start {
                        continue;
                    }
                    let range = Some((start, end));
                    let (w0, w1, first) =
                        resolve_windows(initial, res, horizon, interval, count, range, "fc")
                            .unwrap();
                    assert_eq!(
                        (w0, w1),
                        linear_scan(at, count, (start, end)),
                        "start={start_k} end={end_k}{offset:?}"
                    );
                    assert_eq!(first, start, "start={start_k} end={end_k}{offset:?}");
                }
            }
        }
    }

    #[test]
    fn misaligned_or_reversed_errors() {
        // 1h off the 12h window grid.
        assert!(matches!(
            rw(1, 24),
            Err(TimeSeriesError::InvalidParameter(_))
        ));
        // end < start.
        assert!(matches!(
            rw(24, 12),
            Err(TimeSeriesError::InvalidParameter(_))
        ));
    }
}

#[cfg(test)]
mod read_window_context_tests {
    use super::*;
    use chrono::{Duration, TimeZone, Utc};

    #[test]
    fn window_errors_keep_row_context_and_unrelated_errors_unchanged() {
        let mut store = Store::create(None, true).unwrap();
        let initial = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        let id = store
            .add(AddRequest::new(
                4,
                "Generator",
                OwnerCategory::Component,
                TimeSeriesData::SingleTimeSeries(SingleTimeSeries::new(
                    initial,
                    Duration::hours(1),
                    TypedArray::from_f64(vec![2], &[1.0, 2.0]),
                    "short",
                )),
            ))
            .unwrap();
        let mut metadata = store.get_metadata_by_id(id).unwrap().unwrap();
        metadata.resolution = None;

        let error = ReadWindow::full()
            .with_len(1)
            .resolve(&metadata)
            .unwrap_err();
        assert!(matches!(
            &error,
            TimeSeriesError::IntegrityError(message)
                if message.contains("association")
                    && message.contains("short")
                    && message.contains("owner 4")
        ));

        metadata.id = None;
        let error = ReadWindow::full()
            .with_len(1)
            .resolve(&metadata)
            .unwrap_err();
        assert!(matches!(
            error,
            TimeSeriesError::IntegrityError(message)
                if message.contains("association with unknown id")
                    && message.contains("short")
        ));
        assert!(matches!(
            contextualize_read_window_error(TimeSeriesError::NotFound, &metadata),
            TimeSeriesError::NotFound
        ));
    }
}

#[cfg(test)]
mod pending_format_upgrade_tests {
    //! Closing the loop the `InMemory` open deliberately leaves open.
    //!
    //! A writable open at an upgradable stamp owes a re-stamp.
    //! `open_with_catalog` discharges it immediately for `CatalogMode::Attached`
    //! — but not for `InMemory`, where the migration happened to a *copy* of the
    //! catalog and the file on disk is still stale until it is persisted.
    //! Something has to discharge it once that catalog does land, or the array
    //! file keeps its old stamp for the life of the store and eventually falls
    //! off the bottom of the upgrade window.
    //!
    //! None of this is reachable through the shipped constants, which is why
    //! every test here scopes a wider window.

    use super::*;
    use crate::version::test_bounds;

    const OLD: &str = "1.3.0";
    const MIN: &str = "1.2.0";
    const CUR: &str = "1.5.0";

    fn stamp_of(path: &Path) -> String {
        let file = hdf5_metno::File::open(path).expect("open h5");
        file.attr("data_format_version")
            .and_then(|a| a.read_scalar::<hdf5_metno::types::VarLenUnicode>())
            .map(|v| v.to_string())
            .expect("stamp")
    }

    /// A store whose array file is stamped `OLD` and whose catalog is at the
    /// current revision, built under the real constants and then backdated.
    fn backdated_store(dir: &Path) -> PathBuf {
        let path = dir.join("s.h5");
        {
            let mut store = Store::create(Some(&path), false).expect("create");
            store.flush().expect("flush");
        }
        let file = hdf5_metno::File::open_rw(&path).expect("open rw");
        let attr = file.attr("data_format_version").expect("attr");
        attr.write_scalar(&OLD.parse::<hdf5_metno::types::VarLenUnicode>().unwrap())
            .expect("backdate");
        drop(file);
        path
    }

    /// `persist_catalog` is the moment an `InMemory` store's migrated catalog
    /// becomes the one on disk, so it is the moment the deferred re-stamp is
    /// finally owed to nobody but this call.
    #[test]
    fn persist_catalog_discharges_the_deferred_restamp() {
        let dir = tempfile::tempdir().unwrap();
        let path = backdated_store(dir.path());
        assert_eq!(stamp_of(&path), OLD);

        test_bounds::with(MIN, CUR, || {
            let mut store =
                Store::open_with_catalog(&path, false, CatalogMode::InMemory).expect("open");
            // Deliberately still owed: the catalog on disk has not moved yet.
            assert!(store.backend.pending_format_upgrade());
            assert_eq!(stamp_of(&path), OLD, "the open must not re-stamp");

            store.persist_catalog().expect("persist catalog");
            assert!(!store.backend.pending_format_upgrade());
        });
        assert_eq!(
            stamp_of(&path),
            CUR,
            "the catalog landed, so the stamp moves"
        );
    }

    /// `persist_to` writes a *migrated* catalog beside the arrays it publishes,
    /// so the array file it writes has to carry the current stamp too.
    /// Otherwise the destination is a fresh artifact born already stale, and
    /// nothing there would ever fix it.
    #[test]
    fn persist_to_stamps_the_copy_it_publishes() {
        let dir = tempfile::tempdir().unwrap();
        let path = backdated_store(dir.path());
        let dest = dir.path().join("dest.h5");

        test_bounds::with(MIN, CUR, || {
            let mut store =
                Store::open_with_catalog(&path, false, CatalogMode::InMemory).expect("open");
            assert!(store.backend.pending_format_upgrade());
            store.persist_to(&dest).expect("persist to");
        });

        assert_eq!(
            stamp_of(&dest),
            CUR,
            "the published copy carries the new stamp"
        );
        // The source is untouched: its own catalog on disk never migrated, so
        // it still legitimately owes the re-stamp.
        assert_eq!(stamp_of(&path), OLD);
    }

    /// The `Attached` path already discharges at open, so persisting must not
    /// depend on it and must stay a no-op here.
    #[test]
    fn an_attached_open_has_nothing_left_to_discharge() {
        let dir = tempfile::tempdir().unwrap();
        let path = backdated_store(dir.path());

        test_bounds::with(MIN, CUR, || {
            let mut store =
                Store::open_with_catalog(&path, false, CatalogMode::Attached).expect("open");
            assert!(!store.backend.pending_format_upgrade());
            store.persist_catalog().expect("persist catalog");
        });
        assert_eq!(stamp_of(&path), CUR);
    }
}

#[cfg(test)]
mod forced_rollback_tests {
    //! A transaction SQLite ends on its own — a statement failing with
    //! `SQLITE_FULL` or an I/O error can roll the whole thing back, savepoints
    //! included — leaves the store's marks standing on a connection back in
    //! autocommit. The store has to notice, refuse to write until the caller
    //! discards the dead transaction, and come out usable. A bare `ROLLBACK`
    //! on the connection stands in for the disk filling up: it takes the
    //! transaction down the same way.

    use super::*;
    use chrono::{Duration, TimeZone, Utc};

    fn add(store: &mut Store, owner: i64, base: f64) -> Result<TimeSeriesId> {
        let vals: Vec<f64> = (0..8).map(|i| base + i as f64).collect();
        store.add_time_series(
            owner,
            "Generator",
            OwnerCategory::Component,
            TimeSeriesData::SingleTimeSeries(SingleTimeSeries::new(
                Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
                Duration::hours(1),
                TypedArray::from_f64(vec![8], &vals),
                "load",
            )),
            Features::new(),
        )
    }

    fn refused<T>(result: Result<T>) -> bool {
        matches!(result, Err(TimeSeriesError::InvalidParameter(_)))
    }

    fn count(store: &Store) -> usize {
        store.list_metadata(ListFilter::new()).unwrap().len()
    }

    #[test]
    fn a_transaction_sqlite_rolled_back_is_refused_until_rolled_back() {
        let mut store = Store::create(None, true).unwrap();
        store.begin_transaction().unwrap();
        add(&mut store, 1, 0.0).unwrap();
        store.begin_transaction().unwrap();
        add(&mut store, 2, 100.0).unwrap();
        assert!(!store.write_buffer.is_empty(), "the adds are buffered");

        store.metadata.execute_txn_stmt("ROLLBACK;").unwrap();
        assert!(store.in_transaction(), "the marks still stand");
        assert_eq!(count(&store), 0, "the catalog has already unwound");

        // Every write is refused, and so is nesting or committing: any of them
        // would land in an implicit transaction of its own and commit behind
        // the caller's back.
        assert!(refused(add(&mut store, 3, 200.0)));
        assert!(refused(store.set_store_attribute("k", "v")));
        assert!(refused(store.begin_transaction()));
        assert!(refused(store.commit_transaction()));
        assert!(store.in_transaction(), "commit does not clear it");
        assert!(
            !store.write_buffer.is_empty(),
            "nor does it drop the buffer"
        );

        // Rollback discards every level at once and drops what was buffered.
        store.rollback_transaction().unwrap();
        assert!(!store.in_transaction());
        assert!(store.write_buffer.is_empty());
        assert!(
            refused(store.rollback_transaction()),
            "nothing is left open"
        );

        // And the store is a store again.
        add(&mut store, 3, 200.0).unwrap();
        assert_eq!(count(&store), 1);
        store.begin_transaction().unwrap();
        add(&mut store, 4, 300.0).unwrap();
        store.commit_transaction().unwrap();
        assert_eq!(count(&store), 2);
    }
}

#[cfg(test)]
mod windowed_read_tests {
    //! A forecast read fetches only the windows it was asked for.
    //!
    //! The stored array is the underlying `SingleTimeSeries` column, and the
    //! packed datasets holding those are chunked timestamp-major: a whole-column
    //! read inflates one chunk per timestep. Reading one 24-step window out of
    //! an 8760-step column therefore has to fetch 24 rows, not 8760 -- a cost
    //! that is invisible while the dataset fits the chunk cache and a cliff once
    //! it does not.
    //!
    //! A dense forecast (`Deterministic`, `Probabilistic`, `Scenarios`) has the
    //! same shape of waste without the cliff: its array is standalone rather
    //! than a column in a shared pool, and already chunked in bounded blocks
    //! along its count axis, so one window is a hyperslab the layout is built
    //! for -- but reading the whole array to slice it in memory still costs the
    //! entire forecast.
    //!
    //! `StorageBackend` is crate-private, so the checks live here rather than in
    //! `tests/forecasts.rs`: a delegating backend that tallies whole-array
    //! fetches against windowed ones, and the assertion that a windowed read
    //! makes none of the former.
    //!
    //! Note that `read_window_block_into` only *saves* anything on the HDF5
    //! backend, which overrides it with a hyperslab read; the trait default
    //! (what `MemoryBackend` uses) fetches the array and slices it. These tests
    //! therefore pin the call the read path makes, not the bytes the file moves
    //! -- the hyperslab itself is covered in `storage::hdf5`.

    use super::*;
    use crate::types::time_series::SingleTimeSeries;
    use chrono::{DateTime, Duration, TimeZone, Utc};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Counts {
        full_reads: AtomicUsize,
        slice_reads: AtomicUsize,
        slice_rows: AtomicUsize,
        block_reads: AtomicUsize,
        block_windows: AtomicUsize,
        block_axis: AtomicUsize,
        range_reads: AtomicUsize,
    }

    /// A `MemoryBackend` that tallies whole-array fetches and slice fetches.
    struct CountingBackend {
        inner: MemoryBackend,
        counts: Arc<Counts>,
    }

    impl StorageBackend for CountingBackend {
        fn put_array(
            &mut self,
            hash: &[u8; 32],
            data: &TypedArray,
            group: PackGroup,
            layout: ArrayLayout,
        ) -> Result<bool> {
            self.inner.put_array(hash, data, group, layout)
        }

        fn get_array(&self, hash: &[u8; 32], dtype: Dtype) -> Result<TypedArray> {
            self.counts.full_reads.fetch_add(1, Ordering::Relaxed);
            self.inner.get_array(hash, dtype)
        }

        fn get_slice(
            &self,
            hash: &[u8; 32],
            dtype: Dtype,
            range: Range<usize>,
        ) -> Result<TypedArray> {
            self.counts.slice_reads.fetch_add(1, Ordering::Relaxed);
            self.counts
                .slice_rows
                .fetch_add(range.len(), Ordering::Relaxed);
            self.inner.get_slice(hash, dtype, range)
        }

        fn read_window_block_into(
            &self,
            hash: &[u8; 32],
            dtype: Dtype,
            count_axis: usize,
            window_start: usize,
            len: usize,
            out: &mut Vec<u8>,
        ) -> Result<()> {
            self.counts.block_reads.fetch_add(1, Ordering::Relaxed);
            self.counts.block_windows.fetch_add(len, Ordering::Relaxed);
            self.counts.block_axis.store(count_axis, Ordering::Relaxed);
            // `MemoryBackend` takes the trait default, which fetches through
            // *its own* `get_array` -- so the whole-array tally stays honest.
            self.inner
                .read_window_block_into(hash, dtype, count_axis, window_start, len, out)
        }

        fn read_ranges_into(
            &self,
            hashes: &[[u8; 32]],
            dtypes: &[Dtype],
            ranges: &[Range<usize>],
            out: &mut Vec<u8>,
        ) -> Result<()> {
            self.counts.range_reads.fetch_add(1, Ordering::Relaxed);
            self.inner.read_ranges_into(hashes, dtypes, ranges, out)
        }

        fn array_shape(&self, hash: &[u8; 32]) -> Result<Vec<usize>> {
            self.inner.array_shape(hash)
        }

        fn remove_array(&mut self, hash: &[u8; 32]) -> Result<()> {
            self.inner.remove_array(hash)
        }

        fn contains(&self, hash: &[u8; 32]) -> Result<bool> {
            self.inner.contains(hash)
        }

        fn put_timestamps(
            &mut self,
            hash: &[u8; 32],
            timestamps: &[DateTime<Utc>],
        ) -> Result<bool> {
            self.inner.put_timestamps(hash, timestamps)
        }

        fn get_timestamps(&self, hash: &[u8; 32]) -> Result<Vec<DateTime<Utc>>> {
            self.inner.get_timestamps(hash)
        }

        fn remove_timestamps(&mut self, hash: &[u8; 32]) -> Result<()> {
            self.inner.remove_timestamps(hash)
        }

        fn timestamp_hashes(&self) -> Result<Vec<[u8; 32]>> {
            self.inner.timestamp_hashes()
        }

        fn flush(&mut self) -> Result<()> {
            self.inner.flush()
        }
    }

    /// An in-memory store over a counting backend.
    fn counting_store() -> (Store, Arc<Counts>) {
        let counts = Arc::new(Counts::default());
        let store = Store::from_parts(
            Box::new(CountingBackend {
                inner: MemoryBackend::new(),
                counts: Arc::clone(&counts),
            }),
            MetadataStore::open_in_memory().unwrap(),
            false,
            None,
            CatalogMode::InMemory,
            None,
        );
        (store, counts)
    }

    const LEN: usize = 240;
    const H: usize = 24;

    /// A store over a counting backend, holding one hourly `SingleTimeSeries`
    /// of `LEN` ramp values transformed into a DST of `H`-hour windows.
    fn dst_store() -> (Store, Arc<Counts>, DateTime<Utc>, TimeSeriesId, Vec<f64>) {
        let initial = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        let vals: Vec<f64> = (0..LEN).map(|i| i as f64).collect();
        let (mut store, counts) = counting_store();
        store
            .add_time_series(
                1,
                "Generator",
                OwnerCategory::Component,
                TimeSeriesData::SingleTimeSeries(SingleTimeSeries::new(
                    initial,
                    Duration::hours(1),
                    TypedArray::from_f64(vec![LEN], &vals),
                    "load",
                )),
                Features::new(),
            )
            .unwrap();
        store
            .transform_single_time_series(
                Duration::hours(H as i64),
                Duration::hours(H as i64),
                None,
                None,
                Default::default(),
            )
            .unwrap();
        let id = store
            .list_metadata(
                ListFilter::new().time_series_type(TimeSeriesType::DeterministicSingleTimeSeries),
            )
            .unwrap()[0]
            .id
            .unwrap();
        (store, counts, initial, id, vals)
    }

    /// The tallies so far, reset to zero.
    fn take(counts: &Counts) -> (usize, usize, usize) {
        (
            counts.full_reads.swap(0, Ordering::Relaxed),
            counts.slice_reads.swap(0, Ordering::Relaxed),
            counts.slice_rows.swap(0, Ordering::Relaxed),
        )
    }

    /// The window-block tallies so far, reset to zero: reads, windows, and the
    /// count axis the last one addressed.
    fn take_blocks(counts: &Counts) -> (usize, usize, usize) {
        (
            counts.block_reads.swap(0, Ordering::Relaxed),
            counts.block_windows.swap(0, Ordering::Relaxed),
            counts.block_axis.swap(0, Ordering::Relaxed),
        )
    }

    #[test]
    fn single_window_reads_only_its_own_rows() {
        let (store, counts, initial, id, vals) = dst_store();
        // Window 5 of an hourly 240-step source with a 24 h horizon and
        // interval: source rows 120..144.
        let start = initial + Duration::hours(24 * 5);
        let _ = take(&counts);
        let data = store
            .read_by_id(id, ReadWindow::from(start).with_count(1))
            .unwrap();
        let (full_reads, slice_reads, slice_rows) = take(&counts);

        assert_eq!(
            full_reads, 0,
            "a windowed DST read must not fetch the whole column"
        );
        assert_eq!(slice_reads, 1);
        assert_eq!(slice_rows, H, "one 24-step window, not the 240-step column");

        let TimeSeriesData::Deterministic(det) = data else {
            panic!("a DST reads back as a Deterministic");
        };
        assert_eq!(det.count, 1);
        assert_eq!(det.initial_timestamp, start);
        assert_eq!(det.data.to_f64_vec().unwrap(), vals[120..144].to_vec());
    }

    /// A forecast reader reads every derived slot in one `read_ranges_into`
    /// per `forecast_read`, not one slice per slot (#113), and the dense slots
    /// beside them still go through their own block read.
    #[test]
    fn forecast_reader_batches_derived_slots() {
        let initial = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        let (mut store, counts) = counting_store();
        let n = 5usize;
        let series: Vec<Vec<f64>> = (0..n)
            .map(|s| (0..LEN).map(|i| (s * 1000 + i) as f64).collect())
            .collect();
        for (s, vals) in series.iter().enumerate() {
            store
                .add_time_series(
                    s as i64 + 1,
                    "Generator",
                    OwnerCategory::Component,
                    TimeSeriesData::SingleTimeSeries(SingleTimeSeries::new(
                        initial,
                        Duration::hours(1),
                        TypedArray::from_f64(vec![LEN], vals),
                        "load",
                    )),
                    Features::new(),
                )
                .unwrap();
        }
        store
            .transform_single_time_series(
                Duration::hours(H as i64),
                Duration::hours(H as i64),
                None,
                None,
                Default::default(),
            )
            .unwrap();
        // One dense Deterministic on the same window timeline: `[H, count]`.
        let count = LEN / H;
        let dense: Vec<f64> = (0..H * count).map(|i| -(i as f64)).collect();
        store
            .add_time_series(
                100,
                "Generator",
                OwnerCategory::Component,
                TimeSeriesData::Deterministic(
                    Deterministic::new(
                        initial,
                        Duration::hours(1),
                        Duration::hours(H as i64),
                        Duration::hours(H as i64),
                        count,
                        TypedArray::from_f64(vec![H, count], &dense),
                        "load",
                    )
                    .unwrap(),
                ),
                Features::new(),
            )
            .unwrap();

        let mut reader = store
            .build_forecast_reader(
                ListFilter::new()
                    .time_series_type(TimeSeriesType::Deterministic)
                    .resolution(Duration::hours(1)),
            )
            .unwrap();
        assert_eq!(reader.entries().len(), n + 1);

        for w in [2usize, 3, 0] {
            let _ = take(&counts);
            let _ = take_blocks(&counts);
            counts.range_reads.store(0, Ordering::Relaxed);
            store
                .forecast_read(&mut reader, initial + Duration::hours((H * w) as i64))
                .unwrap();
            assert_eq!(
                counts.range_reads.load(Ordering::Relaxed),
                1,
                "window {w}: one batched range read for {n} derived slots"
            );
            let (full_reads, slice_reads, _) = take(&counts);
            assert_eq!((full_reads, slice_reads), (0, 0), "window {w}");
            // The dense slot's block holds every window, so only the first
            // read of the sweep fetches it.
            let (block_reads, _, _) = take_blocks(&counts);
            assert_eq!(block_reads, usize::from(w == 2), "window {w}");
            for entry in reader.entries() {
                let row = store.get_metadata_by_id(entry.id()).unwrap().unwrap();
                let got = reader
                    .entry_slot(entry.slot())
                    .window_to_vec::<f64>()
                    .unwrap();
                let expected: Vec<f64> = match row.time_series_type {
                    TimeSeriesType::DeterministicSingleTimeSeries => {
                        series[row.owner_id as usize - 1][H * w..H * (w + 1)].to_vec()
                    }
                    TimeSeriesType::Deterministic => (0..H).map(|s| dense[s * count + w]).collect(),
                    other => panic!("unexpected {other:?}"),
                };
                assert_eq!(got, expected, "window {w}, owner {}", row.owner_id);
            }
        }
    }

    /// The unwindowed read still returns every window, and still reads the
    /// column exactly once.
    #[test]
    fn whole_series_read_is_unchanged() {
        let (store, counts, _, id, vals) = dst_store();
        let _ = take(&counts);
        let data = store.read_by_id(id, ReadWindow::full()).unwrap();
        let (full_reads, _, slice_rows) = take(&counts);
        assert_eq!(full_reads, 0);
        assert_eq!(slice_rows, LEN);

        let TimeSeriesData::Deterministic(det) = data else {
            panic!("a DST reads back as a Deterministic");
        };
        let windows = LEN / H;
        assert_eq!(det.count, windows);
        // `[H, count]` row-major: row s holds step s of every window.
        let got = det.data.to_f64_vec().unwrap();
        for w in 0..windows {
            for s in 0..H {
                assert_eq!(got[s * windows + w], vals[w * H + s]);
            }
        }
    }

    // ---- dense forecasts ---------------------------------------------------

    const DENSE_H: usize = 2;
    const DENSE_COUNT: usize = 10;

    /// A store holding one dense forecast, built by `make` from the array its
    /// shape names. Values are a ramp, so every element identifies its own
    /// offset.
    fn dense_store(
        shape: Vec<usize>,
        make: impl FnOnce(DateTime<Utc>, TypedArray) -> TimeSeriesData,
    ) -> (Store, Arc<Counts>, DateTime<Utc>, TimeSeriesId, Vec<f64>) {
        let initial = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        let n: usize = shape.iter().product();
        let vals: Vec<f64> = (0..n).map(|i| i as f64).collect();
        let (mut store, counts) = counting_store();
        let id = store
            .add_time_series(
                1,
                "Generator",
                OwnerCategory::Component,
                make(initial, TypedArray::from_f64(shape, &vals)),
                Features::new(),
            )
            .unwrap();
        (store, counts, initial, id, vals)
    }

    /// `Deterministic` is `[H, count, *E]`: the count axis is 1.
    #[test]
    fn a_deterministic_window_reads_only_that_window() {
        let (store, counts, initial, id, vals) =
            dense_store(vec![DENSE_H, DENSE_COUNT], |initial, arr| {
                TimeSeriesData::Deterministic(
                    Deterministic::new(
                        initial,
                        Duration::hours(1),
                        Duration::hours(DENSE_H as i64),
                        Duration::hours(1),
                        DENSE_COUNT,
                        arr,
                        "load",
                    )
                    .unwrap(),
                )
            });

        let start = initial + Duration::hours(5);
        let _ = (take(&counts), take_blocks(&counts));
        let data = store
            .read_by_id(id, ReadWindow::from(start).with_count(1))
            .unwrap();
        let (full_reads, ..) = take(&counts);
        let (block_reads, block_windows, block_axis) = take_blocks(&counts);

        assert_eq!(
            full_reads, 0,
            "a windowed Deterministic read must not fetch the whole forecast"
        );
        assert_eq!((block_reads, block_windows, block_axis), (1, 1, 1));

        let TimeSeriesData::Deterministic(det) = data else {
            panic!("expected a Deterministic");
        };
        assert_eq!(det.count, 1);
        assert_eq!(det.initial_timestamp, start);
        // Column 5 of the `[H, count]` array: elements `h * count + 5`.
        assert_eq!(
            det.data.to_f64_vec().unwrap(),
            (0..DENSE_H)
                .map(|h| vals[h * DENSE_COUNT + 5])
                .collect::<Vec<_>>()
        );
    }

    /// `Scenarios` is `[S, H, count, *E]`: the count axis is 2, and
    /// `scenario_count` is read off the stored shape rather than the array.
    #[test]
    fn a_scenarios_window_reads_only_that_window() {
        const S: usize = 3;
        let (store, counts, initial, id, vals) =
            dense_store(vec![S, DENSE_H, DENSE_COUNT], |initial, arr| {
                TimeSeriesData::Scenarios(
                    Scenarios::new(
                        initial,
                        Duration::hours(1),
                        Duration::hours(DENSE_H as i64),
                        Duration::hours(1),
                        DENSE_COUNT,
                        S,
                        arr,
                        "load",
                    )
                    .unwrap(),
                )
            });

        let start = initial + Duration::hours(5);
        let _ = (take(&counts), take_blocks(&counts));
        let data = store
            .read_by_id(id, ReadWindow::from(start).with_count(1))
            .unwrap();
        let (full_reads, ..) = take(&counts);
        let (block_reads, block_windows, block_axis) = take_blocks(&counts);

        assert_eq!(full_reads, 0);
        assert_eq!((block_reads, block_windows, block_axis), (1, 1, 2));

        let TimeSeriesData::Scenarios(scen) = data else {
            panic!("expected Scenarios");
        };
        assert_eq!((scen.count, scen.scenario_count), (1, S));
        let want: Vec<f64> = (0..S)
            .flat_map(|sc| (0..DENSE_H).map(move |h| (sc * DENSE_H + h) * DENSE_COUNT + 5))
            .map(|i| vals[i])
            .collect();
        assert_eq!(scen.data.to_f64_vec().unwrap(), want);
    }

    /// A selection covering every window is the whole array, and is read as one
    /// rather than as a hyperslab over everything.
    #[test]
    fn a_full_dense_read_still_takes_the_whole_array_in_one_go() {
        let (store, counts, _, id, vals) =
            dense_store(vec![DENSE_H, DENSE_COUNT], |initial, arr| {
                TimeSeriesData::Deterministic(
                    Deterministic::new(
                        initial,
                        Duration::hours(1),
                        Duration::hours(DENSE_H as i64),
                        Duration::hours(1),
                        DENSE_COUNT,
                        arr,
                        "load",
                    )
                    .unwrap(),
                )
            });
        let _ = (take(&counts), take_blocks(&counts));
        let data = store.read_by_id(id, ReadWindow::full()).unwrap();
        let (full_reads, ..) = take(&counts);
        let (block_reads, ..) = take_blocks(&counts);

        assert_eq!((full_reads, block_reads), (1, 0));
        let TimeSeriesData::Deterministic(det) = data else {
            panic!("expected a Deterministic");
        };
        assert_eq!(det.count, DENSE_COUNT);
        assert_eq!(det.data.to_f64_vec().unwrap(), vals);
    }
}
