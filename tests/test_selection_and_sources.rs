//! `--contract` and `--function` together with imports and a contract that
//! calls others. `contract_and_import/` declares two contracts named `Main`
//! and two named `Worker`, in different folders.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

fn project() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test-programs/contract_and_import")
}

fn run_recorder(out_dir: &Path, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codetracer-evm-recorder"))
        .current_dir(project())
        .args(["record", "Main.sol", "--out-dir"])
        .arg(out_dir)
        .args(extra)
        .env_remove("CODETRACER_EVM_RECORDER_DISABLED")
        .env_remove("CODETRACER_EVM_RECORDER_OUT_DIR")
        .output()
        .unwrap()
}

fn record(extra: &[&str]) -> Value {
    let out = tempfile::tempdir().unwrap();
    let output = run_recorder(out.path(), extra);
    assert!(
        output.status.success(),
        "{extra:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    printed(out.path())
}

/// The recording in `out_dir`, as ct-print shows it.
fn printed(out_dir: &Path) -> Value {
    let container = std::fs::read_dir(out_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "ct"))
        .unwrap();
    let ct_print = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../codetracer-trace-format-nim")
        .join(format!("ct-print{}", std::env::consts::EXE_SUFFIX));
    let printed = Command::new(ct_print)
        .arg("--full")
        .arg(container)
        .output()
        .expect("ct-print is required");
    assert!(printed.status.success());
    serde_json::from_slice(&printed.stdout).unwrap()
}

/// Every integer recorded for `name`, with the file of the step that shows it.
fn values(doc: &Value, name: &str) -> Vec<(String, i64)> {
    let mut out = Vec::new();
    for step in doc["events"].as_array().unwrap() {
        for var in step["vars"].as_array().into_iter().flatten() {
            if step["kind"] == "step" && var["varname"] == name {
                let path = step["path"].as_str().unwrap().replace('\\', "/");
                out.push((path, var["value"]["i"].as_i64().unwrap()));
            }
        }
    }
    out.dedup();
    out
}

/// Lines with steps in the file whose path ends in `file`.
fn lines_in(doc: &Value, file: &str) -> std::collections::BTreeSet<i64> {
    doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "step")
        .filter(|e| {
            let path = e["path"].as_str().unwrap().replace('\\', "/");
            path.ends_with(file)
        })
        .map(|e| e["line"].as_i64().unwrap())
        .collect()
}

#[test]
fn the_recorded_file_comes_before_its_imports() {
    let doc = record(&[]);
    assert_eq!(values(&doc, "chosen").last().map(|v| v.1), Some(10));
    assert!(values(&doc, "imported").is_empty());
}

#[test]
fn a_full_file_path_selects_the_contract_although_another_path_ends_the_same() {
    let doc = record(&["--contract", "Main.sol:Main"]);
    assert_eq!(values(&doc, "chosen").last().map(|v| v.1), Some(10));

    let full = format!("{}/Main.sol:Main", project().display());
    let doc = record(&["--contract", &full]);
    assert_eq!(values(&doc, "chosen").last().map(|v| v.1), Some(10));
}

#[test]
fn a_contract_from_an_import_in_a_subfolder_is_recorded_in_its_own_file() {
    let doc = record(&["--contract", "Imported/Main.sol:Main"]);
    assert_eq!(values(&doc, "imported").last().map(|v| v.1), Some(20));
    assert!(lines_in(&doc, "Imported/Main.sol").contains(&8));

    // The constructor argument is 10 and `amount` is 7.
    let doc = record(&["--contract", "a/Worker.sol:Worker", "--function", "work"]);
    assert_eq!(values(&doc, "worked").last().map(|v| v.1), Some(17));
    assert!(lines_in(&doc, "a/Worker.sol").contains(&13));
    assert!(lines_in(&doc, "b/Worker.sol").is_empty());
}

