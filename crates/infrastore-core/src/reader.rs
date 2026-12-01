//! Timestamp-oriented readers.
//!
//! Simulations consume the store with a `for` loop over every timestamp: at
//! each timestamp they want the value of *every* time series at that instant.
//! [`StaticReader`] serves exactly that access pattern for both static types,
//! which is why their arrays are kept in the compacted/packed on-disk format
//! (one timestamp across all columns of a packed dataset is a single hyperslab).
//!
//! # Design
//!
//! * **One timeline per reader** — with one exception, below. Every column
//!   shares one time axis: for `SingleTimeSeries` a regular grid the build
//!   filter pins by resolution, for `NonSequentialTimeSeries` one explicit
//!   timestamp vector — the same cohort that pools their arrays on disk. See
//!   [`Timeline`].
//! * **The exception: `PersistentTimeSeries` columns may hold independent
//!   breakpoint vectors.** A persistent series is a step function, so it has a
//!   value at every instant from its first breakpoint onward — which means a
//!   reader over several of them does not need them to line up. The motivating
//!   data is per-fuel monthly price curves whose breakpoints genuinely do not.
//!   Such a reader interns the distinct vectors and gives each column the id of
//!   the one it resolves against; its **public axis is the sorted union** of
//!   every vector, i.e. every instant at which *some* column changes value.
//!   [`StaticReader::index_at`] reports a position on that union axis and is
//!   **not** a storage row index — the read path resolves each column on its
//!   own vector instead. See [`Timeline::Persistent`].
//! * **Static and forecast are separate readers.** [`StaticReader`] serves the
//!   static types; [`ForecastReader`] serves dense forecasts (one type per
//!   reader, with `Deterministic` abstract over `DeterministicSingleTimeSeries`).
//! * **Columnar batches.** Results are grouped by `(dtype, element_shape)` — the
//!   same partition the packed datasets already use — so each group is a dense
//!   `[num_columns, *element_shape]` typed buffer.
//! * **No presence mask** — still true, including for the persistent exception.
//!   A reader is built over series that share one timeline, validated at build
//!   (a divergent grid, or a second timestamp vector, is an error), so every
//!   column has a value at every valid timestamp. A persistent reader keeps
//!   that property for a different reason: a carried-forward value always
//!   resolves once `at`
//!   is at or after a column's first breakpoint, and an `at` before some
//!   column's first breakpoint is a hard error naming that column rather than
//!   a hole in the result.
//! * **Buffer reuse.** Each group owns its output buffer; [`Store::static_read`]
//!   overwrites it in place, so a tight read loop allocates nothing per step.
//! * **Off-timeline timestamps are a hard error** (see
//!   [`StaticReader::index_at`]).
//!
//! The reader is a *passive plan*: it holds the resolved layout + reusable
//! buffers but does not borrow the [`Store`]. Reads go through
//! [`Store::static_read`], which fills the buffers; afterwards the caller walks
//! [`StaticReader::groups`] to read the bytes. This keeps the type free of
//! self-referential borrows, which matters for the FFI handle.

use std::collections::HashMap;
use std::ops::Range;

use chrono::{DateTime, Utc};

use crate::error::{Result, TimeSeriesError};
use crate::storage::common::window_block_cols;
use crate::types::array::{Dtype, Element};
use crate::types::element_type::ElementType;
use crate::types::id::TimeSeriesId;
use crate::types::metadata::{Features, TimeSeriesMetadata};
use crate::types::period::Period;
use crate::types::time_reference::TimeReference;
use crate::types::time_series::{TimeSeriesType, compute_h};

/// A prepared reader returning the value of every matching static series at one
/// timestamp. Build with [`Store::build_static_reader`], drive with
/// [`Store::static_read`], then read results via [`Self::groups`].
#[derive(Debug)]
pub struct StaticReader {
    /// The time axis every column in the reader shares.
    timeline: Timeline,
    /// How that axis is spelled — the cohort's own reference when every column
    /// agrees, and `Utc` when they merely agree on *being* instants. See
    /// [`Self::time_reference`].
    time_reference: Option<TimeReference>,
    /// Columnar groups, in a deterministic order (by dtype code then shape).
    groups: Vec<StaticGroup>,
    /// Scratch for a [`Timeline::Persistent`] read: the storage row in force at
    /// the read instant, one entry per *interned vector*. Reused across reads
    /// so a sweep allocates nothing, matching the buffer-reuse discipline the
    /// groups already follow. Empty and untouched for the other timelines.
    per_vector: Vec<usize>,
}

/// The shared time axis of a [`StaticReader`], in the two shapes a static series
/// can have one.
///
/// Both answer the same two questions — "which index is this timestamp?" and
/// "which timestamp is this index?" — and that is all the read path needs, which
/// is why one reader type covers both. A regular grid answers them
/// arithmetically; an irregular one looks them up in the vector it was built
/// from.
#[derive(Debug, Clone)]
pub(crate) enum Timeline {
    /// `SingleTimeSeries`: `initial + k · resolution` for `k` in `[0, length)`.
    Regular {
        initial: DateTime<Utc>,
        resolution: Period,
        length: usize,
    },
    /// `NonSequentialTimeSeries`: one explicit, strictly increasing vector,
    /// shared by every column (they are one storage cohort).
    Irregular { timestamps: Vec<DateTime<Utc>> },
    /// `PersistentTimeSeries`: possibly *several* breakpoint vectors, one per
    /// column, plus their union as the reader's public axis.
    ///
    /// The one place the "one timeline per reader" rule bends, and only because
    /// a step function makes it safe to: every column has a value at every
    /// instant from its own first breakpoint onward, so columns need not agree
    /// on where their breakpoints fall for the result to be dense.
    Persistent {
        /// The distinct breakpoint vectors, interned. A column carries the
        /// index of the one it resolves against (`StaticGroup::vector_ids`), so
        /// a cohort of 50k series sharing one axis holds it once.
        vectors: Vec<Vec<DateTime<Utc>>>,
        /// Sorted, deduplicated union of every vector's breakpoints: the
        /// instants at which *some* column changes value, and therefore the
        /// only instants a sweep needs to visit. This is the reader's public
        /// axis — [`StaticReader::length`], [`StaticReader::timestamp_at`] and
        /// [`StaticReader::timestamps`] all speak in terms of it.
        union: Vec<DateTime<Utc>>,
    },
}

impl Timeline {
    fn length(&self) -> usize {
        match self {
            Timeline::Regular { length, .. } => *length,
            Timeline::Irregular { timestamps } => timestamps.len(),
            Timeline::Persistent { union, .. } => union.len(),
        }
    }

    /// Which static type this timeline belongs to — also what a row must be for
    /// [`build_groups`] to admit it.
    fn time_series_type(&self) -> TimeSeriesType {
        match self {
            Timeline::Regular { .. } => TimeSeriesType::SingleTimeSeries,
            Timeline::Irregular { .. } => TimeSeriesType::NonSequentialTimeSeries,
            Timeline::Persistent { .. } => TimeSeriesType::PersistentTimeSeries,
        }
    }
}

/// One `(dtype, element_shape)` batch. After a read, [`Self::values`] holds a
/// row-major, little-endian `[num_columns, *element_shape]` buffer whose column
/// `j` corresponds to `keys()[j]`.
#[derive(Debug)]
pub struct StaticGroup {
    element_type: ElementType,
    element_shape: Vec<usize>,
    /// Catalog id of each column, in buffer order. Returned once; stable for
    /// the reader's lifetime — read a column's row with `get_metadata_by_id`
    /// when its name or grid is wanted.
    ids: Vec<TimeSeriesId>,
    /// Content hash of each column's array, parallel to `ids`. Drives the read.
    hashes: Vec<[u8; 32]>,
    /// For a [`Timeline::Persistent`] reader, which interned breakpoint vector
    /// each column resolves against — parallel to `ids` and `hashes`. Empty
    /// for the `Regular` and `Irregular` timelines, whose columns all resolve
    /// on the one axis.
    ///
    /// Kept strictly parallel to the other two through the sort in
    /// [`build_groups`], or a column would silently be resolved on another
    /// column's breakpoints: plausible numbers, wrong ones.
    vector_ids: Vec<usize>,
    /// For a *windowed* [`Timeline::Regular`] reader, how many of a column's own
    /// steps lie before the reader's anchor — parallel to `ids` and `hashes`, so
    /// column `j` reads storage row `index + row_offsets[j]`.
    ///
    /// Empty means every column reads the reader's index unshifted, which is the
    /// case for every reader that inherits its grid from the series it matched,
    /// and for a windowed one whose columns all start at the anchor. That is not
    /// merely a space saving: an empty vector selects the uniform backend read,
    /// which fetches one index across a packed dataset in a single pass, where a
    /// shifted group has to scatter like a persistent one.
    ///
    /// Kept parallel through the same sort as `vector_ids`, and for the same
    /// reason: a column resolved at another column's offset would read plausible
    /// numbers from the wrong rows.
    row_offsets: Vec<usize>,
    /// Scratch for a persistent read: `vector_ids` mapped through the reader's
    /// per-vector row indices, giving one storage row per column. Sized once at
    /// build so a read allocates nothing. Also the scratch a windowed group
    /// shifts `row_offsets` into. Empty for a reader that needs neither.
    rows: Vec<usize>,
    /// Reused output buffer: `num_columns * element_count * dtype.size()` bytes.
    buf: Vec<u8>,
    /// Whether `buf` holds data from the most recent read.
    filled: bool,
}

impl StaticGroup {
    /// Physical dtype of the group's bytes, derived from [`Self::element_type`].
    pub fn dtype(&self) -> Dtype {
        self.element_type.physical_dtype()
    }

    /// What the group's elements mean. Columns are grouped by this *and*
    /// [`Self::element_shape`], so one group is uniform in both.
    pub fn element_type(&self) -> ElementType {
        self.element_type
    }

    /// Per-step element shape (trailing dims after the column axis); empty =
    /// scalar per series.
    pub fn element_shape(&self) -> &[usize] {
        &self.element_shape
    }

    /// Column association ids, in buffer order.
    pub fn ids(&self) -> &[TimeSeriesId] {
        &self.ids
    }

    pub fn num_columns(&self) -> usize {
        self.ids.len()
    }

    /// Raw `[num_columns, *element_shape]` bytes from the most recent read.
    /// Empty until [`Store::static_read`] has run at least once.
    pub fn values(&self) -> &[u8] {
        if self.filled { &self.buf } else { &[] }
    }

    /// Decode the most-recent read buffer as a `Vec<T>` in row-major
    /// `[num_columns, *element_shape]` order (dtype-checked; errors if `T` is not
    /// the group's dtype). A copy-based decode, so it is sound regardless of
    /// buffer alignment; use [`Self::values`] for the zero-copy byte view. Empty
    /// until [`Store::static_read`] has run at least once.
    pub fn values_to_vec<T: Element>(&self) -> Result<Vec<T>> {
        if self.dtype() != T::DTYPE {
            return Err(TimeSeriesError::InvalidParameter(format!(
                "group dtype is {}, requested {}",
                self.dtype().as_str(),
                T::DTYPE.as_str()
            )));
        }
        Ok(self
            .values()
            .chunks_exact(T::DTYPE.size())
            .map(T::from_le_bytes)
            .collect())
    }

    /// Number of elements per column (product of `element_shape`; 1 for scalar).
    fn elements_per_column(&self) -> usize {
        self.element_shape.iter().product::<usize>().max(1)
    }

    /// Drive a backend read into this group's reusable buffer. The closure
    /// receives the column hashes (in key order), the dtype they share, and the
    /// output buffer to fill; splitting the borrow across the fields lets the
    /// backend read hashes and write the buffer of the *same* group without
    /// aliasing. The dtype comes from the catalog, via the group's
    /// `element_type`, rather than being inferred by the backend.
    pub(crate) fn fill<F>(&mut self, read: F) -> Result<()>
    where
        F: FnOnce(&[[u8; 32]], Dtype, &mut Vec<u8>) -> Result<()>,
    {
        let dtype = self.element_type.physical_dtype();
        // Cleared before the read, not after: the backend clears and refills the
        // buffer per placement, so a failure part-way leaves it holding fewer
        // columns than `ids()`. A caller that ignores the error must see an
        // empty buffer, not a partial one that still claims to be a row.
        self.filled = false;
        read(&self.hashes, dtype, &mut self.buf)?;
        self.filled = true;
        Ok(())
    }

    /// [`Self::fill`] for a [`Timeline::Persistent`] reader, where each column
    /// reads a row of its own.
    ///
    /// `per_vector` is indexed by *interned vector id* — the reader resolved it
    /// once for the whole read — and this maps it through the group's
    /// `vector_ids` into one row per column, in key order, before handing the
    /// pair to the backend.
    pub(crate) fn fill_per_vector<F>(&mut self, per_vector: &[usize], read: F) -> Result<()>
    where
        F: FnOnce(&[[u8; 32]], Dtype, &[usize], &mut Vec<u8>) -> Result<()>,
    {
        // Destructured so the immutable read of `vector_ids` and the mutable
        // fill of `rows` and `buf` are disjoint field borrows, not overlapping
        // borrows of `self`.
        let Self {
            element_type,
            vector_ids,
            rows,
            hashes,
            buf,
            filled,
            ..
        } = self;
        rows.clear();
        for &v in vector_ids.iter() {
            let row = *per_vector.get(v).ok_or_else(|| {
                TimeSeriesError::IntegrityError(format!(
                    "reader column references breakpoint vector {v}, but the timeline \
                     interned only {}",
                    per_vector.len()
                ))
            })?;
            rows.push(row);
        }
        read(hashes, element_type.physical_dtype(), rows, buf)?;
        *filled = true;
        Ok(())
    }

    /// [`Self::fill`] for a windowed [`Timeline::Regular`] group, where the
    /// reader resolved one index on its own axis and each column sits at a
    /// different place in its own array.
    ///
    /// `index` is the position on the reader's window; adding the column's
    /// offset lands on its storage row. The addition cannot overflow the array:
    /// [`build_groups_inner`] refused any column whose extent does not cover
    /// `offset + length`, and `index < length`.
    pub(crate) fn fill_at_offsets<F>(&mut self, index: usize, read: F) -> Result<()>
    where
        F: FnOnce(&[[u8; 32]], Dtype, &[usize], &mut Vec<u8>) -> Result<()>,
    {
        // Destructured for the same disjoint-borrow reason as `fill_per_vector`.
        let Self {
            element_type,
            row_offsets,
            rows,
            hashes,
            buf,
            filled,
            ..
        } = self;
        rows.clear();
        rows.extend(row_offsets.iter().map(|off| index + off));
        read(hashes, element_type.physical_dtype(), rows, buf)?;
        *filled = true;
        Ok(())
    }
}

impl StaticReader {
    /// Which static type the reader holds: `SingleTimeSeries` on a regular grid,
    /// or `NonSequentialTimeSeries` on an explicit timestamp vector. This is
    /// what tells a caller whether [`Self::resolution`] can be `Some`.
    pub fn time_series_type(&self) -> TimeSeriesType {
        self.timeline.time_series_type()
    }

    /// The first timestamp on the timeline.
    pub fn initial_timestamp(&self) -> DateTime<Utc> {
        match &self.timeline {
            Timeline::Regular { initial, .. } => *initial,
            // Non-empty by construction: `build_groups` rejects an empty
            // irregular timeline, which would have no first timestamp to report.
            Timeline::Irregular { timestamps } => timestamps[0],
            // Non-empty for the same reason: `build_groups` rejects a timeline
            // of length zero, and the union is the persistent timeline's length.
            Timeline::Persistent { union, .. } => union[0],
        }
    }

    /// The grid resolution, or `None` for an irregular reader — a
    /// `NonSequentialTimeSeries` has no constant step between its timestamps,
    /// which is the whole point of the type. Walk [`Self::timestamps`] instead.
    pub fn resolution(&self) -> Option<Period> {
        match &self.timeline {
            Timeline::Regular { resolution, .. } => Some(*resolution),
            Timeline::Irregular { .. } | Timeline::Persistent { .. } => None,
        }
    }

