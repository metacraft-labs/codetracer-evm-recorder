//! Locals, parameters and return values, compared with values worked out by
//! hand from the source.
//!
//! The rule under test: a step never shows a value its variable did not hold.
//! What the recorder cannot read is recorded as an error value that says
//! "not available", shown here as `n/a`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

type Values = BTreeMap<String, String>;

/// One recorded call: its arguments, its steps and what it returned.
#[derive(Debug, Default)]
struct Call {
    function: String,
    arguments: Vec<String>,
    /// Per step: the line, and every `(name, value)` in recorded order.
    steps: Vec<(i64, Vec<(String, String)>)>,
    returned: String,
}

fn text(value: &serde_json::Value) -> String {
    let list = |key: &str| {
        let items = value[key].as_array().expect("elements");
        items.iter().map(text).collect::<Vec<_>>().join(", ")
    };
    match value["kind"].as_str().unwrap_or("") {
        "Int" => value["i"].as_i64().expect("i").to_string(),
        "BigInt" => {
            let sign = if value["negative"] == true { "-" } else { "" };
            format!("{sign}0x{}", value["b_hex"].as_str().expect("b_hex"))
        }
        "Bool" => value["text"].as_str().expect("text").to_string(),
        "Raw" => value["r"].as_str().expect("r").to_string(),
        "String" => format!("\"{}\"", value["text"].as_str().expect("text")),
        "Sequence" => format!("[{}]", list("elements")),
        "Tuple" => format!("({})", list("elements")),
        "Struct" => format!("{{{}}}", list("field_values")),
        "Error" => {
            assert_eq!(value["msg"], "not available", "{value}");
            "n/a".to_string()
        }
        "Void" | "None" => "void".to_string(),
        other => panic!("unexpected value kind {other}: {value}"),
    }
}

fn ct_print() -> PathBuf {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../codetracer-trace-format-nim")
        .join(format!("ct-print{}", std::env::consts::EXE_SUFFIX));
    assert!(path.is_file(), "ct-print required at {path:?}");
    path
}

fn record(program: &str, function: &str, solc: Option<&Path>) -> Vec<Call> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let out = tempfile::tempdir().expect("tempdir");
    let mut command = Command::new(env!("CARGO_BIN_EXE_codetracer-evm-recorder"));
    command
        .arg("record")
        .arg(root.join("test-programs/local_values").join(program))
        .arg("--out-dir")
        .arg(out.path())
        .args(["--function", function])
        .env_remove("CODETRACER_EVM_RECORDER_DISABLED")
        .env_remove("CODETRACER_EVM_RECORDER_OUT_DIR");
    if let Some(solc) = solc {
        command.env("SOLC_PATH", solc);
    }
    let recorded = command.output().expect("run the recorder");
    assert!(
        recorded.status.success(),
        "recording {program} failed: {}",
        String::from_utf8_lossy(&recorded.stderr)
    );
    decode(out.path())
}

/// The calls in the container written to `out`.
fn decode(out: &Path) -> Vec<Call> {
    let ct_print = ct_print();
    let container = std::fs::read_dir(out)
        .expect("out dir")
        .map(|e| e.expect("entry").path())
        .find(|p| p.extension().is_some_and(|e| e == "ct"))
        .expect("a .ct file");
    let printed = Command::new(ct_print)
        .args(["--full", "--strip-paths"])
        .arg(container)
        .output()
        .expect("run ct-print");
    assert!(printed.status.success(), "ct-print failed");
    let doc: serde_json::Value = serde_json::from_slice(&printed.stdout).expect("JSON");
    calls_of(&doc)
}

/// The calls of a recording, in the order they were entered.
fn calls_of(doc: &serde_json::Value) -> Vec<Call> {
    let mut calls: Vec<Call> = Vec::new();
    let mut open: Vec<usize> = Vec::new();
    let pairs = |list: &serde_json::Value| -> Vec<(String, String)> {
        let items = list.as_array().cloned().unwrap_or_default();
        items
            .iter()
            .map(|v| {
                let name = v["varname"].as_str().or(v["name"].as_str());
                (name.expect("a name").to_string(), text(&v["value"]))
            })
            .collect()
    };
    for event in doc["events"].as_array().expect("events") {
        match event["kind"].as_str().expect("kind") {
            "call_entry" => {
                open.push(calls.len());
                calls.push(Call {
                    function: event["function"].as_str().unwrap_or("").to_string(),
                    arguments: pairs(&event["args"])
                        .into_iter()
                        .map(|(name, value)| format!("{name}={value}"))
                        .collect(),
                    ..Call::default()
                });
            }
            "call_exit" => {
                let call = open.pop().expect("an open call");
                calls[call].returned = text(&event["return_value"]);
            }
            "step" => {
                let call = *open.last().expect("an open call");
                let line = event["line"].as_i64().expect("line");
                calls[call].steps.push((line, pairs(&event["vars"])));
            }
            _ => {}
        }
    }
    calls
}

