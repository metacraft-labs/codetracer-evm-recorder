//! Recorded storage values must equal what the EVM holds.
//!
//! The same program runs in a real transaction on a local Anvil node. The
//! expected values come from the contract's public getters after that
//! transaction, the recorded ones from the decoded recording.

use std::path::PathBuf;
use std::process::Command;

use alloy::network::{EthereumWallet, TransactionBuilder};
use alloy::primitives::{Address, Bytes, U256, keccak256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::rpc::types::TransactionRequest;
use alloy::signers::local::PrivateKeySigner;
use serde_json::Value;

fn source() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test-programs/storage_values/StorageValues.sol")
}

fn record() -> Value {
    let out = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codetracer-evm-recorder"))
        .arg("record")
        .arg(source())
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

/// A decoded value as nested numbers, for example `[[1, 2], [3, 4]]`.
fn numbers(value: &Value) -> String {
    let list = |items: &Value| {
        let inner: Vec<String> = items.as_array().unwrap().iter().map(numbers).collect();
        format!("[{}]", inner.join(", "))
    };
    match value["kind"].as_str().unwrap_or_default() {
        "Int" => value["i"].to_string(),
        "Raw" => match value["r"].as_str().unwrap().parse::<U256>() {
            Ok(number) => number.to_string(),
            Err(_) => value["r"].to_string(),
        },
        "Sequence" => list(&value["elements"]),
        "Struct" => list(&value["field_values"]),
        _ => value.to_string(),
    }
}

/// The variables of a step. When a step sets one twice, the last value counts.
fn variables(step: &Value) -> std::collections::BTreeMap<String, String> {
    step["vars"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|v| {
            (
                v["varname"].as_str().unwrap_or_default().to_string(),
                numbers(&v["value"]),
            )
        })
        .collect()
}

fn steps(doc: &Value) -> Vec<&Value> {
    doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "step")
        .collect()
}

/// The storage shown at the first step of every `credit` call.
fn at_entry_of_credit(doc: &Value) -> Vec<(Option<String>, Option<String>)> {
    let text = std::fs::read_to_string(source()).unwrap();
    let line_of = |wanted: &str| {
        let index = text.lines().position(|l| l.contains(wanted));
        index.unwrap() as i64 + 1
    };
    // The function selector runs on the contract's line, then the function.
    let (selector, credit) = (line_of("contract Ledger"), line_of("function credit("));
    let lines: Vec<i64> = steps(doc)
        .iter()
        .map(|s| s["line"].as_i64().unwrap())
        .collect();
    let mut entries = Vec::new();
    for (i, step) in steps(doc).into_iter().enumerate().skip(1) {
        if lines[i] == credit && lines[i - 1] == selector {
            let shown = variables(step);
            entries.push((shown.get("total").cloned(), shown.get("credits").cloned()));
        }
    }
    entries
}

struct Chain<P> {
    provider: P,
    contract: Address,
}

impl<P: Provider> Chain<P> {
    /// The words a getter returns, for example `positions(uint256)` of 1.
    async fn get(&self, at: Address, signature: &str, args: &[u64]) -> Vec<U256> {
        let mut input = keccak256(signature)[..4].to_vec();
        for arg in args {
            input.extend_from_slice(&U256::from(*arg).to_be_bytes::<32>());
        }
        let answer = self
            .provider
            .call(
                TransactionRequest::default()
                    .to(at)
                    .with_input(Bytes::from(input)),
            )
            .await
            .unwrap();
        answer.chunks(32).map(U256::from_be_slice).collect()
    }