#[test]
fn an_ambiguous_contract_lists_names_that_select_one() {
    let out = tempfile::tempdir().unwrap();
    let output = run_recorder(out.path(), &["--contract", "Worker.sol:Worker"]);
    assert!(!output.status.success());
    let message = String::from_utf8_lossy(&output.stderr);
    for candidate in ["a/Worker.sol:Worker", "b/Worker.sol:Worker"] {
        assert!(message.contains(candidate), "{candidate} in {message}");
    }
}

/// `useBoth` calls two contracts of one name from two folders. Both exist
/// before the call and have immutables, at different places in their code.
#[test]
fn a_function_that_calls_two_contracts_of_one_name_shows_each_in_its_file() {
    let doc = record(&["--contract", "Main.sol:Caller", "--function", "useBoth"]);

    assert!(lines_in(&doc, "a/Worker.sol").contains(&13));
    assert!(lines_in(&doc, "b/Worker.sol").contains(&18));
    assert!(lines_in(&doc, "lib/Scale.sol").contains(&6));

    // `amount` is 7: 100 + 7, then 7 * 2 * 2 + 200, then their sum.
    let worked = values(&doc, "worked");
    assert_eq!(worked.last().map(|v| v.1), Some(107));
    assert!(worked.iter().all(|v| v.0.ends_with("a/Worker.sol")));
    let scaled = values(&doc, "scaled");
    assert_eq!(scaled.last().map(|v| v.1), Some(228));
    assert!(scaled.iter().all(|v| !v.0.ends_with("a/Worker.sol")));
    assert_eq!(values(&doc, "result").last().map(|v| v.1), Some(335));
}

/// A recording of one file keeps the file's name beside the container.
/// Guards existing behaviour, and proves no repair.
#[test]
fn a_single_source_is_copied_under_its_own_name() {
    let out = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codetracer-evm-recorder"))
        .args(["record", "lib/../a/Worker.sol", "--function", "work"])
        .arg("--out-dir")
        .arg(out.path())
        .current_dir(project())
        .env_remove("CODETRACER_EVM_RECORDER_DISABLED")
        .env_remove("CODETRACER_EVM_RECORDER_OUT_DIR")
        .output()
        .unwrap();
    assert!(output.status.success());
    let mut names: Vec<String> = std::fs::read_dir(out.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|name| !name.ends_with(".ct") && !name.starts_with('.'))
        .collect();
    names.sort();
    assert_eq!(names, ["Worker.sol"]);
}

/// Two contracts can have the same code. Which one runs follows from the `new`
/// expression that created it, also when that was in the constructor. Where
/// nothing tells, neither is shown.
#[test]
fn contracts_with_the_same_code_are_told_apart_by_their_creation() {
    let program =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test-programs/equal_code/EqualCode.sol");
    // The variables shown in the files of the two vaults, and the messages.
    let shown = |function: &str| -> (Vec<(String, i64)>, String) {
        let out = tempfile::tempdir().unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_codetracer-evm-recorder"))
            .arg("record")
            .arg(&program)
            .args([
                "--contract",
                "EqualCode",
                "--function",
                function,
                "--out-dir",
            ])
            .arg(out.path())
            .env_remove("CODETRACER_EVM_RECORDER_DISABLED")
            .env_remove("CODETRACER_EVM_RECORDER_OUT_DIR")
            .output()
            .unwrap();
        let messages = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{messages}");
        let container = std::fs::read_dir(out.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "ct"))
            .unwrap();
        let printed = Command::new(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../codetracer-trace-format-nim")
                .join(format!("ct-print{}", std::env::consts::EXE_SUFFIX)),
        )
        .arg("--full")
        .arg(container)
        .output()
        .unwrap();
        let doc: serde_json::Value = serde_json::from_slice(&printed.stdout).unwrap();
        let mut found = Vec::new();
        for event in doc["events"].as_array().unwrap() {
            let path = event["path"].as_str().unwrap_or_default().to_string();
            for v in event["vars"].as_array().into_iter().flatten() {
                let name = v["varname"].as_str().unwrap();
                if name != "apples" && name != "bricks" {
                    continue;
                }
                let folder = if path.ends_with("a/Vault.sol") {
                    "a"
                } else {
                    "b"
                };
                assert!(path.ends_with(&format!("{folder}/Vault.sol")), "{path}");
                let one = (
                    format!("{folder} {name}"),
                    v["value"]["i"].as_i64().unwrap(),
                );
                if !found.contains(&one) {
                    found.push(one);
                }
            }
        }
        (found, messages)
    };
    let own = |pairs: &[(&str, i64)]| -> Vec<(String, i64)> {
        pairs.iter().map(|(n, v)| (n.to_string(), *v)).collect()
    };

    let (found, messages) = shown("run");
    assert_eq!(
        found,
        own(&[
            ("a apples", 1),
            ("b bricks", 1),
            ("a apples", 10),
            ("b bricks", 20)
        ])
    );
    assert!(!messages.contains("is the same for"), "{messages}");

    assert_eq!(shown("fromConstructor").0, own(&[("b bricks", 30)]));
    assert_eq!(
        shown("inParentheses").0,
        own(&[("b bricks", 1), ("b bricks", 50)])
    );

    let (found, messages) = shown("unknown");
    assert_eq!(found, own(&[]));
    assert!(
        messages.contains("a/Vault.sol:Vault and ") && messages.contains("b/Vault.sol:Vault"),
        "{messages}"
    );
    assert!(
        messages.contains("its steps are not recorded"),
        "{messages}"
    );
}