fn calls_named<'a>(calls: &'a [Call], function: &str) -> Vec<&'a Call> {
    let found: Vec<&Call> = calls.iter().filter(|c| c.function == function).collect();
    assert!(!found.is_empty(), "no call of {function} recorded");
    found
}

/// The one call of `function`.
fn only<'a>(calls: &'a [Call], function: &str) -> &'a Call {
    let found = calls_named(calls, function);
    assert_eq!(found.len(), 1, "calls of {function}");
    found[0]
}

fn show(values: &Values) -> String {
    let shown: Vec<String> = values.iter().map(|(n, v)| format!("{n}={v}")).collect();
    shown.join(" ")
}

/// Each visit of a line, as `line: values at its start -> values at its end`.
/// Steps between the two may only show the one or the other.
fn visits(call: &Call) -> Vec<String> {
    let mut out = Vec::new();
    for steps in call.steps.chunk_by(|a, b| a.0 == b.0) {
        let mut start = Values::new();
        for (name, value) in &steps[0].1 {
            start.entry(name.clone()).or_insert(value.clone());
        }
        // A variable first stored during the line has no value at its start.
        let mut end = Values::new();
        end.extend(steps.last().expect("a step").1.iter().cloned());
        let mut now = Values::new();
        for (name, value) in steps.iter().flat_map(|(_, values)| values) {
            let was = now.insert(name.clone(), value.clone());
            let from_start =
                start.get(name) == Some(value) && was.as_ref().is_none_or(|w| w == value);
            assert!(
                from_start || end.get(name).is_none_or(|e| e == value),
                "{} line {}: {name}={value} is neither its value before nor after the line",
                call.function,
                steps[0].0
            );
        }
        let (start, end) = (show(&start), show(&end));
        out.push(if start == end {
            format!("{}: {start}", steps[0].0)
        } else {
            format!("{}: {start} -> {end}", steps[0].0)
        });
    }
    out
}

/// Every value each variable of the call shows, repeats left out.
fn histories(call: &Call) -> Vec<String> {
    let mut all: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (name, value) in call.steps.iter().flat_map(|(_, values)| values) {
        let seen = all.entry(name).or_default();
        if seen.last() != Some(&value.as_str()) {
            seen.push(value);
        }
    }
    let shown = all.iter().map(|(n, v)| format!("{n}: {}", v.join(" | ")));
    shown.collect()
}

/// A solc that adds `flag` to the compilation the recorder asks for.
#[cfg(unix)]
fn solc_with(dir: &Path, flag: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("solc-with-flag");
    let script = [
        "#!/bin/sh",
        "case \"$1\" in",
        "--standard-json) exec solc \"$@\" ;;",
        &format!("*) exec solc {flag} \"$@\" ;;"),
        "esac",
    ]
    .join("\n");
    std::fs::write(&path, script).expect("write the wrapper");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    path
}

const BIG: &str = "0x13aaf504e4bc1e62173f87a435fd4ea4a5c95c10a880000000";
const MAX: &str = "0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
const BIG_PLUS_8: &str = "0x13aaf504e4bc1e62173f87a435fd4ea4a5c95c10a880000008";

