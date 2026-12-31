//! Review regressions for multi-source `record` and the shared
//! multi-contract recorder used by the on-chain path.
//!
//! Each test records a small Solidity program, decodes the `.ct` with
//! `ct-print --full`, and asserts files, lines, and values.

use std::path::{Path, PathBuf};
use std::process::Command;

use alloy::network::{EthereumWallet, TransactionBuilder};
use alloy::primitives::{Bytes, TxHash};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::rpc::types::TransactionRequest;
use alloy::signers::local::PrivateKeySigner;

fn ct_print_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("codetracer-trace-format-nim")
        .join(format!("ct-print{}", std::env::consts::EXE_SUFFIX))
}

fn require_tools(test_name: &str) -> PathBuf {
    assert!(
        Command::new("solc")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false),
        "{test_name}: solc required on PATH"
    );
    assert!(
        Command::new("anvil")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false),
        "{test_name}: anvil required on PATH"
    );
    let p = ct_print_path();
    assert!(
        p.is_file(),
        "{test_name}: ct-print required at {}",
        p.display()
    );
    p
}

fn test_program(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel)
}

struct Recorded {
    out_dir: PathBuf,
    doc: serde_json::Value,
    _tmp: tempfile::TempDir,
}

fn record_and_decode(
    test_name: &str,
    source: &Path,
    function_name: &str,
    cwd: Option<&Path>,
    solc_path: Option<&Path>,
) -> Recorded {
    let ct_print = require_tools(test_name);
    let tmp = tempfile::tempdir().expect("tempdir");
    let out_dir = tmp.path().join("traces");
    std::fs::create_dir_all(&out_dir).unwrap();

    let bin = env!("CARGO_BIN_EXE_codetracer-evm-recorder");
    let mut cmd = Command::new(bin);
    cmd.args(["record"])
        .arg(source)
        .args(["--out-dir"])
        .arg(&out_dir)
        .args(["--function", function_name])
        .env_remove("CODETRACER_EVM_RECORDER_DISABLED")
        .env_remove("CODETRACER_EVM_RECORDER_OUT_DIR");
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    if let Some(solc) = solc_path {
        cmd.env("SOLC_PATH", solc);
    }
    let output = cmd.output().expect("failed to run recorder");
    assert!(
        output.status.success(),
        "{test_name}: recorder failed for {} :: {function_name}\nstdout: {}\nstderr: {}",
        source.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let ct = std::fs::read_dir(&out_dir)
        .expect("read out_dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|ext| ext == "ct"))
        .unwrap_or_else(|| panic!("{test_name}: no .ct in {}", out_dir.display()));

    let printed = Command::new(&ct_print)
        .args(["--full", "--strip-paths"])
        .arg(&ct)
        .output()
        .expect("ct-print --full");
    assert!(
        printed.status.success(),
        "{test_name}: ct-print failed: {}",
        String::from_utf8_lossy(&printed.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&printed.stdout).expect("ct-print JSON");
    Recorded {
        out_dir,
        doc,
        _tmp: tmp,
    }
}

fn step_path_lines(doc: &serde_json::Value) -> Vec<(String, i64)> {
    doc["events"]
        .as_array()
        .expect("events")
        .iter()
        .filter(|ev| ev["kind"] == "step")
        .map(|ev| {
            (
                ev["path"].as_str().unwrap_or("").to_string(),
                ev["line"].as_i64().expect("step line"),
            )
        })
        .collect()
}

fn first_step(doc: &serde_json::Value) -> (String, i64) {
    step_path_lines(doc)
        .into_iter()
        .next()
        .expect("recording has a first step")
}

fn step_vars_on_line(
    doc: &serde_json::Value,
    path_suffix: &str,
    line: i64,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for ev in doc["events"].as_array().expect("events") {
        if ev["kind"] != "step" {
            continue;
        }
        let path = ev["path"].as_str().unwrap_or("");
        if !path.ends_with(path_suffix) || ev["line"].as_i64() != Some(line) {
            continue;
        }
        let Some(vars) = ev["vars"].as_array() else {
            continue;
        };
        for v in vars {
            let name = v["varname"].as_str().unwrap_or("").to_string();
            let val = match v["value"]["kind"].as_str().unwrap_or("") {
                "Int" => v["value"]["i"].as_i64().unwrap_or(0).to_string(),
                "Raw" => v["value"]["r"].as_str().unwrap_or("").to_string(),
                other => format!("{other}:{}", v["value"]),
            };
            out.push((name, val));
        }
    }
    out
}

fn last_value_named(doc: &serde_json::Value, name: &str) -> Option<String> {
    let mut last = None;
    for ev in doc["events"].as_array().expect("events") {
        if ev["kind"] != "step" {
            continue;
        }
        let Some(vars) = ev["vars"].as_array() else {
            continue;
        };
        for v in vars {
            if v["varname"].as_str() == Some(name) {
                last = Some(match v["value"]["kind"].as_str().unwrap_or("") {
                    "Int" => v["value"]["i"].as_i64().unwrap_or(0).to_string(),
                    "Raw" => v["value"]["r"].as_str().unwrap_or("").to_string(),
                    _ => v["value"].to_string(),
                });
            }
        }
    }
    last
}

fn collect_sol_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "sol") {
                out.push(path);
            }
        }
    }
    walk(dir, &mut out);
    out.sort();
    out
}