/// Record a function of a program below `test-programs/`.
fn record_program(program: &str, contract: &str, function: &str) -> (Value, String) {
    let out = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codetracer-evm-recorder"))
        .arg("record")
        .arg(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("test-programs")
                .join(program),
        )
        .args(["--contract", contract, "--function", function, "--out-dir"])
        .arg(out.path())
        .env_remove("CODETRACER_EVM_RECORDER_DISABLED")
        .env_remove("CODETRACER_EVM_RECORDER_OUT_DIR")
        .output()
        .unwrap();
    let messages = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "{messages}");
    (printed(out.path()), messages)
}

/// Every value recorded for one of `names`, in order, without repetitions.
fn values_of(doc: &Value, names: &[&str]) -> Vec<(String, i64)> {
    let mut out = Vec::new();
    for event in doc["events"].as_array().unwrap() {
        for var in event["vars"].as_array().into_iter().flatten() {
            let name = var["varname"].as_str().unwrap();
            if names.contains(&name) {
                let one = (name.to_string(), var["value"]["i"].as_i64().unwrap());
                if !out.contains(&one) {
                    out.push(one);
                }
            }
        }
    }
    out
}

/// A creation that a failed call made is undone with it. The contract created
/// next has the same address, but it is another one.
#[test]
fn a_contract_at_the_address_of_an_undone_one_has_its_own_source() {
    for (function, beta) in [("run", 3), ("fromCode", 4)] {
        let (doc, _) = record_program(
            "reused_address/ReusedAddress.sol",
            "ReusedAddress",
            function,
        );
        assert_eq!(
            values_of(&doc, &["alpha", "beta", "done"]),
            [
                ("alpha".to_string(), 1),
                ("beta".to_string(), beta),
                ("done".to_string(), 1)
            ],
            "{function}"
        );
        // Each `set` ran once, on its own line.
        let source = include_str!("../test-programs/reused_address/ReusedAddress.sol");
        for text in ["alpha = value;", "beta = value + 1;"] {
            let line = source.lines().position(|l| l.contains(text)).unwrap() as i64 + 1;
            let mut visits = 0;
            let mut before = 0;
            for step in doc["events"].as_array().unwrap() {
                if step["kind"] == "step" {
                    let now = step["line"].as_i64().unwrap();
                    visits += i64::from(now == line && before != line);
                    before = now;
                }
            }
            assert_eq!(visits, 1, "{function}: {text}");
        }
    }
}