/// `Sums.compute` line by line.
fn sums_by_hand() -> Vec<String> {
    // 123456789012345678901234567890 * 10^30, checked apart from solc.
    let ten_to_30 = alloy::primitives::U256::from(10u64).pow(alloy::primitives::U256::from(30));
    let factor: alloy::primitives::U256 = "123456789012345678901234567890".parse().unwrap();
    assert_eq!(format!("0x{:x}", factor * ten_to_30), BIG);

    vec![
        "6: ".to_string(),
        "7:  -> s=5".to_string(),
        "8: s=5 -> i=0 s=5".to_string(),
        "9: i=0 s=5".to_string(),
        "10: i=0 s=5".to_string(),
        "11: i=0 s=5 -> i=1 s=5".to_string(),
        "9: i=1 s=5".to_string(),
        "10: i=1 s=5 -> i=1 s=6".to_string(),
        "11: i=1 s=6 -> i=2 s=6".to_string(),
        "9: i=2 s=6".to_string(),
        "10: i=2 s=6 -> i=2 s=8".to_string(),
        "11: i=2 s=8 -> i=3 s=8".to_string(),
        "9: i=3 s=8".to_string(),
        format!("13: i=3 s=8 -> big={BIG} i=3 s=8"),
        format!("14: big={BIG} i=3 s=8 -> big={BIG_PLUS_8} i=3 s=8"),
        format!("15: big={BIG_PLUS_8} i=3 s=8 -> big={BIG_PLUS_8} i=3 neg=-7 s=8"),
        format!("16: big={BIG_PLUS_8} i=3 neg=-7 s=8 -> big={BIG_PLUS_8} i=3 neg=-21 s=8"),
        format!(
            "17: big={BIG_PLUS_8} i=3 neg=-21 s=8 -> big={BIG_PLUS_8} flag=true i=3 neg=-21 s=8"
        ),
        format!("18: big={BIG_PLUS_8} flag=true i=3 neg=-21 s=8"),
        "6: ".to_string(),
    ]
}

/// Every named value in all three rounds of the loop and after it, typed.
#[test]
fn test_locals_in_every_loop_round_and_after() {
    let calls = record("Sums.sol", "compute", None);
    assert_eq!(visits(only(&calls, "compute")), sums_by_hand());
}

/// solc 0.8.19 has no `PUSH0` and leaves out the store of `i = 0`, because
/// the slot holds a zero already. `i` is set all the same.
#[test]
fn test_locals_whose_first_store_solc_left_out() {
    let solc = std::env::var_os("SOLC_0_8_19")
        .map(PathBuf::from)
        .or_else(|| {
            let home = std::env::var_os("HOME").map(PathBuf::from)?;
            Some(home.join(".local/solc-0.8.19/solc"))
        })
        .filter(|p| p.is_file())
        .expect("solc 0.8.19 is required: set SOLC_0_8_19");
    let calls = record("Sums.sol", "compute", Some(&solc));
    let mut expected = sums_by_hand();
    // Nothing happens on the line of `i = 0` after its slot exists.
    expected[2] = "8: s=5".to_string();
    assert_eq!(visits(only(&calls, "compute")), expected);
}

#[test]
fn test_compute_returns_eight() {
    let calls = record("Sums.sol", "compute", None);
    assert_eq!(only(&calls, "compute").returned, "8");
}

/// Variables set from calls: no step shows a number the callee left behind,
/// and the caller's variables are all there after the call.
#[test]
fn test_locals_set_from_calls() {
    let calls = record("Calls.sol", "run", None);
    assert_eq!(
        visits(only(&calls, "run")),
        [
            "6: ",
            "7:  -> gross=1000",
            "8: gross=1000 -> gross=1000 net=960",
            "9: gross=1000 net=960 -> gross=1000 net=960 paid=576",
            "10: gross=1000 net=960 paid=576 -> gross=1000 high=577 low=575 net=960 paid=576",
            concat!(
                "11: gross=1000 high=577 low=575 net=960 paid=576",
                " -> gross=1000 high=577 low=575 net=960 paid=576 rest=384"
            ),
            "12: gross=1000 high=577 low=575 net=960 paid=576 rest=384",
            "6: ",
        ]
    );
    assert_eq!(
        visits(only(&calls, "afterFee")),
        [
            "15: amount=1000",
            "16: amount=1000 -> amount=1000 fee=40",
            "17: amount=1000 fee=40",
            "15: amount=1000",
        ]
    );
    // The block's end, on the line of the `for`, still has `part`.
    assert_eq!(
        visits(only(&calls, "share")),
        [
            "20: total=960",
            "21: sum=0 total=960 -> round=1 sum=0 total=960",
            "22: round=1 sum=0 total=960 -> part=96 round=1 sum=0 total=960",
            "23: part=96 round=1 sum=0 total=960 -> part=96 round=1 sum=96 total=960",
            "21: part=96 round=1 sum=96 total=960 -> round=2 sum=96 total=960",
            "22: round=2 sum=96 total=960 -> part=192 round=2 sum=96 total=960",
            "23: part=192 round=2 sum=96 total=960 -> part=192 round=2 sum=288 total=960",
            "21: part=192 round=2 sum=288 total=960 -> round=3 sum=288 total=960",
            "22: round=3 sum=288 total=960 -> part=288 round=3 sum=288 total=960",
            "23: part=288 round=3 sum=288 total=960 -> part=288 round=3 sum=576 total=960",
            "21: part=288 round=3 sum=576 total=960 -> round=4 sum=576 total=960",
            "20: sum=576 total=960",
        ]
    );
    let scale: Vec<Vec<String>> = calls_named(&calls, "scale")
        .into_iter()
        .map(visits)
        .collect();
    let round = |by: u64, scaled: u64| {
        vec![
            format!("27: by={by} value=960"),
            format!("28: by={by} value=960 -> by={by} scaled={scaled} value=960"),
            format!("29: by={by} scaled={scaled} value=960"),
            format!("27: by={by} value=960"),
        ]
    };
    assert_eq!(scale, [round(1, 960), round(2, 1920), round(3, 2880)]);
}

