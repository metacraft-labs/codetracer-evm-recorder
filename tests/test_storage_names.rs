//! What a storage variable is called, and what is shown for one whose value is
//! not in its own slot.

use std::path::PathBuf;
use std::process::Command;

use serde_json::Value;

/// Every value recorded under `name` in a program of `test-programs/storage_names`,
/// without repetitions in a row.
fn values(program: &str, name: &str) -> Vec<Value> {
    let out = tempfile::tempdir().unwrap();
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let output = Command::new(env!("CARGO_BIN_EXE_codetracer-evm-recorder"))
        .arg("record")
        .arg(root.join("test-programs/storage_names").join(program))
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
    let doc: Value = serde_json::from_slice(&printed.stdout).unwrap();
    let mut found: Vec<Value> = doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|event| event["vars"].as_array())
        .flatten()
        .filter(|v| v["varname"] == name)
        .map(|v| v["value"].clone())
        .collect();
    found.dedup();
    found
}

#[test]
fn variables_of_one_name_are_named_by_their_contracts() {
    let numbers = |name: &str| -> Vec<i64> {
        values("EqualNames.sol", name)
            .iter()
            .map(|v| v["i"].as_i64().unwrap())
            .collect()
    };
    assert_eq!(numbers("EqualNames.total"), [100]);
    assert_eq!(numbers("Base.total"), [200]);
    assert_eq!(numbers("last"), [100, 101]);
    // Neither name alone says which one is meant.
    assert_eq!(numbers("total"), [] as [i64; 0]);
}

#[test]
fn a_length_is_not_shown_as_the_value() {
    let title = values("Lengths.sol", "title");
    assert_eq!(title.len(), 2, "{title:?}");
    // A short string is in its slot, with its length in the last byte.
    assert_eq!(
        title[0]["r"],
        format!("0x{}{}0a", "73686f7274", "00".repeat(26))
    );
    let text = "a title that is certainly longer than thirty-two bytes";
    assert!(
        title[1]
            .to_string()
            .contains(&format!("{} bytes, stored in other slots", text.len())),
        "{title:?}"
    );

    let book = values("Lengths.sol", "book");
    let last = book.last().expect("the struct is shown").to_string();
    assert!(last.contains("\"i\":5"), "{last}");
    assert!(last.contains("1 element(s), shown by index"), "{last}");
    assert!(
        last.contains("a mapping: its values are shown by key"),
        "{last}"
    );
}
