//! `trace-onchain --local-sources`: a transaction that something else sent to
//! a local node is recorded with the lines of the local project's contracts,
//! and only of those whose compiled code is the code at the address.
//!
//! Every test compiles with the real solc (or `forge`), deploys to a real
//! Anvil node, and sends its transactions there itself.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use alloy::node_bindings::{Anvil, AnvilInstance};
use alloy::primitives::{Address, B256, U256, keccak256};
use alloy::providers::{DynProvider, Provider, ProviderBuilder};
use alloy::rpc::types::TransactionRequest;
use serde_json::Value;

fn program(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("test-programs/local_sources")
        .join(name)
}

/// A copy of a project, for a test that builds or changes it.
fn copy_of(name: &str) -> tempfile::TempDir {
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).unwrap();
            }
        }
    }
    let folder = tempfile::tempdir().unwrap();
    copy(&program(name), folder.path());
    folder
}

fn change(file: &Path, from: &str, to: &str) {
    let text = std::fs::read_to_string(file).unwrap();
    assert!(text.contains(from), "{from} is not in {}", file.display());
    std::fs::write(file, text.replace(from, to)).unwrap();
}

/// 1-based number of the line of `file` that contains `text`.
fn line_of(file: &Path, text: &str) -> i64 {
    let content = std::fs::read_to_string(file).unwrap();
    let index = content.lines().position(|l| l.contains(text));
    index.unwrap_or_else(|| panic!("{text} is not in {}", file.display())) as i64 + 1
}

/// Creation code of `file:name`, as `solc --combined-json bin <file>` in the
/// project's folder gives it: with solc's own settings and metadata.
fn compile(project: &Path, file: &str, name: &str) -> Vec<u8> {
    let output = Command::new("solc")
        .args(["--combined-json", "bin", file])
        .current_dir(project)
        .output()
        .expect("solc is required");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    let code = json["contracts"][format!("{file}:{name}")]["bin"]
        .as_str()
        .unwrap()
        .to_string();
    alloy::hex::decode(code).unwrap()
}

fn word(value: u64) -> [u8; 32] {
    U256::from(value).to_be_bytes()
}

struct Chain {
    anvil: AnvilInstance,
    provider: DynProvider,
}

impl Chain {
    fn start() -> Self {
        Self::with(Anvil::new())
    }

    fn with(anvil: Anvil) -> Self {
        let anvil = codetracer_evm_recorder::anvil_node::spawn(anvil).expect("anvil is required");
        let provider = ProviderBuilder::new()
            .connect_http(anvil.endpoint().parse().unwrap())
            .erased();
        Self { anvil, provider }
    }

    /// Deploy `code` with ABI-encoded constructor arguments.
    async fn deploy(&self, mut code: Vec<u8>, arguments: &[[u8; 32]]) -> Address {
        code.extend(arguments.concat());
        let request = TransactionRequest {
            to: Some(alloy::primitives::TxKind::Create),
            ..Default::default()
        };
        let receipt = self.send(request.input(code.into())).await;
        receipt.contract_address.unwrap()
    }

    /// Call `signature` without arguments. Returns the transaction's hash.
    async fn call(&self, to: Address, signature: &str) -> B256 {
        let data = keccak256(signature)[..4].to_vec();
        let request = TransactionRequest::default().to(to).input(data.into());
        self.send(request).await.transaction_hash
    }

    async fn send(&self, request: TransactionRequest) -> alloy::rpc::types::TransactionReceipt {
        let receipt = self
            .provider
            .send_transaction(request.from(self.anvil.addresses()[0]))
            .await
            .unwrap()
            .get_receipt()
            .await
            .unwrap();
        assert!(receipt.status(), "the transaction must succeed");
        receipt
    }
}

struct Recorded {
    report: String,
    doc: Value,
    _out: tempfile::TempDir,
}

fn recorder(chain: &Chain, tx: B256, extra: &[&str]) -> (Command, tempfile::TempDir) {
    let out = tempfile::tempdir().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_codetracer-evm-recorder"));
    command
        .args(["trace-onchain", &tx.to_string(), "--rpc-url"])
        .arg(chain.anvil.endpoint())
        .arg("--out-dir")
        .arg(out.path())
        .args(extra)
        .env_remove("CODETRACER_EVM_RECORDER_DISABLED")
        .env_remove("CODETRACER_EVM_RECORDER_OUT_DIR");
    (command, out)
}

fn finish((mut command, out): (Command, tempfile::TempDir)) -> Recorded {
    let output = command.output().unwrap();
    let report = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{report}");
    let container = std::fs::read_dir(out.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "ct"))
        .expect("a .ct container");
    let printed = Command::new(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../codetracer-trace-format-nim")
            .join(format!("ct-print{}", std::env::consts::EXE_SUFFIX)),
    )
    .arg("--full")
    .arg(container)
    .output()
    .expect("ct-print is required");
    assert!(printed.status.success(), "ct-print failed");
    Recorded {
        report,
        doc: serde_json::from_slice(&printed.stdout).unwrap(),
        _out: out,
    }
}

/// Record `tx` with the sources of `project`.
fn record(chain: &Chain, tx: B256, project: &Path) -> Recorded {
    let project = project.to_str().unwrap();
    finish(recorder(chain, tx, &["--local-sources", project]))
}