fn arguments_and_returns(calls: &[Call]) -> Vec<String> {
    let user = calls.iter().filter(|c| c.function != "<toplevel>");
    user.map(|c| {
        format!(
            "{}({}) = {}",
            c.function,
            c.arguments.join(", "),
            c.returned
        )
    })
    .collect()
}

const CALLS_ARGUMENTS_AND_RETURNS: [&str; 7] = [
    "run() = 1536",
    "afterFee(amount=1000) = 960",
    "share(total=960) = 576",
    "scale(value=960, by=1) = 96",
    "scale(value=960, by=2) = 192",
    "scale(value=960, by=3) = 288",
    "bounds(middle=576) = (575, 577)",
];

#[test]
fn test_calls_carry_arguments_and_return_values() {
    let calls = record("Calls.sol", "run", None);
    assert_eq!(arguments_and_returns(&calls), CALLS_ARGUMENTS_AND_RETURNS);
}

/// The other places and shapes of locals. `n/a` is the honest answer for what
/// solc's output does not locate or the run does not contain.
#[test]
fn test_locals_of_every_shape() {
    let calls = record("Shapes.sol", "run", None);
    let all = |function: &str| -> Vec<Vec<String>> {
        let found = calls_named(&calls, function);
        found.into_iter().map(histories).collect()
    };
    let returned = |function: &str| -> Vec<&str> {
        let found = calls_named(&calls, function);
        found.into_iter().map(|c| c.returned.as_str()).collect()
    };

    assert_eq!(all("early"), [vec!["n: 5"], vec!["k: 2", "n: 1"]]);
    assert_eq!(returned("early"), ["10", "2"]);
    assert_eq!(returned("pair"), ["(7, true)"]);
    assert_eq!(
        all("named"),
        [["a: 3", "b: -8", "neg: false | true", "total: 0 | -5"]]
    );
    assert_eq!(returned("named"), ["(-5, true)"]);
    assert_eq!(all("wrap"), [["x: 250 | 4"]]);
    assert_eq!(returned("wrap"), ["4"]);
    assert_eq!(all("scopes"), [["acc: 1 | 6 | 26", "t: 5 | 20"]]);
    assert_eq!(
        all("loops"),
        [["acc: 0 | 4", "i: 0 | 1 | 2 | 3", "s: 0 | 4"]]
    );

    // sum = (0 + 1) + (9 + 1) = 11; small[0] = 11 + 3 + 2.
    assert_eq!(
        all("inMemory"),
        [[
            "p: {0, 0, false} | {7, 0, false} | {7, -2, false}",
            "raw: 0x0102",
            "small: [1, 2, 3] | [16, 2, 3]",
            "sum: 11",
            "text: \"hey\"",
            "xs: [0, 0] | [0, 9]",
        ]]
    );
    assert_eq!(returned("inMemory"), ["[0, 9]"]);
    assert_eq!(
        all("total"),
        [["i: 0 | 1 | 2", "items: n/a", "sum: 0 | 1 | 11"]]
    );
    assert_eq!(returned("total"), ["11"]);

    let references: Vec<String> = all("references").remove(0);
    assert!(references.contains(&"q: n/a".to_string()), "{references:?}");
    assert!(references.contains(&"got: 3".to_string()), "{references:?}");

    // The modifier runs twice around the body, with limits 2 and 4: the inner
    // one has its own `seen`, and the outer one still holds 3 after it.
    let twice: Vec<String> = all("twice").remove(0);
    for expected in ["limit: n/a", "seen: 3 | 5 | 15 | 3 | 13", "v: 4", "w: 12"] {
        assert!(
            twice.contains(&expected.to_string()),
            "{expected} in {twice:?}"
        );
    }
    assert_eq!(returned("twice"), ["12"]);

    let factorial: Vec<Vec<String>> = all("factorial")
        .into_iter()
        .map(|h| h.into_iter().filter(|v| v.starts_with("n:")).collect())
        .collect();
    assert_eq!(factorial, [["n: 3"], ["n: 2"], ["n: 1"], ["n: 0"]]);
    assert_eq!(returned("factorial"), ["6", "2", "1", "1"]);

    let words: Vec<String> = all("words").remove(0);
    for expected in [
        "low: -128 | -64",
        "price: 9",
        "side: 1",
        "tag: 0x01020304",
        "who: 0x0000000000000000000000000000000000001234",
    ] {
        assert!(
            words.contains(&expected.to_string()),
            "{expected} in {words:?}"
        );
    }
    assert_eq!(returned("words"), ["void"]);

    // solc's output does not say where a `try` or `catch` clause has its parameters.
    let attempt: Vec<String> = all("attempt").remove(0);
    for expected in ["kept: 0 | 9 | 11", "reason: n/a", "v: n/a"] {
        assert!(
            attempt.contains(&expected.to_string()),
            "{expected} in {attempt:?}"
        );
    }
    assert_eq!(returned("attempt"), ["11"]);
    assert_eq!(
        returned("fails"),
        ["n/a"],
        "a reverted call returns nothing"
    );

    // A constructor has no return address to find its parameters by.
    let constructor = calls
        .iter()
        .map(histories)
        .find(|h| h.iter().any(|v| v.starts_with("doubled:")))
        .expect("the constructor's steps");
    for expected in ["doubled: 10", "seed: n/a"] {
        assert!(
            constructor.contains(&expected.to_string()),
            "{constructor:?}"
        );
    }
}