    async fn text(&self, signature: &str, args: &[u64]) -> String {
        let words = self.get(self.contract, signature, args).await;
        let words: Vec<String> = words.iter().map(U256::to_string).collect();
        words.join(", ")
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn recorded_storage_equals_the_storage_of_the_evm() {
    let compiled = Command::new("solc")
        .args(["--combined-json", "bin", "--no-cbor-metadata"])
        .arg(source())
        .output()
        .expect("solc is required");
    assert!(compiled.status.success());
    let compiled: Value = serde_json::from_slice(&compiled.stdout).unwrap();
    let code = compiled["contracts"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(key, _)| key.ends_with(":StorageValues"))
        .and_then(|(_, c)| c["bin"].as_str())
        .unwrap();

    let anvil = codetracer_evm_recorder::anvil_node::spawn(alloy::node_bindings::Anvil::new())
        .expect("anvil is required");
    let signer: PrivateKeySigner = anvil.keys()[0].clone().into();
    let from = signer.address();
    let provider = ProviderBuilder::new()
        .wallet(EthereumWallet::from(signer))
        .connect_http(anvil.endpoint().parse().unwrap());
    let deployed = provider
        .send_transaction(
            TransactionRequest::default()
                .from(from)
                .with_deploy_code(Bytes::from(alloy::hex::decode(code).unwrap())),
        )
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    let contract = deployed.contract_address.unwrap();
    let ran = provider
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
    assert!(ran.status());
    let chain = Chain { provider, contract };

    let mut expected = Vec::new();
    let mut whole = Vec::new();
    for i in 0..3 {
        let words = chain.get(contract, "positions(uint256)", &[i]).await;
        for (member, word) in ["shares", "payout", "low", "high"].iter().zip(&words) {
            // `positions` itself stands for its first member.
            if i != 0 || *member != "shares" {
                expected.push((format!("positions[{i}].{member}"), word.to_string()));
            }
        }
        whole.push(format!(
            "[{}]",
            chain.text("positions(uint256)", &[i]).await
        ));
    }
    expected.push(("positions".into(), format!("[{}]", whole.join(", "))));
    for i in 0..2 {
        let words = chain.get(contract, "history(uint256)", &[i]).await;
        for (member, word) in ["shares", "payout", "low", "high"].iter().zip(&words) {
            expected.push((format!("history[{i}].{member}"), word.to_string()));
        }
    }
    expected.push(("history.length".into(), "2".into()));
    let by_id = chain.get(contract, "byId(uint256)", &[7]).await;
    expected.push(("byId[0x7].payout".into(), by_id[1].to_string()));
    for name in ["count", "wide", "done", "big"] {
        let value = chain.text(&format!("{name}()"), &[]).await;
        expected.push((name.to_string(), value));
    }
    for (name, length) in [("seeded", 2), ("small", 4)] {
        let mut items = Vec::new();
        for i in 0..length {
            items.push(chain.text(&format!("{name}(uint256)"), &[i]).await);
        }
        expected.push((name.to_string(), format!("[{}]", items.join(", "))));
    }

    let doc = record();
    // The last step that shows `run`'s storage: the ledgers have no `big`.
    let last = steps(&doc)
        .into_iter()
        .map(variables)
        .rfind(|v| v.contains_key("big"))
        .expect("a step that shows `big`");
    let wrong: Vec<String> = expected
        .iter()
        .filter(|(name, value)| last.get(name) != Some(value))
        .map(|(name, value)| {
            let recorded = last.get(name).map_or("(missing)", String::as_str);
            format!("{name}: expected {value}, recorded {recorded}")
        })
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let unnamed: Vec<_> = last.keys().filter(|k| k.starts_with("storage[")).collect();
    assert!(unnamed.is_empty(), "slots without a name: {unnamed:?}");

    // `credit` runs three times. The second call comes after a call that
    // wrote and failed, the third runs in a contract created just before.
    let ledger = chain.get(contract, "ledger()", &[]).await[0];
    let ledger = Address::from_word(ledger.into());
    let after_all = chain.get(ledger, "total()", &[]).await[0];
    let entries = at_entry_of_credit(&doc);
    assert_eq!(entries.len(), 3, "{entries:?}");
    assert_eq!(
        entries[1],
        (
            Some((after_all - U256::from(1)).to_string()),
            Some("1".into())
        ),
        "the failed call's writes must be gone"
    );
    assert_eq!(
        entries[2],
        (Some("77".into()), None),
        "the constructor's write must belong to the new contract"
    );
}