fn solc_0_8_19() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("SOLC_0_8_19") {
        let path = PathBuf::from(p);
        if path.is_file() {
            return Some(path);
        }
    }
    let home = std::env::var("HOME").ok()?;
    let path = PathBuf::from(home).join(".local/solc-0.8.19/solc");
    path.is_file().then_some(path)
}

// ---------------------------------------------------------------------------
// 1. Main file is solc source 0 only by accident of sort order
// ---------------------------------------------------------------------------

#[test]
fn test_recording_opens_on_recorded_file_when_import_is_source_zero() {
    let recorded = record_and_decode(
        "test_recording_opens_on_recorded_file_when_import_is_source_zero",
        &test_program("test-programs/import_source_zero/Main.sol"),
        "run",
        None,
        None,
    );
    let (path, line) = first_step(&recorded.doc);
    assert!(
        path.ends_with("Main.sol"),
        "recording must open on the recorded file Main.sol, not solc source 0; first step {path}:{line}"
    );
    assert_ne!(
        (path.as_str(), line),
        ("Lib.sol", 1),
        "recording opened at Lib.sol line 1"
    );

    let steps = step_path_lines(&recorded.doc);
    assert!(
        steps
            .iter()
            .any(|(p, l)| p.ends_with("Main.sol") && (*l == 7 || *l == 8)),
        "run() steps must land in Main.sol; got {steps:?}"
    );
    assert!(
        steps
            .iter()
            .any(|(p, l)| p.ends_with("Lib.sol") && (*l == 4 || *l == 5)),
        "add1 steps must land in Lib.sol; got {steps:?}"
    );
    assert!(
        !steps
            .iter()
            .any(|(p, l)| p.ends_with("Main.sol") && (*l == 4 || *l == 5)),
        "Lib.sol lines must not be attributed to Main.sol; got {steps:?}"
    );
}

// ---------------------------------------------------------------------------
// 2. solc names are cwd-relative; never fall back to a bare file name
// ---------------------------------------------------------------------------

#[test]
fn test_cwd_relative_import_is_not_resolved_by_bare_name() {
    let fixture = test_program("test-programs/cwd_relative_import");
    let tmp = tempfile::tempdir().expect("tempdir");
    // Copy the fixture so the recorder's cwd is the project root and solc
    // names the import `src/lib/Lib.sol`. A decoy `src/Lib.sol` sits beside
    // the recorded file.
    for rel in ["src/Main.sol", "src/Lib.sol", "src/lib/Lib.sol"] {
        let dest = tmp.path().join(rel);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::copy(fixture.join(rel), dest).unwrap();
    }

    let recorded = record_and_decode(
        "test_cwd_relative_import_is_not_resolved_by_bare_name",
        Path::new("src/Main.sol"),
        "run",
        Some(tmp.path()),
        None,
    );

    let steps = step_path_lines(&recorded.doc);
    assert!(
        steps
            .iter()
            .any(|(p, l)| p.ends_with("Lib.sol") && (*l == 4 || *l == 5)),
        "add1 of src/lib/Lib.sol is on lines 4-5; got {steps:?}"
    );
    assert!(
        !steps.iter().any(|(p, l)| p.ends_with("Lib.sol") && *l >= 6),
        "decoy src/Lib.sol lines must not appear; got {steps:?}"
    );

    let copies = collect_sol_files(&recorded.out_dir);
    let copied_text: Vec<String> = copies
        .iter()
        .map(|p| std::fs::read_to_string(p).unwrap_or_default())
        .collect();
    assert!(
        copied_text.iter().any(|t| t.contains("return x + 1;")),
        "copied sources must include the real import src/lib/Lib.sol; copies {copies:?}"
    );
    assert!(
        !copied_text.iter().any(|t| t.contains("unused = 999")),
        "must not copy the decoy src/Lib.sol in place of src/lib/Lib.sol; copies {copies:?}"
    );
    let paths: Vec<&str> = recorded.doc["paths"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        paths
            .iter()
            .any(|p| p.contains("lib") && p.ends_with("Lib.sol")),
        "decoded paths must name src/lib/Lib.sol, not the decoy; got {paths:?}"
    );
}