/// A call the transaction reverted in never returned, which is not the same
/// as returning nothing.
#[test]
fn test_a_reverted_transaction_returns_nothing_made_up() {
    let calls = record("Shapes.sol", "fails", None);
    assert_eq!(only(&calls, "fails").returned, "n/a");
}

/// With the optimizer a slot no longer belongs to one variable, so locals are
/// not available. Arguments and return values still follow the calling
/// convention.
#[cfg(unix)]
#[test]
fn test_optimized_code_shows_no_guessed_locals() {
    let dir = tempfile::tempdir().expect("tempdir");
    let calls = record(
        "Calls.sol",
        "run",
        Some(&solc_with(dir.path(), "--optimize")),
    );
    let recorded = arguments_and_returns(&calls);
    assert!(!recorded.is_empty());
    for call in &recorded {
        assert!(
            CALLS_ARGUMENTS_AND_RETURNS.contains(&call.as_str()),
            "{call} never happened; recorded {recorded:?}"
        );
    }
    let run = histories(only(&calls, "run"));
    for name in ["gross", "net", "paid", "rest"] {
        assert!(run.contains(&format!("{name}: n/a")), "{name} in {run:?}");
    }
    // Parameters too, after the step that enters the function: their slots are
    // free for reuse once they are read.
    for call in &calls {
        for (step, (line, values)) in call.steps.iter().enumerate() {
            for (name, value) in values {
                let argument = step == 0 && call.arguments.contains(&format!("{name}={value}"));
                let shown = format!("{} line {line}: {name}={value}", call.function);
                assert!(argument || value == "n/a", "{shown}");
            }
        }
    }
}

