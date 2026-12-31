//! The output folder may hold the user's files, even the recorded sources.
//! A recording never changes them.

use std::path::{Path, PathBuf};
use std::process::Command;

const MAIN: &str = "// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;
import {Lib} from \"./lib/Lib.sol\";
contract Main { uint256 public x; function run() external { x = Lib.one(); } }
";
const LIB: &str = "// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;
library Lib { function one() internal pure returns (uint256) { return 1; } }
";

/// `Main.sol` and `lib/Lib.sol` in `folder`.
fn project(folder: &Path) -> PathBuf {
    std::fs::create_dir_all(folder.join("lib")).unwrap();
    std::fs::write(folder.join("Main.sol"), MAIN).unwrap();
    std::fs::write(folder.join("lib/Lib.sol"), LIB).unwrap();
    folder.join("Main.sol")
}

fn assert_unchanged(folder: &Path) {
    let read = |name: &str| std::fs::read_to_string(folder.join(name)).unwrap();
    assert_eq!(read("Main.sol"), MAIN);
    assert_eq!(read("lib/Lib.sol"), LIB);
}

/// Record from `working_dir`. `Err` holds what the recorder printed.
fn record(working_dir: &Path, source: &str, out_dir: &str) -> Result<(), String> {
    let output = Command::new(env!("CARGO_BIN_EXE_codetracer-evm-recorder"))
        .args(["record", source, "--out-dir", out_dir])
        .current_dir(working_dir)
        .env_remove("CODETRACER_EVM_RECORDER_DISABLED")
        .env_remove("CODETRACER_EVM_RECORDER_OUT_DIR")
        .output()
        .unwrap();
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

#[test]
fn sources_in_the_output_folder_stay_as_they_are() {
    let folder = tempfile::tempdir().unwrap();
    let main = project(folder.path());
    record(
        folder.path(),
        main.to_str().unwrap(),
        folder.path().to_str().unwrap(),
    )
    .unwrap();
    assert_unchanged(folder.path());
    // The same with relative paths, and through a parent folder.
    record(folder.path(), "Main.sol", ".").unwrap();
    assert_unchanged(folder.path());
    record(folder.path(), "lib/../Main.sol", "lib/..").unwrap();
    assert_unchanged(folder.path());
}

#[test]
fn a_yul_source_in_the_output_folder_stays_as_it_is() {
    let folder = tempfile::tempdir().unwrap();
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test-programs");
    let source = walk(&source)
        .into_iter()
        .find(|p| p.extension().is_some_and(|e| e == "yul"))
        .expect("a Yul program");
    let text = std::fs::read_to_string(&source).unwrap();
    let copy = folder.path().join(source.file_name().unwrap());
    std::fs::write(&copy, &text).unwrap();
    record(folder.path(), copy.to_str().unwrap(), ".").unwrap();
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), text);
}

fn walk(folder: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}

#[cfg(unix)]
#[test]
fn links_to_the_sources_do_not_damage_them() {
    use std::os::unix::fs::symlink;
    let folder = tempfile::tempdir().unwrap();
    let main = project(folder.path());
    let elsewhere = tempfile::tempdir().unwrap();

    // The output folder is a link to the project.
    let link = elsewhere.path().join("link");
    symlink(folder.path(), &link).unwrap();
    record(elsewhere.path(), main.to_str().unwrap(), "link").unwrap();
    assert_unchanged(folder.path());

    // The output folder holds a link and a second name of the sources.
    let out = elsewhere.path().join("out");
    std::fs::create_dir_all(out.join("lib")).unwrap();
    symlink(&main, out.join("Main.sol")).unwrap();
    std::fs::hard_link(folder.path().join("lib/Lib.sol"), out.join("lib/Lib.sol")).unwrap();
    record(elsewhere.path(), main.to_str().unwrap(), "out").unwrap();
    assert_unchanged(folder.path());

    // A link to a folder outside the output folder is not followed.
    let trap = elsewhere.path().join("trap");
    std::fs::create_dir(&trap).unwrap();
    symlink(folder.path().join("lib"), trap.join("lib")).unwrap();
    let message = record(elsewhere.path(), main.to_str().unwrap(), "trap").unwrap_err();
    assert!(message.contains("outside the output folder"), "{message}");
    assert_unchanged(folder.path());
}

#[test]
fn another_file_of_the_user_is_not_replaced() {
    let folder = tempfile::tempdir().unwrap();
    let main = project(&folder.path().join("src"));
    // The copy of src/Main.sol would go here.
    let mine = folder.path().join("Main.sol");
    std::fs::write(&mine, "mine").unwrap();
    let message = record(folder.path(), main.to_str().unwrap(), ".").unwrap_err();
    assert!(message.contains("refusing to copy the source"), "{message}");
    assert!(
        message.contains("choose another output folder"),
        "{message}"
    );
    assert_eq!(std::fs::read_to_string(&mine).unwrap(), "mine");
    // Refused before anything is written.
    assert!(!folder.path().join("lib").exists());
    assert_unchanged(&folder.path().join("src"));
}