// ---------------------------------------------------------------------------
// 3. Same basename outside the recorded folder must not overwrite
// ---------------------------------------------------------------------------

#[test]
fn test_parent_imports_with_same_basename_keep_distinct_copies() {
    let recorded = record_and_decode(
        "test_parent_imports_with_same_basename_keep_distinct_copies",
        &test_program("test-programs/parent_imports/pkg/Main.sol"),
        "run",
        None,
        None,
    );

    let copies = collect_sol_files(&recorded.out_dir);
    for copy in &copies {
        assert!(
            copy.starts_with(&recorded.out_dir),
            "source copy {} escaped the output folder {}",
            copy.display(),
            recorded.out_dir.display()
        );
    }
    let texts: Vec<(PathBuf, String)> = copies
        .iter()
        .map(|p| (p.clone(), std::fs::read_to_string(p).unwrap_or_default()))
        .collect();
    assert!(
        texts.iter().any(|(_, t)| t.contains("return 11;")),
        "copy of a/IERC20.sol (returns 11) missing; copies {copies:?}"
    );
    assert!(
        texts.iter().any(|(_, t)| t.contains("return 22;")),
        "copy of b/IERC20.sol (returns 22) missing; copies {copies:?}"
    );

    let steps = step_path_lines(&recorded.doc);
    let a_paths: Vec<_> = steps
        .iter()
        .filter(|(_, l)| *l == 4 || *l == 5)
        .map(|(p, _)| p.clone())
        .collect();
    assert!(
        steps
            .iter()
            .any(|(p, l)| p.contains("a") && p.ends_with("IERC20.sol") && (*l == 4 || *l == 5))
            || a_paths.len() >= 2,
        "aVal/bVal steps must keep distinct source paths; got {steps:?}"
    );

    assert!(
        steps
            .iter()
            .any(|(p, l)| p.contains("/a/") && p.ends_with("IERC20.sol") && (*l == 4 || *l == 5)),
        "aVal steps must land in a/IERC20.sol; got {steps:?}"
    );
    assert!(
        steps
            .iter()
            .any(|(p, l)| p.contains("/b/") && p.ends_with("IERC20.sol") && (*l == 4 || *l == 5)),
        "bVal steps must land in b/IERC20.sol; got {steps:?}"
    );
}

// ---------------------------------------------------------------------------
// 4. Unused contracts with library placeholders must not abort recording
// ---------------------------------------------------------------------------

/// Guards existing behaviour. It proves no repair: a recording of one file
/// never read the code of the other contracts.
#[test]
fn test_unused_library_placeholder_does_not_abort_recording() {
    let recorded = record_and_decode(
        "test_unused_library_placeholder_does_not_abort_recording",
        &test_program("test-programs/unused_library_placeholder/Main.sol"),
        "run",
        None,
        None,
    );
    let steps = step_path_lines(&recorded.doc);
    assert!(
        steps
            .iter()
            .any(|(p, l)| p.ends_with("Main.sol") && (*l == 7 || *l == 8)),
        "Main.run steps must be recorded; got {steps:?}"
    );
    let functions: Vec<&str> = recorded.doc["functions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        functions.contains(&"run"),
        "recording must include Main.run; got {functions:?}"
    );
}

// ---------------------------------------------------------------------------
// 5. Pre-deployed contracts with immutables must still match runtime code
// ---------------------------------------------------------------------------