/// Somebody who only has the recording must see that a call ran code whose
/// source is not known, and must not take its values for the caller's.
#[test]
fn a_recording_says_which_calls_have_no_source() {
    let notes = |doc: &Value| -> Vec<String> {
        doc["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "io" && e["metadata"] == "NoSource")
            .map(|e| e["text"].as_str().unwrap().to_string())
            .collect()
    };
    let storage = |doc: &Value| -> Vec<(String, String)> {
        let mut found = Vec::new();
        for event in doc["events"].as_array().unwrap() {
            for var in event["vars"].as_array().into_iter().flatten() {
                let name = var["varname"].as_str().unwrap().to_string();
                let value = &var["value"];
                let value = value["i"]
                    .as_i64()
                    .map(|i| i.to_string())
                    .or(value["r"].as_str().map(String::from))
                    .unwrap_or_default();
                let one = (name, value);
                if (one.0.starts_with("storage[") || one.0 == "early" || one.0 == "count")
                    && !found.contains(&one)
                {
                    found.push(one);
                }
            }
        }
        found
    };

    let (doc, _) = record_program("equal_code/EqualCode.sol", "EqualCode", "unknown");
    let found = notes(&doc);
    // Its constructor and its function.
    assert_eq!(found.len(), 2, "{found:?}");
    for note in &found {
        assert!(
            note.contains("a/Vault.sol:Vault") && note.contains("b/Vault.sol:Vault"),
            "{note}"
        );
    }
    // Slot 0 of that contract is not slot 0 of the caller.
    assert_eq!(storage(&doc), []);

    // On the caller's own storage its writes are the caller's, by its names.
    let (doc, _) = record_program("equal_code/EqualCode.sol", "EqualCode", "borrowed");
    assert_eq!(notes(&doc).len(), 2);
    let own = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(n, v)| (n.to_string(), v.to_string()))
            .collect()
    };
    assert_eq!(
        storage(&doc),
        own(&[("early", "0x3c"), ("count", "1"), ("count", "2")])
    );

    // Known contracts have no such note.
    let (doc, _) = record_program("equal_code/EqualCode.sol", "EqualCode", "run");
    assert_eq!(notes(&doc), [] as [String; 0]);
}

/// A Yul object has a source map for its own code only. A contract that it
/// creates or calls must not be read through that map.
#[test]
fn contracts_that_a_yul_object_calls_have_no_steps_of_it() {
    let source = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("test-programs/yul_calls/Maker.yul");
    let out = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_codetracer-evm-recorder"))
        .arg("record")
        .arg(&source)
        .arg("--out-dir")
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
    let printed = std::process::Command::new(
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../codetracer-trace-format-nim")
            .join(format!("ct-print{}", std::env::consts::EXE_SUFFIX)),
    )
    .arg("--full")
    .arg(container)
    .output()
    .expect("ct-print is required");
    assert!(printed.status.success());
    let doc: serde_json::Value = serde_json::from_slice(&printed.stdout).unwrap();

    let mut external = 0;
    let mut notes = 0;
    let mut frames = 0;
    let mut steps = 0;
    let mut borrowed = 0;
    let mut open: Vec<bool> = Vec::new();
    for event in doc["events"].as_array().unwrap() {
        let inside = open.contains(&true);
        match event["kind"].as_str().unwrap() {
            "call_entry" => {
                let name = event["function"].as_str().unwrap();
                assert!(!inside, "{name} was never called there");
                let is_external = name.starts_with("external_call");
                external += usize::from(is_external);
                frames += usize::from(!is_external);
                open.push(is_external);
            }
            "call_exit" => {
                open.pop();
            }
            "step" => {
                // A call without own steps stands at the step that made it.
                if inside {
                    borrowed += 1;
                } else {
                    steps += 1;
                }
            }
            "io" if inside && event["metadata"] == "NoSource" => notes += 1,
            _ => {}
        }
    }
    // The constructor and the call.
    assert_eq!((external, notes), (2, 2));
    assert_eq!(borrowed, 2);
    // The object itself still has its steps and its function.
    assert!(frames >= 2 && steps > 4, "{frames} calls, {steps} steps");
}
