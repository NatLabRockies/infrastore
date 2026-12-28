//! Outputs that a program writes while it runs, such as the values of each solve of a simulation,
//! in one HDF5 file.
//!
//! A file has groups, and a group has a number of **records** that is known from the start. Every
//! append writes one record of all arrays of the group. What a record is, is up to the caller: one
//! time step with a value per component, or one solve with a value per step and component.
//!
//! This is not a [`crate::Store`]. There is no catalog and no content addressing, and records are
//! filled in place. An array that exists already as a whole belongs in a `Store`.
//!
//! ```text
//! /                              attribute `output_format`
//! /<group>                       attributes `records`, `finished`, and those of the caller
//!   axes/<records axis>/timestamps       i64, milliseconds since 1970 in UTC
//!   axes/<axis>/labels                   rows, or rows x columns if the axis has ids
//!   axes/<axis>/ids                      rows x columns
//!   datasets/<array>                     f64, records x ...; attributes `axes`, and those of the caller
//!   tables/<table>/<column>              one value per row; attributes of the caller
//! ```
//!
//! The groups `axes`, `datasets` and `tables` are laid out as in the outputs files of
//! InfrastructureSystems.jl. The attributes are not in those, which have a JSON document instead.

use std::collections::BTreeSet;
use std::ops::Range;
use std::path::Path;

use chrono::{DateTime, Utc};
use hdf5_metno as h5;

use h5::types::VarLenUnicode;
use h5::{Dataset, File, Group, H5Type, Location};

use crate::error::{Result, TimeSeriesError};
use crate::storage::common::MAX_CHUNK_BYTES;
use crate::storage::hdf5::{map_h5, sel};
use crate::types::array::TypedArray;

/// Raise it when a file of before can no longer be read.
const FORMAT: i64 = 1;
const FORMAT_ATTR: &str = "output_format";
const RECORDS_ATTR: &str = "records";
const FINISHED_ATTR: &str = "finished";
const AXES_ATTR: &str = "axes";
/// Of DEFLATE, after the byte shuffle, as in a `Store`.
const COMPRESSION: u8 = 3;
/// What HDF5 does with every array, in this order.
pub const FILTERS: [&str; 2] = ["shuffle", "deflate:3"];

fn invalid(why: String) -> TimeSeriesError {
    TimeSeriesError::InvalidParameter(why)
}

/// One dimension of the arrays of a group. Arrays refer to it by name, and can share it.
#[derive(Debug, Clone, PartialEq)]
pub struct Axis {
    name: String,
    rows: AxisRows,
}

#[derive(Debug, Clone, PartialEq)]
enum AxisRows {
    Length(usize),
    Labels(Vec<String>),
    /// Both row by row, with this many columns.
    Entities {
        columns: usize,
        ids: Vec<i64>,
        labels: Vec<String>,
    },
}

impl Axis {
    /// Positions without names, such as the steps of a horizon.
    pub fn length(name: impl Into<String>, length: usize) -> Self {
        let rows = AxisRows::Length(length);
        Self {
            name: name.into(),
            rows,
        }
    }

    /// One label per row, all different.
    pub fn labels(name: impl Into<String>, labels: Vec<String>) -> Self {
        let rows = AxisRows::Labels(labels);
        Self {
            name: name.into(),
            rows,
        }
    }