#[test]
fn test_predeployed_immutable_contract_has_steps() {
    let recorded = record_and_decode(
        "test_predeployed_immutable_contract_has_steps",
        &test_program("test-programs/predeployed_immutable/Main.sol"),
        "run",
        None,
        None,
    );
    let steps = step_path_lines(&recorded.doc);
    assert!(
        steps
            .iter()
            .any(|(p, l)| p.ends_with("Main.sol") && (*l == 11 || *l == 12)),
        "Imm.get lines must appear for a contract deployed in the constructor; got {steps:?}"
    );
    assert!(
        steps
            .iter()
            .any(|(p, l)| p.ends_with("Main.sol") && *l == 12),
        "Imm.get return line must appear once the pre-deployed immutable contract is matched; got {steps:?}"
    );
}

// ---------------------------------------------------------------------------
// 6. Storage values belong to the storage owner, not the call frame
// ---------------------------------------------------------------------------

/// Guards existing behaviour. It proves no repair: the recorder showed these
/// values before storage was kept by owner too.
#[test]
fn test_storage_values_survive_external_call_and_delegatecall() {
    let recorded = record_and_decode(
        "test_storage_values_survive_external_call_and_delegatecall",
        &test_program("test-programs/storage_after_call/Main.sol"),
        "run",
        None,
        None,
    );
    // After `this.setStored(5)`, later steps of `run` must still show stored == 5.
    let after_call = step_vars_on_line(&recorded.doc, "Main.sol", 23);
    assert!(
        after_call.iter().any(|(n, v)| n == "stored" && v == "5"),
        "after this.setStored(5), stored must be 5 on `uint256 afterCall = stored`; got {after_call:?}"
    );

    // DELEGATECALL writes the caller's storage owner, not a frame that is
    // dropped on return.
    let after_delegate = step_vars_on_line(&recorded.doc, "Main.sol", 29);
    assert!(
        after_delegate
            .iter()
            .any(|(n, v)| n == "stored" && v == "9"),
        "after delegatecall setStored(9), stored must be 9; got {after_delegate:?}"
    );
    assert_eq!(
        last_value_named(&recorded.doc, "stored").as_deref(),
        Some("9"),
        "final carried stored must be 9"
    );
}

// ---------------------------------------------------------------------------
// 7. Revert steps must not read the caller's stack
// ---------------------------------------------------------------------------

#[test]
fn test_inner_revert_step_values_keep_callee_locals() {
    let recorded = record_and_decode(
        "test_inner_revert_step_values_keep_callee_locals",
        &test_program("test-programs/inner_revert_values/Main.sol"),
        "run",
        None,
        None,
    );
    let steps = step_path_lines(&recorded.doc);
    assert!(
        steps
            .iter()
            .any(|(p, l)| p.ends_with("Main.sol") && *l == 6),
        "Inner.boom assignment line must appear; got {steps:?}"
    );
    let boom_vars = step_vars_on_line(&recorded.doc, "Main.sol", 6);
    assert!(
        boom_vars.iter().any(|(n, v)| n == "n" && v == "99"),
        "Inner.boom local n must be 99 on its assignment step; got {boom_vars:?}"
    );
    // The revert line is the last step of the inner frame: the next log is
    // the caller, so a missing depth check reads the caller's stack.
    let revert_vars = step_vars_on_line(&recorded.doc, "Main.sol", 8);
    let n_vals: Vec<&str> = revert_vars
        .iter()
        .filter(|(n, _)| n == "n")
        .map(|(_, v)| v.as_str())
        .collect();
    assert!(
        !n_vals.is_empty(),
        "revert step must still report Inner.boom's n; got {revert_vars:?}"
    );
    assert!(
        n_vals.iter().all(|v| *v == "99"),
        "revert step must keep n=99 from the callee stack, not the caller's callerLocal=1; got {n_vals:?}"
    );
}

// ---------------------------------------------------------------------------
// solc 0.8.19: combined-json sources have no `id`; use sourceList
// ---------------------------------------------------------------------------

#[test]
fn test_solc_without_source_id_records_every_source() {
    let Some(solc) = solc_0_8_19() else {
        panic!(
            "solc 0.8.19 is required to check combined-json without source ids; \
            set SOLC_0_8_19 or install it at ~/.local/solc-0.8.19/solc"
        );
    };
    let recorded = record_and_decode(
        "test_solc_without_source_id_records_every_source",
        &test_program("test-programs/import_source_zero/Main.sol"),
        "run",
        None,
        Some(&solc),
    );
    let steps = step_path_lines(&recorded.doc);
    assert!(
        steps.iter().any(|(p, _)| p.ends_with("Main.sol")),
        "0.8.19 recording must include Main.sol; got {steps:?}"
    );
    assert!(
        steps
            .iter()
            .any(|(p, l)| p.ends_with("Lib.sol") && (*l == 4 || *l == 5)),
        "0.8.19 recording must keep Lib.sol via sourceList, not silently drop to one file; got {steps:?}"
    );
}

