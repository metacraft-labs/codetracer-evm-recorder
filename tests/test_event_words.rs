//! Recorded events must equal, as text, the logs of the transaction receipt:
//! every topic is 32 bytes (`0x` and 64 digits) and the data is complete.
//!
//! The transaction is a real one on a local Anvil node. Both commands are
//! checked: `record`, and `trace-onchain` for the same transaction.

use std::path::{Path, PathBuf};
use std::process::Command;

use alloy::network::{EthereumWallet, TransactionBuilder};
use alloy::primitives::{Bytes, keccak256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::rpc::types::TransactionRequest;
use alloy::signers::local::PrivateKeySigner;

fn source() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test-programs/event_words/EventWords.sol")
}

fn run_recorder(args: &[&str]) {
    let output = Command::new(env!("CARGO_BIN_EXE_codetracer-evm-recorder"))
        .args(args)
        .env_remove("CODETRACER_EVM_RECORDER_DISABLED")
        .env_remove("CODETRACER_EVM_RECORDER_OUT_DIR")
        .output()
        .expect("run the recorder");
    assert!(
        output.status.success(),
        "recorder {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// `(opcode, text)` of every recorded event, in order.
fn recorded_events(out_dir: &Path) -> Vec<(String, String)> {
    let container = std::fs::read_dir(out_dir)
        .expect("output folder")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "ct"))
        .expect("a .ct container");
    let ct_print = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../codetracer-trace-format-nim")
        .join(format!("ct-print{}", std::env::consts::EXE_SUFFIX));
    let printed = Command::new(ct_print)
        .arg("--full")
        .arg(container)
        .output()
        .expect("ct-print is required");
    assert!(printed.status.success(), "ct-print failed");
    let doc: serde_json::Value = serde_json::from_slice(&printed.stdout).unwrap();
    doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "io" && e["io_kind"] == "EvmEvent")
        .map(|e| {
            (
                e["metadata"].as_str().unwrap_or_default().to_string(),
                e["text"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

/// A LOG that ran out of gas logged nothing, so the recording has no event for
/// it.
#[test]
fn a_log_that_failed_is_no_event() {
    let program =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test-programs/event_words/FailedEvent.sol");
    let out = tempfile::tempdir().unwrap();
    run_recorder(&[
        "record",
        program.to_str().unwrap(),
        "--function",
        "run",
        "--out-dir",
        out.path().to_str().unwrap(),
    ]);
    // By length, so that a failure stays readable.
    let lengths: Vec<(String, usize)> = recorded_events(out.path())
        .into_iter()
        .map(|(name, text)| (name, text.len()))
        .collect();
    assert_eq!(lengths, [("LOG0".to_string(), 2 + 64)]);
}

/// Events of calls that failed are in the recording, because the program ran
/// them, but not in the receipt, and the recording says so.
#[test]
fn events_that_the_evm_undid_are_marked() {
    let program = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("test-programs/undone_events/UndoneEvents.sol");
    let out = tempfile::tempdir().unwrap();
    run_recorder(&[
        "record",
        program.to_str().unwrap(),
        "--function",
        "run",
        "--out-dir",
        out.path().to_str().unwrap(),
    ]);
    let events: Vec<(String, i64)> = recorded_events(out.path())
        .into_iter()
        .map(|(name, text)| {
            let data = text.rsplit_once("0x").unwrap().1;
            (name, i64::from_str_radix(data, 16).unwrap())
        })
        .collect();
    let undone = "LOG1 (undone: the call failed)";
    // The receipt has 1 and 5. The one in the static call never happened.
    let expected = [("LOG1", 1), (undone, 2), (undone, 3), ("LOG1", 5)];
    let expected: Vec<(String, i64)> = expected.map(|(n, v)| (n.to_string(), v)).into();
    assert_eq!(events, expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn recorded_events_equal_the_receipt_as_text() {
    let compiled = Command::new("solc")
        .args(["--combined-json", "bin", "--no-cbor-metadata"])
        .arg(source())
        .output()
        .expect("solc is required");
    assert!(compiled.status.success());
    let compiled: serde_json::Value = serde_json::from_slice(&compiled.stdout).unwrap();
    let code = compiled["contracts"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .and_then(|c| c["bin"].as_str())
        .unwrap();

    let anvil = codetracer_evm_recorder::anvil_node::spawn(alloy::node_bindings::Anvil::new())
        .expect("anvil is required");
    let signer: PrivateKeySigner = anvil.keys()[0].clone().into();
    let from = signer.address();
    let provider = ProviderBuilder::new()
        .wallet(EthereumWallet::from(signer))
        .connect_http(anvil.endpoint().parse().unwrap());
    let contract = provider
        .send_transaction(
            TransactionRequest::default()
                .from(from)
                .with_deploy_code(Bytes::from(alloy::hex::decode(code).unwrap())),
        )
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap()
        .contract_address
        .unwrap();
    let receipt = provider
        .send_transaction(
            TransactionRequest::default()
                .from(from)
                .to(contract)
                .with_input(Bytes::copy_from_slice(&keccak256("run()")[..4])),
        )
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(receipt.status());

    let expected: Vec<(String, String)> = receipt
        .inner
        .logs()
        .iter()
        .map(|log| {
            let mut parts: Vec<String> = log.topics().iter().map(|t| format!("{t:#x}")).collect();
            if !log.data().data.is_empty() {
                parts.push(format!("{:#x}", log.data().data));
            }
            (format!("LOG{}", log.topics().len()), parts.join(", "))
        })
        .collect();
    assert_eq!(expected.len(), 5);
    assert!(
        expected[0].1.starts_with("0x09950947ad34"),
        "the program must emit an id with a leading zero digit; got {}",
        expected[0].1
    );

    let onchain = tempfile::tempdir().unwrap();
    run_recorder(&[
        "trace-onchain",
        &receipt.transaction_hash.to_string(),
        "--rpc-url",
        &anvil.endpoint(),
        "--skip-source-fetch",
        "--out-dir",
        onchain.path().to_str().unwrap(),
    ]);
    assert_eq!(recorded_events(onchain.path()), expected, "trace-onchain");

    // `record` starts its own node with the same accounts, so the contract
    // gets the same address and emits the same events.
    let local = tempfile::tempdir().unwrap();
    run_recorder(&[
        "record",
        source().to_str().unwrap(),
        "--out-dir",
        local.path().to_str().unwrap(),
    ]);
    assert_eq!(recorded_events(local.path()), expected, "record");
}