impl Recorded {
    /// `(path, line)` of every step, without repetitions in a row.
    fn lines(&self) -> Vec<(String, i64)> {
        let mut out: Vec<(String, i64)> = Vec::new();
        for event in self.doc["events"].as_array().unwrap() {
            if event["kind"] != "step" {
                continue;
            }
            let step = (
                event["path"].as_str().unwrap().to_string(),
                event["line"].as_i64().unwrap(),
            );
            if out.last() != Some(&step) {
                out.push(step);
            }
        }
        out
    }

    fn shows(&self, file: &Path, text: &str) -> bool {
        let file = file.canonicalize().unwrap();
        let wanted = (file.to_str().unwrap().to_string(), line_of(&file, text));
        self.lines().contains(&wanted)
    }

    /// Names of the files that have a step after the opening one.
    fn files(&self) -> BTreeSet<String> {
        self.lines()
            .into_iter()
            .skip(1)
            .map(|(path, _)| {
                let name = Path::new(&path).file_name().unwrap();
                name.to_string_lossy().into_owned()
            })
            .collect()
    }

    /// The report's line about `address`.
    fn about(&self, address: Address) -> &str {
        self.report
            .lines()
            .find(|l| l.trim_start().starts_with(&address.to_string()))
            .unwrap_or_else(|| panic!("{address} is not in the report:\n{}", self.report))
    }
}

fn listing(address: Address) -> String {
    format!("{address:#x}.evmasm")
}

/// Shop calls Till. Both come from the shop project, compiled as its own
/// deploy script does it.
async fn open_shop(chain: &Chain) -> (Address, Address) {
    let shop = program("shop");
    let till = chain
        .deploy(compile(&shop, "contracts/Till.sol", "Till"), &[])
        .await;
    let code = compile(&shop, "contracts/Shop.sol", "Shop");
    let shop = chain.deploy(code, &[till.into_word().0, word(3)]).await;
    (shop, till)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_contract_and_the_one_it_calls_get_their_own_lines() {
    let chain = Chain::start();
    let (shop, till) = open_shop(&chain).await;
    let tx = chain.call(shop, "run()").await;
    let recorded = record(&chain, tx, &program("shop"));

    let (shop_sol, till_sol) = (
        program("shop/contracts/Shop.sol"),
        program("shop/contracts/Till.sol"),
    );
    for text in ["owed = 0", "sold[i] = i", "owed = owed +", "till.put(owed)"] {
        assert!(
            recorded.shows(&shop_sol, text),
            "{text}: {:?}",
            recorded.lines()
        );
    }
    for text in ["total = total + amount", "emit Put(amount)", "return total"] {
        assert!(
            recorded.shows(&till_sol, text),
            "{text}: {:?}",
            recorded.lines()
        );
    }
    assert_eq!(
        recorded.files(),
        BTreeSet::from(["Shop.sol".into(), "Till.sol".into()])
    );
    // The recording opens on the entry contract's file.
    assert_eq!(
        recorded.lines()[0].0,
        shop_sol.canonicalize().unwrap().to_str().unwrap()
    );
    // The metadata hash is equal too: the project names its files as solc did.
    for (address, name) in [(shop, "Shop.sol:Shop"), (till, "Till.sol:Till")] {
        let line = recorded.about(address);
        assert!(
            line.contains(name) && line.contains("[source match: full]"),
            "{line}"
        );
    }
    // The constructor wrote sold[0], and the transaction doesn't touch it.
    let sold = recorded.doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["vars"].as_array())
        .flatten()
        .rfind(|v| v["varname"] == "sold")
        .expect("the array sold")["value"]
        .to_string();
    for value in ["7", "10", "20"] {
        assert!(sold.contains(&format!("\"i\":{value}")), "{value}: {sold}");
    }
}

