//! Outputs that are written one record at a time.

use chrono::{DateTime, TimeDelta, Utc};
use infrastore_core::output::{self, *};
use std::path::Path;

fn times(count: usize) -> Vec<DateTime<Utc>> {
    let start: DateTime<Utc> = "2024-01-01T00:00:00Z".parse().unwrap();
    (0..count)
        .map(|hour| start + TimeDelta::hours(hour as i64))
        .collect()
}

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
}

/// `count` records of arrays with one to four dimensions, all numbers different.
fn all_dimensions(count: usize) -> (OutputGroup, Vec<[Vec<f64>; 4]>) {
    let group = OutputGroup::new("execution", times(count))
        .axis(Axis::length("horizon", 2))
        .axis(Axis::labels("scenario", names(&["low", "high"])))
        .axis(Axis::labels("unit", names(&["a", "b", "c"])))
        .array(OutputArray::new("one", &[]))
        .array(OutputArray::new("two", &["unit"]))
        .array(OutputArray::new("three", &["horizon", "unit"]))
        .array(OutputArray::new("four", &["scenario", "horizon", "unit"]));
    let values = |record: usize, array: usize, size: usize| {
        let first = (1000 * record + 100 * array) as f64;
        (0..size).map(|i| first + i as f64).collect()
    };
    let records = (0..count).map(|r| {
        [
            values(r, 0, 1),
            values(r, 1, 3),
            values(r, 2, 6),
            values(r, 3, 12),
        ]
    });
    (group, records.collect())
}

fn append(writer: &mut OutputWriter, record: &[Vec<f64>; 4]) {
    let record: Vec<&[f64]> = record.iter().map(Vec::as_slice).collect();
    writer.append(&record).unwrap();
}

/// The same is read, whatever the chunks are and whenever they were flushed.
#[test]
fn records_have_any_number_of_dimensions() {
    for (records_per_chunk, flush) in [
        (None, false),
        (Some(1), true),
        (Some(3), false),
        (Some(3), true),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("outputs.h5");
        let (mut group, records) = all_dimensions(7);
        if let Some(count) = records_per_chunk {
            group = group.records_per_chunk(count);
        }
        let store = OutputStore::create(&path).unwrap();
        let mut writer = store.create_group("run", group).unwrap();
        for record in &records {
            append(&mut writer, record);
            if flush {
                writer.flush().unwrap();
            }
        }
        drop((writer, store));

        let run = OutputStore::open(&path).unwrap().group("run").unwrap();
        assert_eq!((run.records(), run.finished()), (7, 7));
        assert_eq!(run.times("execution").unwrap(), times(7));
        let shapes: [&[usize]; 4] = [&[7], &[7, 3], &[7, 2, 3], &[7, 2, 2, 3]];
        for (i, (name, shape)) in ["one", "two", "three", "four"]
            .iter()
            .zip(shapes)
            .enumerate()
        {
            let read = run.read(name, &[]).unwrap();
            assert_eq!(read.shape, shape);
            let expected: Vec<f64> = records.iter().flat_map(|r| r[i].clone()).collect();
            assert_eq!(read.to_f64_vec().unwrap(), expected);
        }
        assert_eq!(
            run.axes("four").unwrap(),
            ["execution", "scenario", "horizon", "unit"]
        );
        // Record 5, "high", both steps, "b"
        let high = run.axis("scenario").unwrap().position(&["high"]).unwrap();
        let part = [
            ("unit", 1..2),
            ("scenario", high..high + 1),
            ("execution", 5..6),
        ];
        let part = run.read("four", &part).unwrap();
        assert_eq!(part.shape, [1, 1, 2, 1]);
        assert_eq!(part.to_f64_vec().unwrap(), [5307.0, 5310.0]);
        assert!(run.read("four", &[("execution", 6..8)]).is_err());
        assert!(run.read("two", &[("horizon", 0..1)]).is_err());
        assert_eq!(run.read("two", &[("unit", 1..1)]).unwrap().shape, [7, 0]);
    }
}

/// How a dataset is stored: its dimensions, and those of a chunk.
fn layout(path: &Path, dataset: &str) -> (Vec<usize>, Vec<usize>) {
    let file = hdf5_metno::File::open(path).unwrap();
    let dataset = file.dataset(dataset).unwrap();
    (dataset.shape(), dataset.chunk().unwrap())
}