/// solc merges functions with the same instructions and names only the one it
/// keeps. A call that can be of either is of an unknown function; `alone` has
/// no double and keeps its name and values.
#[cfg(unix)]
#[test]
fn test_merged_functions_are_not_given_one_name() {
    let dir = tempfile::tempdir().expect("tempdir");
    let solc = solc_with(dir.path(), "--optimize");
    let calls = record("Merged.sol", "run", Some(&solc));
    assert_eq!(
        arguments_and_returns(&calls),
        [
            "run() = -2",
            "unknown_fn() = n/a",
            "unknown_fn() = n/a",
            "unknown_fn() = n/a",
            "unknown_fn() = n/a",
            "alone(n=8934) = 8935",
            "unknown_fn() = n/a",
            "unknown_fn() = n/a",
        ]
    );

    let named = record("Merged.sol", "run", None);
    assert_eq!(
        arguments_and_returns(&named),
        [
            "run() = -2".to_string(),
            "lowS(p1=-1, p2=-2) = -1".to_string(),
            format!("highU(v1={MAX}, v2=2) = {MAX}"),
            "ab(first=8, second=9) = (8, 9)".to_string(),
            "cd(width=3, height=4) = (3, 4)".to_string(),
            "alone(n=8934) = 8935".to_string(),
            "nestedA() = (8936, 1, 2)".to_string(),
            "nestedB() = (8936, 1, 2)".to_string(),
        ]
    );
}

/// Where a local hides a state variable of the same name, that name shows the
/// local alone; elsewhere it shows the state variable.
#[test]
fn test_state_variables_hidden_by_a_local() {
    let calls = record("Shadow.sol", "run", None);
    assert_eq!(
        histories(only(&calls, "calc")),
        [
            "a: 4",
            "balance: 0 | 9",
            // The state variable before the local `fee` is declared, the
            // local, and the state variable again when the body has ended.
            "fee: 222 | 1222 | 8 | 5",
            "k: 3",
        ]
    );
    let bump = histories(only(&calls, "bump"));
    assert_eq!(bump, ["balance: 111", "fee: 222 | 1222"]);
    let run = histories(only(&calls, "run"));
    assert_eq!(run, ["balance: 111", "fee: 222 | 5"]);
}

