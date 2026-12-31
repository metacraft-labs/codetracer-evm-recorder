//! Arrays in storage: only elements that exist are shown, whatever the size.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;

use serde_json::Value;

/// Record a program of `test-programs/array_sizes`.
fn record(name: &str) -> Value {
    let out = tempfile::tempdir().unwrap();
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let output = Command::new(env!("CARGO_BIN_EXE_codetracer-evm-recorder"))
        .arg("record")
        .arg(root.join("test-programs/array_sizes").join(name))
        .args(["--function", "run", "--out-dir"])
        .arg(out.path())
        .env_remove("CODETRACER_EVM_RECORDER_DISABLED")
        .env_remove("CODETRACER_EVM_RECORDER_OUT_DIR")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let container = std::fs::read_dir(out.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "ct"))
        .unwrap();
    let printed = Command::new(
        root.join("../codetracer-trace-format-nim")
            .join(format!("ct-print{}", std::env::consts::EXE_SUFFIX)),
    )
    .arg("--full")
    .arg(container)
    .output()
    .expect("ct-print is required");
    assert!(printed.status.success());
    serde_json::from_slice(&printed.stdout).unwrap()
}

/// The numbers shown at the first step after `done` became `value`.
fn shown_when_done(doc: &Value, value: i64) -> BTreeMap<String, i64> {
    doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|event| event["vars"].as_array())
        .map(|vars| {
            // The first value of each: what the step found. Those that the
            // step itself wrote come after.
            let mut found = BTreeMap::new();
            for v in vars {
                if let (Some(name), Some(number)) =
                    (v["varname"].as_str(), v["value"]["i"].as_i64())
                {
                    found.entry(name.to_string()).or_insert(number);
                }
            }
            found
        })
        // The write itself shows only what it changed.
        .find(|vars| vars.get("done") == Some(&value) && vars.len() > 1)
        .unwrap_or_else(|| panic!("done = {value} is not shown"))
}

fn numbers(pairs: &[(&str, i64)]) -> BTreeMap<String, i64> {
    pairs.iter().map(|(n, v)| (n.to_string(), *v)).collect()
}

#[test]
fn elements_that_do_not_exist_are_not_shown() {
    let doc = record("DynamicArrays.sol");
    let elements = |done: i64| {
        let mut shown = shown_when_done(&doc, done);
        shown.remove("done");
        shown
    };
    assert_eq!(
        elements(1),
        numbers(&[("small.length", 1), ("small[0]", 7)])
    );
    assert_eq!(
        elements(2),
        numbers(&[
            ("small.length", 3),
            ("small[0]", 7),
            ("small[1]", 8),
            ("small[2]", 9)
        ])
    );
    let popped = numbers(&[
        ("small.length", 2),
        ("small[0]", 7),
        ("small[1]", 8),
        ("wide.length", 1),
        ("wide[0]", 5),
    ]);
    assert_eq!(elements(3), popped);
    // The call that removed them failed.
    assert_eq!(elements(4), popped);
    assert_eq!(
        elements(5),
        numbers(&[("small.length", 0), ("wide.length", 1), ("wide[0]", 5)])
    );
}

/// Arrays that are not shown whole: each write is shown by the name of the
/// element.
#[test]
fn large_fixed_arrays_are_recorded_by_element() {
    let doc = record("LargeArrays.sol");
    let mut shown = shown_when_done(&doc, 1);
    shown.remove("i");
    assert_eq!(
        shown,
        numbers(&[
            ("done", 1),
            ("grid.last", 6),
            ("long[0]", 3),
            ("long[1152921504606846975]", 4),
            // Too far from the start of `larger` for a name.
            ("storage[1181744542222018150400]", 5),
        ])
    );
    let shown = shown_when_done(&doc, 2);
    assert!(shown.len() < 300, "{} variables at one step", shown.len());
    // Also an element that later steps don't show any more is shown where it
    // is written.
    let written = doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["vars"].as_array())
        .flatten()
        .any(|v| v["varname"] == "grid.cells[1499]" && v["value"]["i"] == 1);
    assert!(written);
}

/// For each value of `done`, the number of elements that the first step after
/// it says it leaves out. Steps that show everything show one of `always` too.
fn left_out(doc: &Value, always: &[&str]) -> Vec<(i64, String)> {
    let mut said: Vec<(i64, String)> = Vec::new();
    for vars in doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["vars"].as_array())
    {
        let of = |name: &str| vars.iter().find(|v| v["varname"] == name);
        if let (Some(done), true) = (of("done"), always.iter().any(|n| of(n).is_some())) {
            let text = of("elements not shown")
                .map(|v| v["value"].to_string())
                .unwrap_or_default();
            let count = text
                .split('"')
                .find_map(|part| part.split_once(" more, each"))
                .map(|(count, _)| count.to_string())
                .unwrap_or_default();
            let one = (done["value"]["i"].as_i64().unwrap(), count);
            if said.last().map(|(d, _)| *d) != Some(one.0) {
                said.push(one);
            }
        }
    }
    said
}

/// An element that is left out must not look like one that was never written.
#[test]
fn a_step_says_how_many_elements_it_leaves_out() {
    let said = left_out(&record("ManyKeys.sol"), &["kept[0x0]", "kept[0]"]);
    let expected = [(1, ""), (2, "2"), (3, "2"), (4, "4"), (5, "3")];
    let expected: Vec<(i64, String)> = expected.map(|(d, c)| (d, c.to_string())).into();
    // The last write of `done` is followed by one more line.
    assert_eq!(said[..5], expected[..], "{said:?}");
}

/// An array that every step shows whole leaves nothing out, however many of its
/// elements were written.
#[test]
fn elements_of_an_array_shown_whole_are_not_left_out() {
    let doc = record("WholeArray.sol");
    let elements = doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["vars"].as_array())
        .flatten()
        .filter(|v| v["varname"] == "whole")
        .map(|v| v["value"]["elements"].as_array().unwrap().len());
    assert_eq!(elements.max(), Some(400));

    let said = left_out(&doc, &["whole"]);
    // The two keys do get left out.
    let expected = [(1, String::new()), (2, "2".to_string())];
    assert_eq!(said[..2], expected[..], "{said:?}");
}

/// The slots that an array gives up are cleared. They hold nothing to show,
/// also when it keeps more elements than it had slots.
#[test]
fn slots_that_an_array_gave_up_are_not_shown() {
    let doc = record("SmallElements.sol");
    let mut shown = shown_when_done(&doc, 2);
    shown.remove("i");
    let mut expected = numbers(&[("done", 2), ("long.length", 5), ("short.length", 5)]);
    for i in 0..5 {
        expected.insert(format!("long[{i}]"), i + 1);
        expected.insert(format!("short[{i}]"), i + 1);
    }
    assert_eq!(shown, expected);
}