    /// Number of timestamps on the timeline (`[0, length)`).
    pub fn length(&self) -> usize {
        self.timeline.length()
    }

    /// How the materialized timestamp axis is spelled.
    ///
    /// A reader has *one* axis, so it needs one spelling. Every column agreeing
    /// on a reference gives that reference; a cohort mixing `Utc`,
    /// `FixedOffset` and `Zone` still agrees on holding instants, so the axis is
    /// reported as [`TimeReference::Utc`] — the spelling that is true of all of
    /// them. A cohort mixing zoneless with the rest never gets this far:
    /// [`Store::build_static_reader`] refuses to build it, because there is no
    /// spelling that covers both.
    pub fn time_reference(&self) -> Option<&TimeReference> {
        self.time_reference.as_ref()
    }

    pub fn groups(&self) -> &[StaticGroup] {
        &self.groups
    }

    /// Drop every group's buffer.
    ///
    /// A read is one operation over the whole reader, so its failure has to
    /// leave the whole reader empty. `StaticGroup::fill` already clears the
    /// group it is filling, but that is per group, and it is the groups it does
    /// *not* reach that are the problem: a failure part way through would leave
    /// the groups already filled holding the **new** timestamp's values while
    /// the rest still hold the **previous** read's — so a caller that ignored
    /// the error would read two different instants side by side. Resolving the timestamp can fail before any group is
    /// touched at all, which is the same hazard with none of them updated.
    ///
    /// [`Store::static_read`] therefore calls this on the error path of
    /// [`Self::read_at`], which is the one path every failure inside a read
    /// lands on: invalidating up front handles only the second case, and leaves
    /// the first exactly as it was.
    ///
    /// Public because a binding can refuse a read before the core sees it — the
    /// Julia wrapper checks the bound's spelling against the reader's timeline,
    /// which the C ABI's bare `i64` cannot carry — and such a refusal owes the
    /// caller the same empty reader that a refusal inside [`Store::static_read`]
    /// produces.
    pub fn invalidate(&mut self) {
        for group in &mut self.groups {
            group.filled = false;
        }
    }

    /// Map a wall-clock timestamp to its 0-based index on the reader's
    /// timeline. Errors (never clamps) if `at` is not a point on it — before the
    /// start, off-grid or absent from the vector, or past the end. The
    /// simulation contract is that it only ever reads valid points.
    ///
    /// # Not a storage index on a persistent reader
    ///
    /// For a [`Timeline::Persistent`] reader this is a position on the reader's
    /// **union axis** — the merged breakpoints of every column — and is
    /// emphatically *not* the row to read from any column's array: each column
    /// sits on its own breakpoint vector and resolves its own row, which
    /// [`Store::static_read`] does per column. Use this to locate an instant on
    /// [`Self::timestamps`], never to index storage. (It also holds the last
    /// value forward rather than requiring an exact hit, since that is what a
    /// step function means; only an `at` before the very first breakpoint is an
    /// error.)
    pub fn index_at(&self, at: DateTime<Utc>) -> Result<usize> {
        match &self.timeline {
            Timeline::Regular {
                initial,
                resolution,
                length,
            } => index_on_grid(*initial, *resolution, *length, at, "grid"),
            // Strictly increasing (the store validates it on write), so the
            // vector is sorted and a binary search is exact.
            Timeline::Irregular { timestamps } => timestamps.binary_search(&at).map_err(|_| {
                TimeSeriesError::InvalidParameter(format!(
                    "timestamp {at} is not on the reader's timeline (an irregular timeline has \
                     no value between its timestamps, so only the {} stored instants are \
                     readable)",
                    timestamps.len()
                ))
            }),
            // Carried forward on the *union*, because a step function has a
            // value between its breakpoints. Only the lower end is a hard error.
            Timeline::Persistent { union, .. } => crate::timestamps::index_at(union, at)
                .ok_or_else(|| {
                    TimeSeriesError::InvalidParameter(format!(
                        "timestamp {at} is before the reader's first breakpoint ({}), where a \
                         step function is undefined",
                        union
                            .first()
                            .map(|t| t.to_string())
                            .unwrap_or_else(|| "<none>".into())
                    ))
                }),
        }
    }

    /// The wall-clock timestamp at 0-based index `index` — `initial_timestamp +
    /// index · resolution` on a regular grid (calendar-aware for a
    /// `Period::Months` one), or the vector's `index`th entry on an irregular
    /// timeline. The inverse of [`Self::index_at`]. Errors if `index >= length`
    /// or the date arithmetic overflows.
    pub fn timestamp_at(&self, index: usize) -> Result<DateTime<Utc>> {
        match &self.timeline {
            Timeline::Regular {
                initial,
                resolution,
                length,
            } => timestamp_on_grid(*initial, *resolution, *length, index, "grid"),
            Timeline::Irregular { timestamps } => timestamps.get(index).copied().ok_or_else(|| {
                TimeSeriesError::InvalidParameter(format!(
                    "index {index} is past the timeline extent ({})",
                    timestamps.len()
                ))
            }),
            Timeline::Persistent { union, .. } => union.get(index).copied().ok_or_else(|| {
                TimeSeriesError::InvalidParameter(format!(
                    "index {index} is past the timeline extent ({})",
                    union.len()
                ))
            }),
        }
    }

    /// Iterate every timestamp on the reader's timeline, `[0, length)` in order.
    /// The canonical simulation loop is:
    ///
    /// ```no_run
    /// # use infrastore_core::{Store, ListFilter};
    /// # use chrono::Duration;
    /// # fn run(store: &mut Store) -> infrastore_core::Result<()> {
    /// let mut reader = store.build_static_reader(ListFilter::new().resolution(Duration::hours(1)))?;
    /// // Collect first so the iterator's borrow of `reader` ends before the
    /// // `&mut reader` read below.
    /// let timeline: Vec<_> = reader.timestamps().collect();
    /// for t in timeline {
    ///     store.static_read(&mut reader, t)?;
    ///     // ... walk reader.groups() for the columnar bytes at `t` ...
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn timestamps(&self) -> impl Iterator<Item = DateTime<Utc>> + '_ {
        (0..self.length()).map(move |k| {
            self.timestamp_at(k)
                .expect("timestamp on the reader timeline is representable")
        })
    }

    /// Fill every group's buffer with the value of each column at `at`.
    ///
    /// The two closures are the backend seam, kept out of this module so the
    /// reader stays a passive plan that does not borrow the [`Store`]:
    /// `uniform` reads one row index across a whole batch of hashes
    /// ([`crate::storage::StorageBackend::read_index_into`]), `scattered` reads
    /// a row *per column* ([`crate::storage::StorageBackend::read_indices_into`]).
    ///
    /// Which one runs is decided by the timeline, once per read:
    ///
    /// * `Regular` / `Irregular` — one index for every column, resolved by
    ///   [`Self::index_at`], so `uniform` handles the whole reader.
    /// * `Persistent` — one index per *interned breakpoint vector*, resolved
    ///   into the reusable `per_vector` scratch and then mapped per column by
    ///   [`StaticGroup::fill_per_vector`], so `scattered` handles it.
    ///
    /// Driven by [`Store::static_read`], which supplies the two closures.
    pub(crate) fn read_at<U, S>(
        &mut self,
        at: DateTime<Utc>,
        uniform: U,
        scattered: S,
    ) -> Result<()>
    where
        U: Fn(&[[u8; 32]], Dtype, usize, &mut Vec<u8>) -> Result<()>,
        S: Fn(&[[u8; 32]], Dtype, &[usize], &mut Vec<u8>) -> Result<()>,
    {
        // Disjoint field borrows: the timeline is read while the groups and the
        // scratch are written.
        let Self {
            timeline,
            groups,
            per_vector,
            ..
        } = self;
        match timeline {
            Timeline::Regular { .. } | Timeline::Irregular { .. } => {
                let index = index_on_timeline(timeline, at)?;
                for group in groups.iter_mut() {
                    // A group whose columns all sit at the reader's own index
                    // takes the uniform read; one shifted by a window scatters,
                    // exactly as a persistent group does. `row_offsets` is empty
                    // for every non-windowed reader, so its hot path always takes
                    // the uniform branch.
                    if group.row_offsets.is_empty() {
                        group.fill(|hashes, dtype, out| uniform(hashes, dtype, index, out))?;
                    } else {
                        group.fill_at_offsets(index, |hashes, dtype, rows, out| {
                            scattered(hashes, dtype, rows, out)
                        })?;
                    }
                }
            }
            Timeline::Persistent { vectors, .. } => {
                per_vector.clear();
                for (v, breakpoints) in vectors.iter().enumerate() {
                    let row = crate::timestamps::index_at(breakpoints, at)
                        .ok_or_else(|| before_first_breakpoint(groups, v, breakpoints, at))?;
                    per_vector.push(row);
                }
                for group in groups.iter_mut() {
                    group.fill_per_vector(per_vector, |hashes, dtype, rows, out| {
                        scattered(hashes, dtype, rows, out)
                    })?;
                }
            }
        }
        Ok(())
    }
}

/// [`StaticReader::index_at`] against a borrowed timeline, so [`StaticReader::read_at`]
/// can call it while holding the groups mutably.
fn index_on_timeline(timeline: &Timeline, at: DateTime<Utc>) -> Result<usize> {
    match timeline {
        Timeline::Regular {
            initial,
            resolution,
            length,
        } => index_on_grid(*initial, *resolution, *length, at, "grid"),
        Timeline::Irregular { timestamps } => timestamps.binary_search(&at).map_err(|_| {
            TimeSeriesError::InvalidParameter(format!(
                "timestamp {at} is not on the reader's timeline (an irregular timeline has \
                 no value between its timestamps, so only the {} stored instants are \
                 readable)",
                timestamps.len()
            ))
        }),
        Timeline::Persistent { .. } => Err(TimeSeriesError::IntegrityError(
            "a persistent timeline resolves a row per column, not one for the reader".into(),
        )),
    }
}

/// A `(initial, resolution, length)` grid as it reads in an error message —
/// RFC 3339 and ISO 8601, not the `Debug` of a `TimeDelta`.
fn describe_grid((initial, resolution, length): (DateTime<Utc>, Period, usize)) -> String {
    format!(
        "({}, {}, {length})",
        initial.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        resolution.to_iso8601()
    )
}

/// A row's `initial_timestamp` as it reads in a reader error message.
fn describe_grid_start(initial: Option<DateTime<Utc>>) -> String {
    initial
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_else(|| "?".into())
}

/// The error for a persistent read at an instant before interned vector `v`'s
/// first breakpoint.
///
/// Names a *column* that sits on that vector, not just the vector's index: a
/// reader may hold tens of thousands of columns, and "some column starts later
/// than this" is not something a caller can act on. A group holds ids rather
/// than rows, so the id is what the message carries — enough to look the series
/// up with [`Store::get_metadata_by_id`]. Falls back to the vector's own
/// description if no column claims it, which cannot happen for a reader built
/// by [`Store::build_static_reader`] but is not worth panicking over.
fn before_first_breakpoint(
    groups: &[StaticGroup],
    vector: usize,
    breakpoints: &[DateTime<Utc>],
    at: DateTime<Utc>,
) -> TimeSeriesError {
    let first = breakpoints
        .first()
        .map(|t| t.to_string())
        .unwrap_or_else(|| "<none>".into());
    let named = groups.iter().find_map(|g| {
        let column = g.vector_ids.iter().position(|&v| v == vector)?;
        Some(*g.ids.get(column)?)
    });
    match named {
        Some(id) => TimeSeriesError::InvalidParameter(format!(
            "timestamp {at} is before the first breakpoint ({first}) of PersistentTimeSeries \
             association {id}, where a step function is undefined. Start the sweep at or after \
             that instant, or narrow the reader so it excludes that series."
        )),
        None => TimeSeriesError::InvalidParameter(format!(
            "timestamp {at} is before the first breakpoint ({first}) of one of the reader's \
             breakpoint vectors, where a step function is undefined"
        )),
    }
}

/// Map `at` to a 0-based index on a regular grid `initial + k·step` for
/// `k ∈ [0, len)`. Errors (never clamps) if `at` precedes `initial`, is not
/// aligned to `step`, or lands at/after `len`. Shared by [`StaticReader`]
/// (step = resolution, len = length) and [`ForecastReader`] (step = interval,
/// len = window count). `what` names the grid in error messages.
fn index_on_grid(
    initial: DateTime<Utc>,
    step: Period,
    len: usize,
    at: DateTime<Utc>,
    what: &str,
) -> Result<usize> {
    // A single-window forecast may carry a zero interval; its grid has exactly
    // one point, `initial`.
    if step.is_zero() && len == 1 {
        if at == initial {
            return Ok(0);
        }
        return Err(TimeSeriesError::InvalidParameter(format!(
            "timestamp {at} is off the single-point {what} grid at {initial}"
        )));
    }
    // `steps_between` is calendar-aware and rejects off-grid / pre-origin
    // timestamps; here we add the extent bound.
    let idx = step.steps_between(initial, at)?;
    if idx >= len {
        return Err(TimeSeriesError::InvalidParameter(format!(
            "timestamp {at} (index {idx}) is past the {what} extent ({len})"
        )));
    }
    Ok(idx)
}

/// The timestamp at 0-based `index` on a regular grid `initial + index·step`.
/// The inverse of [`index_on_grid`]: bounds-checks `index < len` and errors on
/// date-arithmetic overflow. `what` names the grid in error messages.
pub(crate) fn timestamp_on_grid(
    initial: DateTime<Utc>,
    step: Period,
    len: usize,
    index: usize,
    what: &str,
) -> Result<DateTime<Utc>> {
    if index >= len {
        return Err(TimeSeriesError::InvalidParameter(format!(
            "index {index} is past the {what} extent ({len})"
        )));
    }
    step.add_to(initial, index as i64).ok_or_else(|| {
        TimeSeriesError::InvalidParameter(format!(
            "timestamp at index {index} on the {what} grid is out of range"
        ))
    })
}

/// The master grid every `SingleTimeSeries` in `rows` shares, or an error naming
/// the first row that diverges from it.
///
/// Pure (no I/O) so it can be unit-tested without a backend. This uniformity is
/// what makes the per-read path mask-free. Its irregular counterpart is settled
/// in the catalog instead — series on one time axis are exactly the ones sharing
/// a `timestamps_hash`, so [`Store::build_static_reader`] resolves that with a
/// `DISTINCT` query rather than comparing vectors row by row.
pub(crate) fn regular_timeline(rows: &[TimeSeriesMetadata]) -> Result<Timeline> {
    let first = rows.first().ok_or_else(|| {
        TimeSeriesError::InvalidParameter(
            "build_static_reader: no SingleTimeSeries match the filter".into(),
        )
    })?;
    let grid = grid_of(first)?;
    for r in rows {
        let g = grid_of(r)?;
        if g != grid {
            return Err(TimeSeriesError::InvalidParameter(format!(
                "StaticReader requires a uniform grid; series '{}' (owner {}) has grid {} \
                 but the reader grid is {}. Either build the reader over a window (a start, \
                 plus a length if you want one) to sweep a span they share, or filter to one \
                 grid with initial_timestamp + length.",
                r.name,
                r.owner_id,
                describe_grid(g),
                describe_grid(grid)
            )));
        }
    }
    let (initial, resolution, length) = grid;
    Ok(Timeline::Regular {
        initial,
        resolution,
        length,
    })
}

