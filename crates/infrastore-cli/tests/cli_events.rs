//! `infrastore events`, on a file that is finished and on one that is still written.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};

use infrastore_core::{Event, Recorder};

#[derive(serde::Serialize)]
struct Solved {
    window: usize,
}

impl Event for Solved {
    const NAME: &'static str = "Solved";
}

#[derive(serde::Serialize)]
struct Moved {
    window: usize,
}

impl Event for Moved {
    const NAME: &'static str = "Moved";
}

fn events(path: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_infrastore"));
    command.arg("events").arg(path).args(args);
    command
}

/// `name window` of each line.
fn parse(line: &str) -> String {
    let event: serde_json::Value = serde_json::from_str(line).unwrap();
    assert!(event["timestamp"].is_string());
    format!("{} {}", event["name"].as_str().unwrap(), event["window"])
}

#[test]
fn prints_what_was_recorded() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("events.sqlite");
    let recorder = Recorder::create(&path).unwrap();
    for window in 0..2 {
        recorder.record(&Solved { window }).unwrap();
        recorder.record(&Moved { window }).unwrap();
    }
    drop(recorder);
    let run = |args: &[&str]| {
        let output = events(&path, args).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let lines = |args| run(args).lines().map(parse).collect::<Vec<_>>();
    assert_eq!(lines(&[]), ["Solved 0", "Moved 0", "Solved 1", "Moved 1"]);
    assert_eq!(lines(&["--name", "Moved"]), ["Moved 0", "Moved 1"]);
    // The last of those with the name.
    assert_eq!(lines(&["--name", "Solved", "--last", "1"]), ["Solved 1"]);
    assert_eq!(
        lines(&["--name", "Solved", "--name", "Moved", "--last", "9"]).len(),
        4
    );
    assert!(run(&["-f", "csv"]).starts_with("Timestamp,Name,Event\n"));
    let document: serde_json::Value = serde_json::from_str(&run(&["-f", "json"])).unwrap();
    assert_eq!(document["items"].as_array().unwrap().len(), 4);

    let error = |path: &Path, args: &[&str]| {
        let output = events(path, args).output().unwrap();
        assert!(!output.status.success());
        String::from_utf8(output.stderr).unwrap()
    };
    assert!(error(&path, &["--follow", "-f", "table"]).contains("needs -f jsonl"));
    assert!(error(&path, &["--interval", "5"]).contains("--follow"));
    for interval in ["0", "NaN", "soon"] {
        assert!(error(&path, &["--follow", "--interval", interval]).contains("--interval"));
    }
    assert!(error(&directory.path().join("none"), &[]).contains("not found"));
}

#[test]
fn follows_a_run_to_its_end() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("events.sqlite");
    let recorder = Recorder::create(&path).unwrap();
    recorder.record(&Solved { window: 0 }).unwrap();
    recorder.record(&Solved { window: 1 }).unwrap();
    let mut child = events(&path, &["--follow", "--last", "1", "--interval", "0.1"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut next = || parse(&lines.next().unwrap().unwrap());
    // Each is there before the next one is recorded.
    assert_eq!(next(), "Solved 1");
    recorder.record(&Moved { window: 2 }).unwrap();
    assert_eq!(next(), "Moved 2");
    recorder.record(&Solved { window: 3 }).unwrap();
    drop(recorder);
    assert_eq!(next(), "Solved 3");
    child.kill().unwrap();
    child.wait().unwrap();
}