#[test]
fn small_records_share_a_chunk_and_large_ones_are_split() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("outputs.h5");
    let store = OutputStore::create(&path).unwrap();
    let small = OutputGroup::new("time", times(8760))
        .axis(Axis::length("unit", 100))
        .array(OutputArray::new("power", &["unit"]));
    drop(store.create_group("small", small).unwrap());

    // 48 steps of 10,000 units are 3.7 MiB.
    let large = OutputGroup::new("execution", times(2))
        .axis(Axis::length("horizon", 48))
        .axis(Axis::length("unit", 10_000))
        .array(OutputArray::new("power", &["horizon", "unit"]));
    let mut writer = store.create_group("large", large).unwrap();
    let record: Vec<f64> = (0..480_000).map(f64::from).collect();
    writer.append(&[&record]).unwrap();
    assert_eq!(writer.chunks("power"), Some(vec![1, 13, 10_000]));
    assert_eq!(writer.chunks("energy"), None);
    drop((writer, store));

    let file = hdf5_metno::File::open(&path).unwrap();
    let filters = file.dataset("small/datasets/power").unwrap().filters();
    let filters = filters.iter().map(|filter| match filter {
        hdf5_metno::filters::Filter::Shuffle => "shuffle".to_string(),
        hdf5_metno::filters::Filter::Deflate(level) => format!("deflate:{level}"),
        other => format!("{other:?}"),
    });
    assert_eq!(filters.collect::<Vec<_>>(), output::FILTERS);
    drop(file);
    let (shape, chunk) = layout(&path, "small/datasets/power");
    assert_eq!((shape, chunk), (vec![8760, 100], vec![1310, 100]));
    let (shape, chunk) = layout(&path, "large/datasets/power");
    assert_eq!((shape, chunk), (vec![2, 48, 10_000], vec![1, 13, 10_000]));
    let run = OutputStore::open(&path).unwrap().group("large").unwrap();
    let read = run.read("power", &[]).unwrap().to_f64_vec().unwrap();
    assert_eq!(read[..480_000], record);
    assert!(read[480_000..].iter().all(|value| value.is_nan()));
}

#[test]
fn axes_have_ids_and_labels() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("outputs.h5");
    let labels = names(&["spin", "gen1", "spin", "gen2"]);
    let offers = Axis::entities("offer", 2, vec![7, 1, 7, 2], labels);
    let none = Axis::entities("none", 1, vec![], vec![]);
    let group = OutputGroup::new("time", times(2))
        .axis(offers.clone())
        .axis(none.clone())
        .array(OutputArray::new("award", &["offer"]).attribute("units", "MW"))
        .array(OutputArray::new("cost", &["offer"]))
        .array(OutputArray::new("nothing", &["none"]))
        .attribute("base_power", 100.0)
        .attribute("interval", 24);
    let store = OutputStore::create(&path).unwrap();
    let mut writer = store.create_group("run", group).unwrap();
    writer.append(&[&[1.0, 2.0], &[3.0, 4.0], &[]]).unwrap();
    drop((writer, store));

    let run = OutputStore::open(&path).unwrap().group("run").unwrap();
    let axis = run.axis("offer").unwrap();
    assert_eq!(axis, offers);
    assert_eq!(run.axis("none").unwrap(), none);
    assert_eq!((axis.row_ids(1), axis.len()), (&[7, 2][..], 2));
    assert_eq!(axis.position(&["spin", "gen2"]), Some(1));
    assert_eq!(axis.position(&["spin"]), None);
    assert_eq!(run.arrays().unwrap(), ["award", "cost", "nothing"]);
    let units = run.array_attribute("award", "units").unwrap();
    assert_eq!(units, Some("MW".into()));
    assert_eq!(run.array_attribute("cost", "units").unwrap(), None);
    assert_eq!(run.attribute("base_power").unwrap(), Some(100.0.into()));
    assert_eq!(run.attribute("interval").unwrap(), Some(24.into()));
    assert_eq!(run.read("nothing", &[]).unwrap().shape, [2, 0]);
}