/// Place each row against a caller-named window: the reader's own axis, plus
/// the offset at which every column starts reading.
///
/// The counterpart of [`regular_timeline`] for
/// [`Store::build_static_reader_over`], and pure for the same reason. Where
/// `regular_timeline` derives one grid and demands every row match it, this is
/// given the grid and asks of each row only that the anchor lie on it —
/// coverage is then checked by [`build_groups_windowed`], which is where a
/// column's extent is already in hand.
///
/// With `len` unset the extent is the largest every column can serve: the
/// minimum, over the columns, of what each has left after its own offset. That
/// is the widest span on which no column has to be dropped or masked, which is
/// the same invariant the uniform reader keeps — arrived at by shortening the
/// axis rather than by refusing the call.
pub(crate) fn window_timeline(
    rows: Vec<TimeSeriesMetadata>,
    resolution: Period,
    anchor: DateTime<Utc>,
    zoneless_bound: bool,
    len: Option<usize>,
) -> Result<(Timeline, Vec<(TimeSeriesMetadata, usize)>)> {
    if rows.is_empty() {
        return Err(TimeSeriesError::InvalidParameter(
            "build_static_reader: no SingleTimeSeries match the filter".into(),
        ));
    }
    let mut placed: Vec<(TimeSeriesMetadata, usize)> = Vec::with_capacity(rows.len());
    for r in rows {
        let what = format!("series '{}' (owner {})", r.name, r.owner_id);
        // The anchor is a query bound like any other: it has to be spelled the
        // way the series is, and the store will not coerce one into the other.
        crate::types::time_reference::TimeRange::spelled(anchor, anchor, zoneless_bound)
            .check_against(r.time_reference.as_ref(), &what)?;
        let initial = r.initial_timestamp.ok_or_else(|| {
            TimeSeriesError::IntegrityError(format!("{what} is a SingleTimeSeries with no start"))
        })?;
        // Checked, never floored -- unlike `read_by_id`, which floors a start
        // inside a step because a value covers its step. A reader hands back a
        // whole cohort at one instant, so an anchor floored per column would
        // shift columns against each other by up to a step.
        let offset = resolution.steps_between(initial, anchor).map_err(|_| {
            TimeSeriesError::InvalidParameter(format!(
                "the reader window starts at {}, which is not on the grid of {what} \
                 ({}, {}, {}). An anchor must fall at or after a series' start, on one of \
                 its own step boundaries.",
                anchor.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                describe_grid_start(r.initial_timestamp),
                resolution.to_iso8601(),
                r.length.unwrap_or(0),
            ))
        })?;
        placed.push((r, offset));
    }
    let length = match len {
        Some(n) => n,
        None => placed
            .iter()
            .map(|(r, offset)| r.length.unwrap_or(0).saturating_sub(*offset))
            .min()
            .unwrap_or(0),
    };
    if length == 0 {
        return Err(TimeSeriesError::InvalidParameter(format!(
            "the reader window at {} is empty: {}",
            anchor.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            match len {
                Some(_) => "a length of 0 reads nothing".to_string(),
                None => "at least one matched series ends there, so there is no step every \
                         column can serve"
                    .to_string(),
            }
        )));
    }
    // A calendar grid is not closed under re-anchoring, and a reader window is
    // exactly a re-anchoring: `Period::Months` clamps to month end
    // non-associatively, so a monthly grid from Jan-31 read from its own Feb-29
    // would report Feb-29, Mar-29, Apr-29 against the values of Feb-29, Mar-31,
    // Apr-30. No anchor fixes it, so the window is refused -- the same rule
    // `read_by_id` and `transform_single_time_series` are held to.
    for (r, offset) in &placed {
        let initial = r.initial_timestamp.expect("checked above");
        if !resolution.sub_grid_is_anchorable(initial, *offset, length) {
            return Err(TimeSeriesError::InvalidParameter(format!(
                "a reader window over a {} grid cannot be re-anchored at {}: series '{}' \
                 (owner {}) starts at {}, and stepping from the window's own anchor lands on \
                 different dates than stepping from that start. Read the series whole and \
                 slice the materialized timestamps.",
                resolution.to_iso8601(),
                anchor.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                r.name,
                r.owner_id,
                initial.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            )));
        }
    }
    Ok((
        Timeline::Regular {
            initial: anchor,
            resolution,
            length,
        },
        placed,
    ))
}

/// The one spelling a reader's shared timestamp axis can carry.
///
/// Refuses a cohort spanning both coherence groups — there is no spelling that
/// is true of a wall clock and an instant at once — and reports the disagreeing
/// members, which is why this runs at build time rather than at read time,
/// where the only thing left to say is that the bound is wrong. Within the
/// zoned group a disagreement is not an error: all three spellings name
/// instants, so the axis falls back to the one that is true of all of them.
///
/// Takes borrowed rows, in one pass. The forecast reader holds its rows beside
/// their read plans rather than in a slice, and collecting them into a
/// `Vec<TimeSeriesMetadata>` to call this would deep-copy every name, feature
/// map and element shape in the selection — on the path documented as the one
/// you build once and sweep many times.
///
/// `what` names the reader being built, because both readers share this, and
/// an error naming the other one would point a mixed forecast cohort at an API
/// the caller never invoked.
fn cohort_time_reference<'a>(
    what: &str,
    rows: impl IntoIterator<Item = &'a TimeSeriesMetadata>,
) -> Result<Option<TimeReference>> {
    let mut zoneless: Option<&TimeSeriesMetadata> = None;
    let mut zoned: Option<&TimeSeriesMetadata> = None;
    let mut first: Option<&Option<TimeReference>> = None;
    let mut uniform = true;
    for r in rows {
        let slot = if matches!(r.time_reference, Some(TimeReference::Zoneless)) {
            &mut zoneless
        } else {
            &mut zoned
        };
        slot.get_or_insert(r);
        match first {
            None => first = Some(&r.time_reference),
            Some(f) => uniform &= *f == r.time_reference,
        }
    }
    if let (Some(a), Some(b)) = (zoneless, zoned) {
        return Err(TimeSeriesError::InvalidParameter(format!(
            "{what} requires one spelling for its timestamp axis, and the matched \
             series disagree: '{}' (owner {}) is zoneless while '{}' (owner {}) records \
             instants. Narrow the filter with ListFilter::zoneless.",
            a.name, a.owner_id, b.name, b.owner_id
        )));
    }
    let first = first.cloned().flatten();
    if uniform {
        return Ok(first);
    }
    Ok(Some(TimeReference::Utc))
}

/// Resolve metadata rows lying on `timeline` into a reader's
/// `(dtype, element_shape)` groups.
///
/// Pure (no I/O). Validates that every row is of the timeline's type and spans
/// its full extent — a column shorter than the timeline would read out of
/// bounds part-way through a sweep.
pub(crate) fn build_groups(
    timeline: Timeline,
    rows: Vec<TimeSeriesMetadata>,
) -> Result<StaticReader> {
    // Every column resolves on the reader's single axis, so the companion is a
    // constant nobody reads. `build_groups_inner` leaves both per-column
    // vectors empty for this role.
    build_groups_inner(
        timeline,
        rows.into_iter().map(|r| (r, 0)).collect(),
        ColumnRole::Shared,
    )
}

/// [`build_groups`] for a [`Timeline::Persistent`] reader, where each row
/// carries the id of the interned breakpoint vector it resolves against.
pub(crate) fn build_groups_persistent(
    timeline: Timeline,
    rows: Vec<(TimeSeriesMetadata, usize)>,
) -> Result<StaticReader> {
    build_groups_inner(timeline, rows, ColumnRole::Vector)
}

/// [`build_groups`] for a *windowed* [`Timeline::Regular`] reader, where each
/// row carries the offset of the reader's anchor within its own array.
///
/// The rows need not share a grid — that is the whole point of a window — so
/// this checks *coverage* instead of equality: a column must have a row for
/// every step of the reader's axis, counting from its own offset.
/// [`Store::build_static_reader_over`] computed those offsets against each row's
/// grid, so a column is here at all only because the anchor lies on it.
pub(crate) fn build_groups_windowed(
    timeline: Timeline,
    rows: Vec<(TimeSeriesMetadata, usize)>,
) -> Result<StaticReader> {
    build_groups_inner(timeline, rows, ColumnRole::Offset)
}

/// What the `usize` beside each row in [`build_groups_inner`] means, and
/// therefore how a column finds its storage row at read time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColumnRole {
    /// Nothing: every column reads the reader's own index. The companion is
    /// ignored.
    Shared,
    /// The interned breakpoint vector this column resolves against
    /// ([`Timeline::Persistent`]).
    Vector,
    /// How many of this column's own steps precede the reader's anchor; its
    /// storage row is `index + offset` (a windowed [`Timeline::Regular`]).
    Offset,
}

fn build_groups_inner(
    timeline: Timeline,
    mut rows: Vec<(TimeSeriesMetadata, usize)>,
    role: ColumnRole,
) -> Result<StaticReader> {
    let persistent = matches!(timeline, Timeline::Persistent { .. });
    if rows.is_empty() {
        return Err(TimeSeriesError::InvalidParameter(format!(
            "build_static_reader: no {} match the filter",
            timeline.time_series_type().as_str()
        )));
    }
    if timeline.length() == 0 {
        return Err(TimeSeriesError::InvalidParameter(
            "build_static_reader: the matched series have no timestamps to read".into(),
        ));
    }
    for (r, companion) in &rows {
        if r.time_series_type != timeline.time_series_type() {
            return Err(TimeSeriesError::InvalidParameter(format!(
                "StaticReader for {} cannot hold {} '{}'",
                timeline.time_series_type().as_str(),
                r.time_series_type.as_str(),
                r.name
            )));
        }
        // A column has to span its whole axis, or a sweep reads out of bounds
        // part-way through. A windowed reader is the one case where that is
        // *coverage* rather than equality -- see below -- so it is checked
        // apart from the two that demand the whole extent.
        if role == ColumnRole::Offset {
            let Timeline::Regular {
                initial,
                resolution,
                length,
            } = &timeline
            else {
                return Err(TimeSeriesError::IntegrityError(
                    "a reader window applies to a regular grid only".into(),
                ));
            };
            let have = r.length.unwrap_or(0);
            // `length` is caller-supplied, so the sum can overflow; an
            // overflowing window covers nothing.
            if companion
                .checked_add(*length)
                .is_none_or(|need| have < need)
            {
                return Err(TimeSeriesError::InvalidParameter(format!(
                    "series '{}' (owner {}) spans ({}, {}, {have}) and does not cover the \
                     reader window ({}, {}, {length}). Narrow the filter, or shorten the \
                     window.",
                    r.name,
                    r.owner_id,
                    describe_grid_start(r.initial_timestamp),
                    r.resolution
                        .map(|p| p.to_iso8601())
                        .unwrap_or_else(|| "?".into()),
                    initial.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    resolution.to_iso8601(),
                )));
            }
            continue;
        }
        let expected = match &timeline {
            Timeline::Persistent { vectors, .. } => {
                vectors.get(*companion).map(Vec::len).ok_or_else(|| {
                    TimeSeriesError::IntegrityError(format!(
                        "series '{}' (owner {}) references breakpoint vector {companion}, but \
                         the timeline interned only {}",
                        r.name,
                        r.owner_id,
                        vectors.len()
                    ))
                })?
            }
            _ => timeline.length(),
        };
        if r.length != Some(expected) {
            return Err(TimeSeriesError::InvalidParameter(format!(
                "StaticReader requires a uniform timeline; series '{}' (owner {}) has length \
                 {:?} but {} {expected}. Either build the reader over a window (a start, \
                 plus a length if you want one) to sweep a span the series share, or filter \
                 to one grid with initial_timestamp + length.",
                r.name,
                r.owner_id,
                r.length,
                if persistent {
                    "its breakpoint vector has"
                } else {
                    "the reader timeline has"
                },
            )));
        }
    }

    let time_reference = cohort_time_reference("StaticReader", rows.iter().map(|(r, _)| r))?;

    // Deterministic layout: order by element type, then element shape, then key
    // identity, so column positions are stable across processes. Grouping on the
    // logical element type rather than the physical dtype keeps a group uniform
    // in meaning as well as in bytes — a quadratic-cost column never shares a
    // group with a plain 3-tuple column that happens to have the same layout.
    //
    // The row and its companion are sorted *together*, as one item: they are
    // parallel data, and sorting the rows alone would leave every persistent
    // column resolving on some other column's breakpoints, or every windowed
    // column reading at another column's offset — plausible numbers, wrong
    // ones, and no error anywhere.
    rows.sort_by(|(a, _), (b, _)| {
        a.element_type
            .cmp(&b.element_type)
            .then_with(|| a.element_shape.cmp(&b.element_shape))
            .then_with(|| identity_sort_key(a).cmp(&identity_sort_key(b)))
    });

    let mut groups: Vec<StaticGroup> = Vec::new();
    for (r, companion) in rows {
        let want = (r.element_type, r.element_shape.as_slice());
        let push_new = groups
            .last()
            .map(|g| (g.element_type, g.element_shape.as_slice()) != want)
            .unwrap_or(true);
        if push_new {
            groups.push(StaticGroup {
                element_type: r.element_type,
                element_shape: r.element_shape.clone(),
                ids: Vec::new(),
                hashes: Vec::new(),
                vector_ids: Vec::new(),
                row_offsets: Vec::new(),
                rows: Vec::new(),
                buf: Vec::new(),
                filled: false,
            });
        }
        let g = groups.last_mut().expect("group present");
        g.ids.push(r.id.ok_or_else(|| {
            TimeSeriesError::IntegrityError("a reader column carries no catalog id".into())
        })?);
        g.hashes.push(r.data_hash);
        match role {
            ColumnRole::Shared => {}
            ColumnRole::Vector => g.vector_ids.push(companion),
            ColumnRole::Offset => g.row_offsets.push(companion),
        }
    }

    // A window whose columns all start at the anchor is the ordinary uniform
    // reader wearing different clothes: dropping the all-zero offsets puts it
    // back on the single-index backend read, which is the whole reason the
    // empty vector means "unshifted" rather than "not a window".
    for g in &mut groups {
        if g.row_offsets.iter().all(|&o| o == 0) {
            g.row_offsets.clear();
        }
    }

    // Pre-size each reuse buffer so the read loop never reallocates.
    for g in &mut groups {
        let bytes = g.num_columns() * g.elements_per_column() * g.dtype().size();
        g.buf = vec![0u8; bytes];
        g.buf.clear();
        if persistent || !g.row_offsets.is_empty() {
            g.rows = Vec::with_capacity(g.num_columns());
        }
    }

    let per_vector = match &timeline {
        Timeline::Persistent { vectors, .. } => Vec::with_capacity(vectors.len()),
        _ => Vec::new(),
    };

    Ok(StaticReader {
        timeline,
        time_reference,
        groups,
        per_vector,
    })
}

// ---- ForecastReader -------------------------------------------------------

/// A prepared reader returning the forecast window at one timestamp for every
/// matching dense forecast of a single type. Build with
/// [`Store::build_forecast_reader`], drive with [`Store::forecast_read`], then
/// read results via [`Self::entries`].
///
/// Dense forecasts (`Deterministic` / `Probabilistic` / `Scenarios`) are stored
/// as standalone, native-shape arrays, so unlike [`StaticReader`] the result is
/// a **per-key window list**, not columnar batches. One reader covers exactly
/// one forecast type; every entry shares the window timeline
/// (`initial_timestamp`, `interval`, `count`), validated at build — the
/// forecast analog of the static uniform-grid check.
#[derive(Debug)]
pub struct ForecastReader {
    time_series_type: TimeSeriesType,
    /// How the window timeline is spelled — see [`Self::time_reference`].
    time_reference: Option<TimeReference>,
    initial_timestamp: DateTime<Utc>,
    resolution: Period,
    interval: Period,
    count: usize,
    /// Deduplicated physical reads, one per unique `(array, read plan)`.
    /// [`Store::forecast_read`] fills these — one backend read each.
    slots: Vec<WindowSlot>,
    /// Per-key entries; each indexes into `slots`. Multiple entries may share a
    /// slot when their forecasts reference the same array and read plan.
    entries: Vec<ForecastEntry>,
}

