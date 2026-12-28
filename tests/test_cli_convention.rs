//! CLI convention regression tests for the EVM recorder.
//!
//! These tests pin down the recorder's compliance with
//! `Recorder-CLI-Conventions.md` (in `codetracer-specs`):
//!
//!   * §3 — `--out-dir` / `-o` is the canonical output flag.
//!   * §4 — recorders never expose a `--format` flag (CTFS-only).
//!     Human-readable conversion is performed by `ct print` from
//!     `codetracer-trace-format-nim`.
//!   * §5 — `CODETRACER_EVM_RECORDER_OUT_DIR` is honoured as a
//!     fallback for `--out-dir`; `CODETRACER_EVM_RECORDER_DISABLED`
//!     skips recording entirely.
//!
//! `--trace-dir` is kept as a deprecated alias so existing scripts
//! don't break immediately; it must still work AND emit a one-line
//! stderr deprecation note.
//!
//! See `AUDIT-CTFS-2026-05.md` ("Convention compliance follow-up")
//! for the full record.

use std::path::{Path, PathBuf};
use std::process::Command;

// ---------------------------------------------------------------------------
// Toolchain detection
// ---------------------------------------------------------------------------

fn has_solc() -> bool {
    Command::new("solc")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn has_anvil() -> bool {
    Command::new("anvil")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Path to the `ct-print` binary shipped with `codetracer-trace-format-nim`.
///
/// Tests that need to make content-level assertions on a recorded
/// trace pipe the `.ct` container through `ct-print --json` and
/// assert on the resulting JSON.  This is the workflow that
/// `Recorder-CLI-Conventions.md` §4 prescribes for downstream tools /
/// golden snapshots.
fn ct_print_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("codetracer-trace-format-nim")
        .join(format!("ct-print{}", std::env::consts::EXE_SUFFIX))
}

/// Helper: collect every `.ct` file in `out_dir`.
fn ct_files_in(out_dir: &Path) -> Vec<PathBuf> {
    if !out_dir.exists() {
        return Vec::new();
    }
    std::fs::read_dir(out_dir)
        .expect("read_dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "ct"))
        .collect()
}

/// Path to the canonical FlowTest.sol fixture.
fn flow_test_source() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("contracts/FlowTest.sol")
}

// ---------------------------------------------------------------------------
// §3 / §4 — `--help` shape
// ---------------------------------------------------------------------------

/// The CLI binary must not expose a `--format` flag at any level.
/// Convention: `Recorder-CLI-Conventions.md` §4 — recorders are
/// CTFS-only.
#[test]
fn test_no_format_flag_in_help() {
    let bin = env!("CARGO_BIN_EXE_codetracer-evm-recorder");

    for subcmd in [None, Some("record"), Some("trace-onchain")] {
        let mut cmd = Command::new(bin);
        if let Some(s) = subcmd {
            cmd.arg(s);
        }
        cmd.arg("--help");

        let output = cmd.output().expect("failed to run --help");
        assert!(
            output.status.success(),
            "--help (subcmd={:?}) should exit 0",
            subcmd
        );

        let help = String::from_utf8_lossy(&output.stdout);
        assert!(
            !help.contains("--format"),
            "--help (subcmd={:?}) must not advertise --format; got:\n{help}",
            subcmd
        );
        assert!(
            !help.contains("CODETRACER_FORMAT"),
            "--help (subcmd={:?}) must not advertise CODETRACER_FORMAT; got:\n{help}",
            subcmd
        );
    }
}

/// `--help` must mention `ct print` so users know where to go for
/// human-readable conversion of the recorded CTFS bundle.
#[test]
fn test_help_mentions_ct_print() {
    let bin = env!("CARGO_BIN_EXE_codetracer-evm-recorder");
    let output = Command::new(bin)
        .arg("--help")
        .output()
        .expect("failed to run --help");
    assert!(output.status.success(), "--help should exit 0");

    let help = String::from_utf8_lossy(&output.stdout);
    assert!(
        help.contains("ct print"),
        "--help must mention `ct print` as the conversion tool; got:\n{help}"
    );
}

// ---------------------------------------------------------------------------
// §5 — env-var contract
// ---------------------------------------------------------------------------

/// `CODETRACER_EVM_RECORDER_OUT_DIR` must be honoured as a fallback
/// for `--out-dir`.  Convention: `Recorder-CLI-Conventions.md` §5.
///
/// Real recorder run — requires solc + anvil on PATH (Nix dev shell).
#[test]
fn test_env_out_dir_used_when_flag_omitted() {
    assert!(has_solc(), "solc required on PATH");
    assert!(has_anvil(), "anvil required on PATH");

    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let env_out_dir = tmp_dir.path().join("via-env");

    let bin = env!("CARGO_BIN_EXE_codetracer-evm-recorder");
    let output = Command::new(bin)
        .args(["record"])
        .arg(flow_test_source())
        .args(["--function", "compute"])
        .env("CODETRACER_EVM_RECORDER_OUT_DIR", &env_out_dir)
        .env_remove("CODETRACER_EVM_RECORDER_DISABLED")
        .output()
        .expect("failed to run recorder");

    assert!(
        output.status.success(),
        "recorder should succeed when CODETRACER_EVM_RECORDER_OUT_DIR is set; \
         stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let ct_files = ct_files_in(&env_out_dir);
    assert!(
        !ct_files.is_empty(),
        "expected the env-supplied output dir {:?} to receive the .ct container",
        env_out_dir
    );
}

/// `CODETRACER_EVM_RECORDER_DISABLED=1` must skip recording entirely.
/// The recorder process should still exit 0 — the EVM recorder doesn't
/// run a separate target subprocess (it spins up Anvil and calls the
/// contract itself), so "disabled" simply means "don't write any
/// trace artefacts and skip the Anvil round-trip".
///
/// Note: we don't require solc/anvil here because the disabled path
/// must short-circuit before any toolchain calls.
#[test]
fn test_env_disabled_skips_recording() {
    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let out_dir = tmp_dir.path().join("should-stay-empty");

    let bin = env!("CARGO_BIN_EXE_codetracer-evm-recorder");
    let output = Command::new(bin)
        .args(["record"])
        .arg(flow_test_source())
        .args(["--out-dir"])
        .arg(&out_dir)
        .env("CODETRACER_EVM_RECORDER_DISABLED", "1")
        .output()
        .expect("failed to run recorder");

    assert!(
        output.status.success(),
        "recorder should succeed in disabled mode; stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // No .ct file should have been written.
    assert!(
        !out_dir.exists() || ct_files_in(&out_dir).is_empty(),
        "no .ct container should be written when CODETRACER_EVM_RECORDER_DISABLED=1; \
         got files in {:?}",
        out_dir
    );
}

// ---------------------------------------------------------------------------
// Deprecated `--trace-dir` alias
// ---------------------------------------------------------------------------

/// The legacy `--trace-dir` flag must still work (existing scripts
/// shouldn't break immediately) AND must emit a one-line stderr
/// deprecation note.  See `Recorder-CLI-Conventions.md` §3.
#[test]
fn test_trace_dir_alias_still_works_with_deprecation_note() {
    assert!(has_solc(), "solc required on PATH");
    assert!(has_anvil(), "anvil required on PATH");

    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let out_dir = tmp_dir.path().join("legacy-trace-dir");

    let bin = env!("CARGO_BIN_EXE_codetracer-evm-recorder");
    let output = Command::new(bin)
        .args(["record"])
        .arg(flow_test_source())
        .args(["--trace-dir"])
        .arg(&out_dir)
        .args(["--function", "compute"])
        .env_remove("CODETRACER_EVM_RECORDER_DISABLED")
        .env_remove("CODETRACER_EVM_RECORDER_OUT_DIR")
        .output()
        .expect("failed to run recorder");

    assert!(
        output.status.success(),
        "legacy --trace-dir should still work; stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // Deprecation note must surface on stderr.
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--trace-dir is deprecated"),
        "stderr must contain a deprecation note for --trace-dir; got:\n{stderr}"
    );

    // The legacy flag still routes to the resolved output dir.
    let ct_files = ct_files_in(&out_dir);
    assert!(
        !ct_files.is_empty(),
        "expected --trace-dir to receive the .ct container; dir: {:?}",
        out_dir
    );
}

// ---------------------------------------------------------------------------
// `ct print` integration — content-level assertion on a real recording
// ---------------------------------------------------------------------------

/// Record `FlowTest.sol`, then convert the produced `.ct` container to
/// JSON via `ct-print` and assert on:
///
/// 1. **Structural anchors** (legacy layer): `ct-print --json` output
///    contains the source filename, contract program label, the `add`
///    Solidity helper in the function table, and the storage variable
///    names somewhere in the textual rendering.
/// 2. **Exact decoded values** (the layer enabled by `ct-print --full`):
///    the FlowTest.sol contract executes `compute()` with `a=10`,
///    `b=20`, `storedA = a = 10`, `result = add(a, b) = 30`,
///    `storedResult = result = 30`, where `add(x, y) = x + y`.  The
///    recorder must surface stable byte-level snapshots of those
///    storage / parameter values, decoded by `ct-print --full` to
///    `{"kind":"Raw","r":"0x<hex>","type_id":N}`.
///
/// **EVM-specific note**: the EVM recorder writes every variable value
/// as `ValueRecord::Raw{r:[bytes]}` (a stack/memory slice) rather than
/// the typed `ValueRecord::Int{i,...}` variant the cairo / cardano /
/// circom / aiken recorders use.  This is a pre-existing recorder
/// limitation — the EVM has no source-level let-binding semantics on
/// the stack, so the recorder snapshots raw stack words at every
/// JUMP/PUSH transition, mixing in dispatcher noise (function
/// selectors like `0x4b`, hashes like `0xb9`) with the source values.
/// See `AUDIT-CTFS-2026-05.md` ("Internal-call `register_return`
/// value", "Internal-call `Call.args` staged from the callee stack")
/// for the open follow-ups around typed-value emission.
///
/// The test therefore asserts on **stable Raw-payload anchors** — the
/// final post-storage values for `storedA` (= `0xa` = 10) and
/// `storedResult` (= `0x1e` = 30), and the recovered `add(x, y)`
/// callee parameters (`x = 0xa = 10`, `y = 0x14 = 20`, surfaced via
/// the AST-aware stack-label seeding from
/// `AUDIT-CTFS-2026-05.md` §4).  The strict `value.kind == "Raw"`
/// invariant means: if a future EVM recorder upgrade emits
/// `ValueRecord::Int` (or any other variant), this test fails loudly
/// and the next maintainer extends the assertion to the new variant
/// rather than silently accepting it.
///
/// Pre-2026-05-08 a similar assertion was made directly on a recorder-
/// emitted `trace.json` file.  The convention now mandates CTFS-only
/// output; `ct print` is the canonical conversion tool.  See
/// `Recorder-CLI-Conventions.md` §4.  `ct-print --full` (added
/// 2026-05 in `codetracer-trace-format-nim`) is what enables the
/// exact-value layer — its output is a deterministic JSON document
/// with every CBOR `ValueRecord` decoded to a structured form.
#[test]
fn test_recorded_trace_via_ct_print_json() {
    assert!(has_solc(), "solc required on PATH");
    assert!(has_anvil(), "anvil required on PATH");

    let ct_print = ct_print_path();
    assert!(
        ct_print.is_file(),
        "ct-print required at {}",
        ct_print.display()
    );

    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let out_dir = tmp_dir.path().join("traces");

    let bin = env!("CARGO_BIN_EXE_codetracer-evm-recorder");
    let output = Command::new(bin)
        .args(["record"])
        .arg(flow_test_source())
        .args(["--out-dir"])
        .arg(&out_dir)
        .args(["--function", "compute"])
        .env_remove("CODETRACER_EVM_RECORDER_DISABLED")
        .env_remove("CODETRACER_EVM_RECORDER_OUT_DIR")
        .output()
        .expect("failed to run recorder");

    assert!(
        output.status.success(),
        "recorder should succeed; stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let ct_files = ct_files_in(&out_dir);
    assert!(
        !ct_files.is_empty(),
        "expected a .ct container in {:?}",
        out_dir
    );

    // -----------------------------------------------------------------
    // Layer 1 (legacy): ct-print --json — substring presence checks.
    // Kept as a safety net so a regression in the textual rendering
    // is caught even if --full's JSON shape evolves.
    // -----------------------------------------------------------------
    let print_out = Command::new(&ct_print)
        .args(["--json"])
        .arg(&ct_files[0])
        .output()
        .expect("failed to run ct-print");

    assert!(
        print_out.status.success(),
        "ct-print --json should succeed; stderr: {}",
        String::from_utf8_lossy(&print_out.stderr)
    );

    let stdout_json = String::from_utf8_lossy(&print_out.stdout);
    assert!(
        !stdout_json.is_empty(),
        "ct-print --json produced empty output"
    );

    assert!(
        stdout_json.contains("FlowTest.sol"),
        "ct-print --json output should mention the source file; got:\n{stdout_json}"
    );
    // `metadata.program` carries the canonical absolute path of the
    // source file (recorder-test-requirements.md §1).  Pre-2026-05 the
    // EVM recorder labelled the trace with the bare contract name
    // (`"FlowTest"`); the spec-correct label is the source path.
    //
    // Compare it as a parsed JSON *value* rather than a raw-text
    // substring: a Windows canonical path contains backslashes (and the
    // `\\?\` extended-length prefix), which JSON-escapes to doubled
    // backslashes in the serialized text -- so a substring check against
    // the un-escaped `PathBuf` string would never match on Windows.
    let expected_program = flow_test_source()
        .canonicalize()
        .expect("FlowTest.sol must be canonicalizable")
        .to_string_lossy()
        .to_string();
    let print_doc: serde_json::Value =
        serde_json::from_str(&stdout_json).expect("ct-print --json must emit valid JSON");
    let program_label = print_doc["metadata"]["program"]
        .as_str()
        .expect("ct-print --json output must carry metadata.program");
    assert_eq!(
        program_label, expected_program,
        "ct-print --json `metadata.program` should be the canonical source \
         path (recorder-test-requirements §1)"
    );
    assert!(
        stdout_json.contains("\"add\""),
        "ct-print --json output should mention the `add` Solidity helper \
         in the function table; got:\n{stdout_json}"
    );
    for varname in ["storedA", "storedResult"] {
        assert!(
            stdout_json.contains(&format!("\"{varname}\"")),
            "ct-print --json output should mention the `{varname}` storage \
             variable in the varname table; got:\n{stdout_json}"
        );
    }

    // -----------------------------------------------------------------
    // Layer 2 (the upgrade): ct-print --full — exact decoded values.
    // -----------------------------------------------------------------
    let full_output = Command::new(&ct_print)
        .args(["--full", "--strip-paths"])
        .arg(&ct_files[0])
        .output()
        .expect("failed to run ct-print --full");

    assert!(
        full_output.status.success(),
        "ct-print --full should succeed; stderr: {}",
        String::from_utf8_lossy(&full_output.stderr)
    );

    let doc: serde_json::Value = serde_json::from_slice(&full_output.stdout)
        .expect("ct-print --full should emit valid JSON");

    // ----- Function table: `add` must appear --------------------------
    // The EVM recorder resolves internal Solidity calls' function names
    // via the AST lookahead from `AUDIT-CTFS-2026-05.md` §3, so `add`
    // (the only internal Solidity helper called from `compute()`) lands
    // in the function table as a bare identifier.
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        functions.iter().any(|f| f.ends_with("add")),
        "expected `add` in functions table; got {:?}",
        functions
    );

    // ----- Path table: the canonical fixture path must appear ---------
    let paths: Vec<&str> = doc["paths"]
        .as_array()
        .expect("paths array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        paths.iter().any(|p| p.ends_with("FlowTest.sol")),
        "expected FlowTest.sol in paths table; got {:?}",
        paths
    );

    // Unstripped paths must reference the canonical input source_path (not
    // the copy inside out_dir) so Ctrl+R / editor navigation opens the real
    // user source file.
    let unstripped_output = Command::new(&ct_print)
        .args(["--full"])
        .arg(&ct_files[0])
        .output()
        .expect("failed to run unstripped ct-print --full");
    assert!(
        unstripped_output.status.success(),
        "unstripped ct-print --full should succeed; stderr: {}",
        String::from_utf8_lossy(&unstripped_output.stderr)
    );
    let unstripped_doc: serde_json::Value = serde_json::from_slice(&unstripped_output.stdout)
        .expect("unstripped ct-print --full should emit valid JSON");
    let canonical_fixture = flow_test_source()
        .canonicalize()
        .expect("FlowTest.sol should canonicalize");
    let canonical_str = canonical_fixture.to_string_lossy();
    let unstripped_paths: Vec<&str> = unstripped_doc["paths"]
        .as_array()
        .expect("unstripped paths array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        unstripped_paths
            .iter()
            .any(|p| *p == canonical_str.as_ref()),
        "expected canonical source path `{canonical_str}` in unstripped paths; got {unstripped_paths:?}"
    );
    let out_dir_copy = out_dir.join("FlowTest.sol");
    let out_dir_copy_str = out_dir_copy.to_string_lossy();
    assert!(
        !unstripped_paths
            .iter()
            .any(|p| *p == out_dir_copy_str.as_ref()),
        "unstripped paths must not point to trace-dir copy `{out_dir_copy_str}`; got {unstripped_paths:?}"
    );

    // ----- Step / call counts ----------------------------------------
    // The EVM recorder emits column-aware step events: one step per
    // distinct `(line, column)` transition rather than one per source
    // line (recorder commit 0f39133, "emit column-aware step events for
    // Solidity sources"; Column-Aware-Navigation.status.org).  Each
    // sub-expression that occupies its own byte offset on a line lands
    // as its own step, so multi-part lines in `compute()` / `add()`
    // (e.g. `uint256 result = add(a, b);` → the assignment target at
    // col 9, the `add(...)` call at col 26, and the `a` / `b` argument
    // loads at cols 30 / 33) surface as distinct consecutive steps.
    // 33 = the exact column-aware step count for this fixture; the
    // pre-column-aware line-only count was 15 (which equals the number
    // of distinct source *lines* visited — collapse consecutive
    // same-line steps and 33 → 15).
    // These are stable properties of the canonical fixture under the
    // current EVM recorder — if they change, that's a real regression
    // to investigate, not a flake.
    let counts = &doc["counts"];
    assert_eq!(
        counts["steps"].as_u64(),
        Some(33),
        "expected 33 column-aware step events for FlowTest.sol \
         (one per distinct (line, column)); counts={counts}",
    );
    // The genuine dispatcher entry is distinct from the synthetic root.
    // Recorded-entry-identity 4fc5486 and the owning dispatcher contract require
    // root + compute + add, with the original 33 source steps unchanged.
    assert_eq!(
        counts["calls"].as_u64(),
        Some(3),
        "exact root/compute/add count; counts={counts}"
    );
    assert_eq!(
        doc["metadata"]["entry"],
        serde_json::json!({"call_key":1,"function_id":1,"entry_step":3})
    );

    let events = doc["events"].as_array().expect("events array");

    // ----- Call sequence: exactly the program's calls -----------------
    let call_entries: Vec<&str> = events
        .iter()
        .filter(|e| e["kind"] == "call_entry")
        .map(|e| e["function"].as_str().unwrap_or("<unresolved>"))
        .collect();
    assert_eq!(
        call_entries,
        vec!["<toplevel>", "compute", "add"],
        "call_entry sequence"
    );
    let call_exits: Vec<&str> = events
        .iter()
        .filter(|e| e["kind"] == "call_exit")
        .map(|e| e["function"].as_str().unwrap_or("<unresolved>"))
        .collect();
    assert_eq!(
        call_exits,
        vec!["add", "compute", "<toplevel>"],
        "call_exit sequence"
    );
    let calls: Vec<_> = events
        .iter()
        .filter(|e| e["kind"] == "call_entry")
        .collect();
    assert_eq!(
        calls
            .iter()
            .map(|e| e["depth"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    assert_eq!(
        calls
            .iter()
            .map(|e| e["parent_call_key"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        vec![-1, 0, 1]
    );
    assert_eq!(calls[0]["children"], serde_json::json!([1]));
    assert_eq!(calls[1]["children"], serde_json::json!([2]));

    // ----- Strict ValueRecord variant invariant -----------------------
    // Every step var that surfaces must carry a `value.kind` field.
    //
    // The EVM recorder emits two variants today (the upgrade landed
    // when the `_decodes_loop_sums` ignored test was promoted):
    //   * `ValueRecord::Raw` — storage carry-forward and the raw
    //     stack-snapshot path used for internal call args.
    //   * `ValueRecord::Int` — small uint256 / int256 / bool stack
    //     values that fit in i64, surfaced for AST-resolved locals.
    //
    // Each variant is checked strictly: Raw must carry a `0x`-prefixed
    // hex `r` field; Int must carry a numeric `i` field.  Any *other*
    // kind (Sequence / Struct / ...) is a hard error so a future
    // recorder upgrade has to extend this assertion explicitly rather
    // than silently weakening it.
    for ev in events {
        if ev["kind"] != "step" {
            continue;
        }
        let step_index = ev["step_index"].as_u64().unwrap_or_default();
        let vars = ev["vars"].as_array().cloned().unwrap_or_default();
        for v in vars {
            let name = v["varname"].as_str().unwrap_or("<missing>");
            let value = &v["value"];
            let kind = value["kind"].as_str().unwrap_or_else(|| {
                panic!("step {step_index} var `{name}` is missing value.kind; got {value}")
            });
            match kind {
                "Raw" => {
                    let r = value["r"].as_str().unwrap_or_else(|| {
                        panic!(
                            "step {step_index} var `{name}` Raw value missing `r` field; got {value}"
                        )
                    });
                    assert!(
                        r.starts_with("0x"),
                        "step {step_index} var `{name}` Raw `r` should be hex-prefixed; got {r}"
                    );
                }
                "Int" => {
                    let _i = value["i"].as_i64().unwrap_or_else(|| {
                        panic!(
                            "step {step_index} var `{name}` Int value missing `i` field; got {value}"
                        )
                    });
                }
                other => panic!(
                    "step {step_index} var `{name}` decoded as unexpected kind `{other}`; \
                     got {value}; if a new ValueRecord variant has landed for the EVM \
                     recorder, extend this test to assert on it explicitly rather than \
                     silently accepting it"
                ),
            }
        }
    }

    // ----- Exact decoded values (anchored on stable snapshots) --------
    // Small integer storage writes (`SSTORE`), carry-forwards, and internal
    // call args now decode as `ValueRecord::Int` (decimal) rather than `Raw`
    // hex.  Verify that each canonical (var, int_value) pair guaranteed by
    // `compute()` appears at least once across the trace:
    //
    //   * `storedA = a = 10`              → Int(10)
    //   * `storedResult = add(10, 20) = 30` → Int(30)
    //   * `add(x = 10, y = 20)`           → Int(10) and Int(20)
    let observed_ints: Vec<(String, i64)> = events
        .iter()
        .filter(|e| e["kind"] == "step")
        .flat_map(|e| {
            e["vars"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
        })
        .filter_map(|v| {
            if v["value"]["kind"].as_str() != Some("Int") {
                return None;
            }
            let name = v["varname"].as_str()?.to_string();
            let i = v["value"]["i"].as_i64()?;
            Some((name, i))
        })
        .collect();

    let expected: &[(&str, i64)] = &[("storedA", 10), ("storedResult", 30), ("x", 10), ("y", 20)];
    for (name, value) in expected {
        assert!(
            observed_ints.iter().any(|(n, v)| n == name && v == value),
            "expected step variable `{name}` = Int({value}) in --full output; \
             observed = {observed_ints:?}"
        );
    }

    // Internal call arguments for `add(x, y)` must also decode as Int.
    let add_call = events
        .iter()
        .find(|e| e["kind"] == "call_entry" && e["function"] == "add")
        .expect("expected call_entry for `add`");
    let add_args: Vec<(String, Option<i64>)> = add_call["args"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|a| {
            let name = a["varname"].as_str().unwrap_or("").to_string();
            let val = if a["value"]["kind"].as_str() == Some("Int") {
                a["value"]["i"].as_i64()
            } else {
                None
            };
            (name, val)
        })
        .collect();
    assert_eq!(
        add_args,
        vec![("x".to_string(), Some(10)), ("y".to_string(), Some(20))],
        "internal call args for `add` must decode as decimal Int"
    );
}

// ---------------------------------------------------------------------------
// `record` entry-point selection — function, overload, arrays, contract
// ---------------------------------------------------------------------------

fn recorder_bin() -> &'static str {
    env!("CARGO_BIN_EXE_codetracer-evm-recorder")
}

fn write_temp_sol(dir: &Path, name: &str, source: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, source).expect("write temp solidity fixture");
    path
}

fn run_record(source: &Path, out_dir: &Path, extra: &[&str]) -> std::process::Output {
    let mut cmd = Command::new(recorder_bin());
    cmd.args(["record"])
        .arg(source)
        .args(["--out-dir"])
        .arg(out_dir)
        .env_remove("CODETRACER_EVM_RECORDER_DISABLED")
        .env_remove("CODETRACER_EVM_RECORDER_OUT_DIR");
    cmd.args(extra);
    cmd.output().expect("failed to run recorder")
}

fn combined_output(output: &std::process::Output) -> String {
    format!(
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// An unknown `--function` must fail and name the functions that exist.
/// Falling back to the first ABI function records the wrong entry point.
#[test]
fn test_unknown_function_errors_with_available_functions() {
    assert!(has_solc(), "solc required on PATH");
    assert!(has_anvil(), "anvil required on PATH");

    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let out_dir = tmp_dir.path().join("unknown-fn");
    let output = run_record(
        &flow_test_source(),
        &out_dir,
        &["--function", "doesNotExist"],
    );

    assert!(
        !output.status.success(),
        "unknown --function must fail; {}",
        combined_output(&output)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("doesNotExist"),
        "error must name the unknown function; got:\n{stderr}"
    );
    assert!(
        stderr.contains("compute"),
        "error must list available functions such as `compute`; got:\n{stderr}"
    );
    assert!(
        ct_files_in(&out_dir).is_empty(),
        "unknown --function must not write a recording"
    );
}

/// Omitting `--function` keeps the documented default: `run`, or the first
/// function when the contract has no `run`.
#[test]
fn test_default_function_falls_back_when_run_is_absent() {
    assert!(has_solc(), "solc required on PATH");
    assert!(has_anvil(), "anvil required on PATH");

    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let out_dir = tmp_dir.path().join("default-fn");
    let output = run_record(&flow_test_source(), &out_dir, &[]);

    assert!(
        output.status.success(),
        "default --function fallback should record FlowTest.compute; {}",
        combined_output(&output)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("compute"),
        "default fallback should call compute when run is absent; got:\n{stderr}"
    );
    assert!(
        !ct_files_in(&out_dir).is_empty(),
        "default fallback should write a .ct container"
    );
}

/// An overloaded name without a signature is ambiguous and must list the
/// matching signatures. A full signature selects one overload.
#[test]
fn test_overloaded_function_requires_signature() {
    assert!(has_solc(), "solc required on PATH");
    assert!(has_anvil(), "anvil required on PATH");

    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let source = write_temp_sol(
        tmp_dir.path(),
        "Overload.sol",
        r#"
pragma solidity ^0.8.0;
contract Overload {
    function pick(uint256 x) public pure returns (uint256) { return x; }
    function pick(address a) public pure returns (address) { return a; }
    function run() public pure returns (uint256) { return 1; }
}
"#,
    );

    let ambiguous_dir = tmp_dir.path().join("overload-ambiguous");
    let ambiguous = run_record(&source, &ambiguous_dir, &["--function", "pick"]);
    assert!(
        !ambiguous.status.success(),
        "overloaded --function pick must fail; {}",
        combined_output(&ambiguous)
    );
    let stderr = String::from_utf8_lossy(&ambiguous.stderr);
    assert!(
        stderr.contains("pick(uint256)") && stderr.contains("pick(address)"),
        "error must list matching overload signatures; got:\n{stderr}"
    );
    assert!(
        ct_files_in(&ambiguous_dir).is_empty(),
        "ambiguous overload must not write a recording"
    );

    let chosen_dir = tmp_dir.path().join("overload-chosen");
    let chosen = run_record(&source, &chosen_dir, &["--function", "pick(uint256)"]);
    assert!(
        chosen.status.success(),
        "--function 'pick(uint256)' should select that overload; {}",
        combined_output(&chosen)
    );
    let chosen_err = String::from_utf8_lossy(&chosen.stderr);
    assert!(
        chosen_err.contains("pick(uint256)"),
        "selected overload should be the recorded entry point; got:\n{chosen_err}"
    );
    assert!(
        chosen_err.contains("status=ok"),
        "pick(uint256) with the default argument must succeed; got:\n{chosen_err}"
    );
}

/// Array parameters must be encoded as arrays, or refused with the existing
/// unsupported-type diagnostic. Prefix matching `uint*` currently treats
/// `uint256[]` as a scalar, sends the wrong calldata, records the revert,
/// and still exits 0.
#[test]
fn test_array_parameters_are_not_encoded_as_scalars() {
    assert!(has_solc(), "solc required on PATH");
    assert!(has_anvil(), "anvil required on PATH");

    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let source = write_temp_sol(
        tmp_dir.path(),
        "Arrays.sol",
        r#"
pragma solidity ^0.8.0;
contract Arrays {
    function takeUintArr(uint256[] calldata xs) public pure returns (uint256) {
        return xs.length;
    }
    function takeIntArr(int256[] calldata xs) public pure returns (uint256) {
        return xs.length;
    }
    function takeUintFixed(uint256[2] calldata xs) public pure returns (uint256) {
        return xs[0] + xs[1];
    }
    function takeBytes32Arr(bytes32[] calldata xs) public pure returns (uint256) {
        return xs.length;
    }
    function takeAddrArr(address[] calldata xs) public pure returns (uint256) {
        return xs.length;
    }
    function takeBoolFixed(bool[2] calldata xs) public pure returns (bool) {
        return xs[0] || xs[1];
    }
}
"#,
    );

    for function in [
        "takeUintArr",
        "takeIntArr",
        "takeUintFixed",
        "takeBytes32Arr",
        "takeAddrArr",
        "takeBoolFixed",
    ] {
        let out_dir = tmp_dir.path().join(function);
        let output = run_record(&source, &out_dir, &["--function", function]);
        let text = combined_output(&output);
        let stderr = String::from_utf8_lossy(&output.stderr);

        if output.status.success() {
            assert!(
                stderr.contains("status=ok"),
                "{function}: encoded default must produce a successful call, not a recorded revert; {text}"
            );
            assert!(
                !stderr.contains("Transaction reverted"),
                "{function}: wrong calldata must not be sent; {text}"
            );
        } else {
            assert!(
                stderr.contains("cannot synthesise a default value")
                    || stderr.contains("cannot synthesize a default value"),
                "{function}: unsupported array types must use the existing diagnostic; {text}"
            );
            assert!(
                ct_files_in(&out_dir).is_empty(),
                "{function}: a refused type must not write a recording"
            );
        }
    }
}

/// When several deployable contracts exist and none is named like the file,
/// `record` must fail and list the candidates instead of deploying the
/// alphabetically first one.
#[test]
fn test_ambiguous_contract_errors_with_candidates() {
    assert!(has_solc(), "solc required on PATH");
    assert!(has_anvil(), "anvil required on PATH");

    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let source = write_temp_sol(
        tmp_dir.path(),
        "Multi.sol",
        r#"
pragma solidity ^0.8.0;
contract Alpha {
    function run() public pure returns (uint256) { return 1; }
}
contract Beta {
    function run() public pure returns (uint256) { return 2; }
}
"#,
    );
    let out_dir = tmp_dir.path().join("ambiguous-contract");
    let output = run_record(&source, &out_dir, &[]);

    assert!(
        !output.status.success(),
        "several deployable contracts and no file-stem match must fail; {}",
        combined_output(&output)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Alpha") && stderr.contains("Beta"),
        "error must list deployable candidates; got:\n{stderr}"
    );
    assert!(
        ct_files_in(&out_dir).is_empty(),
        "ambiguous contract selection must not write a recording"
    );
}

/// Exactly one deployable contract is taken even when its name differs from
/// the file stem. Interfaces, libraries, and abstract contracts are ignored.
#[test]
fn test_single_deployable_contract_is_selected() {
    assert!(has_solc(), "solc required on PATH");
    assert!(has_anvil(), "anvil required on PATH");

    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let source = write_temp_sol(
        tmp_dir.path(),
        "Wrapper.sol",
        r#"
pragma solidity ^0.8.0;
interface IFace {
    function run() external returns (uint256);
}
library Lib {
    function id(uint256 x) internal pure returns (uint256) { return x; }
}
abstract contract Base {
    function run() public virtual returns (uint256);
}
contract OnlyOne is Base {
    function run() public pure override returns (uint256) { return 7; }
}
"#,
    );
    let out_dir = tmp_dir.path().join("single-deployable");
    let output = run_record(&source, &out_dir, &[]);
    assert!(
        output.status.success(),
        "the single deployable contract should be selected; {}",
        combined_output(&output)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Deployed OnlyOne"),
        "must deploy OnlyOne, not an interface, library, or abstract contract; got:\n{stderr}"
    );
}

/// `--contract` names the deployable contract when the file holds several.
#[test]
fn test_contract_flag_selects_named_contract() {
    assert!(has_solc(), "solc required on PATH");
    assert!(has_anvil(), "anvil required on PATH");

    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let source = write_temp_sol(
        tmp_dir.path(),
        "Multi.sol",
        r#"
pragma solidity ^0.8.0;
contract Alpha {
    function run() public pure returns (uint256) { return 1; }
}
contract Beta {
    function run() public pure returns (uint256) { return 2; }
}
"#,
    );
    let out_dir = tmp_dir.path().join("named-contract");
    let output = run_record(&source, &out_dir, &["--contract", "Beta"]);
    assert!(
        output.status.success(),
        "--contract Beta should deploy Beta; {}",
        combined_output(&output)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Deployed Beta"),
        "--contract Beta must deploy Beta; got:\n{stderr}"
    );
}

/// A contract and an imported interface can share a bare name. Kind lookup
/// must use file and name together, or the later AST entry hides the
/// deployable contract and `record` reports that there is nothing to deploy.
#[test]
fn test_imported_interface_with_same_name_does_not_hide_contract() {
    assert!(has_solc(), "solc required on PATH");
    assert!(has_anvil(), "anvil required on PATH");

    let tmp_dir = tempfile::tempdir().expect("tempdir");
    write_temp_sol(
        tmp_dir.path(),
        "ZSame.sol",
        r#"
pragma solidity ^0.8.0;
interface Same {
    function run() external returns (uint256);
}
"#,
    );
    let source = write_temp_sol(
        tmp_dir.path(),
        "ASame.sol",
        r#"
pragma solidity ^0.8.0;
import {Same as ISame} from "./ZSame.sol";
contract Same {
    function run() public pure returns (uint256) { return 1; }
}
"#,
    );
    let out_dir = tmp_dir.path().join("same-name-import");
    let output = run_record(&source, &out_dir, &[]);
    assert!(
        output.status.success(),
        "contract Same must stay deployable when an imported interface is also named Same; {}",
        combined_output(&output)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Deployed Same"),
        "must deploy the contract Same, not skip it as an interface; got:\n{stderr}"
    );
    assert!(
        !ct_files_in(&out_dir).is_empty(),
        "recording Same must write a .ct container"
    );
}

/// Two files can declare the same contract name. `--contract Shared` is
/// then ambiguous and must list `file:Name` candidates. A unique bare name
/// still works, and `--contract file:Name` selects one of the duplicates.
#[test]
fn test_duplicate_contract_name_requires_file_qualified_selection() {
    assert!(has_solc(), "solc required on PATH");
    assert!(has_anvil(), "anvil required on PATH");

    let tmp_dir = tempfile::tempdir().expect("tempdir");
    write_temp_sol(
        tmp_dir.path(),
        "SharedA.sol",
        r#"
pragma solidity ^0.8.0;
contract Shared {
    function run() public pure returns (uint256) { return 1; }
}
"#,
    );
    write_temp_sol(
        tmp_dir.path(),
        "SharedB.sol",
        r#"
pragma solidity ^0.8.0;
contract Shared {
    function run() public pure returns (uint256) { return 2; }
}
"#,
    );
    let source = write_temp_sol(
        tmp_dir.path(),
        "UseShared.sol",
        r#"
pragma solidity ^0.8.0;
import "./SharedA.sol";
import {Shared as SharedFromB} from "./SharedB.sol";
contract UseShared {
    function run() public pure returns (uint256) { return 0; }
}
"#,
    );

    let ambiguous_dir = tmp_dir.path().join("shared-ambiguous");
    let ambiguous = run_record(&source, &ambiguous_dir, &["--contract", "Shared"]);
    assert!(
        !ambiguous.status.success(),
        "--contract Shared must fail when two files declare Shared; {}",
        combined_output(&ambiguous)
    );
    let stderr = String::from_utf8_lossy(&ambiguous.stderr);
    assert!(
        stderr.contains("SharedA.sol:Shared") && stderr.contains("SharedB.sol:Shared"),
        "error must list candidates as file:Name; got:\n{stderr}"
    );
    assert!(
        ct_files_in(&ambiguous_dir).is_empty(),
        "ambiguous --contract Shared must not write a recording"
    );

    let qualified_dir = tmp_dir.path().join("shared-qualified");
    let qualified = run_record(
        &source,
        &qualified_dir,
        &["--contract", "SharedB.sol:Shared"],
    );
    assert!(
        qualified.status.success(),
        "--contract SharedB.sol:Shared should deploy that contract; {}",
        combined_output(&qualified)
    );
    let qualified_err = String::from_utf8_lossy(&qualified.stderr);
    assert!(
        qualified_err.contains("Deployed Shared"),
        "--contract SharedB.sol:Shared must deploy Shared; got:\n{qualified_err}"
    );

    let unique_dir = tmp_dir.path().join("shared-unique");
    let unique = run_record(&source, &unique_dir, &["--contract", "UseShared"]);
    assert!(
        unique.status.success(),
        "a unique --contract name must keep working; {}",
        combined_output(&unique)
    );
    let unique_err = String::from_utf8_lossy(&unique.stderr);
    assert!(
        unique_err.contains("Deployed UseShared"),
        "unique --contract UseShared must deploy UseShared; got:\n{unique_err}"
    );
}

/// Default arguments must inspect types without building values. An empty
/// outer array of a huge fixed inner array must not allocate that inner
/// array. A fixed array that is actually needed must fail with a limit
/// error instead of trying to materialise it.
///
/// solc rejects `uint256[1000000000]` as too large for calldata, so the
/// fixture uses `uint256[100000000]`, which is still large enough that
/// building the default value is not viable.
#[test]
fn test_huge_fixed_array_default_checks_types_without_building() {
    assert!(has_solc(), "solc required on PATH");
    assert!(has_anvil(), "anvil required on PATH");

    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let source = write_temp_sol(
        tmp_dir.path(),
        "HugeArray.sol",
        r#"
pragma solidity ^0.8.0;
contract HugeArray {
    function takeEmpty(uint256[100000000][] calldata xs) public pure returns (uint256) {
        return xs.length;
    }
    function takeFixed(uint256[100000000] calldata xs) public pure returns (uint256) {
        return xs[0];
    }
}
"#,
    );

    let empty_dir = tmp_dir.path().join("huge-empty");
    let empty = run_record_with_timeout(
        &source,
        &empty_dir,
        &["--function", "takeEmpty"],
        std::time::Duration::from_secs(20),
    );
    assert!(
        empty.status.success(),
        "empty uint256[100000000][] must encode without building the inner fixed array; {}",
        combined_output(&empty)
    );
    let empty_err = String::from_utf8_lossy(&empty.stderr);
    assert!(
        empty_err.contains("status=ok"),
        "takeEmpty with the default empty array must succeed; got:\n{empty_err}"
    );
    assert!(
        !ct_files_in(&empty_dir).is_empty(),
        "takeEmpty must write a .ct container"
    );

    let fixed_dir = tmp_dir.path().join("huge-fixed");
    let fixed = run_record_with_timeout(
        &source,
        &fixed_dir,
        &["--function", "takeFixed"],
        std::time::Duration::from_secs(20),
    );
    assert!(
        !fixed.status.success(),
        "a needed uint256[100000000] default must fail with a limit error; {}",
        combined_output(&fixed)
    );
    let fixed_err = String::from_utf8_lossy(&fixed.stderr);
    assert!(
        fixed_err.contains("limit")
            || fixed_err.contains("too large")
            || fixed_err.contains("exceed"),
        "error must say the fixed array exceeds the default-value limit; got:\n{fixed_err}"
    );
    assert!(
        ct_files_in(&fixed_dir).is_empty(),
        "a refused huge fixed array must not write a recording"
    );
}

fn run_record_with_timeout(
    source: &Path,
    out_dir: &Path,
    extra: &[&str],
    timeout: std::time::Duration,
) -> std::process::Output {
    let mut cmd = Command::new(recorder_bin());
    cmd.args(["record"])
        .arg(source)
        .args(["--out-dir"])
        .arg(out_dir)
        .env_remove("CODETRACER_EVM_RECORDER_DISABLED")
        .env_remove("CODETRACER_EVM_RECORDER_OUT_DIR")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    cmd.args(extra);
    let mut child = cmd.spawn().expect("failed to spawn recorder");
    let start = std::time::Instant::now();
    loop {
        if child.try_wait().expect("wait recorder").is_some() {
            return child.wait_with_output().expect("collect recorder output");
        }
        if start.elapsed() > timeout {
            let _ = child.kill();
            let output = child
                .wait_with_output()
                .expect("collect timed-out recorder output");
            panic!(
                "recorder exceeded {:?}; {}",
                timeout,
                combined_output(&output)
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}