// ---------------------------------------------------------------------------
// On-chain path: opcode recording stays stable; source-mapped revert values
// use the same multi-contract recorder
// ---------------------------------------------------------------------------

fn compile_creation_bytecode(source: &Path, contract: &str) -> Bytes {
    let output = Command::new("solc")
        .args([
            "--combined-json",
            "bin",
            "--no-cbor-metadata",
            source.to_str().unwrap(),
        ])
        .output()
        .expect("solc");
    assert!(
        output.status.success(),
        "solc failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let compiled: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let contracts = compiled["contracts"].as_object().unwrap();
    let suffix = format!(":{contract}");
    let bin = contracts
        .iter()
        .find(|(k, _)| k.ends_with(&suffix))
        .map(|(_, v)| v["bin"].as_str().unwrap())
        .expect("contract bin");
    Bytes::from(alloy::hex::decode(bin).unwrap())
}

/// Guards existing behaviour: `trace-onchain` shares the recorder with `record`
/// and must not change with it.
#[tokio::test(flavor = "multi_thread")]
async fn test_onchain_path_output_stable_except_revert_depth_values() {
    require_tools("test_onchain_path_output_stable_except_revert_depth_values");

    use alloy::node_bindings::Anvil;
    let anvil = codetracer_evm_recorder::anvil_node::spawn(Anvil::new()).expect("anvil");
    let rpc_url = anvil.endpoint();
    let signer: PrivateKeySigner = anvil.keys()[0].clone().into();
    let deployer = signer.address();
    let provider = ProviderBuilder::new()
        .wallet(EthereumWallet::from(signer))
        .connect_http(rpc_url.parse().unwrap());

    let source = test_program("test-programs/inner_revert_values/Main.sol");
    let deploy = provider
        .send_transaction(
            TransactionRequest::default()
                .from(deployer)
                .with_deploy_code(compile_creation_bytecode(&source, "Main")),
        )
        .await
        .expect("deploy")
        .get_receipt()
        .await
        .expect("deploy receipt");
    let contract = deploy.contract_address.expect("contract address");

    // run() selector
    let selector = &alloy::primitives::keccak256("run()")[..4];
    let tx_hash: TxHash = provider
        .send_transaction(
            TransactionRequest::default()
                .from(deployer)
                .to(contract)
                .with_input(Bytes::copy_from_slice(selector)),
        )
        .await
        .expect("call")
        .get_receipt()
        .await
        .expect("call receipt")
        .transaction_hash;

    let tmp = tempfile::tempdir().unwrap();
    let mut options =
        codetracer_evm_recorder::onchain::OnchainOptions::new(rpc_url.clone(), tx_hash, tmp.path());
    options.skip_source_fetch = true;
    options.recording_id = Some(codetracer_evm_recorder::onchain::RecordingId::Derive);

    let recording = codetracer_evm_recorder::onchain::record_onchain_transaction(&options)
        .await
        .expect("on-chain record");
    assert!(
        recording.succeeded,
        "run() succeeds after catching the revert"
    );
    assert!(
        recording.step_count > 10,
        "replay must capture the inner call; steps {}",
        recording.step_count
    );

    let ct = std::fs::read_dir(tmp.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "ct"))
        .expect("on-chain .ct");
    let ct_print = ct_print_path();
    let printed = Command::new(&ct_print)
        .args(["--full", "--strip-paths"])
        .arg(&ct)
        .output()
        .expect("ct-print");
    assert!(printed.status.success());
    let doc: serde_json::Value = serde_json::from_slice(&printed.stdout).unwrap();
    let opcode_steps = doc["counts"]["steps"].as_u64().unwrap_or(0);
    // Opcode-granularity output of this transaction is unchanged by the
    // review fixes: 283 replayed opcodes plus the opening step.
    assert_eq!(recording.step_count, 283, "replayed opcode count");
    assert_eq!(
        recording.container_steps_read_back, 284,
        "container holds the opening step plus one step per opcode"
    );
    assert_eq!(opcode_steps, 284, "ct-print step count");

    // Source-mapped recording of the same transaction through the same
    // multi-contract recorder the on-chain route uses. The intended
    // correction is the revert-frame depth check: Inner.boom's `n` stays 99.
    let replayed = codetracer_evm_recorder::replay::replay_transaction_detailed(
        &rpc_url,
        tx_hash,
        codetracer_evm_recorder::replay::ReplayOptions {
            capture_memory: true,
        },
    )
    .await
    .expect("replay");
    let struct_logs =
        codetracer_evm_recorder::onchain::execution_data_to_struct_logs(&replayed.execution);

    let compiled = Command::new("solc")
        .args([
            "--combined-json",
            "abi,bin,bin-runtime,srcmap,srcmap-runtime,storage-layout,ast,metadata",
            "--no-cbor-metadata",
            source.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(compiled.status.success());
    let json: serde_json::Value = serde_json::from_slice(&compiled.stdout).unwrap();
    let sources = json["sources"].as_object().unwrap();
    let mut by_id: Vec<(u64, String)> = sources
        .iter()
        .filter_map(|(k, v)| {
            v.get("id")
                .and_then(|id| id.as_u64())
                .map(|id| (id, k.clone()))
        })
        .collect();
    by_id.sort_by_key(|(id, _)| *id);
    let mut source_paths = Vec::new();
    let mut source_contents = Vec::new();
    for (_, key) in &by_id {
        let path = PathBuf::from(key);
        let resolved = if path.exists() {
            path
        } else {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(key)
        };
        source_contents.push(std::fs::read_to_string(&resolved).unwrap());
        source_paths.push(resolved);
    }
    let contracts = json["contracts"].as_object().unwrap();
    let main_json = contracts
        .iter()
        .find(|(k, _)| k.ends_with(":Main"))
        .map(|(_, v)| v)
        .unwrap();
    let inner_json = contracts
        .iter()
        .find(|(k, _)| k.ends_with(":Inner"))
        .map(|(_, v)| v)
        .unwrap();

    fn artifacts(
        name: &str,
        json: &serde_json::Value,
        source_paths: &[PathBuf],
        source_contents: &[String],
        ast: &codetracer_evm_recorder::solidity_ast::SolidityAst,
    ) -> codetracer_evm_recorder::contract_registry::ContractArtifacts {
        let runtime = alloy::hex::decode(json["bin-runtime"].as_str().unwrap()).unwrap();
        let source_map = codetracer_evm_recorder::source_map::SourceMap::parse(
            json["srcmap-runtime"].as_str().unwrap(),
        );
        let pc_to_idx =
            codetracer_evm_recorder::source_map::build_pc_to_instruction_index(&runtime);
        let storage_layout = json
            .get("storage-layout")
            .filter(|v| v.as_object().is_some_and(|o| !o.is_empty()))
            .and_then(|v| serde_json::from_value(v.clone()).ok());
        codetracer_evm_recorder::contract_registry::ContractArtifacts {
            name: name.to_string(),
            source_map,
            runtime_bytecode: runtime,
            pc_to_idx,
            source_paths: source_paths.to_vec(),
            source_contents: source_contents.to_vec(),
            storage_layout,
            solidity_ast: Some(ast.clone()),
            source_match: None,
        }
    }

    let ast = codetracer_evm_recorder::solidity_ast::SolidityAst::from_combined_json(
        std::str::from_utf8(&compiled.stdout).unwrap(),
        codetracer_evm_recorder::locals::CompilerSettings::InMetadata,
    )
    .unwrap();
    let mut registry = codetracer_evm_recorder::contract_registry::ContractRegistry::new();
    registry.register(
        contract,
        artifacts("Main", main_json, &source_paths, &source_contents, &ast),
    );
    // Inner was created in the constructor, so its address is in Main's storage.
    // Read slot of `inner` (slot 0).
    let inner_slot = provider
        .get_storage_at(contract, alloy::primitives::U256::ZERO)
        .await
        .unwrap();
    let inner_addr = alloy::primitives::Address::from_slice(&inner_slot.to_be_bytes::<32>()[12..]);
    registry.register(
        inner_addr,
        artifacts("Inner", inner_json, &source_paths, &source_contents, &ast),
    );

    let mapped_dir = tempfile::tempdir().unwrap();
    let mut recorder =
        codetracer_evm_recorder::recorder::EvmRecorder::new("onchain-mapped", mapped_dir.path())
            .unwrap();
    recorder.initialize().unwrap();
    recorder
        .record_from_structlog_multi_contract(&struct_logs, &registry, contract)
        .unwrap();
    recorder.finalize().unwrap();

    let mapped_ct = std::fs::read_dir(mapped_dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "ct"))
        .expect("mapped .ct");
    let mapped_print = Command::new(&ct_print)
        .args(["--full", "--strip-paths"])
        .arg(&mapped_ct)
        .output()
        .unwrap();
    assert!(
        mapped_print.status.success(),
        "mapped ct-print: {}",
        String::from_utf8_lossy(&mapped_print.stderr)
    );
    let mapped: serde_json::Value = serde_json::from_slice(&mapped_print.stdout).unwrap();
    let revert_vars = step_vars_on_line(&mapped, "Main.sol", 8);
    let n_vals: Vec<&str> = revert_vars
        .iter()
        .filter(|(n, _)| n == "n")
        .map(|(_, v)| v.as_str())
        .collect();
    assert!(
        !n_vals.is_empty() && n_vals.iter().all(|v| *v == "99"),
        "on-chain multi-contract recording must keep Inner.boom n=99 on the revert step; got {n_vals:?} steps {:?}",
        step_path_lines(&mapped)
    );

    // Opcode-granularity container: pin the step count so an unrelated
    // on-chain change is visible. Update this pin only with a listed
    // correction in the PR body.
    assert_eq!(
        recording.container_steps_read_back, opcode_steps,
        "ct-print step count must match the reader"
    );
}

/// Verified sources have no recorded file to open on. The recording must open on
/// the file of the contract that runs, not on the first file of its compilation.
#[test]
fn a_recording_without_a_recorded_file_opens_on_the_running_contract() {
    use codetracer_evm_recorder::contract_registry::{ContractArtifacts, ContractRegistry};
    use codetracer_evm_recorder::recorder::EvmRecorder;
    use codetracer_evm_recorder::source_map::{SourceMap, build_pc_to_instruction_index};
    use codetracer_evm_recorder::structlog::StructLog;

    let out = tempfile::tempdir().unwrap();
    let files = ["AAA.sol", "Main.sol"].map(|name| out.path().join(name));
    let texts = ["library AAA {}\n", "contract Main {}\n"].map(str::to_string);
    for (file, text) in files.iter().zip(&texts) {
        std::fs::write(file, text).unwrap();
    }
    let code = vec![0x5b, 0x00];
    let address = alloy::primitives::Address::from([0x11; 20]);
    let mut registry = ContractRegistry::new();
    registry.register(
        address,
        ContractArtifacts {
            name: "Main".to_string(),
            source_map: SourceMap::parse("0:16:1:-;;"),
            pc_to_idx: build_pc_to_instruction_index(&code),
            runtime_bytecode: code,
            source_paths: files.to_vec(),
            source_contents: texts.to_vec(),
            storage_layout: None,
            solidity_ast: None,
            source_match: None,
        },
    );
    let step = |pc: u64, op: &str| -> StructLog {
        serde_json::from_value(serde_json::json!({
            "pc": pc, "op": op, "gas": 10, "gasCost": 1, "depth": 1, "stack": []
        }))
        .unwrap()
    };
    let mut recorder = EvmRecorder::new("evm-1-0x00-1", out.path()).unwrap();
    recorder.initialize().unwrap();
    recorder
        .record_from_structlog_multi_contract(
            &[step(0, "JUMPDEST"), step(1, "STOP")],
            &registry,
            address,
        )
        .unwrap();
    recorder.finalize().unwrap();
    let printed = std::process::Command::new(
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../codetracer-trace-format-nim")
            .join(format!("ct-print{}", std::env::consts::EXE_SUFFIX)),
    )
    .arg("--full")
    .arg(out.path().join("evm-1-0x00-1.ct"))
    .output()
    .expect("ct-print is required");
    assert!(printed.status.success());
    let doc: serde_json::Value = serde_json::from_slice(&printed.stdout).unwrap();
    let shown: Vec<&str> = doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "step")
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert!(!shown.is_empty());
    assert!(
        shown.iter().all(|path| path.ends_with("Main.sol")),
        "{shown:?}"
    );
}