    /// Rows of one or more entities, such as a generator, or a reserve and a generator. `ids` and
    /// `labels` have `columns` entries for each row, row by row. No two rows have the same ids.
    pub fn entities(
        name: impl Into<String>,
        columns: usize,
        ids: Vec<i64>,
        labels: Vec<String>,
    ) -> Self {
        let rows = AxisRows::Entities {
            columns,
            ids,
            labels,
        };
        Self {
            name: name.into(),
            rows,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn len(&self) -> usize {
        match &self.rows {
            AxisRows::Length(length) => *length,
            AxisRows::Labels(labels) => labels.len(),
            AxisRows::Entities { columns, ids, .. } => ids.len() / (*columns).max(1),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The labels of a row: one, or one per column. Nothing if the axis has no labels or no such
    /// row.
    pub fn row_labels(&self, row: usize) -> &[String] {
        match &self.rows {
            AxisRows::Length(_) => &[],
            AxisRows::Labels(labels) => labels.get(row..row + 1).unwrap_or_default(),
            AxisRows::Entities {
                columns, labels, ..
            } => labels
                .get(row * columns..(row + 1) * columns)
                .unwrap_or_default(),
        }
    }

    /// The ids of a row, one per column. Nothing if the axis has no ids or no such row.
    pub fn row_ids(&self, row: usize) -> &[i64] {
        match &self.rows {
            AxisRows::Entities { columns, ids, .. } => ids
                .get(row * columns..(row + 1) * columns)
                .unwrap_or_default(),
            _ => &[],
        }
    }

    /// The first row with these labels, one per column.
    pub fn position(&self, labels: &[&str]) -> Option<usize> {
        if labels.is_empty() {
            return None;
        }
        (0..self.len()).find(|&row| self.row_labels(row) == labels)
    }

    fn check(&self) -> Result<()> {
        let name = &self.name;
        check_name("axis", name)?;
        let is_unique = match &self.rows {
            AxisRows::Length(_) => true,
            AxisRows::Labels(labels) => {
                labels.iter().collect::<BTreeSet<_>>().len() == labels.len()
            }
            AxisRows::Entities {
                columns,
                ids,
                labels,
            } => {
                if *columns == 0 || ids.len() % columns != 0 || ids.len() != labels.len() {
                    return Err(invalid(format!(
                        "axis '{name}' has {} ids and {} labels for {columns} columns",
                        ids.len(),
                        labels.len()
                    )));
                }
                ids.chunks(*columns).collect::<BTreeSet<_>>().len() == self.len()
            }
        };
        if !is_unique {
            return Err(invalid(format!("axis '{name}' has the same row twice")));
        }
        Ok(())
    }

    fn write(&self, axes: &Group) -> Result<()> {
        let group = axes.create_group(&self.name).map_err(map_h5)?;
        match &self.rows {
            AxisRows::Length(length) => {
                write_attribute(&group, "length", &Attribute::I64(*length as i64))?
            }
            AxisRows::Labels(labels) => {
                write_data(&group, "labels", &[labels.len()], &vlen(labels)?)?
            }
            AxisRows::Entities {
                columns,
                ids,
                labels,
            } => {
                let shape = [self.len(), *columns];
                write_data(&group, "ids", &shape, ids)?;
                write_data(&group, "labels", &shape, &vlen(labels)?)?;
            }
        }
        Ok(())
    }

    fn read(axes: &Group, name: &str) -> Result<Self> {
        let group = axes.group(name).map_err(map_h5)?;
        let labels = || -> Result<Vec<String>> { read_strings(&dataset(&group, "labels")?) };
        let rows = if group.link_exists("ids") {
            let ids = dataset(&group, "ids")?;
            AxisRows::Entities {
                columns: ids.shape()[1],
                ids: ids.read_raw().map_err(map_h5)?,
                labels: labels()?,
            }
        } else if group.link_exists("labels") {
            AxisRows::Labels(labels()?)
        } else if group.link_exists("timestamps") {
            AxisRows::Length(dataset(&group, "timestamps")?.size())
        } else {
            match read_attribute(&group, "length")? {
                Some(Attribute::I64(length)) => AxisRows::Length(length as usize),
                _ => return Err(damaged(format!("axis '{name}' has no length"))),
            }
        };
        Ok(Self {
            name: name.into(),
            rows,
        })
    }
}

/// A fact about a group or an array, which this crate keeps and does not interpret.
#[derive(Debug, Clone, PartialEq)]
pub enum Attribute {
    Str(String),
    F64(f64),
    I64(i64),
}

impl From<&str> for Attribute {
    fn from(value: &str) -> Self {
        Self::Str(value.into())
    }
}

impl From<f64> for Attribute {
    fn from(value: f64) -> Self {
        Self::F64(value)
    }
}

impl From<i64> for Attribute {
    fn from(value: i64) -> Self {
        Self::I64(value)
    }
}

type Attributes = Vec<(String, Attribute)>;

/// An array to fill. Its first dimension is the records of its group.
#[derive(Debug, Clone, PartialEq)]
pub struct OutputArray {
    name: String,
    axes: Vec<String>,
    attributes: Attributes,
}

impl OutputArray {
    /// `axes` are the names of the dimensions of one record. Without any, a record is one number.
    pub fn new(name: impl Into<String>, axes: &[&str]) -> Self {
        Self {
            name: name.into(),
            axes: axes.iter().map(|axis| axis.to_string()).collect(),
            attributes: vec![],
        }
    }

    #[must_use]
    pub fn attribute(mut self, name: impl Into<String>, value: impl Into<Attribute>) -> Self {
        self.attributes.push((name.into(), value.into()));
        self
    }
}

/// The type of a column of a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnType {
    F64,
    I64,
    /// In the file, a byte that is 0 or 1
    Bool,
    Str,
}

/// Values of a column of a table.
#[derive(Debug, Clone, PartialEq)]
pub enum Column {
    F64(Vec<f64>),
    I64(Vec<i64>),
    Bool(Vec<bool>),
    Str(Vec<String>),
}

impl Column {
    pub fn len(&self) -> usize {
        match self {
            Self::F64(v) => v.len(),
            Self::I64(v) => v.len(),
            Self::Bool(v) => v.len(),
            Self::Str(v) => v.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn column_type(&self) -> ColumnType {
        match self {
            Self::F64(_) => ColumnType::F64,
            Self::I64(_) => ColumnType::I64,
            Self::Bool(_) => ColumnType::Bool,
            Self::Str(_) => ColumnType::Str,
        }
    }
}

/// Columns of the same length and of any type. Rows that are not written are NaN, 0, false or "".
#[derive(Debug, Clone, PartialEq)]
pub struct OutputTable {
    name: String,
    rows: usize,
    columns: Vec<(String, ColumnType)>,
    /// With the name of the column first
    attributes: Vec<(String, Attributes)>,
}

impl OutputTable {
    pub fn new(name: impl Into<String>, rows: usize, columns: &[(&str, ColumnType)]) -> Self {
        Self {
            name: name.into(),
            rows,
            columns: columns.iter().map(|(n, t)| (n.to_string(), *t)).collect(),
            attributes: vec![],
        }
    }

    /// Attributes of one column, such as its units.
    #[must_use]
    pub fn column_attributes(mut self, column: &str, attributes: &[(&str, Attribute)]) -> Self {
        let attributes = attributes.iter().map(|(n, v)| (n.to_string(), v.clone()));
        self.attributes.push((column.into(), attributes.collect()));
        self
    }
}

/// All that a group has. Its size cannot change afterwards.
#[derive(Debug, Clone, PartialEq)]
pub struct OutputGroup {
    records: String,
    times: Vec<DateTime<Utc>>,
    axes: Vec<Axis>,
    arrays: Vec<OutputArray>,
    tables: Vec<OutputTable>,
    attributes: Attributes,
    records_per_chunk: Option<usize>,
}

impl OutputGroup {
    /// `records` is the name of the axis of the records, such as "time", and `times` has one entry
    /// for each of them.
    pub fn new(records: impl Into<String>, times: Vec<DateTime<Utc>>) -> Self {
        Self {
            records: records.into(),
            times,
            axes: vec![],
            arrays: vec![],
            tables: vec![],
            attributes: vec![],
            records_per_chunk: None,
        }
    }

    #[must_use]
    pub fn axis(mut self, axis: Axis) -> Self {
        self.axes.push(axis);
        self
    }

    #[must_use]
    pub fn array(mut self, array: OutputArray) -> Self {
        self.arrays.push(array);
        self
    }

    #[must_use]
    pub fn table(mut self, table: OutputTable) -> Self {
        self.tables.push(table);
        self
    }

    #[must_use]
    pub fn attribute(mut self, name: impl Into<String>, value: impl Into<Attribute>) -> Self {
        self.attributes.push((name.into(), value.into()));
        self
    }

    /// How many records are kept in memory, and then compressed and written together. By default,
    /// as many as make a chunk of 1 MiB of the largest array.
    #[must_use]
    pub fn records_per_chunk(mut self, records: usize) -> Self {
        self.records_per_chunk = Some(records);
        self
    }

    /// The dimensions of one record.
    fn record_shape(&self, array: &OutputArray) -> Result<Vec<usize>> {
        let length = |name: &String| {
            let axis = self.axes.iter().find(|axis| axis.name == *name);
            axis.map(Axis::len).ok_or_else(|| {
                invalid(format!(
                    "array '{}' has axis '{name}', which the group does not have",
                    array.name
                ))
            })
        };
        array.axes.iter().map(length).collect()
    }

    fn check(&self) -> Result<()> {
        if self.times.is_empty() {
            return Err(invalid("a group needs at least one record".into()));
        }
        if self.records_per_chunk == Some(0) {
            return Err(invalid("a chunk needs at least one record".into()));
        }
        check_name("axis", &self.records)?;
        self.axes.iter().try_for_each(Axis::check)?;
        let axes = self.axes.iter().map(|axis| &axis.name);
        check_unique("axis", axes.chain([&self.records]))?;
        check_unique("array", self.arrays.iter().map(|array| &array.name))?;
        check_unique("table", self.tables.iter().map(|table| &table.name))?;
        let reserved = [RECORDS_ATTR, FINISHED_ATTR];
        check_attributes(&self.attributes, &reserved)?;
        for array in &self.arrays {
            check_name("array", &array.name)?;
            check_unique("axis of an array", array.axes.iter())?;
            check_attributes(&array.attributes, &[AXES_ATTR])?;
            self.record_shape(array)?;
        }
        for table in &self.tables {
            check_name("table", &table.name)?;
            for (name, _) in &table.columns {
                check_name("column", name)?;
            }
            check_unique("column", table.columns.iter().map(|(name, _)| name))?;
            check_unique(
                "column with attributes",
                table.attributes.iter().map(|(name, _)| name),
            )?;
            for (column, attributes) in &table.attributes {
                if !table.columns.iter().any(|(name, _)| name == column) {
                    return Err(invalid(format!(
                        "table '{}' has no column '{column}'",
                        table.name
                    )));
                }
                check_attributes(attributes, &[])?;
            }
        }
        Ok(())
    }
}

/// A file of outputs: see the [module](self).
///
/// ```
/// # use infrastore_core::output::*;
/// # use chrono::{DateTime, TimeDelta, Utc};
/// # let directory = tempfile::tempdir()?;
/// # let path = directory.path().join("outputs.h5");
/// # let start: DateTime<Utc> = "2024-01-01T00:00:00Z".parse()?;
/// // One value per component and time step
/// let times = (0..24).map(|hour| start + TimeDelta::hours(hour)).collect();
/// let units = Axis::labels("unit", vec!["gen1".into(), "gen2".into()]);
/// let power = OutputArray::new("power", &["unit"]).attribute("units", "MW");
/// let group = OutputGroup::new("time", times).axis(units).array(power);
///
/// let store = OutputStore::create(&path)?;
/// let mut run = store.create_group("run", group)?;
/// for hour in 0..24 {
///     run.append(&[&[hour as f64, 50.0]])?;
/// }
/// run.flush()?;
/// drop((run, store));
///
/// let run = OutputStore::open(&path)?.group("run")?;
/// let unit = run.axis("unit")?.position(&["gen1"]).unwrap();
/// let gen1 = run.read("power", &[("time", 0..3), ("unit", unit..unit + 1)])?;
/// assert_eq!(gen1.shape, [3, 1]);
/// assert_eq!(gen1.to_f64_vec()?, [0.0, 1.0, 2.0]);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct OutputStore {
    file: File,
}

impl OutputStore {
    /// Make a new file. An existing one is an error, not replaced.
    pub fn create(path: impl AsRef<Path>) -> Result<Self> {
        let file = File::create_excl(path).map_err(map_h5)?;
        write_attribute(&file, FORMAT_ATTR, &Attribute::I64(FORMAT))?;
        file.flush().map_err(map_h5)?;
        Ok(Self { file })
    }

    /// Open a file to read it, also one of a run that did not finish.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let file = File::open(path).map_err(map_h5)?;
        match read_attribute(&file, FORMAT_ATTR)? {
            Some(Attribute::I64(FORMAT)) => Ok(Self { file }),
            Some(Attribute::I64(other)) => Err(invalid(format!(
                "{} has format {other} of output files, and this version reads {FORMAT}",
                path.display()
            ))),
            _ => Err(invalid(format!(
                "{} is not a file of outputs",
                path.display()
            ))),
        }
    }

    /// Make a group with everything in it at its full size. Several can be filled at the same
    /// time. Nothing is written if the definition has a mistake.
    pub fn create_group(&self, name: &str, group: OutputGroup) -> Result<OutputWriter> {
        check_name("group", name)?;
        group.check()?;
        if self.file.link_exists(name) {
            return Err(invalid(format!("the file already has a group '{name}'")));
        }
        OutputWriter::create(&self.file, name, group)
    }

    pub fn groups(&self) -> Result<Vec<String>> {
        self.file.member_names().map_err(map_h5)
    }

    pub fn group(&self, name: &str) -> Result<OutputReader> {
        let group = self.file.group(name).map_err(map_h5)?;
        let count = |name| match read_attribute(&group, name)? {
            Some(Attribute::I64(count)) => Ok(count as usize),
            _ => Err(damaged(format!("a group has no attribute '{name}'"))),
        };
        Ok(OutputReader {
            records: count(RECORDS_ATTR)?,
            finished: count(FINISHED_ATTR)?,
            group,
        })
    }
}

/// Fills the arrays and tables of one group.
///
/// Records are kept in memory until there are enough for a chunk. Then, on [`Self::flush`] and
/// when this is dropped, they go to the file. A process that crashes loses those that were not
/// flushed, and the file says how many records it has.
pub struct OutputWriter {
    file: File,
    group: Group,
    arrays: Vec<ArrayWriter>,
    tables: Vec<OutputTable>,
    records: usize,
    records_per_chunk: usize,
    /// In the file
    finished: usize,
    /// In memory
    pending: usize,
}

struct ArrayWriter {
    name: String,
    dataset: Dataset,
    record_shape: Vec<usize>,
    pending: Vec<f64>,
}

impl OutputWriter {
    fn create(file: &File, name: &str, definition: OutputGroup) -> Result<Self> {
        let records = definition.times.len();
        let shapes: Vec<Vec<usize>> = definition
            .arrays
            .iter()
            .map(|array| definition.record_shape(array))
            .collect::<Result<_>>()?;
        let largest = shapes.iter().map(|s| s.iter().product::<usize>()).max();
        let bytes = largest.unwrap_or(0).max(1) * size_of::<f64>();
        let records_per_chunk = definition
            .records_per_chunk
            .unwrap_or(MAX_CHUNK_BYTES / bytes)
            .clamp(1, records);

        let group = file.create_group(name).map_err(map_h5)?;
        write_attributes(&group, &definition.attributes)?;
        write_attribute(&group, RECORDS_ATTR, &Attribute::I64(records as i64))?;
        write_attribute(&group, FINISHED_ATTR, &Attribute::I64(0))?;

        let axes = group.create_group("axes").map_err(map_h5)?;
        let own = axes.create_group(&definition.records).map_err(map_h5)?;
        let times: Vec<i64> = definition
            .times
            .iter()
            .map(DateTime::timestamp_millis)
            .collect();
        write_data(&own, "timestamps", &[records], &times)?;
        for axis in &definition.axes {
            axis.write(&axes)?;
        }

        let datasets = group.create_group("datasets").map_err(map_h5)?;
        let mut arrays = vec![];
        for (array, record_shape) in definition.arrays.into_iter().zip(shapes) {
            let mut shape = vec![records];
            shape.extend(&record_shape);
            let dataset = datasets
                .new_dataset::<f64>()
                .shape(shape)
                .chunk(chunk(records_per_chunk, &record_shape))
                .shuffle()
                .deflate(COMPRESSION)
                .fill_value(f64::NAN)
                .create(array.name.as_str())
                .map_err(map_h5)?;
            write_attributes(&dataset, &array.attributes)?;
            let names: Vec<String> = [definition.records.clone()]
                .into_iter()
                .chain(array.axes)
                .collect();
            let names = vlen(&names)?;
            dataset
                .new_attr_builder()
                .with_data(&names)
                .create(AXES_ATTR)
                .map_err(map_h5)?;
            arrays.push(ArrayWriter {
                name: array.name,
                dataset,
                record_shape,
                pending: vec![],
            });
        }

        let tables = group.create_group("tables").map_err(map_h5)?;
        for table in &definition.tables {
            let group = tables.create_group(&table.name).map_err(map_h5)?;
            for (name, column) in &table.columns {
                let (shape, n) = ([table.rows], table.rows);
                match column {
                    ColumnType::F64 => write_data(&group, name, &shape, &vec![f64::NAN; n])?,
                    ColumnType::I64 => write_data(&group, name, &shape, &vec![0i64; n])?,
                    ColumnType::Bool => write_data(&group, name, &shape, &vec![0u8; n])?,
                    ColumnType::Str => {
                        write_data(&group, name, &shape, &vec![VarLenUnicode::default(); n])?
                    }
                }
            }
        }
        for table in &definition.tables {
            for (column, attributes) in &table.attributes {
                let column = dataset(&tables, &format!("{}/{column}", table.name))?;
                write_attributes(&column, attributes)?;
            }
        }
        file.flush().map_err(map_h5)?;
        Ok(Self {
            file: file.clone(),
            group,
            arrays,
            tables: definition.tables,
            records,
            records_per_chunk,
            finished: 0,
            pending: 0,
        })
    }

    /// The size of the pieces in which an array is stored, or `None` if there is no such array.
    pub fn chunks(&self, array: &str) -> Option<Vec<usize>> {
        let array = self.arrays.iter().find(|own| own.name == array)?;
        array.dataset.chunk()
    }

    /// How many records were appended, in the file or not.
    pub fn appended(&self) -> usize {
        self.finished + self.pending
    }

    /// Add the next record: for each array, in the order of the definition, its values with the
    /// last axis running fastest. NaN is for what does not exist.
    pub fn append(&mut self, values: &[&[f64]]) -> Result<()> {
        if self.appended() == self.records {
            return Err(invalid(format!(
                "there is no room for another record after {}",
                self.records
            )));
        }
        if values.len() != self.arrays.len() {
            return Err(invalid(format!(
                "a record has {} arrays, not {}",
                self.arrays.len(),
                values.len()
            )));
        }
        for (array, values) in self.arrays.iter().zip(values) {
            let expected: usize = array.record_shape.iter().product();
            if values.len() != expected {
                return Err(invalid(format!(
                    "a record of '{}' has {expected} values, not {}",
                    array.name,
                    values.len()
                )));
            }
        }
        for (array, values) in self.arrays.iter_mut().zip(values) {
            array.pending.extend_from_slice(values);
        }
        self.pending += 1;
        if self.appended().is_multiple_of(self.records_per_chunk) || self.appended() == self.records
        {
            self.flush()?;
        }
        Ok(())
    }

    /// Write rows of a table from `first` on, with all columns in the order of the definition.
    /// They are safe from a crash after the next [`Self::flush`].
    pub fn write_table(&mut self, table: &str, first: usize, columns: &[Column]) -> Result<()> {
        let Some(own) = self.tables.iter().find(|own| own.name == table) else {
            return Err(invalid(format!("the group has no table '{table}'")));
        };
        let types = own.columns.iter().map(|(_, column)| *column);
        if !types.eq(columns.iter().map(Column::column_type)) {
            return Err(invalid(format!(
                "the columns of table '{table}' are {:?}",
                own.columns
            )));
        }
        let count = columns.first().map_or(0, Column::len);
        if columns.iter().any(|column| column.len() != count) {
            return Err(invalid(format!(
                "the columns for table '{table}' differ in length"
            )));
        }
        if first.checked_add(count).is_none_or(|end| end > own.rows) {
            return Err(invalid(format!(
                "table '{table}' has {} rows, not {count} from {first} on",
                own.rows
            )));
        }
        let group = self
            .group
            .group(&format!("tables/{table}"))
            .map_err(map_h5)?;
        for ((name, _), values) in own.columns.iter().zip(columns) {
            let dataset = dataset(&group, name)?;
            let rows = first..first + count;
            match values {
                Column::F64(values) => dataset.write_slice(values, rows),
                Column::I64(values) => dataset.write_slice(values, rows),
                Column::Bool(values) => {
                    let bytes: Vec<u8> = values.iter().map(|&value| value as u8).collect();
                    dataset.write_slice(&bytes, rows)
                }
                Column::Str(values) => dataset.write_slice(&vlen(values)?, rows),
            }
            .map_err(map_h5)?;
        }
        Ok(())
    }

    /// Put all records in the file now. If that is before a chunk is full, the chunk is compressed
    /// and written again later, so a flush after each of many small records is slow.
    pub fn flush(&mut self) -> Result<()> {
        if self.pending > 0 {
            for array in &self.arrays {
                let mut shape = vec![self.pending];
                shape.extend(&array.record_shape);
                let mut ranges: Vec<Range<usize>> = shape.iter().map(|&n| 0..n).collect();
                ranges[0] = self.finished..self.appended();
                let view = ndarray::ArrayViewD::from_shape(shape, &array.pending)
                    .map_err(|e| damaged(format!("the shape of a record: {e}")))?;
                if !view.is_empty() {
                    array
                        .dataset
                        .write_slice(view, sel(ranges))
                        .map_err(map_h5)?;
                }
            }
            // The values first: until they are there, the count does not include them.
            self.file.flush().map_err(map_h5)?;
            let finished = self.appended();
            self.group
                .attr(FINISHED_ATTR)
                .and_then(|attribute| attribute.write_scalar(&(finished as i64)))
                .map_err(map_h5)?;
            self.finished = finished;
            self.pending = 0;
            for array in &mut self.arrays {
                array.pending.clear();
            }
        }
        self.file.flush().map_err(map_h5)
    }
}

impl Drop for OutputWriter {
    fn drop(&mut self) {
        if let Err(e) = self.flush() {
            tracing::error!("the last records of an output file are lost: {e}");
        }
    }
}

/// Reads one group.
pub struct OutputReader {
    group: Group,
    records: usize,
    finished: usize,
}

impl OutputReader {
    /// How many records the group has room for.
    pub fn records(&self) -> usize {
        self.records
    }

    /// How many are there, from the first one on. The others are NaN, unless the run crashed while
    /// it wrote them.
    pub fn finished(&self) -> usize {
        self.finished
    }

    pub fn arrays(&self) -> Result<Vec<String>> {
        self.members("datasets")
    }

    pub fn tables(&self) -> Result<Vec<String>> {
        self.members("tables")
    }

    fn members(&self, group: &str) -> Result<Vec<String>> {
        let group = self.group.group(group).map_err(map_h5)?;
        group.member_names().map_err(map_h5)
    }

    /// The names of the axes of an array. The first one is that of the records.
    pub fn axes(&self, array: &str) -> Result<Vec<String>> {
        let axes = self.array(array)?.attr(AXES_ATTR).map_err(map_h5)?;
        let names = axes.read_raw::<VarLenUnicode>().map_err(map_h5)?;
        Ok(names.iter().map(|name| name.to_string()).collect())
    }

    pub fn axis(&self, name: &str) -> Result<Axis> {
        Axis::read(&self.group.group("axes").map_err(map_h5)?, name)
    }

    /// Of all records, `axis` being the name of theirs.
    pub fn times(&self, axis: &str) -> Result<Vec<DateTime<Utc>>> {
        let times = dataset(&self.group, &format!("axes/{axis}/timestamps"))?;
        let times = times.read_raw::<i64>().map_err(map_h5)?;
        let time = |millis| {
            DateTime::from_timestamp_millis(millis)
                .ok_or_else(|| damaged(format!("{millis} is not a time")))
        };
        times.into_iter().map(time).collect()
    }

    pub fn attribute(&self, name: &str) -> Result<Option<Attribute>> {
        read_attribute(&self.group, name)
    }

    pub fn array_attribute(&self, array: &str, name: &str) -> Result<Option<Attribute>> {
        read_attribute(&*self.array(array)?, name)
    }

    /// The part of an array that has these rows of the axes. An axis without a range is read whole.
    /// The result has all dimensions of the array, and what was not written is NaN.
    pub fn read(&self, array: &str, rows: &[(&str, Range<usize>)]) -> Result<TypedArray> {
        let dataset = self.array(array)?;
        let axes = self.axes(array)?;
        let mut ranges: Vec<Range<usize>> = dataset.shape().into_iter().map(|n| 0..n).collect();
        for (axis, range) in rows {
            let Some(i) = axes.iter().position(|name| name == axis) else {
                return Err(invalid(format!("array '{array}' has no axis '{axis}'")));
            };
            if range.start > range.end || range.end > dataset.shape()[i] {
                return Err(invalid(format!(
                    "axis '{axis}' has {} rows, not {range:?}",
                    dataset.shape()[i]
                )));
            }
            ranges[i] = range.clone();
        }
        let shape: Vec<usize> = ranges.iter().map(ExactSizeIterator::len).collect();
        if shape.contains(&0) {
            return Ok(TypedArray::from_f64(shape, &[]));
        }
        let values = dataset
            .read_slice::<f64, _, ndarray::IxDyn>(sel(ranges))
            .map_err(map_h5)?;
        let values = values.as_standard_layout();
        let values = values.as_slice().expect("it is in standard layout");
        Ok(TypedArray::from_f64(shape, values))
    }

    /// One column of a table.
    pub fn column(&self, table: &str, column: &str) -> Result<Column> {
        let data = dataset(&self.group, &format!("tables/{table}/{column}"))?;
        let dtype = data.dtype().map_err(map_h5)?;
        if dtype.is::<f64>() {
            Ok(Column::F64(data.read_raw().map_err(map_h5)?))
        } else if dtype.is::<i64>() {
            Ok(Column::I64(data.read_raw().map_err(map_h5)?))
        } else if dtype.is::<u8>() {
            let bytes = data.read_raw::<u8>().map_err(map_h5)?;
            Ok(Column::Bool(bytes.into_iter().map(|b| b != 0).collect()))
        } else {
            Ok(Column::Str(read_strings(&data)?))
        }
    }

    pub fn column_attribute(
        &self,
        table: &str,
        column: &str,
        name: &str,
    ) -> Result<Option<Attribute>> {
        let column = dataset(&self.group, &format!("tables/{table}/{column}"))?;
        read_attribute(&column, name)
    }

    fn array(&self, name: &str) -> Result<Dataset> {
        dataset(&self.group, &format!("datasets/{name}"))
    }
}

/// The dimensions of a chunk with this many records. A record that is too large for one is split,
/// along its first dimensions first.
fn chunk(records: usize, record_shape: &[usize]) -> Vec<usize> {
    let mut chunk = vec![records];
    chunk.extend(record_shape.iter().map(|&n| n.max(1)));
    for i in 1..chunk.len() {
        let others: usize = chunk.iter().product::<usize>() / chunk[i];
        let most = MAX_CHUNK_BYTES / (others * size_of::<f64>());
        chunk[i] = most.clamp(1, chunk[i]);
    }
    chunk
}

fn damaged(why: String) -> TimeSeriesError {
    TimeSeriesError::IntegrityError(why)
}

/// It becomes one part of a path in the file.
fn check_name(what: &str, name: &str) -> Result<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) {
        return Err(invalid(format!("'{name}' cannot be the name of a {what}")));
    }
    Ok(())
}

fn check_unique<'a>(what: &str, names: impl Iterator<Item = &'a String>) -> Result<()> {
    let mut seen = BTreeSet::new();
    for name in names {
        if !seen.insert(name) {
            return Err(invalid(format!("there are two of the {what} '{name}'")));
        }
    }
    Ok(())
}