/// The lines of the replayed transaction are those `record` gives for the same
/// contract and call, which take a different way through the program.
#[tokio::test(flavor = "multi_thread")]
async fn the_lines_equal_those_of_record() {
    let chain = Chain::start();
    let twin = program("twins/a/Twin.sol");
    let code = compile(&program("twins/a"), "Twin.sol", "Twin");
    let address = chain.deploy(code, &[]).await;
    let tx = chain.call(address, "run()").await;
    let onchain = record(&chain, tx, &twin);

    let out = tempfile::tempdir().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_codetracer-evm-recorder"));
    command
        .arg("record")
        .arg(&twin)
        .arg("--out-dir")
        .arg(out.path());
    let local = finish((command, out));
    assert!(onchain.lines().len() > 2);
    assert_eq!(onchain.lines(), local.lines());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_proxy_shows_the_lines_of_its_implementation() {
    let chain = Chain::start();
    let shop = program("shop");
    let till = chain
        .deploy(compile(&shop, "contracts/Till.sol", "Till"), &[])
        .await;
    let proxy = chain
        .deploy(
            compile(&shop, "contracts/Proxy.sol", "Proxy"),
            &[till.into_word().0],
        )
        .await;
    let mut data = keccak256("put(uint256)")[..4].to_vec();
    data.extend(word(12));
    let request = TransactionRequest::default().to(proxy).input(data.into());
    let tx = chain.send(request).await.transaction_hash;
    let till_sol = program("shop/contracts/Till.sol");

    let recorded = record(&chain, tx, &shop);
    assert!(recorded.shows(&program("shop/contracts/Proxy.sol"), "delegatecall("));
    assert!(recorded.shows(&till_sol, "total = total + amount"));
    assert!(recorded.about(proxy).contains("Proxy.sol:Proxy"));
    assert!(recorded.about(till).contains("Till.sol:Till"));

    // A project that has only the implementation shows it all the same.
    let project = copy_of("shop");
    std::fs::remove_file(project.path().join("contracts/Proxy.sol")).unwrap();
    let recorded = record(&chain, tx, project.path());
    assert!(recorded.shows(
        &project.path().join("contracts/Till.sol"),
        "emit Put(amount)"
    ));
    assert!(recorded.about(proxy).contains("NO LOCAL SOURCE"));
    assert_eq!(
        recorded.files(),
        BTreeSet::from([listing(proxy), "Till.sol".into()])
    );
}

/// Every refusal runs beside a contract that is shown, for one transaction.
#[tokio::test(flavor = "multi_thread")]
async fn code_that_no_local_source_describes_gets_no_lines() {
    let chain = Chain::start();
    let (shop, till) = open_shop(&chain).await;
    let tx = chain.call(shop, "run()").await;

    // Positive control.
    let recorded = record(&chain, tx, &program("shop"));
    assert!(
        !recorded.report.contains("NO LOCAL SOURCE"),
        "{}",
        recorded.report
    );

    // Changed source: only the changed contract loses its lines.
    let changed = copy_of("shop");
    let file = changed.path().join("contracts/Till.sol");
    change(&file, "total + amount", "total + amount + 1");
    let recorded = record(&chain, tx, changed.path());
    assert!(recorded.about(till).contains("NO LOCAL SOURCE"));
    assert!(recorded.about(shop).contains("Shop.sol:Shop"));
    assert_eq!(
        recorded.files(),
        BTreeSet::from(["Shop.sol".into(), listing(till)])
    );

    // Wrong project, although its contracts have the same names.
    let recorded = record(&chain, tx, &program("other"));
    assert!(
        recorded
            .about(shop)
            .contains("none of the 2 compiled contract(s)")
    );
    assert!(recorded.about(till).contains("NO LOCAL SOURCE"));
    assert_eq!(
        recorded.files(),
        BTreeSet::from([listing(shop), listing(till)])
    );

    // Unknown address: the shop's till is a contract of another project.
    let stranger = chain
        .deploy(compile(&program("other"), "Garden.sol", "Till"), &[])
        .await;
    let code = compile(&program("shop"), "contracts/Shop.sol", "Shop");
    let second = chain.deploy(code, &[stranger.into_word().0, word(4)]).await;
    let tx = chain.call(second, "run()").await;
    let recorded = record(&chain, tx, &program("shop"));
    assert!(recorded.about(stranger).contains("NO LOCAL SOURCE"));
    assert!(recorded.about(second).contains("Shop.sol:Shop"));
    assert_eq!(
        recorded.files(),
        BTreeSet::from(["Shop.sol".into(), listing(stranger)])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn two_contracts_with_the_deployed_code_are_both_refused() {
    let chain = Chain::start();
    // Compiled in its own folder, so that neither name gives the same metadata hash.
    let code = compile(&program("twins/a"), "Twin.sol", "Twin");
    let twin = chain.deploy(code, &[]).await;
    let tx = chain.call(twin, "run()").await;
    let recorded = record(&chain, tx, &program("twins"));
    let line = recorded.about(twin);
    assert!(
        line.contains(
            "2 contracts have the deployed code equally (a/Twin.sol:Twin, b/Twin.sol:Twin)"
        ),
        "{line}"
    );
    assert_eq!(recorded.files(), BTreeSet::from([listing(twin)]));

    // The metadata hash names the file, so it decides where it is equal.
    let code = compile(&program("twins"), "b/Twin.sol", "Twin");
    let twin = chain.deploy(code, &[]).await;
    let tx = chain.call(twin, "run()").await;
    let recorded = record(&chain, tx, &program("twins"));
    assert!(recorded.about(twin).contains("b/Twin.sol:Twin"));
    assert!(recorded.shows(&program("twins/b/Twin.sol"), "value = 5"));
}

/// The optimizer settings, an immutable and a library are only known from the
/// project's build and the deployed code.
#[tokio::test(flavor = "multi_thread")]
async fn a_foundry_project_is_matched_with_its_own_settings() {
    let project = copy_of("linked");
    let refused = recorder(
        &Chain::start(),
        B256::ZERO,
        &["--local-sources", project.path().to_str().unwrap()],
    )
    .0
    .output()
    .unwrap();
    assert!(!refused.status.success());
    let message = String::from_utf8_lossy(&refused.stderr).into_owned();
    assert!(message.contains("has no build output"), "{message}");

    let solc = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join(format!("solc{}", std::env::consts::EXE_SUFFIX)))
        .find(|p| p.is_file())
        .expect("solc is required");
    let built = Command::new("forge")
        .args(["build", "--offline", "--use"])
        .arg(solc)
        .current_dir(project.path())
        .output()
        .expect("forge is required");
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let artifact = |name: &str| -> Value {
        let file = project.path().join(format!("build/{name}.sol/{name}.json"));
        serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()
    };

    let chain = Chain::start();
    let code = |json: &Value| json["bytecode"]["object"].as_str().unwrap()[2..].to_string();
    let doubler = chain
        .deploy(alloy::hex::decode(code(&artifact("Doubler"))).unwrap(), &[])
        .await;
    let json = artifact("Linked");
    let mut linked = code(&json);
    for place in json["bytecode"]["linkReferences"]["src/Doubler.sol"]["Doubler"]
        .as_array()
        .unwrap()
    {
        let start = place["start"].as_u64().unwrap() as usize * 2;
        linked.replace_range(start..start + 40, &format!("{doubler:x}"));
    }
    let linked = chain
        .deploy(alloy::hex::decode(linked).unwrap(), &[word(21)])
        .await;
    let tx = chain.call(linked, "run()").await;

    let recorded = record(&chain, tx, project.path());
    let (linked_sol, doubler_sol) = (
        project.path().join("src/Linked.sol"),
        project.path().join("src/Doubler.sol"),
    );
    assert!(
        recorded.about(linked).contains("[source match: full]"),
        "{}",
        recorded.report
    );
    assert!(
        recorded.about(doubler).contains("[source match: full]"),
        "{}",
        recorded.report
    );
    assert!(recorded.shows(&linked_sol, "Doubler.double(start)"));
    assert!(recorded.shows(&doubler_sol, "value * 2"));
    assert_eq!(
        recorded.files(),
        BTreeSet::from(["Linked.sol".into(), "Doubler.sol".into()])
    );

    // A source that changed after the build no longer has the lines that ran.
    // Both contracts were built from it.
    change(&doubler_sol, "library Doubler", "\n\n\nlibrary Doubler");
    let recorded = record(&chain, tx, project.path());
    for address in [linked, doubler] {
        let line = recorded.about(address);
        assert!(
            line.contains("src/Doubler.sol changed after the build that made this code"),
            "{line}"
        );
    }
    assert_eq!(
        recorded.files(),
        BTreeSet::from([listing(linked), listing(doubler)])
    );
}

/// Hardhat 2 and 3 both keep the compiler input that made the code.
#[tokio::test(flavor = "multi_thread")]
async fn a_hardhat_build_is_matched_with_its_own_settings() {
    let source = std::fs::read_to_string(program("twins/a/Twin.sol")).unwrap();
    for (version, name) in [(2, "contracts/Twin.sol"), (3, "project/contracts/Twin.sol")] {
        let input = serde_json::json!({
            "language": "Solidity",
            "sources": { name: { "content": source } },
            "settings": {
                "optimizer": { "enabled": true, "runs": 7 },
                "outputSelection": { "*": { "*": ["evm.bytecode", "evm.deployedBytecode"] } }
            }
        });
        let output = {
            use std::io::Write;
            let mut solc = Command::new("solc")
                .arg("--standard-json")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .expect("solc is required");
            solc.stdin
                .take()
                .unwrap()
                .write_all(input.to_string().as_bytes())
                .unwrap();
            let output = solc.wait_with_output().unwrap();
            serde_json::from_slice::<Value>(&output.stdout).unwrap()
        };
        let project = tempfile::tempdir().unwrap();
        let build = project.path().join("artifacts/build-info");
        std::fs::create_dir_all(&build).unwrap();
        std::fs::create_dir_all(project.path().join("contracts")).unwrap();
        let file = project.path().join("contracts/Twin.sol");
        std::fs::write(&file, &source).unwrap();
        std::fs::write(project.path().join("hardhat.config.ts"), "").unwrap();
        if version == 2 {
            let info = serde_json::json!({
                "_format": "hh-sol-build-info-1", "input": input, "output": output
            });
            std::fs::write(build.join("1.json"), info.to_string()).unwrap();
        } else {
            let info = serde_json::json!({
                "_format": "hh3-sol-build-info-1",
                "userSourceNameMap": { "contracts/Twin.sol": name },
                "input": input
            });
            let output = serde_json::json!({
                "_format": "hh3-sol-build-info-output-1", "output": output
            });
            std::fs::write(build.join("1.json"), info.to_string()).unwrap();
            std::fs::write(build.join("1.output.json"), output.to_string()).unwrap();
        }

        let chain = Chain::start();
        let code = output["contracts"][name]["Twin"]["evm"]["bytecode"]["object"]
            .as_str()
            .unwrap();
        let twin = chain.deploy(alloy::hex::decode(code).unwrap(), &[]).await;
        let tx = chain.call(twin, "run()").await;
        let recorded = record(&chain, tx, project.path());
        assert!(
            recorded.about(twin).contains("[source match: full]"),
            "{}",
            recorded.report
        );
        assert!(recorded.shows(&file, "value = 5"), "Hardhat {version}");

        // The build holds the text that was compiled. When the file changed
        // since, that text is shown, not the file.
        change(&file, "contract Twin", "\n\n\ncontract Twin");
        let recorded = record(&chain, tx, project.path());
        let original = line_of(&program("twins/a/Twin.sol"), "value = 5");
        let shown = recorded.lines();
        let (path, _) = shown.iter().find(|(_, l)| *l == original).unwrap();
        assert_ne!(Path::new(path), file.canonicalize().unwrap());
        assert!(path.ends_with("Twin.sol"), "{path}");
    }
}

/// Counts the connections to a proxy that every request to the outside must
/// use. It answers none of them, so nothing is sent on.
struct Outside {
    address: String,
    connections: Arc<AtomicUsize>,
}

impl Outside {
    fn watch() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let connections = Arc::new(AtomicUsize::new(0));
        let counter = connections.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                counter.fetch_add(1, Ordering::SeqCst);
                let _ = stream.unwrap().read(&mut [0u8; 64]);
            }
        });
        Self {
            address,
            connections,
        }
    }

    fn connections_of(&self, chain: &Chain, tx: B256, extra: &[&str]) -> (usize, Recorded) {
        let before = self.connections.load(Ordering::SeqCst);
        let (mut command, out) = recorder(chain, tx, extra);
        for name in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
            command.env(name, &self.address);
        }
        command.env("NO_PROXY", "127.0.0.1,localhost");
        let recorded = finish((command, out));
        (self.connections.load(Ordering::SeqCst) - before, recorded)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_about_a_local_contract_is_sent_to_sourcify() {
    let outside = Outside::watch();
    let other = program("other");
    let local = ["--local-sources", other.to_str().unwrap()];

    // A node that calls itself a public chain, as a fork does.
    let fork = Chain::with(Anvil::new().chain_id(10));
    let (shop, _) = open_shop(&fork).await;
    let tx = fork.call(shop, "run()").await;
    // Positive control: without local sources the watch sees the lookups.
    let (connections, _) = outside.connections_of(&fork, tx, &[]);
    assert!(connections > 0, "the watch must see a lookup");
    // Not even for an address that the project doesn't know.
    let (connections, recorded) = outside.connections_of(&fork, tx, &local);
    assert!(recorded.about(shop).contains("NO LOCAL SOURCE"));
    assert_eq!(connections, 0);

    // A local chain id is not looked up, with or without local sources.
    let chain = Chain::start();
    let (shop, _) = open_shop(&chain).await;
    let tx = chain.call(shop, "run()").await;
    let (connections, recorded) = outside.connections_of(&chain, tx, &[]);
    assert_eq!(connections, 0);
    let line = recorded.about(shop);
    assert!(
        line.contains("chain 31337 is a local development chain"),
        "{line}"
    );
}