#[test]
fn copies_of_an_earlier_recording_are_replaced() {
    let folder = tempfile::tempdir().unwrap();
    let main = project(&folder.path().join("src"));
    record(folder.path(), main.to_str().unwrap(), "trace").unwrap();
    let changed = MAIN.replace("Lib.one()", "Lib.one() + 1");
    std::fs::write(&main, &changed).unwrap();
    record(folder.path(), main.to_str().unwrap(), "trace").unwrap();
    let copy = folder.path().join("trace/Main.sol");
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), changed);

    // Unless the user edited the copy since.
    std::fs::write(&copy, "edited").unwrap();
    assert!(record(folder.path(), main.to_str().unwrap(), "trace").is_err());
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), "edited");
}

/// An older recorder left copies but no list. The message must not say that
/// no recording made the file.
#[test]
fn an_old_copy_without_a_list_is_kept_and_the_message_says_what_to_do() {
    let folder = tempfile::tempdir().unwrap();
    let main = project(&folder.path().join("src"));
    project(&folder.path().join("trace"));
    record(folder.path(), main.to_str().unwrap(), "trace").unwrap();
    std::fs::write(&main, MAIN.replace("Lib.one()", "Lib.one() + 1")).unwrap();
    let message = record(folder.path(), main.to_str().unwrap(), "trace").unwrap_err();
    assert!(!message.contains("no earlier recording made"), "{message}");
    assert!(
        message.contains("If it is an old copy, delete it"),
        "{message}"
    );
    assert_unchanged(&folder.path().join("trace"));
    // What the message advises works.
    std::fs::remove_file(folder.path().join("trace/Main.sol")).unwrap();
    record(folder.path(), main.to_str().unwrap(), "trace").unwrap();
}

/// A list of copies can come with a downloaded project. It must not make the
/// recorder take a file of the user for a copy.
#[test]
fn a_list_from_elsewhere_does_not_give_up_a_file_of_the_user() {
    let folder = tempfile::tempdir().unwrap();
    let main = project(&folder.path().join("src"));
    let old = MAIN.replace("Lib.one()", "Lib.one() + 1");

    // A list that somebody's recorder wrote, for the same names and contents.
    let theirs = folder.path().join("theirs");
    std::fs::write(&main, &old).unwrap();
    record(folder.path(), main.to_str().unwrap(), "theirs").unwrap();
    std::fs::write(&main, MAIN).unwrap();

    let mine = folder.path().join("mine");
    std::fs::create_dir(&mine).unwrap();
    std::fs::write(mine.join("Main.sol"), &old).unwrap();
    let list = ".codetracer-source-copies.json";
    std::fs::copy(theirs.join(list), mine.join(list)).unwrap();
    record(folder.path(), main.to_str().unwrap(), "mine").unwrap_err();
    assert_eq!(std::fs::read_to_string(mine.join("Main.sol")).unwrap(), old);

    // One in the plain form that names only the contents.
    let hash = alloy::primitives::keccak256(old.as_bytes());
    std::fs::write(mine.join(list), format!("{{\"Main.sol\": \"{hash:#x}\"}}")).unwrap();
    record(folder.path(), main.to_str().unwrap(), "mine").unwrap_err();
    assert_eq!(std::fs::read_to_string(mine.join("Main.sol")).unwrap(), old);
}

/// The number of a file system can change when it is mounted again. A list
/// written before that must still fit.
#[cfg(unix)]
#[test]
fn copies_are_known_after_the_file_system_got_another_number() {
    use std::os::unix::fs::MetadataExt;
    let folder = tempfile::tempdir().unwrap();
    let main = project(&folder.path().join("src"));
    record(folder.path(), main.to_str().unwrap(), "trace").unwrap();
    let copy = folder.path().join("trace/Main.sol");
    let list = folder.path().join("trace/.codetracer-source-copies.json");
    let written = std::fs::read_to_string(&list).unwrap();
    let mut marks: std::collections::BTreeMap<String, String> =
        serde_json::from_str(&written).unwrap();
    let changed = MAIN.replace("Lib.one()", "Lib.one() + 1");
    std::fs::write(&main, &changed).unwrap();

    let metadata = copy.metadata().unwrap();
    let (inode, time) = (
        metadata.ino().to_string(),
        format!("{}.{:09}", metadata.ctime(), metadata.ctime_nsec()),
    );
    // What still ties the list to this file: with another inode or another
    // time in it, the copy is kept.
    let mark = marks["Main.sol"].clone();
    for (part, other) in [(&inode, "1"), (&time, "1.000000001")] {
        let mut parts: Vec<&str> = mark.split(':').collect();
        let place = parts.iter().rposition(|p| p == part).expect("in the mark");
        parts[place] = other;
        marks.insert("Main.sol".to_string(), parts.join(":"));
        std::fs::write(&list, serde_json::to_string(&marks).unwrap()).unwrap();
        record(folder.path(), main.to_str().unwrap(), "trace").unwrap_err();
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), MAIN);
    }

    // As if the list had been written under another number.
    let mut parts: Vec<String> = mark.split(':').map(str::to_string).collect();
    let before_inode = parts.iter().rposition(|p| *p == inode).unwrap();
    for part in &mut parts[..before_inode] {
        *part = (metadata.dev() + 1).to_string();
    }
    marks.insert("Main.sol".to_string(), parts.join(":"));
    std::fs::write(&list, serde_json::to_string(&marks).unwrap()).unwrap();
    record(folder.path(), main.to_str().unwrap(), "trace").unwrap();
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), changed);
}