fn check_attributes(attributes: &Attributes, reserved: &[&str]) -> Result<()> {
    check_unique("attribute", attributes.iter().map(|(name, _)| name))?;
    for (name, _) in attributes {
        if name.is_empty() || reserved.contains(&name.as_str()) {
            return Err(invalid(format!("an attribute cannot be called '{name}'")));
        }
    }
    Ok(())
}

fn vlen(values: &[String]) -> Result<Vec<VarLenUnicode>> {
    let value = |value: &String| {
        let parsed = value.parse::<VarLenUnicode>();
        parsed.map_err(|e| invalid(format!("{value:?} cannot be in a file: {e}")))
    };
    values.iter().map(value).collect()
}

fn dataset(group: &Group, name: &str) -> Result<Dataset> {
    group.dataset(name).map_err(map_h5)
}

fn read_strings(dataset: &Dataset) -> Result<Vec<String>> {
    let values = dataset.read_raw::<VarLenUnicode>().map_err(map_h5)?;
    Ok(values.iter().map(|value| value.to_string()).collect())
}

fn write_data<T: H5Type>(group: &Group, name: &str, shape: &[usize], data: &[T]) -> Result<()> {
    let dataset = group.new_dataset::<T>().shape(shape.to_vec());
    let dataset = dataset.create(name).map_err(map_h5)?;
    if data.is_empty() {
        return Ok(());
    }
    dataset.write_raw(data).map_err(map_h5)
}