/// How an entry's window is read from storage. Dense forecasts slice a
/// standalone array along its count axis; a `DeterministicSingleTimeSeries`
/// gathers a contiguous run from the packed underlying `SingleTimeSeries`, so
/// both yield an identical `[H, *E]` window.
///
/// `(hash, WindowRead)` is the dedup key for [`WindowSlot`]s: two forecasts that
/// reference the same array *and* slice it the same way read byte-identical
/// windows, so they share one physical read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum WindowRead {
    /// Dense forecast: slice the standalone array at the window index along
    /// `count_axis` (1 for Deterministic, 2 for Probabilistic/Scenarios).
    Dense { count_axis: usize },
    /// `DeterministicSingleTimeSeries`: read `horizon_steps` consecutive steps
    /// of the underlying array starting at `window · interval_steps`.
    Derived {
        interval_steps: usize,
        horizon_steps: usize,
    },
}

/// One deduplicated physical window read. After a read, [`Self::window`] holds
/// the row-major, little-endian bytes of a single window and
/// [`Self::window_shape`] its shape: `[H, *E]` (Deterministic /
/// DeterministicSingleTimeSeries), `[P, H, *E]` (Probabilistic),
/// `[scenarios, H, *E]` (Scenarios).
///
/// Every [`ForecastEntry`] whose array and read plan match shares one slot, so
/// [`Store::forecast_read`] reads each slot once regardless of how many
/// components reference it — the forecast analog of a packed static column read
/// once and gathered into many owners.
///
/// For dense forecasts the slot caches one storage chunk's worth of windows (a
/// block of [`Self::block_cols`] consecutive windows, matching the on-disk
/// [`window_block_cols`] chunking). Reads whose window falls in the cached block
/// are served from memory, so sweeping the timeline decompresses each block
/// once instead of once per window.
///
/// A derived slot has no block of its own: its window is a run of rows of a
/// packed `SingleTimeSeries` column, chunked one timestamp row across every
/// column of the pool. [`Store::forecast_read`] therefore reads every derived
/// slot of a reader in one batch — hyperslabs per packed dataset and row range, in
/// bounded strips — and hands
/// each its run through [`Self::set_window`].
#[derive(Debug)]
pub struct WindowSlot {
    hash: [u8; 32],
    element_type: ElementType,
    /// Shape of a single window.
    window_shape: Vec<usize>,
    /// How to read this slot's window from storage.
    read: WindowRead,
    /// Total windows on the timeline; bounds the final (short) cache block.
    count: usize,
    /// Windows per cached block for the dense path — the storage chunk width
    /// along the count axis (1 for the derived path, which is read in a batch).
    block_cols: usize,
    /// Window index range currently held in [`Self::block`], if any.
    cached: Option<Range<usize>>,
    /// Raw bytes of the cached block: the array's rows for windows
    /// `cached`, in native (count-axis-interior) row-major order. Dense only.
    block: Vec<u8>,
    /// Reused single-window output buffer: `product(window_shape) * dtype.size()`
    /// bytes, gathered from [`Self::block`] (dense) or handed in (derived).
    buf: Vec<u8>,
    filled: bool,
}

impl WindowSlot {
    /// The array this slot reads.
    pub(crate) fn hash(&self) -> &[u8; 32] {
        &self.hash
    }

    /// Whether a read of `window` would be answered from the cached block
    /// without touching the backend -- the case a caller has to probe for
    /// itself, because a removal since the block was read is invisible to a
    /// read that does no I/O.
    pub(crate) fn serves_from_cache(&self, window: usize) -> bool {
        match self.read {
            WindowRead::Dense { .. } => {
                let cols = self.block_cols.max(1);
                let start = (window / cols) * cols;
                let end = (start + cols).min(self.count);
                self.cached.as_ref() == Some(&(start..end))
            }
            WindowRead::Derived { .. } => false,
        }
    }

    /// Drop the cached block and the last window: the array is gone, so
    /// neither describes anything the store still holds.
    pub(crate) fn forget(&mut self) {
        self.cached = None;
        self.filled = false;
    }

    /// Physical dtype of the window bytes, derived from [`Self::element_type`].
    pub fn dtype(&self) -> Dtype {
        self.element_type.physical_dtype()
    }

    /// What the window's elements mean.
    pub fn element_type(&self) -> ElementType {
        self.element_type
    }

    pub fn window_shape(&self) -> &[usize] {
        &self.window_shape
    }

    /// Raw window bytes from the most recent read. Empty until
    /// [`Store::forecast_read`] has run at least once.
    pub fn window(&self) -> &[u8] {
        if self.filled { &self.buf } else { &[] }
    }

    /// Decode the most-recent window buffer as a `Vec<T>` in row-major
    /// [`Self::window_shape`] order (dtype-checked; errors if `T` is not the
    /// slot's dtype). Copy-based, so alignment-safe; use [`Self::window`] for the
    /// zero-copy byte view. Empty until [`Store::forecast_read`] has run.
    pub fn window_to_vec<T: Element>(&self) -> Result<Vec<T>> {
        if self.dtype() != T::DTYPE {
            return Err(TimeSeriesError::InvalidParameter(format!(
                "slot dtype is {}, requested {}",
                self.dtype().as_str(),
                T::DTYPE.as_str()
            )));
        }
        Ok(self
            .window()
            .chunks_exact(T::DTYPE.size())
            .map(T::from_le_bytes)
            .collect())
    }

    /// The rows of the underlying `SingleTimeSeries` column that make up
    /// window `window` of a derived slot; `None` for a dense one, which reads
    /// through [`Self::read_window`].
    pub(crate) fn derived_span(&self, window: usize) -> Option<Range<usize>> {
        match self.read {
            WindowRead::Dense { .. } => None,
            WindowRead::Derived {
                interval_steps,
                horizon_steps,
            } => {
                let start = window * interval_steps;
                Some(start..start + horizon_steps)
            }
        }
    }

    /// Bytes of one window: `product(window_shape) * dtype.size()`.
    pub(crate) fn window_bytes(&self) -> usize {
        self.window_shape.iter().product::<usize>() * self.dtype().size()
    }

    /// Install `window` — exactly [`Self::window_bytes`] bytes, row-major,
    /// little-endian — as the slot's current window.
    pub(crate) fn set_window(&mut self, window: &[u8]) {
        debug_assert_eq!(window.len(), self.window_bytes());
        self.buf.clear();
        self.buf.extend_from_slice(window);
        self.filled = true;
    }

    /// Fill this slot's single-window buffer for window index `window` of a
    /// dense forecast: read the enclosing chunk block once via `read_block`
    /// (`hash, dtype, count_axis, block_start, block_len, out`) and gather the
    /// window from the cache; a repeat read inside the cached block does no I/O.
    ///
    /// A derived slot is an error here: its rows come from the batch
    /// [`Store::forecast_read`] reads for every derived slot at once (see
    /// [`Self::derived_span`]).
    pub(crate) fn read_window<FBlock>(&mut self, window: usize, read_block: FBlock) -> Result<()>
    where
        FBlock: FnOnce(&[u8; 32], Dtype, usize, usize, usize, &mut Vec<u8>) -> Result<()>,
    {
        let WindowRead::Dense { count_axis } = self.read else {
            return Err(TimeSeriesError::IntegrityError(
                "read_window on a derived slot; derived windows are read in a batch".into(),
            ));
        };
        // The slot's element type comes from the catalog; the backend is told
        // the dtype rather than inferring one from what it stored.
        let dtype = self.element_type.physical_dtype();
        // Cleared before the read, so a failed read cannot leave `window()`
        // serving the previous window as if it were the one asked for.
        self.filled = false;
        let cols = self.block_cols.max(1);
        let start = (window / cols) * cols;
        let end = (start + cols).min(self.count);
        if self.cached.as_ref() != Some(&(start..end)) {
            // Invalidated *before* the read, not after it. `read_block`
            // may clear `self.block` and then fail — the HDF5 backend
            // does exactly that, emptying `out` before the lookup that
            // returns `NotFound` — and leaving `cached` set across that
            // failure would leave the slot advertising a range it no
            // longer holds. The next read landing in that range would
            // skip the I/O and `gather_window` would index an empty
            // buffer, turning a removed array into an out-of-range panic
            // instead of the `NotFound` the failing read already reported.
            self.cached = None;
            read_block(
                &self.hash,
                dtype,
                count_axis,
                start,
                end - start,
                &mut self.block,
            )?;
            self.cached = Some(start..end);
        }
        gather_window(
            &self.block,
            &self.window_shape,
            count_axis,
            end - start,
            window - start,
            self.dtype().size(),
            &mut self.buf,
        );
        self.filled = true;
        Ok(())
    }
}

/// Gather a single window (local count-axis index `lw`) out of a cached block.
///
/// `block` holds `block_len` windows in the array's native row-major order (the
/// count axis interior at `count_axis`); `window_shape` is one window's shape
/// (the array shape with the count axis removed). The window's rows are strided
/// by `block_len` along `count_axis`, so they are copied one outer index at a
/// time into `out` (cleared first).
fn gather_window(
    block: &[u8],
    window_shape: &[usize],
    count_axis: usize,
    block_len: usize,
    lw: usize,
    elem_size: usize,
    out: &mut Vec<u8>,
) {
    let outer: usize = window_shape[..count_axis].iter().product();
    let inner_bytes: usize = window_shape[count_axis..].iter().product::<usize>() * elem_size;
    out.clear();
    out.reserve(outer * inner_bytes);
    for o in 0..outer {
        let start = (o * block_len + lw) * inner_bytes;
        out.extend_from_slice(&block[start..start + inner_bytes]);
    }
}

/// One forecast's catalog id, mapped to the [`WindowSlot`] that supplies its
/// window. Many entries can reference the same slot when they share an array and
/// read plan; reach the window bytes via [`ForecastReader::entry_slot`].
#[derive(Debug)]
pub struct ForecastEntry {
    id: TimeSeriesId,
    /// Index into [`ForecastReader::slots`].
    slot: usize,
}

impl ForecastEntry {
    /// The association id of the forecast this entry reads.
    pub fn id(&self) -> TimeSeriesId {
        self.id
    }

    /// Index of the [`WindowSlot`] backing this entry. Entries that share an
    /// array and read plan return the same index.
    pub fn slot(&self) -> usize {
        self.slot
    }
}

impl ForecastReader {
    /// How the window timeline is spelled: the cohort's own reference when every
    /// forecast agrees, [`TimeReference::Utc`] when they merely agree on naming
    /// instants, and `None` when none of them declares one. A cohort mixing
    /// zoneless with the rest is refused at build time.
    pub fn time_reference(&self) -> Option<&TimeReference> {
        self.time_reference.as_ref()
    }

    pub fn time_series_type(&self) -> TimeSeriesType {
        self.time_series_type
    }

    pub fn initial_timestamp(&self) -> DateTime<Utc> {
        self.initial_timestamp
    }

    pub fn resolution(&self) -> Period {
        self.resolution
    }

    pub fn interval(&self) -> Period {
        self.interval
    }

    /// Number of windows on the forecast timeline (`[0, count)`).
    pub fn count(&self) -> usize {
        self.count
    }

    pub fn entries(&self) -> &[ForecastEntry] {
        &self.entries
    }

    /// The deduplicated window slots — [`Store::forecast_read`] performs exactly
    /// one backend read per slot per timestamp. `slots().len()` is the per-read
    /// I/O count regardless of how many entries reference each slot.
    pub fn slots(&self) -> &[WindowSlot] {
        &self.slots
    }

    pub(crate) fn slots_mut(&mut self) -> &mut [WindowSlot] {
        &mut self.slots
    }

    /// The [`WindowSlot`] backing entry `i`. Panics if `i >= entries().len()`;
    /// callers taking an external index should bounds-check `entries()` first.
    pub fn entry_slot(&self, i: usize) -> &WindowSlot {
        &self.slots[self.entries[i].slot]
    }

    /// Drop every slot's window, for the
    /// reason [`StaticReader::invalidate`] gives.
    ///
    /// The slots' cached *blocks* are deliberately kept: `cached` is the I/O
    /// optimization that makes stepping a timeline cheap, and it describes what
    /// the backend holds rather than what the reader is advertising. `filled` is
    /// the half that gates [`WindowSlot::window`], so clearing it is what makes
    /// a failed read read as empty. A block that has genuinely gone is dropped
    /// by `WindowSlot::forget` on the path that discovers it.
    ///
    /// Public for the reason [`StaticReader::invalidate`] gives.
    pub fn invalidate(&mut self) {
        for slot in &mut self.slots {
            slot.filled = false;
        }
    }

    /// Window index for `at` on the forecast timeline (`initial + k·interval`).
    /// Hard error (never clamps) if off-grid.
    pub fn window_index(&self, at: DateTime<Utc>) -> Result<usize> {
        index_on_grid(
            self.initial_timestamp,
            self.interval,
            self.count,
            at,
            "forecast window",
        )
    }

    /// The initial timestamp of window `index` on the forecast timeline
    /// (`initial_timestamp + index · interval`). The inverse of
    /// [`Self::window_index`]. Errors if `index >= count` or the arithmetic
    /// overflows.
    pub fn timestamp_at(&self, index: usize) -> Result<DateTime<Utc>> {
        timestamp_on_grid(
            self.initial_timestamp,
            self.interval,
            self.count,
            index,
            "forecast window",
        )
    }

    /// Iterate every window start timestamp, `[0, count)` in order — the forecast
    /// analog of [`StaticReader::timestamps`], stepping by `interval`.
    pub fn timestamps(&self) -> impl Iterator<Item = DateTime<Utc>> + '_ {
        let (initial, interval) = (self.initial_timestamp, self.interval);
        (0..self.count).map(move |k| {
            interval
                .add_to(initial, k as i64)
                .expect("timestamp on the forecast timeline is representable")
        })
    }
}

/// Derive one entry's `(window_shape, read)` from its stored shape, concrete
/// type, and the shared window `count`.
fn entry_layout(
    m: &TimeSeriesMetadata,
    shape: &[usize],
    count: usize,
) -> Result<(Vec<usize>, WindowRead)> {
    let dense = |count_axis: usize| -> Result<(Vec<usize>, WindowRead)> {
        if count_axis >= shape.len() {
            return Err(TimeSeriesError::IntegrityError(format!(
                "forecast '{}' stored shape {shape:?} has no count axis {count_axis}",
                m.name
            )));
        }
        if shape[count_axis] != count {
            return Err(TimeSeriesError::IntegrityError(format!(
                "forecast '{}' window count {count} disagrees with stored axis length {}",
                m.name, shape[count_axis]
            )));
        }
        let window_shape = shape
            .iter()
            .enumerate()
            .filter_map(|(i, &d)| (i != count_axis).then_some(d))
            .collect();
        Ok((window_shape, WindowRead::Dense { count_axis }))
    };

    match m.time_series_type {
        // Stored `[H, count, *E]` / `[P, H, count, *E]` / `[scenarios, H, count, *E]`.
        TimeSeriesType::Deterministic => dense(1),
        TimeSeriesType::Probabilistic | TimeSeriesType::Scenarios => dense(2),
        // Derived from the packed underlying SingleTimeSeries `[total_len, *E]`:
        // window k is the contiguous slice `[k·interval_steps .. +H]`.
        TimeSeriesType::DeterministicSingleTimeSeries => {
            let missing = |f: &str| {
                TimeSeriesError::IntegrityError(format!(
                    "DeterministicSingleTimeSeries '{}' missing {f}",
                    m.name
                ))
            };
            let resolution = m.resolution.ok_or_else(|| missing("resolution"))?;
            let horizon = m.horizon.ok_or_else(|| missing("horizon"))?;
            let interval = m.interval.ok_or_else(|| missing("interval"))?;
            let h = compute_h(horizon, resolution).map_err(TimeSeriesError::IntegrityError)?;
            // A single-window view carries a zero interval; its one window
            // starts at index 0, so the step width is irrelevant.
            let interval_steps = if count == 1 && interval.is_zero() {
                0
            } else {
                resolution.divide_into(&interval).map_err(|_| {
                    TimeSeriesError::IntegrityError(format!(
                        "DeterministicSingleTimeSeries '{}' interval ({}) is not a multiple of \
                         resolution ({})",
                        m.name,
                        interval.to_iso8601(),
                        resolution.to_iso8601()
                    ))
                })?
            };
            let total_len = shape.first().copied().unwrap_or(0);
            let required = count.saturating_sub(1) * interval_steps + h;
            if required > total_len {
                return Err(TimeSeriesError::IntegrityError(format!(
                    "DeterministicSingleTimeSeries '{}' needs {required} underlying steps \
                     ((count-1)·interval_steps + H) but the array has {total_len}",
                    m.name
                )));
            }
            let mut window_shape = vec![h];
            window_shape.extend_from_slice(shape.get(1..).unwrap_or(&[]));
            Ok((
                window_shape,
                WindowRead::Derived {
                    interval_steps,
                    horizon_steps: h,
                },
            ))
        }
        other => Err(TimeSeriesError::InvalidParameter(format!(
            "ForecastReader handles dense forecast types and DeterministicSingleTimeSeries; \
             got {}",
            other.as_str()
        ))),
    }
}