/// A merged function is found wherever its only call stands: outside of a
/// function, or in the expression that says which function to call.
#[cfg(unix)]
#[test]
fn test_merged_functions_called_in_unusual_places() {
    let dir = tempfile::tempdir().expect("tempdir");
    let optimizing = solc_with(dir.path(), "--optimize");
    let twins = |place: &str, solc: Option<&Path>| -> Vec<String> {
        arguments_and_returns(&record("CallPlaces.sol", place, solc))
            .into_iter()
            .filter(|call| call.starts_with("Twins.") || call.starts_with("unknown_fn"))
            .filter(|call| !call.starts_with("Twins.at("))
            .collect()
    };
    let mut wrong = Vec::new();
    for place in [
        "argument",
        "inherited",
        "initial",
        "constructorModifier",
        "modifierArgument",
        "options",
        "listed",
        "chosen",
        "parentheses",
        "returned",
        "pointer",
        "pointerFromFunction",
        "otherPointer",
        "otherPointerFromFunction",
    ] {
        let mut named = twins(place, None);
        named.sort();
        assert_eq!(
            named,
            ["Twins.hi(y=4) = 4", "Twins.lo(x=6) = 6"],
            "{place}, without the optimizer"
        );
        let merged = twins(place, Some(&optimizing));
        if merged != ["unknown_fn() = n/a", "unknown_fn() = n/a"] {
            wrong.push(format!("{place}: {merged:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert_eq!(
        twins("apart", Some(&optimizing)),
        ["Twins.hi(y=4) = 4", "Twins.lo(x=6) = 6"]
    );
}

/// Only the optimizer merges functions. Without it every function keeps its
/// name, in via-IR code too, where an unused or simple function can leave no
/// range of its own.
#[cfg(unix)]
#[test]
fn test_no_function_is_unknown_without_the_optimizer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let solc = solc_with(dir.path(), "--via-ir");
    for program in ["Shapes.sol", "Calls.sol", "Merged.sol"] {
        for solc in [None, Some(&solc)] {
            let calls = record(program, "run", solc.map(|s| s.as_path()));
            let names: Vec<&str> = calls.iter().map(|c| c.function.as_str()).collect();
            assert!(names.contains(&"run"), "{program}: {names:?}");
            assert!(!names.contains(&"unknown_fn"), "{program}: {names:?}");
        }
    }
}

/// The via-IR pipeline places everything differently: nothing is read.
#[cfg(unix)]
#[test]
fn test_via_ir_code_shows_no_guessed_values() {
    let dir = tempfile::tempdir().expect("tempdir");
    let calls = record("Calls.sol", "run", Some(&solc_with(dir.path(), "--via-ir")));
    let mut unavailable = 0;
    for call in &calls {
        for history in histories(call) {
            assert!(history.ends_with(": n/a"), "{} {history}", call.function);
            unavailable += 1;
        }
        for argument in &call.arguments {
            assert!(argument.ends_with("=n/a"), "{} {argument}", call.function);
        }
        assert!(
            ["n/a", "void"].contains(&call.returned.as_str()),
            "{} returned {}",
            call.function,
            call.returned
        );
    }
    assert!(
        unavailable >= 5,
        "the locals must be named as not available"
    );
}

/// The on-chain route compiles from the verified sources by standard JSON,
/// whose output does not repeat the settings. They have to reach the locals
/// all the same, or every one of them is "not available".
#[tokio::test(flavor = "multi_thread")]
async fn test_locals_of_a_contract_compiled_from_its_verified_sources() {
    use alloy::network::{EthereumWallet, TransactionBuilder};
    use alloy::primitives::{Bytes, keccak256};
    use alloy::providers::{Provider, ProviderBuilder};
    use alloy::rpc::types::TransactionRequest;
    use alloy::signers::local::PrivateKeySigner;
    use codetracer_evm_recorder::contract_registry::ContractRegistry;
    use codetracer_evm_recorder::source_fetcher::{
        SourcifyContract, SourcifyMatch, SourcifySourceFile,
        compile_sourcify_bundle_with_immutables,
    };
    use codetracer_evm_recorder::{anvil_node, onchain, recorder::EvmRecorder, replay};

    let folder = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test-programs/local_values");
    let compiled = Command::new("solc")
        .current_dir(&folder)
        .args(["--combined-json", "bin,metadata", "Sums.sol"])
        .output()
        .expect("run solc");
    assert!(compiled.status.success());
    let compiled: serde_json::Value = serde_json::from_slice(&compiled.stdout).expect("JSON");
    let contract = &compiled["contracts"]["Sums.sol:Sums"];
    let bundle = SourcifyContract {
        match_status: SourcifyMatch::Full,
        sources: vec![SourcifySourceFile {
            name: "Sums.sol".to_string(),
            path: "Sums.sol".to_string(),
            content: std::fs::read_to_string(folder.join("Sums.sol")).expect("source"),
        }],
        metadata_json: Some(contract["metadata"].as_str().expect("metadata").to_string()),
    };
    let recompiled = compile_sourcify_bundle_with_immutables(&bundle, "solc", Some("Sums"))
        .expect("compile the bundle");

    let anvil = anvil_node::spawn(alloy::node_bindings::Anvil::new()).expect("anvil");
    let signer: PrivateKeySigner = anvil.keys()[0].clone().into();
    let from = signer.address();
    let provider = ProviderBuilder::new()
        .wallet(EthereumWallet::from(signer))
        .connect_http(anvil.endpoint().parse().expect("url"));
    let code = alloy::hex::decode(contract["bin"].as_str().expect("bin")).expect("hex");
    let deploy = TransactionRequest::default()
        .from(from)
        .with_deploy_code(Bytes::from(code));
    let deployed = provider.send_transaction(deploy).await.expect("deploy");
    let receipt = deployed.get_receipt().await.expect("receipt");
    let address = receipt.contract_address.expect("address");
    let call = TransactionRequest::default()
        .from(from)
        .to(address)
        .with_input(Bytes::copy_from_slice(&keccak256("compute()")[..4]));
    let sent = provider.send_transaction(call).await.expect("call");
    let transaction = sent.get_receipt().await.expect("receipt").transaction_hash;

    let options = replay::ReplayOptions {
        capture_memory: true,
    };
    let replayed = replay::replay_transaction_detailed(&anvil.endpoint(), transaction, options)
        .await
        .expect("replay");
    let struct_logs = onchain::execution_data_to_struct_logs(&replayed.execution);
    let mut registry = ContractRegistry::new();
    registry.register(address, recompiled.artifacts);
    let out = tempfile::tempdir().expect("tempdir");
    let mut recorder = EvmRecorder::new("verified", out.path()).expect("recorder");
    recorder.initialize().expect("initialize");
    recorder
        .record_from_structlog_multi_contract(&struct_logs, &registry, address)
        .expect("record");
    recorder.finalize().expect("finalize");

    let calls = decode(out.path());
    let compute = only(&calls, "compute");
    assert_eq!(visits(compute), sums_by_hand());
    assert_eq!(compute.returned, "8");
}