/// The storage of a local project is named as `record` names it.
#[tokio::test(flavor = "multi_thread")]
async fn equal_storage_names_are_told_apart_in_local_sources() {
    let chain = Chain::start();
    let names = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test-programs/storage_names");
    let code = compile(&names, "EqualNames.sol", "EqualNames");
    let address = chain.deploy(code, &[]).await;
    let tx = chain.call(address, "run()").await;
    let recorded = record(&chain, tx, &names.join("EqualNames.sol"));
    let shown: BTreeSet<&str> = recorded.doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["vars"].as_array())
        .flatten()
        .filter_map(|v| v["varname"].as_str())
        .filter(|name| name.ends_with("total"))
        .collect();
    assert_eq!(shown, BTreeSet::from(["Base.total", "EqualNames.total"]));
}

/// A creation that a failed call made is undone, and the next contract gets its
/// address. The chain only has the second one's code.
#[tokio::test(flavor = "multi_thread")]
async fn a_contract_at_the_address_of_an_undone_one_has_its_own_lines() {
    let chain = Chain::start();
    let folder = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test-programs/reused_address");
    let source = folder.join("ReusedAddress.sol");
    let code = compile(&folder, "ReusedAddress.sol", "ReusedAddress");
    let address = chain.deploy(code, &[]).await;
    let tx = chain.call(address, "run()").await;

    let recorded = record(&chain, tx, &source);
    let mut values: Vec<(String, i64)> = Vec::new();
    for var in recorded.doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["vars"].as_array())
        .flatten()
    {
        let name = var["varname"].as_str().unwrap();
        if ["alpha", "beta"].contains(&name) {
            let one = (name.to_string(), var["value"]["i"].as_i64().unwrap());
            if !values.contains(&one) {
                values.push(one);
            }
        }
    }
    assert_eq!(values, [("alpha".to_string(), 1), ("beta".to_string(), 3)]);
    // Listings have lines with the same numbers.
    let lines = recorded.lines();
    for text in ["alpha = value;", "beta = value + 1;"] {
        let line = line_of(&source, text);
        let there: Vec<bool> = lines
            .iter()
            .map(|(path, l)| path.ends_with("ReusedAddress.sol") && *l == line)
            .collect();
        let visits = there.windows(2).filter(|w| !w[0] && w[1]).count();
        assert_eq!(visits, 1, "{text}: {lines:?}");
    }

    // Without sources each has its own listing too: the caller, the two
    // constructors and the two contracts.
    let recorded = finish(recorder(&chain, tx, &["--skip-source-fetch"]));
    assert_eq!(recorded.files().len(), 5, "{:?}", recorded.files());
}