/// `(initial_timestamp, resolution, interval, count)` of a forecast row.
fn forecast_timeline(m: &TimeSeriesMetadata) -> Result<(DateTime<Utc>, Period, Period, usize)> {
    let missing = |f: &str| {
        TimeSeriesError::IntegrityError(format!("{} missing {f}", m.time_series_type.as_str()))
    };
    Ok((
        m.initial_timestamp
            .ok_or_else(|| missing("initial_timestamp"))?,
        m.resolution.ok_or_else(|| missing("resolution"))?,
        m.interval.ok_or_else(|| missing("interval"))?,
        m.count.ok_or_else(|| missing("count"))?,
    ))
}

/// Resolve forecast metadata rows (paired with their stored array shapes) into
/// a [`ForecastReader`] reported as `reported`. Pure (no I/O). Validates a
/// uniform window timeline across all rows (mirroring [`build_groups`] for
/// static) and that each row's concrete type is acceptable for `reported`.
pub(crate) fn build_forecast_entries(
    reported: TimeSeriesType,
    mut items: Vec<(TimeSeriesMetadata, Vec<usize>)>,
) -> Result<ForecastReader> {
    if items.is_empty() {
        return Err(TimeSeriesError::InvalidParameter(
            "build_forecast_reader: no forecasts match the filter".into(),
        ));
    }

    // Deterministic entry order, by key identity.
    items.sort_by(|a, b| identity_sort_key(&a.0).cmp(&identity_sort_key(&b.0)));

    // One window timeline means one spelling for it, on the same terms as the
    // static reader's axis.
    let time_reference = cohort_time_reference("ForecastReader", items.iter().map(|(m, _)| m))?;

    let timeline = forecast_timeline(&items[0].0)?;
    let (_, _, _, count) = timeline;
    let mut slots: Vec<WindowSlot> = Vec::new();
    // Dedup key: forecasts sharing an array *and* read plan read identical
    // windows, so they collapse to one slot (one backend read per timestamp).
    // Keyed on the element type as well as the array and its read shape. A slot
    // carries the `element_type` its window bytes are to be read under, and
    // `array_hash` covers dtype, shape and bytes but *not* that logical type —
    // so on the hash alone, two forecasts holding byte-identical arrays under
    // different declared element types would collapse into one slot, and
    // whichever arrived second would be handed the first one's meaning.
    // `entry_slot(i).element_type()` is the only place a caller learns how to
    // decode a window, so the wrong answer there is silently wrong values, not
    // an error.
    let mut slot_of: HashMap<([u8; 32], WindowRead, ElementType), usize> = HashMap::new();
    let mut entries = Vec::with_capacity(items.len());
    for (m, shape) in items {
        if !reported.accepts(m.time_series_type) {
            return Err(TimeSeriesError::IntegrityError(format!(
                "ForecastReader for {} cannot hold {} '{}'",
                reported.as_str(),
                m.time_series_type.as_str(),
                m.name
            )));
        }
        let tl = forecast_timeline(&m)?;
        if tl != timeline {
            return Err(TimeSeriesError::InvalidParameter(format!(
                "ForecastReader requires a uniform window timeline; forecast '{}' (owner {}) \
                 has timeline {:?} but the reader timeline is {:?}",
                m.name, m.owner_id, tl, timeline
            )));
        }
        // Validate every row's layout, even ones that land on an existing slot.
        let (window_shape, read) = entry_layout(&m, &shape, count)?;
        let slot = *slot_of
            .entry((m.data_hash, read, m.element_type))
            .or_insert_with(|| {
                let bytes = window_shape.iter().product::<usize>().max(1)
                    * m.element_type.physical_dtype().size();
                let mut buf = vec![0u8; bytes];
                buf.clear();
                // Block-cache the dense path at the storage chunk width so a window
                // sweep decompresses each chunk once; the derived path is read in
                // one batch across every derived slot and keeps no block.
                let block_cols = match read {
                    WindowRead::Dense { count_axis } => {
                        window_block_cols(m.element_type.physical_dtype(), &shape, count_axis)
                    }
                    WindowRead::Derived { .. } => 1,
                };
                slots.push(WindowSlot {
                    hash: m.data_hash,
                    element_type: m.element_type,
                    window_shape: window_shape.clone(),
                    read,
                    count,
                    block_cols,
                    cached: None,
                    block: Vec::new(),
                    buf,
                    filled: false,
                });
                slots.len() - 1
            });
        entries.push(ForecastEntry {
            id: m.id.ok_or_else(|| {
                TimeSeriesError::IntegrityError("a reader entry carries no catalog id".into())
            })?,
            slot,
        });
    }

    let (initial, resolution, interval, count) = timeline;
    Ok(ForecastReader {
        time_series_type: reported,
        time_reference,
        initial_timestamp: initial,
        resolution,
        interval,
        count,
        slots,
        entries,
    })
}

/// `(initial_timestamp, resolution, length)` of a `SingleTimeSeries` row, or an
/// error if a required field is missing or the row is not a `SingleTimeSeries`.
fn grid_of(m: &TimeSeriesMetadata) -> Result<(DateTime<Utc>, Period, usize)> {
    if m.time_series_type != TimeSeriesType::SingleTimeSeries {
        return Err(TimeSeriesError::InvalidParameter(format!(
            "StaticReader handles SingleTimeSeries only; got {}",
            m.time_series_type.as_str()
        )));
    }
    let initial = m.initial_timestamp.ok_or_else(|| {
        TimeSeriesError::IntegrityError("SingleTimeSeries missing initial_timestamp".into())
    })?;
    let resolution = m.resolution.ok_or_else(|| {
        TimeSeriesError::IntegrityError("SingleTimeSeries missing resolution".into())
    })?;
    let length = m
        .length
        .ok_or_else(|| TimeSeriesError::IntegrityError("SingleTimeSeries missing length".into()))?;
    Ok((initial, resolution, length))
}