fn write_attributes(place: &Location, attributes: &Attributes) -> Result<()> {
    attributes
        .iter()
        .try_for_each(|(name, value)| write_attribute(place, name, value))
}

fn write_attribute(place: &Location, name: &str, value: &Attribute) -> Result<()> {
    fn put<T: H5Type>(place: &Location, name: &str, value: &T) -> Result<()> {
        let attribute = place.new_attr::<T>().create(name).map_err(map_h5)?;
        attribute.write_scalar(value).map_err(map_h5)
    }
    match value {
        Attribute::Str(value) => put(place, name, &vlen(std::slice::from_ref(value))?[0]),
        Attribute::F64(value) => put(place, name, value),
        Attribute::I64(value) => put(place, name, value),
    }
}

fn read_attribute(place: &Location, name: &str) -> Result<Option<Attribute>> {
    if !place
        .attr_names()
        .map_err(map_h5)?
        .iter()
        .any(|n| n == name)
    {
        return Ok(None);
    }
    let attribute = place.attr(name).map_err(map_h5)?;
    let dtype = attribute.dtype().map_err(map_h5)?;
    let value = if dtype.is::<f64>() {
        Attribute::F64(attribute.read_scalar().map_err(map_h5)?)
    } else if dtype.is::<i64>() {
        Attribute::I64(attribute.read_scalar().map_err(map_h5)?)
    } else {
        let value = attribute.read_scalar::<VarLenUnicode>().map_err(map_h5)?;
        Attribute::Str(value.to_string())
    };
    Ok(Some(value))
}