/// Each local of `Values.sol` with the values that it has, worked out by hand.
fn values_by_hand() -> BTreeSet<(String, String)> {
    let all: [(&str, &[u64]); 8] = [
        ("first", &[3]),
        ("second", &[6]),
        ("sum", &[9]),
        ("step", &[0, 1, 2]),
        ("more", &[29, 30]),
        ("left", &[3, 9]),
        ("right", &[6, 20, 21]),
        ("both", &[9, 29, 30]),
    ];
    all.iter()
        .flat_map(|(name, values)| values.iter().map(|v| (name.to_string(), v.to_string())))
        .collect()
}

/// Every local of `Values.sol` that a step shows. The value is empty where it
/// is not available.
fn locals_shown(recorded: &Recorded) -> BTreeSet<(String, String)> {
    let names: BTreeSet<String> = values_by_hand().into_iter().map(|(n, _)| n).collect();
    recorded.doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["vars"].as_array())
        .flatten()
        .filter_map(|var| {
            let name = var["varname"].as_str().unwrap().to_string();
            let value = &var["value"];
            let text = match value["kind"].as_str().unwrap() {
                "Int" => value["i"].to_string(),
                "Raw" => {
                    let hex = value["r"].as_str().unwrap().trim_start_matches("0x");
                    U256::from_str_radix(hex, 16).unwrap().to_string()
                }
                "Error" => String::new(),
                other => panic!("{name} is a {other}"),
            };
            names.contains(&name).then_some((name, text))
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn locals_of_a_contract_with_local_sources_have_their_values() {
    let chain = Chain::start();
    let folder = program("values");
    let contract = chain
        .deploy(compile(&folder, "Values.sol", "Values"), &[])
        .await;
    let tx = chain.call(contract, "run()").await;
    let recorded = record(&chain, tx, &folder);
    assert_eq!(locals_shown(&recorded), values_by_hand());

    let returned: Vec<&Value> = recorded.doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "call_exit" && e["function"] == "add")
        .map(|e| &e["return_value"]["i"])
        .collect();
    assert_eq!(returned, [9, 29, 30]);
}

/// The optimizer moves values on the stack. The settings of the build tell, so
/// no local gets the value of another.
#[tokio::test(flavor = "multi_thread")]
async fn optimized_code_with_local_sources_shows_no_wrong_local() {
    let project = tempfile::tempdir().unwrap();
    let source = std::fs::read_to_string(program("values").join("Values.sol")).unwrap();
    let input = serde_json::json!({
        "language": "Solidity",
        "sources": { "Values.sol": { "content": source } },
        "settings": {
            "optimizer": { "enabled": true, "runs": 200 },
            "outputSelection": { "*": { "*": ["evm.bytecode.object"] } }
        }
    });
    std::fs::write(project.path().join("Values.sol"), &source).unwrap();
    let file = project.path().join("input.json");
    std::fs::write(&file, input.to_string()).unwrap();
    let built = Command::new("solc")
        .arg("--standard-json")
        .arg(&file)
        .output()
        .expect("solc is required");
    let built: Value = serde_json::from_slice(&built.stdout).unwrap();
    let code = built["contracts"]["Values.sol"]["Values"]["evm"]["bytecode"]["object"]
        .as_str()
        .unwrap();

    let chain = Chain::start();
    let contract = chain.deploy(alloy::hex::decode(code).unwrap(), &[]).await;
    let tx = chain.call(contract, "run()").await;
    let recorded = record(&chain, tx, &file);
    assert!(
        recorded.about(contract).contains("[source match: full]"),
        "{}",
        recorded.report
    );
    // The recording has its own copy of the source in the compiler's input.
    let line = line_of(&project.path().join("Values.sol"), "both = left + right");
    let here = |(path, l): &(String, i64)| path.ends_with("/Values.sol") && *l == line;
    assert!(recorded.lines().iter().any(here));
    let right = values_by_hand();
    let wrong: Vec<_> = locals_shown(&recorded)
        .into_iter()
        .filter(|one| !one.1.is_empty() && !right.contains(one))
        .collect();
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// A constructor runs without a layout, so what it writes has a slot for a
/// name. When a function writes the slot under the variable's name, the old
/// value must not stay beside it, unless that call is undone.
#[tokio::test(flavor = "multi_thread")]
async fn a_slot_that_a_constructor_wrote_is_not_shown_twice() {
    let chain = Chain::start();
    let folder = program("purse");
    let shop = chain
        .deploy(compile(&folder, "Purse.sol", "Shop"), &[])
        .await;
    let tx = chain.call(shop, "run()").await;
    let recorded = record(&chain, tx, &folder);
    // The values shown for a slot under either name, without repetitions.
    let shown = |names: [&str; 2]| -> Vec<(String, i64)> {
        let mut out: Vec<(String, i64)> = Vec::new();
        for var in recorded.doc["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["vars"].as_array())
            .flatten()
        {
            let name = var["varname"].as_str().unwrap();
            if names.contains(&name) {
                let one = (name.to_string(), var["value"]["i"].as_i64().unwrap());
                if out.last() != Some(&one) {
                    out.push(one);
                }
            }
        }
        out
    };
    let own = |all: &[(&str, i64)]| -> Vec<(String, i64)> {
        all.iter().map(|(n, v)| (n.to_string(), *v)).collect()
    };
    assert_eq!(
        shown(["storage[0]", "balance"]),
        own(&[
            ("storage[0]", 100),
            ("balance", 5),
            ("storage[0]", 100),
            ("balance", 70),
            ("balance", 5),
            ("balance", 70),
            ("balance", 20),
        ])
    );
    assert_eq!(
        shown(["storage[1]", "limit"]),
        own(&[
            ("storage[1]", 7),
            ("limit", 6),
            ("storage[1]", 7),
            ("limit", 8),
            ("limit", 6),
            ("limit", 8),
            ("limit", 9),
        ])
    );
}

/// Two contracts with the same code, whose names say different things.
const PAYOUT: &str = "// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;
contract Payout {
    uint256 internal paid;
    function run() external { uint256 gross = 100; uint256 cut = 4; paid = gross - cut; }
}
";
const PENALTY: &str = "// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;
contract Penalty {
    uint256 internal fee;
    function run() external { uint256 cut = 100; uint256 gross = 4; fee = cut - gross; }
}
";

/// Write a standard-JSON input with these sources and settings to `file`, and
/// return the creation code of `contract`.
fn standard_json(
    file: &Path,
    sources: &[(&str, &str)],
    metadata: Value,
    contract: &str,
) -> Vec<u8> {
    let sources: serde_json::Map<String, Value> = sources
        .iter()
        .map(|(name, text)| (name.to_string(), serde_json::json!({ "content": text })))
        .collect();
    let input = serde_json::json!({
        "language": "Solidity",
        "sources": sources,
        "settings": {
            "metadata": metadata,
            "outputSelection": { "*": { "*": ["evm.bytecode.object"] } }
        }
    });
    std::fs::write(file, input.to_string()).unwrap();
    let built = Command::new("solc")
        .arg("--standard-json")
        .arg(file)
        .output()
        .expect("solc is required");
    let built: Value = serde_json::from_slice(&built.stdout).unwrap();
    let code = built["contracts"][format!("{contract}.sol")][contract]["evm"]["bytecode"]["object"]
        .as_str()
        .unwrap_or_else(|| panic!("{built}"));
    alloy::hex::decode(code).unwrap()
}

/// Without a metadata hash nothing tells whether the names and lines are those
/// of the deployed contract. The report must not call that a full match.
#[tokio::test(flavor = "multi_thread")]
async fn code_without_a_metadata_hash_is_no_full_match() {
    let chain = Chain::start();
    let folder = tempfile::tempdir().unwrap();
    let theirs = folder.path().join("theirs.json");
    let mine = folder.path().join("mine.json");
    let both = folder.path().join("both.json");
    let (payout, penalty) = (("Payout.sol", PAYOUT), ("Penalty.sol", PENALTY));
    for metadata in [
        serde_json::json!({ "bytecodeHash": "none" }),
        serde_json::json!({ "appendCBOR": false }),
    ] {
        let code = standard_json(&theirs, &[payout], metadata.clone(), "Payout");
        let deployed = chain.deploy(code, &[]).await;
        let tx = chain.call(deployed, "run()").await;

        standard_json(&mine, &[penalty], metadata.clone(), "Penalty");
        let recorded = record(&chain, tx, &mine);
        let line = recorded.about(deployed);
        assert!(line.contains("Penalty.sol:Penalty"), "{line}");
        assert!(line.contains("[source match: partial]"), "{line}");
        assert!(line.contains("has no metadata hash"), "{line}");

        // With both, neither is claimed.
        standard_json(&both, &[payout, penalty], metadata.clone(), "Penalty");
        let recorded = record(&chain, tx, &both);
        let line = recorded.about(deployed);
        assert!(
            line.contains("(Payout.sol:Payout, Penalty.sol:Penalty), so none is used"),
            "{line}"
        );
        assert_eq!(recorded.files(), BTreeSet::from([listing(deployed)]));
    }

    // A hash that is equal does tell.
    let hash = serde_json::json!({ "bytecodeHash": "ipfs" });
    let code = standard_json(&theirs, &[payout], hash.clone(), "Payout");
    let deployed = chain.deploy(code, &[]).await;
    let tx = chain.call(deployed, "run()").await;
    standard_json(&both, &[payout, penalty], hash, "Payout");
    let recorded = record(&chain, tx, &both);
    let line = recorded.about(deployed);
    assert!(line.contains("Payout.sol:Payout"), "{line}");
    assert!(line.contains("[source match: full]"), "{line}");
}

/// The contract that is meant may be in a file that doesn't compile.
#[tokio::test(flavor = "multi_thread")]
async fn a_partial_match_names_the_files_that_could_not_be_compared() {
    let chain = Chain::start();
    let folder = tempfile::tempdir().unwrap();
    let source = folder.path().join("Payout.sol");
    std::fs::write(&source, PAYOUT).unwrap();
    let deployed = chain
        .deploy(compile(folder.path(), "Payout.sol", "Payout"), &[])
        .await;
    let tx = chain.call(deployed, "run()").await;
    std::fs::write(&source, "contract Payout { broken }").unwrap();
    std::fs::write(folder.path().join("Penalty.sol"), PENALTY).unwrap();
    let recorded = record(&chain, tx, folder.path());
    let line = recorded.about(deployed);
    assert!(line.contains("Penalty.sol:Penalty"), "{line}");
    assert!(line.contains("did not compile"), "{line}");
    assert!(line.contains("Payout.sol"), "{line}");
}

/// The report is gone when somebody opens the recording later, so what is not
/// certain about a source is in the recording too.
#[tokio::test(flavor = "multi_thread")]
async fn the_recording_says_what_is_not_certain_about_its_sources() {
    let chain = Chain::start();
    let folder = tempfile::tempdir().unwrap();
    let theirs = folder.path().join("theirs.json");
    let mine = folder.path().join("mine.json");
    let none = serde_json::json!({ "bytecodeHash": "none" });
    let (payout, penalty) = (("Payout.sol", PAYOUT), ("Penalty.sol", PENALTY));
    let notes = |recorded: &Recorded| -> Vec<(String, String)> {
        let events = recorded.doc["events"].as_array().unwrap();
        events
            .iter()
            .filter(|e| e["kind"] == "io")
            .map(|e| {
                let text = |key: &str| e[key].as_str().unwrap().to_string();
                (text("metadata"), text("text"))
            })
            .collect()
    };
    let code = standard_json(&theirs, &[payout], none.clone(), "Payout");
    let deployed = chain.deploy(code, &[]).await;
    let tx = chain.call(deployed, "run()").await;

    standard_json(&mine, &[penalty], none.clone(), "Penalty");
    let said = notes(&record(&chain, tx, &mine));
    assert_eq!(said.len(), 1, "{said:?}");
    assert_eq!(said[0].0, "SourceMatch");
    for part in [
        &deployed.to_string(),
        "Penalty.sol:Penalty",
        "has no metadata hash",
    ] {
        assert!(said[0].1.contains(part), "{said:?}");
    }

    standard_json(&mine, &[payout, penalty], none, "Penalty");
    let said = notes(&record(&chain, tx, &mine));
    assert_eq!(said.len(), 1, "{said:?}");
    assert_eq!(said[0].0, "NoSource");
    assert!(
        said[0].1.contains("Payout.sol:Payout, Penalty.sol:Penalty"),
        "{said:?}"
    );

    // Nothing to say about a full match.
    let hash = serde_json::json!({ "bytecodeHash": "ipfs" });
    let code = standard_json(&theirs, &[payout], hash, "Payout");
    let deployed = chain.deploy(code, &[]).await;
    let tx = chain.call(deployed, "run()").await;
    let said = notes(&record(&chain, tx, &theirs));
    assert!(said.is_empty(), "{said:?}");
}

/// The steps inside each external call, as `(file name, line)`, and the calls
/// and notes there, in order.
fn inside_external_calls(doc: &Value) -> Vec<String> {
    let mut open: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for event in doc["events"].as_array().unwrap() {
        let inside = open.iter().any(|name| name.starts_with("external_call"));
        match event["kind"].as_str().unwrap() {
            "call_entry" => {
                let name = event["function"].as_str().unwrap().to_string();
                if inside {
                    out.push(format!("call {name}"));
                }
                open.push(name);
            }
            "call_exit" => {
                open.pop();
            }
            "step" if inside => {
                let path = Path::new(event["path"].as_str().unwrap());
                let name = path.file_name().unwrap().to_string_lossy();
                out.push(format!("step {name}:{}", event["line"]));
            }
            "io" if inside => out.push(format!(
                "{} {}",
                event["metadata"].as_str().unwrap(),
                event["text"].as_str().unwrap()
            )),
            _ => {}
        }
    }
    out
}

fn numbers_of(doc: &Value, wanted: &str) -> BTreeSet<i64> {
    doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["vars"].as_array())
        .flatten()
        .filter(|v| v["varname"] == wanted)
        .map(|v| v["value"]["i"].as_i64().unwrap())
        .collect()
}

/// After the block nothing tells which code a contract had that was created and
/// destroyed in it. The replay ran that code, so it is known all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_contract_that_is_gone_after_the_transaction_has_its_own_lines() {
    let chain = Chain::start();
    let folder = program("gone");
    let host = chain
        .deploy(compile(&folder, "Host.sol", "Host"), &[])
        .await;
    let tx = chain.call(host, "run()").await;

    let recorded = record(&chain, tx, &folder);
    assert!(recorded.shows(&folder.join("Temp.sol"), "secret = amount * 3"));
    assert_eq!(numbers_of(&recorded.doc, "n"), BTreeSet::from([7, 8]));
    assert_eq!(numbers_of(&recorded.doc, "secret"), BTreeSet::from([15]));
    let inside = inside_external_calls(&recorded.doc);
    assert!(
        inside.iter().any(|e| e.starts_with("step Temp.sol:")),
        "{inside:?}"
    );
    assert!(!inside.iter().any(|e| e.contains("Host.sol")), "{inside:?}");
}

/// The option promises no steps for code without a source, not the steps of
/// another contract.
#[tokio::test(flavor = "multi_thread")]
async fn without_a_listing_code_without_a_source_has_no_steps() {
    let chain = Chain::start();
    let folder = program("shop");
    let (shop, _till) = open_shop(&chain).await;
    let tx = chain.call(shop, "run()").await;
    // The shop's own source, and a till with other code than the deployed one.
    let project = tempfile::tempdir().unwrap();
    let contracts = project.path().join("contracts");
    std::fs::create_dir(&contracts).unwrap();
    std::fs::copy(
        folder.join("contracts/Shop.sol"),
        contracts.join("Shop.sol"),
    )
    .unwrap();
    std::fs::write(
        contracts.join("Till.sol"),
        "pragma solidity ^0.8.0;
contract Till {
    function put(uint256 a) external returns (uint256) { return a; }
}
",
    )
    .unwrap();
    let recorded = finish(recorder(
        &chain,
        tx,
        &[
            "--local-sources",
            project.path().to_str().unwrap(),
            "--no-disassembly-fallback",
        ],
    ));
    let inside = inside_external_calls(&recorded.doc);
    // A call without own steps stands at the step that made it, here
    // `till.put(owed)`.
    let shown: Vec<&String> = inside
        .iter()
        .filter(|e| e.starts_with("step") || e.starts_with("call"))
        .collect();
    assert_eq!(shown, ["step Shop.sol:24"]);
    // A call without steps would look like one that did nothing.
    let notes: Vec<&String> = inside
        .iter()
        .filter(|e| e.starts_with("NoSource"))
        .collect();
    assert_eq!(notes.len(), 1, "{inside:?}");
    assert!(
        notes[0].contains("its steps are not recorded"),
        "{inside:?}"
    );
    let missing = recorded
        .report
        .lines()
        .find(|l| l.contains("ran where no listing or source map was registered"))
        .unwrap();
    assert!(!missing.trim_start().starts_with("0 "), "{missing}");
}

/// Without a listing no opcodes are shown, and the recording must not say so.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_contract_without_a_listing_is_not_said_to_be_shown() {
    let chain = Chain::start();
    let code = compile(&program("twins/a"), "Twin.sol", "Twin");
    let twin = chain.deploy(code, &[]).await;
    let tx = chain.call(twin, "run()").await;
    let twins = program("twins");
    let project = ["--local-sources", twins.to_str().unwrap()];
    for (option, what) in [
        (None, "is shown as opcodes"),
        (
            Some("--no-disassembly-fallback"),
            "its steps are not recorded",
        ),
    ] {
        let arguments: Vec<&str> = project.into_iter().chain(option).collect();
        let recorded = finish(recorder(&chain, tx, &arguments));
        let said: Vec<&str> = recorded.doc["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "io")
            .map(|e| e["text"].as_str().unwrap())
            .collect();
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains(what), "{said:?}");
        assert!(
            said[0].contains("a/Twin.sol:Twin, b/Twin.sol:Twin"),
            "{said:?}"
        );
    }
}