#[test]
fn tables_have_columns_of_any_type() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("outputs.h5");
    let columns = [
        ("cost", ColumnType::F64),
        ("nodes", ColumnType::I64),
        ("optimal", ColumnType::Bool),
        ("message", ColumnType::Str),
    ];
    let table = OutputTable::new("solves", 3, &columns)
        .column_attributes("cost", &[("units", "USD".into()), ("digits", 2.into())]);
    let group = OutputGroup::new("time", times(1)).table(table);
    let store = OutputStore::create(&path).unwrap();
    let mut writer = store.create_group("run", group).unwrap();
    let rows = [
        Column::F64(vec![1.5, 2.5]),
        Column::I64(vec![3, 4]),
        Column::Bool(vec![true, false]),
        Column::Str(names(&["ok", "größer"])),
    ];
    writer.write_table("solves", 0, &rows).unwrap();
    assert!(writer.write_table("solves", 2, &rows).is_err());
    assert!(writer.write_table("solves", 0, &rows[..3]).is_err());
    assert!(writer.write_table("other", 0, &rows).is_err());
    drop((writer, store));

    let run = OutputStore::open(&path).unwrap().group("run").unwrap();
    assert_eq!(run.tables().unwrap(), ["solves"]);
    let Column::F64(cost) = run.column("solves", "cost").unwrap() else {
        panic!("the type of a column changed");
    };
    assert_eq!(cost[..2], [1.5, 2.5]);
    assert!(cost[2].is_nan());
    let read = |name| run.column("solves", name).unwrap();
    let attribute = |column, name| run.column_attribute("solves", column, name).unwrap();
    assert_eq!(attribute("cost", "units"), Some("USD".into()));
    assert_eq!(attribute("cost", "digits"), Some(2.into()));
    assert_eq!(attribute("nodes", "units"), None);
    assert_eq!(read("nodes"), Column::I64(vec![3, 4, 0]));
    assert_eq!(read("optimal"), Column::Bool(vec![true, false, false]));
    assert_eq!(read("message"), Column::Str(names(&["ok", "größer", ""])));
}

#[test]
fn mistakes_are_errors_before_anything_is_written() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("outputs.h5");
    let store = OutputStore::create(&path).unwrap();
    let valid = || {
        let unit = Axis::labels("unit", names(&["a", "b"]));
        OutputGroup::new("time", times(1))
            .axis(unit)
            .array(OutputArray::new("p", &["unit"]))
    };
    let twice = Axis::labels("other", names(&["a", "a"]));
    let uneven = Axis::entities("other", 2, vec![1, 2, 3], names(&["a", "b", "c"]));
    let wrong = [
        OutputGroup::new("time", vec![]),
        valid().axis(twice),
        valid().axis(uneven),
        valid().axis(Axis::length("unit", 2)),
        valid().axis(Axis::length("time", 2)),
        valid().axis(Axis::length("a/b", 2)),
        valid().array(OutputArray::new("p", &[])),
        valid().array(OutputArray::new("q", &["bus"])),
        valid().array(OutputArray::new("q", &["unit", "unit"])),
        valid().array(OutputArray::new("q", &[]).attribute("axes", "mine")),
        valid().attribute("finished", 1),
        valid().records_per_chunk(0),
        valid().table(OutputTable::new("t", 1, &[]).column_attributes("x", &[])),
    ];
    for group in wrong {
        assert!(store.create_group("run", group).is_err());
        assert!(store.groups().unwrap().is_empty());
    }
    let mut writer = store.create_group("run", valid()).unwrap();
    assert!(store.create_group("run", valid()).is_err());
    assert!(writer.append(&[&[1.0]]).is_err());
    assert!(writer.append(&[]).is_err());
    assert_eq!(writer.appended(), 0);
    writer.append(&[&[1.0, 2.0]]).unwrap();
    let error = writer.append(&[&[1.0, 2.0]]).unwrap_err().to_string();
    assert!(error.contains("no room"), "{error}");
    assert!(OutputStore::create(&path).is_err());

    // The two kinds of files are not mixed up.
    drop((writer, store));
    assert!(infrastore_core::Store::open(&path, true).is_err());

    // Another HDF5 file
    let other = directory.path().join("other.h5");
    hdf5_metno::File::create(&other).unwrap();
    let error = OutputStore::open(&other).err().unwrap().to_string();
    assert!(error.contains("not a file of outputs"), "{error}");
}

/// A process that is killed keeps the records before its last flush.
#[test]
fn a_crash_keeps_what_was_flushed() {
    const PATH: &str = "INFRASTORE_TEST_CRASH";
    let (group, records) = all_dimensions(7);
    if let Ok(path) = std::env::var(PATH) {
        let store = OutputStore::create(path).unwrap();
        let mut writer = store
            .create_group("run", group.records_per_chunk(4))
            .unwrap();
        // The first four fill a chunk, the fifth is flushed, and the sixth is lost.
        records[..5].iter().for_each(|r| append(&mut writer, r));
        writer.flush().unwrap();
        append(&mut writer, &records[5]);
        std::process::abort();
    }
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("outputs.h5");
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["a_crash_keeps_what_was_flushed", "--exact"])
        .env(PATH, &path)
        .output()
        .unwrap()
        .status;
    assert!(!status.success());
    let run = OutputStore::open(&path).unwrap().group("run").unwrap();
    assert_eq!((run.records(), run.finished()), (7, 5));
    let four = run.read("four", &[]).unwrap().to_f64_vec().unwrap();
    let expected: Vec<f64> = records[..5].iter().flat_map(|r| r[3].clone()).collect();
    assert_eq!(four[..60], expected);
    assert!(four[60..].iter().all(|value| value.is_nan()));
}