/// A total ordering key for deterministic column layout within a group.
///
/// `features` is part of it because it is part of the identity: the catalog's
/// uniqueness index deliberately allows one owner to hold the same name at the
/// same resolution under different `features_hash` values — scenarios of one
/// variable — so series that agree on everything else are a normal state, not a
/// pathological one. Without features in the key those rows would tie, and
/// since `sort_by` is stable and the catalog query carries no `ORDER BY`, their
/// column positions would fall through to whatever row order SQLite produces.
/// That is not stable across index choices, catalog rebuilds, or SQLite
/// versions, so a consumer caching "column j is component X" could read another
/// component's values with nothing reporting an error.
///
/// The remaining identity fields need not appear: a reader spans one timeline,
/// so `resolution` is uniform across its rows, and `interval` is uniform too —
/// `None` throughout for the static types, one value for a `ForecastReader`.
fn identity_sort_key(m: &TimeSeriesMetadata) -> (i64, &'static str, &str, &Features) {
    (
        m.owner_id,
        m.owner_category.as_str(),
        m.name.as_str(),
        &m.features,
    )
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, TimeZone};

    use std::collections::HashMap;

    use crate::store::{ListFilter, Store};
    use crate::types::array::{Dtype, TypedArray};
    use crate::types::metadata::OwnerCategory;
    use crate::types::time_series::{
        Deterministic, Probabilistic, Scenarios, SingleTimeSeries, TimeSeriesData,
    };

    use super::*;

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2030, 1, 1, 0, 0, 0).unwrap()
    }

    /// The `owner_id` of the column a reader placed at `col`.
    ///
    /// A group carries ids, not keys, so a column maps back to its series
    /// through the catalog. That is the point: the id resolves to the row as it
    /// is *now*, where a key snapshot would freeze it at build time.
    fn col_owner(store: &Store, g: &StaticGroup, col: usize) -> i64 {
        store
            .get_metadata_by_id(g.ids()[col])
            .unwrap()
            .unwrap()
            .owner_id
    }

    /// The catalog row a forecast reader placed at `entry`.
    fn entry_row(store: &Store, r: &ForecastReader, entry: usize) -> TimeSeriesMetadata {
        store
            .get_metadata_by_id(r.entries()[entry].id())
            .unwrap()
            .unwrap()
    }

    fn add(store: &mut Store, owner_id: i64, name: &str, data: TypedArray) {
        let ts = SingleTimeSeries::new(t0(), Duration::hours(1), data, name);
        store
            .add_time_series(
                owner_id,
                "Generator",
                OwnerCategory::Component,
                TimeSeriesData::SingleTimeSeries(ts),
                Default::default(),
            )
            .unwrap();
    }

    fn add_f64(store: &mut Store, owner_id: i64, name: &str, vals: &[f64]) {
        add(
            store,
            owner_id,
            name,
            TypedArray::from_f64(vec![vals.len()], vals),
        );
    }

    fn add_f64_nd(store: &mut Store, owner_id: i64, name: &str, shape: Vec<usize>, vals: &[f64]) {
        add(store, owner_id, name, TypedArray::from_f64(shape, vals));
    }

    fn add_i64(store: &mut Store, owner_id: i64, name: &str, vals: &[i64]) {
        let mut bytes = Vec::new();
        for v in vals {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        let data = TypedArray::new(Dtype::I64, vec![vals.len()], bytes).unwrap();
        add(store, owner_id, name, data);
    }

    fn f64_cols(group: &StaticGroup) -> Vec<f64> {
        group
            .values()
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| f64::from_le_bytes(*c))
            .collect()
    }

    #[test]
    fn reads_columnar_values_at_a_timestamp() {
        let mut store = Store::create(None, true).unwrap();
        add_f64(&mut store, 2, "load", &[20.0, 21.0, 22.0, 23.0]);
        add_f64(&mut store, 1, "load", &[10.0, 11.0, 12.0, 13.0]);
        add_i64(&mut store, 3, "count", &[100, 101, 102, 103]);

        let mut reader = store
            .build_static_reader(ListFilter::new().resolution(Duration::hours(1)))
            .unwrap();

        assert_eq!(reader.length(), 4);
        assert_eq!(reader.groups().len(), 2, "one f64 group, one i64 group");

        // Read at t0 + 2h -> index 2.
        store
            .static_read(&mut reader, t0() + Duration::hours(2))
            .unwrap();

        // Group 0: f64, columns ordered by owner_id (1 then 2).
        let g0 = &reader.groups()[0];
        assert_eq!(g0.dtype(), Dtype::F64);
        assert_eq!(g0.num_columns(), 2);
        assert_eq!(f64_cols(g0), vec![12.0, 22.0]);
        assert_eq!(col_owner(&store, g0, 0), 1);
        assert_eq!(col_owner(&store, g0, 1), 2);

        // Group 1: i64, single column.
        let g1 = &reader.groups()[1];
        assert_eq!(g1.dtype(), Dtype::I64);
        assert_eq!(g1.num_columns(), 1);
        let v = i64::from_le_bytes(g1.values().try_into().unwrap());
        assert_eq!(v, 102);

        // Buffers reuse: a second read at a different index overwrites in place.
        store
            .static_read(&mut reader, t0() + Duration::hours(3))
            .unwrap();
        assert_eq!(f64_cols(&reader.groups()[0]), vec![13.0, 23.0]);
    }

    #[test]
    fn off_grid_timestamp_is_an_error() {
        let mut store = Store::create(None, true).unwrap();
        add_f64(&mut store, 1, "load", &[10.0, 11.0, 12.0, 13.0]);
        let mut reader = store
            .build_static_reader(ListFilter::new().resolution(Duration::hours(1)))
            .unwrap();

        // Not aligned to the resolution.
        assert!(
            store
                .static_read(&mut reader, t0() + Duration::minutes(30))
                .is_err()
        );
        // Past the end (length 4 -> valid indices 0..=3).
        assert!(
            store
                .static_read(&mut reader, t0() + Duration::hours(4))
                .is_err()
        );
        // Before the start.
        assert!(
            store
                .static_read(&mut reader, t0() - Duration::hours(1))
                .is_err()
        );
    }

    #[test]
    fn divergent_grid_is_rejected_at_build() {
        let mut store = Store::create(None, true).unwrap();
        add_f64(&mut store, 1, "load", &[10.0, 11.0, 12.0, 13.0]);
        // Same resolution, different length -> divergent grid.
        add_f64(&mut store, 2, "load", &[20.0, 21.0]);
        let err = store
            .build_static_reader(ListFilter::new().resolution(Duration::hours(1)))
            .unwrap_err();
        assert!(matches!(err, TimeSeriesError::InvalidParameter(_)));
    }

    /// Populate `store` with the same mixed-dtype, mixed-shape set used to
    /// exercise both the default and on-disk read paths.
    fn populate(store: &mut Store) {
        add_f64(store, 2, "load", &[20.0, 21.0, 22.0, 23.0]);
        add_f64(store, 1, "load", &[10.0, 11.0, 12.0, 13.0]);
        add_i64(store, 3, "count", &[100, 101, 102, 103]);
        // f64 with a 2-element per-step shape -> its own group. Step t = [t0+.., ..].
        add_f64_nd(
            store,
            5,
            "pair",
            vec![4, 2],
            &[0.0, 0.5, 10.0, 10.5, 20.0, 20.5, 30.0, 30.5],
        );
    }

    /// On-disk store: drives `Hdf5Backend::read_index_into` (the one-hyperslab-
    /// per-dataset override) and cross-checks it byte-for-byte against the
    /// in-memory backend (the default per-hash path).
    #[test]
    fn disk_override_matches_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.h5");

        let mut disk = Store::create(Some(&path), false).unwrap();
        populate(&mut disk);
        let mut mem = Store::create(None, true).unwrap();
        populate(&mut mem);

        let filter = || ListFilter::new().resolution(Duration::hours(1));
        let mut r_disk = disk.build_static_reader(filter()).unwrap();
        let mut r_mem = mem.build_static_reader(filter()).unwrap();

        // Layout must be identical across backends.
        assert_eq!(r_disk.groups().len(), 3);
        assert_eq!(r_mem.groups().len(), 3);

        for idx in 0..4u32 {
            let at = t0() + Duration::hours(idx as i64);
            disk.static_read(&mut r_disk, at).unwrap();
            mem.static_read(&mut r_mem, at).unwrap();
            for (gd, gm) in r_disk.groups().iter().zip(r_mem.groups()) {
                assert_eq!(gd.dtype(), gm.dtype());
                assert_eq!(gd.element_shape(), gm.element_shape());
                // Ids are per-store, so two stores holding the same series do
                // not agree on them; what has to match is the column *layout*.
                assert_eq!(gd.ids().len(), gm.ids().len());
                assert_eq!(gd.values(), gm.values(), "mismatch at index {idx}");
            }
        }

        // Spot-check concrete values at index 2 on the on-disk (override) reader.
        disk.static_read(&mut r_disk, t0() + Duration::hours(2))
            .unwrap();
        // Group 0: f64 scalar, owners 1 then 2.
        assert_eq!(r_disk.groups()[0].element_shape(), &[] as &[usize]);
        assert_eq!(f64_cols(&r_disk.groups()[0]), vec![12.0, 22.0]);
        // Group 1: f64 shape [2], owner 5 -> step 2 = [20.0, 20.5].
        assert_eq!(r_disk.groups()[1].element_shape(), &[2]);
        assert_eq!(f64_cols(&r_disk.groups()[1]), vec![20.0, 20.5]);
        // Group 2: i64 scalar, owner 3.
        let g2 = &r_disk.groups()[2];
        assert_eq!(g2.dtype(), Dtype::I64);
        assert_eq!(i64::from_le_bytes(g2.values().try_into().unwrap()), 102);
    }

    /// After removals the surviving series sit at non-contiguous, higher column
    /// indices. Exercises the bounded row read (`width = max_col + 1`) and the
    /// per-column gather offsets for a non-zero column.
    #[test]
    fn override_handles_noncontiguous_high_columns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.h5");
        let mut store = Store::create(Some(&path), false).unwrap();

        // Four f64 scalar series -> columns 0,1,2,3 in add order.
        add_f64(&mut store, 1, "load", &[10.0, 11.0, 12.0, 13.0]); // col 0
        add_f64(&mut store, 2, "load", &[20.0, 21.0, 22.0, 23.0]); // col 1
        add_f64(&mut store, 3, "load", &[30.0, 31.0, 32.0, 33.0]); // col 2
        add_f64(&mut store, 4, "load", &[40.0, 41.0, 42.0, 43.0]); // col 3

        // Remove owners 2 and 3 -> survivors keep columns 0 and 3 (gap + high col).
        let doomed: Vec<_> = store
            .list_metadata(ListFilter::new())
            .unwrap()
            .iter()
            .filter(|m| m.owner_id == 2 || m.owner_id == 3)
            .map(|m| m.id.unwrap())
            .collect();
        store.remove_by_ids(&doomed).unwrap();

        let mut reader = store
            .build_static_reader(ListFilter::new().resolution(Duration::hours(1)))
            .unwrap();
        assert_eq!(reader.groups().len(), 1);
        assert_eq!(reader.groups()[0].num_columns(), 2);

        store
            .static_read(&mut reader, t0() + Duration::hours(2))
            .unwrap();
        let g = &reader.groups()[0];
        assert_eq!(col_owner(&store, g, 0), 1);
        assert_eq!(col_owner(&store, g, 1), 4);
        // col 0 @ idx 2 -> 12.0; col 3 @ idx 2 -> 42.0.
        assert_eq!(f64_cols(g), vec![12.0, 42.0]);
    }

    // ---- StaticReader over an irregular cohort ----------------------------

    /// Add a `NonSequentialTimeSeries` on the explicit `stamps` axis.
    fn add_ns(
        store: &mut Store,
        owner_id: i64,
        name: &str,
        stamps: &[DateTime<Utc>],
        vals: &[f64],
    ) {
        let ns = crate::types::time_series::NonSequentialTimeSeries::new(
            stamps.to_vec(),
            TypedArray::from_f64(vec![vals.len()], vals),
            name,
        )
        .unwrap();
        store
            .add_time_series(
                owner_id,
                "Generator",
                OwnerCategory::Component,
                TimeSeriesData::NonSequentialTimeSeries(ns),
                Default::default(),
            )
            .unwrap();
    }

    /// Three irregular timestamps, none a multiple of the others — the point
    /// being that the reader never assumes a step.
    fn irregular_stamps() -> Vec<DateTime<Utc>> {
        vec![
            t0(),
            t0() + Duration::minutes(37),
            t0() + Duration::hours(9),
        ]
    }

    fn irregular_filter() -> ListFilter {
        ListFilter::new().time_series_type(TimeSeriesType::NonSequentialTimeSeries)
    }

    /// The irregular counterpart of `reads_columnar_values_at_a_timestamp`:
    /// series sharing one timestamp vector read columnar at each of its
    /// instants, on disk (where they are packed into one cohort dataset) exactly
    /// as in memory.
    #[test]
    fn reads_columnar_values_across_an_irregular_cohort() {
        let stamps = irregular_stamps();
        let populate = |store: &mut Store| {
            add_ns(store, 2, "outage", &stamps, &[20.0, 21.0, 22.0]);
            add_ns(store, 1, "outage", &stamps, &[10.0, 11.0, 12.0]);
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.h5");
        let mut disk = Store::create(Some(&path), false).unwrap();
        populate(&mut disk);
        let mut mem = Store::create(None, true).unwrap();
        populate(&mut mem);

        let mut r_disk = disk.build_static_reader(irregular_filter()).unwrap();
        let mut r_mem = mem.build_static_reader(irregular_filter()).unwrap();

        assert_eq!(
            r_disk.time_series_type(),
            TimeSeriesType::NonSequentialTimeSeries
        );
        // No constant step to report, and the timeline is the vector itself.
        assert_eq!(r_disk.resolution(), None);
        assert_eq!(r_disk.length(), 3);
        assert_eq!(r_disk.initial_timestamp(), stamps[0]);
        assert_eq!(r_disk.timestamps().collect::<Vec<_>>(), stamps);

        // Sweep the timeline: at each instant, every column at once.
        for (index, at) in stamps.iter().enumerate() {
            disk.static_read(&mut r_disk, *at).unwrap();
            mem.static_read(&mut r_mem, *at).unwrap();
            assert_eq!(r_disk.index_at(*at).unwrap(), index);
            let g = &r_disk.groups()[0];
            assert_eq!(g.num_columns(), 2);
            assert_eq!(col_owner(&disk, g, 0), 1, "columns order by identity");
            assert_eq!(
                f64_cols(g),
                vec![10.0 + index as f64, 20.0 + index as f64],
                "at {at}"
            );
            assert_eq!(f64_cols(g), f64_cols(&r_mem.groups()[0]));
        }
    }

    #[test]
    fn a_timestamp_off_the_irregular_timeline_is_an_error() {
        let stamps = irregular_stamps();
        let mut store = Store::create(None, true).unwrap();
        add_ns(&mut store, 1, "outage", &stamps, &[10.0, 11.0, 12.0]);
        let mut reader = store.build_static_reader(irregular_filter()).unwrap();

        // Between two stored instants: an irregular series has no value there,
        // so this is a hard error rather than a nearest-neighbor read.
        let err = store
            .static_read(&mut reader, stamps[0] + Duration::minutes(1))
            .unwrap_err();
        assert!(
            err.to_string().contains("not on the reader's timeline"),
            "{err}"
        );
        // The message is prose a caller reads, so the source wrapping must not
        // survive into it. This one exists twice -- `StaticReader::index_at` and
        // `index_on_timeline` -- and each copy needs its own continuations.
        assert!(
            !err.to_string().contains("  "),
            "the message carries the source's own indentation: {err}"
        );
        assert_eq!(
            err.to_string(),
            reader
                .index_at(stamps[0] + Duration::minutes(1))
                .unwrap_err()
                .to_string(),
            "the two copies of this message must stay identical"
        );
        // Before the first and after the last, too.
        assert!(
            store
                .static_read(&mut reader, t0() - Duration::hours(1))
                .is_err()
        );
        assert!(
            store
                .static_read(&mut reader, t0() + Duration::days(1))
                .is_err()
        );
    }

    #[test]
    fn divergent_timestamp_vectors_are_rejected_at_build() {
        let stamps = irregular_stamps();
        let mut other = stamps.clone();
        other[1] += Duration::minutes(1);

        let mut store = Store::create(None, true).unwrap();
        add_ns(&mut store, 1, "outage", &stamps, &[10.0, 11.0, 12.0]);
        add_ns(&mut store, 2, "outage", &other, &[20.0, 21.0, 22.0]);
        let err = store.build_static_reader(irregular_filter()).unwrap_err();
        assert!(err.to_string().contains("uniform timeline"), "{err}");

        // Narrowing to one cohort builds, which is what the error suggests.
        let reader = store
            .build_static_reader(irregular_filter().owner_id(1))
            .unwrap();
        assert_eq!(reader.groups()[0].num_columns(), 1);
    }

    /// The two static types never share a reader: their timelines are different
    /// kinds of thing, and a filter that pinned a resolution would silently
    /// match no irregular series at all.
    #[test]
    fn the_two_static_types_get_separate_readers() {
        let stamps = irregular_stamps();
        let mut store = Store::create(None, true).unwrap();
        add_f64(&mut store, 1, "load", &[10.0, 11.0, 12.0]);
        add_ns(&mut store, 1, "outage", &stamps, &[20.0, 21.0, 22.0]);

        // A default (SingleTimeSeries) reader ignores the irregular series.
        let regular = store
            .build_static_reader(ListFilter::new().resolution(Duration::hours(1)))
            .unwrap();
        assert_eq!(regular.time_series_type(), TimeSeriesType::SingleTimeSeries);
        assert_eq!(regular.resolution(), Some(Period::from(Duration::hours(1))));
        assert_eq!(regular.groups()[0].num_columns(), 1);

        // And an irregular reader rejects a resolution filter outright.
        let err = store
            .build_static_reader(irregular_filter().resolution(Duration::hours(1)))
            .unwrap_err();
        assert!(err.to_string().contains("no resolution filter"), "{err}");

        // Forecast types were never eligible.
        let err = store
            .build_static_reader(
                ListFilter::new()
                    .time_series_type(TimeSeriesType::Deterministic)
                    .resolution(Duration::hours(1)),
            )
            .unwrap_err();
        assert!(err.to_string().contains("static types"), "{err}");
    }

    // ---- ForecastReader ---------------------------------------------------

    fn f64_window(s: &WindowSlot) -> Vec<f64> {
        s.window()
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| f64::from_le_bytes(*c))
            .collect()
    }

    /// Add a dense `Deterministic` forecast: resolution 1h, horizon = `h` hours,
    /// interval 1h, `count` windows. `vals` is the row-major `[h, count, *E]`
    /// array.
    fn add_det(
        store: &mut Store,
        owner_id: i64,
        name: &str,
        h: usize,
        count: usize,
        element_shape: Vec<usize>,
        vals: &[f64],
    ) {
        let mut shape = vec![h, count];
        shape.extend_from_slice(&element_shape);
        let data = TypedArray::from_f64(shape, vals);
        let det = Deterministic::new(
            t0(),
            Duration::hours(1),
            Duration::hours(h as i64),
            Duration::hours(1),
            count,
            data,
            name,
        )
        .unwrap();
        store
            .add_time_series(
                owner_id,
                "Generator",
                OwnerCategory::Component,
                TimeSeriesData::Deterministic(det),
                Default::default(),
            )
            .unwrap();
    }

    fn forecast_filter() -> ListFilter {
        ListFilter::new()
            .time_series_type(TimeSeriesType::Deterministic)
            .resolution(Duration::hours(1))
    }

    /// On-disk forecast reader (drives the HDF5 hyperslab window read) cross-
    /// checked byte-for-byte against the in-memory default, plus concrete value
    /// assertions including a multi-dimensional per-step shape.
    #[test]
    fn forecast_reader_reads_windows() {
        // Scalar forecast: H=2, count=3. Row-major [s, k]; value = k*10 + s.
        let scalar = [0.0, 10.0, 20.0, 1.0, 11.0, 21.0];
        // Shaped forecast: H=2, count=3, E=[2]. Row-major [s, k, e].
        let shaped = [
            100.0, 101.0, 110.0, 111.0, 120.0, 121.0, // s=0
            200.0, 201.0, 210.0, 211.0, 220.0, 221.0, // s=1
        ];
        let populate = |store: &mut Store| {
            add_det(store, 1, "gen", 2, 3, vec![], &scalar);
            add_det(store, 2, "gen", 2, 3, vec![2], &shaped);
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.h5");
        let mut disk = Store::create(Some(&path), false).unwrap();
        populate(&mut disk);
        let mut mem = Store::create(None, true).unwrap();
        populate(&mut mem);

        let mut rd = disk.build_forecast_reader(forecast_filter()).unwrap();
        let mut rm = mem.build_forecast_reader(forecast_filter()).unwrap();
        assert_eq!(rd.entries().len(), 2);
        assert_eq!(rd.count(), 3);
        assert_eq!(rd.time_series_type(), TimeSeriesType::Deterministic);

        for k in 0..3u32 {
            let at = t0() + Duration::hours(k as i64);
            disk.forecast_read(&mut rd, at).unwrap();
            mem.forecast_read(&mut rm, at).unwrap();
            for i in 0..rd.entries().len() {
                // Ids are per-store; the entry *order* is what has to agree.
                assert_eq!(
                    disk.get_metadata_by_id(rd.entries()[i].id())
                        .unwrap()
                        .unwrap()
                        .owner_id,
                    mem.get_metadata_by_id(rm.entries()[i].id())
                        .unwrap()
                        .unwrap()
                        .owner_id
                );
                assert_eq!(
                    rd.entry_slot(i).window_shape(),
                    rm.entry_slot(i).window_shape()
                );
                assert_eq!(
                    rd.entry_slot(i).window(),
                    rm.entry_slot(i).window(),
                    "mismatch at window {k}"
                );
            }
        }

        // Window at index 1 (t0 + 1h) on the on-disk (override) reader.
        disk.forecast_read(&mut rd, t0() + Duration::hours(1))
            .unwrap();
        // Entry 0: scalar, owner 1 -> window k=1 = [value(1,0), value(1,1)] = [10, 11].
        let s0 = rd.entry_slot(0);
        assert_eq!(entry_row(&disk, &rd, 0).owner_id, 1);
        assert_eq!(s0.window_shape(), &[2]); // [H]
        assert_eq!(f64_window(s0), vec![10.0, 11.0]);
        // Entry 1: shaped, owner 2 -> window k=1, shape [H, E] = [2, 2].
        let s1 = rd.entry_slot(1);
        assert_eq!(entry_row(&disk, &rd, 1).owner_id, 2);
        assert_eq!(s1.window_shape(), &[2, 2]);
        assert_eq!(f64_window(s1), vec![110.0, 111.0, 210.0, 211.0]);
    }

    /// The dense window cache reads its enclosing chunk block once and serves
    /// every window in it from memory: sweeping a `[H=2, count=5]` array with
    /// `block_cols = 2` hits the backend three times (blocks `[0,2) [2,4) [4,5)`),
    /// re-reading a cached window does no I/O, and every gathered window is
    /// correct across block boundaries.
    #[test]
    fn dense_window_cache_reads_each_block_once() {
        use std::cell::Cell;

        let (h, count, block_cols) = (2usize, 5usize, 2usize);
        // Model array value[hi][k] = k*10 + hi (native `[H, count]` row-major).
        let mut slot = WindowSlot {
            hash: [0u8; 32],
            element_type: ElementType::Scalar(Dtype::F64),
            window_shape: vec![h], // count axis removed
            read: WindowRead::Dense { count_axis: 1 },
            count,
            block_cols,
            cached: None,
            block: Vec::new(),
            buf: Vec::new(),
            filled: false,
        };
        let reads = Cell::new(0usize);

        for k in 0..count {
            slot.read_window(k, |_hash, _dtype, _axis, start, len, out| {
                reads.set(reads.get() + 1);
                out.clear();
                // Emit the `[H, len]` block in native row-major order.
                for hi in 0..h {
                    for kk in start..start + len {
                        out.extend_from_slice(&((kk * 10 + hi) as f64).to_le_bytes());
                    }
                }
                Ok(())
            })
            .unwrap();
            assert_eq!(
                f64_window(&slot),
                vec![(k * 10) as f64, (k * 10 + 1) as f64],
                "window {k}"
            );
        }
        assert_eq!(reads.get(), 3, "one backend read per 2-window block over 5");

        // Re-reading a window inside the currently cached block does no I/O.
        slot.read_window(count - 1, |_, _, _, _, _, _| -> Result<()> {
            panic!("cached block must not re-read")
        })
        .unwrap();
        assert_eq!(reads.get(), 3);
    }

    /// Components sharing one forecast array dedup to a single [`WindowSlot`], so
    /// a timestamp read hits the backend once no matter how many components
    /// reference it — while each component still resolves to its own (identical)
    /// window. This is the forecast analog of the static packed-column read.
    #[test]
    fn shared_forecast_reads_once_per_timestamp() {
        // Scalar forecast H=2, count=3; row-major [s, k], value = k*10 + s.
        let scalar = [0.0, 10.0, 20.0, 1.0, 11.0, 21.0];
        // A distinct array (offset by 5) for the non-shared owner.
        let other = [5.0, 15.0, 25.0, 6.0, 16.0, 26.0];

        let mut store = Store::create(None, true).unwrap();
        // Owners 1..=3 add byte-identical data (content-addressed -> one array);
        // owner 4 is distinct.
        add_det(&mut store, 1, "gen", 2, 3, vec![], &scalar);
        add_det(&mut store, 2, "gen", 2, 3, vec![], &scalar);
        add_det(&mut store, 3, "gen", 2, 3, vec![], &scalar);
        add_det(&mut store, 4, "gen", 2, 3, vec![], &other);

        let mut reader = store.build_forecast_reader(forecast_filter()).unwrap();
        // Four components, two unique arrays: four entries, two physical reads.
        assert_eq!(reader.entries().len(), 4);
        assert_eq!(
            reader.slots().len(),
            2,
            "shared forecast collapses to one slot per unique array"
        );

        store
            .forecast_read(&mut reader, t0() + Duration::hours(1))
            .unwrap();

        // Entries 0..=2 (owners 1-3) share one slot and identical window bytes.
        let shared_slot = reader.entries()[0].slot();
        let shared_window = reader.entry_slot(0).window().to_vec();
        for i in 0..3 {
            assert_eq!(reader.entries()[i].slot(), shared_slot);
            assert_eq!(reader.entry_slot(i).window(), shared_window.as_slice());
        }
        // Window k=1 of the shared array = [value(0,1), value(1,1)] = [10, 11].
        assert_eq!(f64_window(reader.entry_slot(0)), vec![10.0, 11.0]);

        // Owner 4 is a distinct slot with its own data (window k=1 = [15, 16]).
        assert_ne!(reader.entries()[3].slot(), shared_slot);
        assert_eq!(f64_window(reader.entry_slot(3)), vec![15.0, 16.0]);
    }

    #[test]
    fn forecast_reader_build_validation() {
        let mut store = Store::create(None, true).unwrap();
        add_det(&mut store, 1, "gen", 2, 3, vec![], &[0.0; 6]);

        // A length is no part of a window timeline.
        assert!(
            store
                .build_forecast_reader(forecast_filter().length(2))
                .unwrap_err()
                .to_string()
                .contains("length")
        );
        // No forecast type in the filter.
        assert!(
            store
                .build_forecast_reader(ListFilter::new().resolution(Duration::hours(1)))
                .is_err()
        );
        // A static type is rejected.
        assert!(
            store
                .build_forecast_reader(
                    ListFilter::new()
                        .time_series_type(TimeSeriesType::SingleTimeSeries)
                        .resolution(Duration::hours(1)),
                )
                .is_err()
        );
        // Missing resolution.
        assert!(
            store
                .build_forecast_reader(
                    ListFilter::new().time_series_type(TimeSeriesType::Deterministic)
                )
                .is_err()
        );
    }

    #[test]
    fn forecast_reader_off_grid_is_an_error() {
        let mut store = Store::create(None, true).unwrap();
        add_det(&mut store, 1, "gen", 2, 3, vec![], &[0.0; 6]);
        let mut reader = store.build_forecast_reader(forecast_filter()).unwrap();
        // Unaligned to the interval.
        assert!(
            store
                .forecast_read(&mut reader, t0() + Duration::minutes(30))
                .is_err()
        );
        // Past the last window (count 3 -> valid 0..=2).
        assert!(
            store
                .forecast_read(&mut reader, t0() + Duration::hours(3))
                .is_err()
        );
    }

    /// A Deterministic reader is abstract: it includes DeterministicSingleTime-
    /// Series, read into windows byte-identical to a real Deterministic with the
    /// same windows. DST window k is the contiguous underlying slice
    /// `[k·interval_steps .. +H]`. Cross-checked disk vs memory.
    #[test]
    fn deterministic_reader_includes_dst_identically() {
        // Underlying SingleTimeSeries: total_len 6, resolution 1h.
        let sts = [10.0, 11.0, 12.0, 13.0, 14.0, 15.0];
        // Real Deterministic whose windows match the DST: value[s, k] = sts[k+s].
        // Shape [H=2, count=5], row-major [s, k].
        let det = [
            10.0, 11.0, 12.0, 13.0, 14.0, // s=0
            11.0, 12.0, 13.0, 14.0, 15.0, // s=1
        ];
        let populate = |store: &mut Store| {
            add_f64(store, 1, "load", &sts);
            add_det(store, 2, "gen", 2, 5, vec![], &det);
            // Derive a DST view for owner 1 from its SingleTimeSeries.
            store
                .transform_single_time_series(
                    Duration::hours(2),
                    Duration::hours(1),
                    None,
                    None,
                    Default::default(),
                )
                .unwrap();
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.h5");
        let mut disk = Store::create(Some(&path), false).unwrap();
        populate(&mut disk);
        let mut mem = Store::create(None, true).unwrap();
        populate(&mut mem);

        let mut rd = disk.build_forecast_reader(forecast_filter()).unwrap();
        let mut rm = mem.build_forecast_reader(forecast_filter()).unwrap();

        // DST (owner 1) + Deterministic (owner 2); the SingleTimeSeries is excluded.
        assert_eq!(rd.entries().len(), 2);
        assert_eq!(rd.count(), 5);
        assert_eq!(
            entry_row(&disk, &rd, 0).time_series_type,
            TimeSeriesType::DeterministicSingleTimeSeries
        );
        assert_eq!(
            entry_row(&disk, &rd, 1).time_series_type,
            TimeSeriesType::Deterministic
        );

        for k in 0..5u32 {
            let at = t0() + Duration::hours(k as i64);
            disk.forecast_read(&mut rd, at).unwrap();
            mem.forecast_read(&mut rm, at).unwrap();
            let dst = rd.entry_slot(0);
            let det_entry = rd.entry_slot(1);
            // DST read identically to Deterministic: same shape and bytes.
            assert_eq!(dst.window_shape(), &[2]);
            assert_eq!(dst.window_shape(), det_entry.window_shape());
            assert_eq!(
                dst.window(),
                det_entry.window(),
                "DST != Deterministic at window {k}"
            );
            // Concrete expectation: window k = [sts[k], sts[k+1]].
            assert_eq!(f64_window(dst), vec![sts[k as usize], sts[k as usize + 1]]);
            // On-disk (packed underlying hyperslab) == in-memory default.
            assert_eq!(dst.window(), rm.entry_slot(0).window());
            assert_eq!(det_entry.window(), rm.entry_slot(1).window());
        }
    }

    /// The batched derived read gathers each slot's own rows when the slots
    /// span several packed pools (two batch-sized `f64` datasets plus an `f32`
    /// one) and sit at different columns of them: every window of every entry
    /// equals the windowed `read_by_id` of the same row, on disk.
    #[test]
    fn derived_windows_batch_across_pools_and_dtypes() {
        use crate::storage::ArrayLocation;
        use crate::store::{AddRequest, ReadWindow};

        let len = 6usize;
        let sts = |owner: i64, dtype: Dtype| {
            let vals: Vec<f64> = (0..len).map(|i| (owner * 100 + i as i64) as f64).collect();
            let data = match dtype {
                Dtype::F64 => TypedArray::from_f64(vec![len], &vals),
                Dtype::F32 => TypedArray::new(
                    Dtype::F32,
                    vec![len],
                    vals.iter()
                        .flat_map(|v| (*v as f32).to_le_bytes())
                        .collect(),
                )
                .unwrap(),
                other => panic!("{other:?}"),
            };
            AddRequest {
                owner_id: owner,
                owner_type: "Generator".into(),
                owner_category: OwnerCategory::Component,
                data: TimeSeriesData::SingleTimeSeries(SingleTimeSeries::new(
                    t0(),
                    Duration::hours(1),
                    data,
                    "load",
                )),
                features: Default::default(),
            }
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.h5");
        let mut store = Store::create(Some(&path), false).unwrap();
        // Three bulk adds, each sized to its batch: two f64 pools and an f32 one.
        store
            .add_time_series_bulk((1..=3).map(|o| sts(o, Dtype::F64)).collect())
            .unwrap();
        store
            .add_time_series_bulk((4..=5).map(|o| sts(o, Dtype::F64)).collect())
            .unwrap();
        store
            .add_time_series_bulk((6..=7).map(|o| sts(o, Dtype::F32)).collect())
            .unwrap();
        store
            .transform_single_time_series(
                Duration::hours(2),
                Duration::hours(1),
                None,
                None,
                Default::default(),
            )
            .unwrap();
        store.flush().unwrap();

        let mut reader = store.build_forecast_reader(forecast_filter()).unwrap();
        assert_eq!(reader.entries().len(), 7);
        let datasets: std::collections::HashSet<String> = reader
            .slots()
            .iter()
            .map(|s| match store.locate_array(s.hash()).unwrap() {
                ArrayLocation::Packed { dataset, .. } => dataset,
                other => panic!("a DST source is packed, got {other:?}"),
            })
            .collect();
        assert_eq!(datasets.len(), 3, "three pools: {datasets:?}");

        for k in 0..reader.count() {
            let at = t0() + Duration::hours(k as i64);
            store.forecast_read(&mut reader, at).unwrap();
            for entry in reader.entries() {
                let slot = reader.entry_slot(entry.slot());
                let TimeSeriesData::Deterministic(det) = store
                    .read_by_id(entry.id(), ReadWindow::from(at).with_count(1))
                    .unwrap()
                else {
                    panic!("a DST reads back as a Deterministic")
                };
                assert_eq!(slot.dtype(), det.data.dtype);
                assert_eq!(slot.window(), &det.data.bytes[..], "window {k}");
                // Concrete: owner o's window k is [o*100 + k, o*100 + k + 1].
                let owner = store
                    .get_metadata_by_id(entry.id())
                    .unwrap()
                    .unwrap()
                    .owner_id as f64;
                let got: Vec<f64> = match slot.dtype() {
                    Dtype::F64 => slot.window_to_vec::<f64>().unwrap(),
                    _ => slot
                        .window_to_vec::<f32>()
                        .unwrap()
                        .into_iter()
                        .map(f64::from)
                        .collect(),
                };
                assert_eq!(
                    got,
                    vec![owner * 100.0 + k as f64, owner * 100.0 + k as f64 + 1.0]
                );
            }
        }
    }

    /// The batched derived read is bytes-in, bytes-out: every dtype, a scalar
    /// or multi-dimensional per-step shape, and each composite element type
    /// (whose rows are wider than one value) round-trips through an on-disk
    /// `ForecastReader` byte-identical to the windowed `read_by_id`. Each
    /// shape lands in a pool of its own, so one read also spans them all.
    #[test]
    fn derived_windows_cover_every_dtype_and_element_type() {
        use crate::store::ReadWindow;

        let len = 7usize;
        fn arr<T: Element + Copy>(
            len: usize,
            element_shape: &[usize],
            f: impl Fn(usize) -> T,
        ) -> TypedArray {
            let per_step: usize = element_shape.iter().product();
            let vals: Vec<T> = (0..len * per_step).map(f).collect();
            let mut shape = vec![len];
            shape.extend_from_slice(element_shape);
            TypedArray::from_slice(shape, &vals).unwrap()
        }
        // (array, declared element type); a scalar's shape may still be dense.
        let cases: Vec<(TypedArray, ElementType)> = vec![
            (
                arr(len, &[], |i| i as f64 + 0.5),
                ElementType::Scalar(Dtype::F64),
            ),
            (
                arr(len, &[3], |i| i as f32),
                ElementType::Scalar(Dtype::F32),
            ),
            (
                arr(len, &[2, 2], |i| -(i as i64)),
                ElementType::Scalar(Dtype::I64),
            ),
            (
                arr(len, &[], |i| i as i32 * 7),
                ElementType::Scalar(Dtype::I32),
            ),
            (
                arr(len, &[2], |i| (i as u64) << 40),
                ElementType::Scalar(Dtype::U64),
            ),
            (
                arr(len, &[3], |i| i % 3 == 0),
                ElementType::Scalar(Dtype::Bool),
            ),
            (
                arr(len, &[2], |i| i as f64),
                ElementType::Tuple {
                    arity: 2,
                    dtype: Dtype::F64,
                },
            ),
            (
                arr(len, &[2], |i| i as f64 * 1.5),
                ElementType::LinearFunction,
            ),
            (
                arr(len, &[3], |i| i as f64 * 2.5),
                ElementType::QuadraticFunction,
            ),
            // `[1 + 2w]` with w = 2: n, x1, y1, x2, y2.
            (
                arr(len, &[5], |i| if i % 5 == 0 { 2.0 } else { i as f64 }),
                ElementType::PiecewiseLinear,
            ),
            // `[2w]` with w = 2: n, x1, x2, y1.
            (
                arr(len, &[4], |i| if i % 4 == 0 { 2.0 } else { i as f64 }),
                ElementType::PiecewiseStep,
            ),
        ];

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.h5");
        let mut store = Store::create(Some(&path), false).unwrap();
        for (owner, (data, element_type)) in cases.iter().enumerate() {
            store
                .add_time_series(
                    owner as i64 + 1,
                    "Generator",
                    OwnerCategory::Component,
                    TimeSeriesData::SingleTimeSeries(
                        SingleTimeSeries::new(t0(), Duration::hours(1), data.clone(), "load")
                            .with_element_type(*element_type),
                    ),
                    Default::default(),
                )
                .unwrap();
        }
        store
            .transform_single_time_series(
                Duration::hours(3),
                Duration::hours(2),
                None,
                None,
                Default::default(),
            )
            .unwrap();
        store.flush().unwrap();

        let mut reader = store.build_forecast_reader(forecast_filter()).unwrap();
        assert_eq!(reader.entries().len(), cases.len());
        assert_eq!(reader.count(), 3, "windows at steps 0, 2, 4");
        for k in 0..reader.count() {
            let at = t0() + Duration::hours(2 * k as i64);
            store.forecast_read(&mut reader, at).unwrap();
            for entry in reader.entries() {
                let slot = reader.entry_slot(entry.slot());
                let row = store.get_metadata_by_id(entry.id()).unwrap().unwrap();
                let (data, element_type) = &cases[row.owner_id as usize - 1];
                assert_eq!(slot.element_type(), *element_type);
                let TimeSeriesData::Deterministic(det) = store
                    .read_by_id(entry.id(), ReadWindow::from(at).with_count(1))
                    .unwrap()
                else {
                    panic!("a DST reads back as a Deterministic")
                };
                assert_eq!(
                    slot.window(),
                    &det.data.bytes[..],
                    "window {k} of {element_type:?}"
                );
                // And against the source itself: steps 2k..2k+3 of the array.
                let step = data.bytes.len() / len;
                assert_eq!(
                    slot.window(),
                    &data.bytes[2 * k * step..(2 * k + 3) * step],
                    "window {k} of {element_type:?}"
                );
            }
        }
    }

    // ---- Oracle cross-checks against get_time_series ----------------------
    //
    // The strongest correctness check: a reader's bytes must equal what the
    // independent, separately-tested `get_time_series` path returns for the
    // same series at the same timestamp / window. These run on-disk so they
    // exercise the HDF5 hyperslab overrides.

    /// Encode `vals` into `dtype`'s little-endian bytes for a typed array.
    fn typed_from(dtype: Dtype, shape: Vec<usize>, vals: &[f64]) -> TypedArray {
        let mut bytes = Vec::new();
        for &v in vals {
            match dtype {
                Dtype::F64 => bytes.extend_from_slice(&v.to_le_bytes()),
                Dtype::F32 => bytes.extend_from_slice(&(v as f32).to_le_bytes()),
                Dtype::I64 => bytes.extend_from_slice(&(v as i64).to_le_bytes()),
                Dtype::I32 => bytes.extend_from_slice(&(v as i32).to_le_bytes()),
                Dtype::I16 => bytes.extend_from_slice(&(v as i16).to_le_bytes()),
                Dtype::I8 => bytes.extend_from_slice(&(v as i8).to_le_bytes()),
                Dtype::U64 => bytes.extend_from_slice(&(v as u64).to_le_bytes()),
                Dtype::U32 => bytes.extend_from_slice(&(v as u32).to_le_bytes()),
                Dtype::U16 => bytes.extend_from_slice(&(v as u16).to_le_bytes()),
                Dtype::U8 => bytes.extend_from_slice(&(v as u8).to_le_bytes()),
                Dtype::Bool => bytes.push(if v != 0.0 { 1 } else { 0 }),
            }
        }
        TypedArray::new(dtype, shape, bytes).unwrap()
    }

    fn distinct(base: f64, n: usize) -> Vec<f64> {
        (0..n).map(|k| base + k as f64).collect()
    }

    /// Every dtype × element-shape × timestamp: static reader bytes must equal
    /// `get_time_series` (full series, indexed at the same step).
    #[test]
    fn static_reader_matches_get_time_series_all_dtypes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.h5");
        let mut store = Store::create(Some(&path), false).unwrap();
        let length = 5usize;
        let res = Duration::hours(1);
        let dtypes = [
            Dtype::F64,
            Dtype::F32,
            Dtype::I64,
            Dtype::I32,
            Dtype::U64,
            Dtype::Bool,
        ];
        let shapes: [Vec<usize>; 3] = [vec![], vec![2], vec![2, 3]];
        let mut owner = 1i64;
        for &dt in &dtypes {
            for esh in &shapes {
                let ecount: usize = esh.iter().product::<usize>().max(1);
                // Distinct values per (timestep, element) to catch any stride bug.
                let vals = distinct(owner as f64 * 1000.0, length * ecount);
                let mut shape = vec![length];
                shape.extend_from_slice(esh);
                let ts = SingleTimeSeries::new(t0(), res, typed_from(dt, shape, &vals), "v");
                store
                    .add_time_series(
                        owner,
                        "Gen",
                        OwnerCategory::Component,
                        TimeSeriesData::SingleTimeSeries(ts),
                        Default::default(),
                    )
                    .unwrap();
                owner += 1;
            }
        }

        let mut reader = store
            .build_static_reader(ListFilter::new().resolution(res))
            .unwrap();
        // Oracle: full series bytes per owner, read by the same ids the reader
        // laid its columns out with.
        let mut full: HashMap<i64, Vec<u8>> = HashMap::new();
        for g in reader.groups() {
            for id in g.ids() {
                let owner = store.get_metadata_by_id(*id).unwrap().unwrap().owner_id;
                match store.read_by_id(*id, crate::ReadWindow::full()).unwrap() {
                    TimeSeriesData::SingleTimeSeries(s) => {
                        full.insert(owner, s.data.bytes);
                    }
                    other => panic!("expected SingleTimeSeries, got {other:?}"),
                }
            }
        }
        // 6 dtypes × 3 shapes = 18 columns spread over groups.
        assert_eq!(
            reader
                .groups()
                .iter()
                .map(|g| g.num_columns())
                .sum::<usize>(),
            18
        );

        for i in 0..length {
            store
                .static_read(&mut reader, t0() + res * (i as i32))
                .unwrap();
            for g in reader.groups() {
                let eb = g.element_shape().iter().product::<usize>().max(1) * g.dtype().size();
                let vals = g.values();
                for (j, id) in g.ids().iter().enumerate() {
                    let owner = store.get_metadata_by_id(*id).unwrap().unwrap().owner_id;
                    let col = &vals[j * eb..(j + 1) * eb];
                    let oracle = &full[&owner];
                    assert_eq!(
                        col,
                        &oracle[i * eb..(i + 1) * eb],
                        "owner {owner} dtype {:?} shape {:?} index {i}",
                        g.dtype(),
                        g.element_shape()
                    );
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn add_prob(
        store: &mut Store,
        owner: i64,
        name: &str,
        h: usize,
        count: usize,
        p: usize,
        eshape: Vec<usize>,
        vals: &[f64],
    ) {
        let mut shape = vec![p, h, count];
        shape.extend_from_slice(&eshape);
        let percentiles: Vec<f64> = (1..=p).map(|i| i as f64 / (p as f64 + 1.0)).collect();
        let prob = Probabilistic::new(
            t0(),
            Duration::hours(1),
            Duration::hours(h as i64),
            Duration::hours(1),
            count,
            percentiles,
            TypedArray::from_f64(shape, vals),
            name,
        )
        .unwrap();
        store
            .add_time_series(
                owner,
                "Gen",
                OwnerCategory::Component,
                TimeSeriesData::Probabilistic(prob),
                Default::default(),
            )
            .unwrap();
    }

    #[allow(clippy::too_many_arguments)]
    fn add_scen(
        store: &mut Store,
        owner: i64,
        name: &str,
        h: usize,
        count: usize,
        sc: usize,
        eshape: Vec<usize>,
        vals: &[f64],
    ) {
        let mut shape = vec![sc, h, count];
        shape.extend_from_slice(&eshape);
        let scen = Scenarios::new(
            t0(),
            Duration::hours(1),
            Duration::hours(h as i64),
            Duration::hours(1),
            count,
            sc,
            TypedArray::from_f64(shape, vals),
            name,
        )
        .unwrap();
        store
            .add_time_series(
                owner,
                "Gen",
                OwnerCategory::Component,
                TimeSeriesData::Scenarios(scen),
                Default::default(),
            )
            .unwrap();
    }

    fn forecast_bytes(d: &TimeSeriesData) -> Vec<u8> {
        match d {
            TimeSeriesData::Deterministic(x) => x.data.bytes.clone(),
            TimeSeriesData::Probabilistic(x) => x.data.bytes.clone(),
            TimeSeriesData::Scenarios(x) => x.data.bytes.clone(),
            other => panic!("not a forecast: {other:?}"),
        }
    }

    /// Every forecast type (Deterministic, Probabilistic, Scenarios, DST) and
    /// every window: reader window bytes must equal a single-window
    /// `get_time_series` (whose count axis is length 1, so its bytes are exactly
    /// the window). Covers the count-axis-2 layouts (Prob/Scen) and multidim E.
    #[test]
    fn forecast_reader_matches_get_time_series_all_types() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.h5");
        let mut store = Store::create(Some(&path), false).unwrap();
        let res = Duration::hours(1);
        let ivl = Duration::hours(1);
        let (h, count) = (2usize, 4usize);

        add_det(
            &mut store,
            1,
            "d0",
            h,
            count,
            vec![],
            &distinct(1000.0, h * count),
        );
        add_det(
            &mut store,
            2,
            "d1",
            h,
            count,
            vec![2],
            &distinct(2000.0, h * count * 2),
        );
        add_prob(
            &mut store,
            3,
            "p0",
            h,
            count,
            3,
            vec![],
            &distinct(3000.0, 3 * h * count),
        );
        add_prob(
            &mut store,
            4,
            "p1",
            h,
            count,
            3,
            vec![2],
            &distinct(4000.0, 3 * h * count * 2),
        );
        add_scen(
            &mut store,
            5,
            "sc0",
            h,
            count,
            2,
            vec![],
            &distinct(5000.0, 2 * h * count),
        );
        add_scen(
            &mut store,
            6,
            "sc1",
            h,
            count,
            2,
            vec![2],
            &distinct(6000.0, 2 * h * count * 2),
        );
        // DST owner 7: underlying length (count-1)*interval_steps + H = 3*1 + 2 = 5.
        add_f64(&mut store, 7, "load", &distinct(7000.0, 5));
        store
            .transform_single_time_series(
                Duration::hours(h as i64),
                ivl,
                None,
                None,
                Default::default(),
            )
            .unwrap();

        for ts_type in [
            TimeSeriesType::Deterministic, // abstract -> Deterministic + DST
            TimeSeriesType::Probabilistic,
            TimeSeriesType::Scenarios,
        ] {
            let mut reader = store
                .build_forecast_reader(ListFilter::new().time_series_type(ts_type).resolution(res))
                .unwrap();
            assert!(!reader.entries().is_empty());
            for w in 0..count {
                let t_w = t0() + ivl * (w as i32);
                store.forecast_read(&mut reader, t_w).unwrap();
                for i in 0..reader.entries().len() {
                    let id = reader.entries()[i].id();
                    let owner = store.get_metadata_by_id(id).unwrap().unwrap().owner_id;
                    let window = store
                        .read_by_ids_range(&[id], (t_w, t_w + ivl).into())
                        .map(|mut v| v.remove(0))
                        .unwrap();
                    assert_eq!(
                        reader.entry_slot(i).window(),
                        forecast_bytes(&window).as_slice(),
                        "type {ts_type:?} owner {owner} window {w}"
                    );
                }
            }
        }
    }

    /// More than DEFAULT_COLS_PER_DATASET series in one group spill into a second
    /// packed dataset; the row read must gather across the dataset boundary.
    /// A single `add_time_series` fills a slot of a shared default-width dataset,
    /// which spills once full (a managed bulk batch
    /// would instead size one dataset to the batch).
    #[test]
    fn static_reader_spans_spilled_datasets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spill.h5");
        let mut store = Store::create(Some(&path), false).unwrap();
        let res = Duration::hours(1);
        let length = 3usize;
        let n = 1001i64; // > DEFAULT_COLS_PER_DATASET (1000) -> two datasets
        for owner in 1..=n {
            let vals = distinct(owner as f64 * 10.0, length);
            let ts =
                SingleTimeSeries::new(t0(), res, TypedArray::from_f64(vec![length], &vals), "v");
            store
                .add_time_series(
                    owner,
                    "Gen",
                    OwnerCategory::Component,
                    TimeSeriesData::SingleTimeSeries(ts),
                    Default::default(),
                )
                .unwrap();
        }

        let mut reader = store
            .build_static_reader(ListFilter::new().resolution(res))
            .unwrap();
        assert_eq!(reader.groups().len(), 1);
        assert_eq!(reader.groups()[0].num_columns(), n as usize);

        for i in 0..length {
            store
                .static_read(&mut reader, t0() + res * (i as i32))
                .unwrap();
            let g = &reader.groups()[0];
            let vals = g.values();
            for j in 0..g.num_columns() {
                let got = f64::from_le_bytes(vals[j * 8..j * 8 + 8].try_into().unwrap());
                assert_eq!(got, col_owner(&store, g, j) as f64 * 10.0 + i as f64);
            }
        }
    }

    #[test]
    fn timestamps_iterator_agrees_with_index_at() {
        let mut store = Store::create(None, true).unwrap();
        add_f64(&mut store, 1, "load", &[10.0, 11.0, 12.0, 13.0]);
        let reader = store
            .build_static_reader(ListFilter::new().resolution(Duration::hours(1)))
            .unwrap();

        let stamps: Vec<_> = reader.timestamps().collect();
        assert_eq!(stamps.len(), 4);
        for (i, t) in stamps.iter().enumerate() {
            assert_eq!(reader.index_at(*t).unwrap(), i);
            assert_eq!(reader.timestamp_at(i).unwrap(), *t);
        }
        // Out-of-bounds index errors.
        assert!(reader.timestamp_at(4).is_err());
    }

    #[test]
    fn timestamps_iterator_on_months_grid() {
        let mut store = Store::create(None, true).unwrap();
        // 3-month calendar grid from t0.
        let ts = SingleTimeSeries::new(
            t0(),
            Period::Months(1),
            TypedArray::from_f64(vec![3], &[1.0, 2.0, 3.0]),
            "monthly",
        );
        store
            .add_time_series(
                1,
                "Gen",
                OwnerCategory::Component,
                TimeSeriesData::SingleTimeSeries(ts),
                Default::default(),
            )
            .unwrap();

        let reader = store
            .build_static_reader(ListFilter::new().resolution(Period::Months(1)))
            .unwrap();
        let stamps: Vec<_> = reader.timestamps().collect();
        assert_eq!(
            stamps,
            vec![
                t0(),
                t0() + Duration::days(31), // Jan -> Feb (2030-02-01)
                t0() + Duration::days(31 + 28),
            ]
        );
        for (i, t) in stamps.iter().enumerate() {
            assert_eq!(reader.index_at(*t).unwrap(), i);
        }
    }

    #[test]
    fn values_to_vec_typed_decode() {
        let mut store = Store::create(None, true).unwrap();
        add_f64(&mut store, 1, "load", &[10.0, 11.0, 12.0, 13.0]);
        add_i64(&mut store, 2, "count", &[100, 101, 102, 103]);
        let mut reader = store
            .build_static_reader(ListFilter::new().resolution(Duration::hours(1)))
            .unwrap();
        store
            .static_read(&mut reader, t0() + Duration::hours(2))
            .unwrap();

        let f = &reader.groups()[0];
        assert_eq!(f.values_to_vec::<f64>().unwrap(), vec![12.0]);
        // Wrong dtype errors.
        assert!(f.values_to_vec::<i64>().is_err());

        let i = &reader.groups()[1];
        assert_eq!(i.values_to_vec::<i64>().unwrap(), vec![102]);
    }

    #[test]
    fn window_to_vec_typed_decode() {
        let mut store = Store::create(None, true).unwrap();
        add_det(
            &mut store,
            1,
            "gen",
            2,
            3,
            vec![],
            &[0.0, 10.0, 20.0, 1.0, 11.0, 21.0],
        );
        let mut reader = store.build_forecast_reader(forecast_filter()).unwrap();
        store
            .forecast_read(&mut reader, t0() + Duration::hours(1))
            .unwrap();
        let slot = reader.entry_slot(0);
        // Window k=1 = [10, 11].
        assert_eq!(slot.window_to_vec::<f64>().unwrap(), vec![10.0, 11.0]);
        assert!(slot.window_to_vec::<i64>().is_err());
    }

    /// A reader pins one resolution: series at other resolutions are excluded
    /// (pulling them in would violate the uniform-grid invariant).
    #[test]
    fn static_reader_scopes_to_one_resolution() {
        let mut store = Store::create(None, true).unwrap();
        add_f64(&mut store, 1, "load", &[1.0, 2.0, 3.0, 4.0]); // 1h
        add_f64(&mut store, 2, "load", &[5.0, 6.0, 7.0, 8.0]); // 1h
        let two_hour = SingleTimeSeries::new(
            t0(),
            Duration::hours(2),
            TypedArray::from_f64(vec![4], &[9.0, 10.0, 11.0, 12.0]),
            "load",
        );
        store
            .add_time_series(
                3,
                "Gen",
                OwnerCategory::Component,
                TimeSeriesData::SingleTimeSeries(two_hour),
                Default::default(),
            )
            .unwrap();

        let reader = store
            .build_static_reader(ListFilter::new().resolution(Duration::hours(1)))
            .unwrap();
        let owners: Vec<i64> = reader
            .groups()
            .iter()
            .flat_map(|g| (0..g.num_columns()).map(|j| col_owner(&store, g, j)))
            .collect();
        assert_eq!(owners, vec![1, 2], "the 2h series must be excluded");
    }
}
