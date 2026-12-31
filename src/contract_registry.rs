//! Registry mapping contract addresses to their compilation artifacts.
//!
//! When tracing multi-contract transactions, the recorder must switch source
//! maps, AST and storage layouts as execution crosses contract boundaries.
//! This module provides the central lookup table for those artifacts.

use std::collections::HashMap;
use std::path::PathBuf;

use alloy::primitives::Address;

use crate::solidity_ast::SolidityAst;
use crate::source_map::SourceMap;
use crate::storage_layout::StorageLayout;

// ---------------------------------------------------------------------------
// ContractArtifacts
// ---------------------------------------------------------------------------

/// Compilation artifacts for a single deployed contract.
#[derive(Clone)]
pub struct ContractArtifacts {
    /// Human-readable contract name.
    pub name: String,
    /// Parsed source map for the deployed (runtime) bytecode.
    pub source_map: SourceMap,
    /// Deployed bytecode bytes (used to build PC-to-instruction mapping).
    pub runtime_bytecode: Vec<u8>,
    /// PC-to-instruction-index mapping derived from `runtime_bytecode`.
    pub pc_to_idx: Vec<usize>,
    /// Source file paths (indexed by the source map's file_index).
    pub source_paths: Vec<PathBuf>,
    /// Source file contents (indexed by the source map's file_index).
    pub source_contents: Vec<String>,
    /// Optional Solidity storage layout (for decoding SSTORE operations).
    pub storage_layout: Option<StorageLayout>,
    /// Optional Solidity AST (for local variable reconstruction).
    pub solidity_ast: Option<SolidityAst>,
    /// How the recompiled code compares with the code deployed at the address these
    /// artifacts are registered for, when they are a recompile of verified source checked
    /// against deployed code. `None` for anything else, such as a disassembly listing or a
    /// contract compiled from local source.
    pub source_match: Option<SourceMatch>,
}

impl ContractArtifacts {
    /// The source line of the instruction at `pc`, if it has one.
    pub fn location(&self, pc: usize) -> Option<crate::source_map::SourceLocation> {
        let contents: Vec<&str> = self.source_contents.iter().map(String::as_str).collect();
        self.source_map.resolve_pc(pc, &self.pc_to_idx, &contents)
    }
}

/// How a recompile of verified source compares with the code deployed at its address, as
/// recorded with the artifacts registered for that address and in the run's ledger.
///
/// Serialized as `"full"`, `"partial"` and `"kept-mismatch"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SourceMatch {
    /// The deployed code is the recompile byte for byte, its metadata section included
    /// (immutable values masked), and that section has a hash of the sources.
    Full,
    /// The deployed code is the recompile except for the hash values in its metadata
    /// section, or has no such hash.
    Partial,
    /// The recompile does not describe the deployed code, and was registered anyway because
    /// the caller asked to keep mismatches. Its source lines may be wrong.
    KeptMismatch,
}

impl SourceMatch {
    /// The marker as it is serialized: `"full"`, `"partial"` or `"kept-mismatch"`.
    pub fn as_str(self) -> &'static str {
        match self {
            SourceMatch::Full => "full",
            SourceMatch::Partial => "partial",
            SourceMatch::KeptMismatch => "kept-mismatch",
        }
    }
}

// ---------------------------------------------------------------------------
// DelegateCallView
// ---------------------------------------------------------------------------

/// A combined view used when processing a DELEGATECALL:
///
/// - Source map / AST / bytecode come from the *implementation* contract
///   (the code being executed).
/// - Storage layout comes from the *proxy* contract (the storage context).
pub struct DelegateCallView<'a> {
    pub source_map: &'a SourceMap,
    pub pc_to_idx: &'a [usize],
    pub source_paths: &'a [PathBuf],
    pub source_contents: &'a [String],
    /// Storage layout from the proxy contract.
    pub storage_layout: Option<&'a StorageLayout>,
    /// AST from the implementation contract.
    pub solidity_ast: Option<&'a SolidityAst>,
}

// ---------------------------------------------------------------------------
// ContractRegistry
// ---------------------------------------------------------------------------

/// Maps contract addresses to their compilation artifacts.
///
/// An address that is not registered has none. There is no fallback: the lines
/// of another contract would look like steps that ran.
pub struct ContractRegistry {
    contracts: HashMap<Address, ContractArtifacts>,
    /// Keys of constructor frames by the step that creates the contract.
    creations: HashMap<usize, Address>,
    /// What the traced transaction itself put at an address, in order: the
    /// step and the key of the artifacts from then on. `None` when nothing is
    /// there any more, because the call that created it failed.
    deployments: HashMap<Address, Vec<(usize, Option<Address>)>>,
    /// Why there are no artifacts for a key, in words for the user.
    unknown: HashMap<Address, String>,
}

impl ContractRegistry {
    /// Create an empty registry.
    pub fn new() -> Self {
        Self {
            contracts: HashMap::new(),
            creations: HashMap::new(),
            deployments: HashMap::new(),
            unknown: HashMap::new(),
        }
    }

    /// Register artifacts for a contract at a known address.
    pub fn register(&mut self, address: Address, artifacts: ContractArtifacts) {
        self.contracts.insert(address, artifacts);
    }

    /// Register the artifacts of the constructor that the CREATE or CREATE2 at
    /// step `step` runs, under `key`.
    ///
    /// The code alone is not always enough to find them: two contracts can have
    /// the same one.
    pub fn register_creation(
        &mut self,
        step: usize,
        key: Address,
        artifacts: Result<ContractArtifacts, Option<String>>,
    ) {
        self.insert(key, artifacts);
        self.creations.insert(step, key);
    }

    /// Register artifacts, or why there are none, if there is something to say.
    fn insert(&mut self, key: Address, artifacts: Result<ContractArtifacts, Option<String>>) {
        match artifacts {
            Ok(artifacts) => {
                self.contracts.insert(key, artifacts);
            }
            Err(Some(reason)) => self.register_unknown(key, reason),
            Err(None) => {}
        }
    }

    /// Say why the source of the contract at `address` is not known. The
    /// recording shows it for each call.
    pub fn register_unknown(&mut self, address: Address, reason: String) {
        self.unknown.insert(address, reason);
    }

    /// What [`Self::register_unknown`] was given for `key`.
    pub fn unknown_reason(&self, key: &Address) -> Option<&str> {
        self.unknown.get(key).map(String::as_str)
    }

    /// The storage layout of the contract that `key` names.
    pub fn storage_layout(&self, key: &Address) -> Option<&StorageLayout> {
        self.contracts.get(key)?.storage_layout.as_ref()
    }

    /// The contract created at `address` runs from step `step` on, with
    /// `artifacts` if its source is known, or the reason why not.
    ///
    /// One address can hold different contracts in one transaction. When a
    /// call fails, the EVM also takes back the addresses it used, and the next
    /// contract created gets the same one.
    pub fn register_deployment(
        &mut self,
        step: usize,
        address: Address,
        artifacts: Result<ContractArtifacts, Option<String>>,
    ) {
        let key = self.other_code(step, address);
        self.insert(key, artifacts);
    }

    /// From step `step` on, `address` runs other code than before. Returns the
    /// key to register that code's artifacts under.
    pub fn other_code(&mut self, step: usize, address: Address) -> Address {
        let key = Address::from_word(alloy::primitives::keccak256(
            format!("deployment at step {step}").as_bytes(),
        ));
        self.deployments
            .entry(address)
            .or_default()
            .push((step, Some(key)));
        key
    }

    /// The call that created the contract at `address` failed at step `step`,
    /// so the contract is gone.
    pub fn undo_deployment(&mut self, step: usize, address: Address) {
        self.deployments
            .entry(address)
            .or_default()
            .push((step, None));
    }

    /// Whether the traced transaction created a contract at `address`.
    pub fn is_deployment(&self, address: &Address) -> bool {
        self.deployments.contains_key(address)
    }

    /// The key to look up artifacts with for the code that `address` runs at
    /// step `step`. This is `address` itself unless the traced transaction
    /// created the contract.
    pub fn code_key(&self, step: usize, address: Address) -> Address {
        self.deployments
            .get(&address)
            .and_then(|all| all.iter().rfind(|(from, _)| *from <= step))
            .and_then(|(_, key)| *key)
            .unwrap_or(address)
    }

    /// The key that [`Self::register_creation`] was given for `step`.
    pub fn creation_key(&self, step: usize) -> Option<Address> {
        self.creations.get(&step).copied()
    }

    /// Look up the artifacts registered for `address`.
    pub fn get(&self, address: &Address) -> Option<&ContractArtifacts> {
        self.contracts.get(address)
    }

    /// Every registered address with its artifacts, in no particular order.
    pub fn iter(&self) -> impl Iterator<Item = (&Address, &ContractArtifacts)> {
        self.contracts.iter()
    }

    /// The contracts that the traced transaction created and that are there
    /// after it, with their artifacts.
    pub fn into_deployed(mut self) -> Vec<(Address, ContractArtifacts)> {
        self.deployments
            .into_iter()
            .filter_map(|(address, all)| {
                let key = all.last()?.1?;
                Some((address, self.contracts.remove(&key)?))
            })
            .collect()
    }

    /// Mutably look up the artifacts registered for `address`. The on-chain
    /// route rewrites `source_paths` after materialising the recovered sources
    /// into the trace directory.
    pub fn get_mut(&mut self, address: &Address) -> Option<&mut ContractArtifacts> {
        self.contracts.get_mut(address)
    }

    /// Look up artifacts for a DELEGATECALL.
    ///
    /// A DELEGATECALL runs the *implementation* contract's bytecode but
    /// operates on the *proxy* contract's storage.  The returned view
    /// combines:
    ///
    /// - Source map, bytecode, source files, AST — from `implementation`.
    /// - Storage layout — from `proxy`.
    ///
    /// Returns `None` if the implementation contract is not in the registry.
    pub fn get_delegatecall<'a>(
        &'a self,
        implementation: &Address,
        proxy: &Address,
    ) -> Option<DelegateCallView<'a>> {
        let impl_artifacts = self.get(implementation)?;
        let proxy_storage = self
            .contracts
            .get(proxy)
            .and_then(|a| a.storage_layout.as_ref());

        Some(DelegateCallView {
            source_map: &impl_artifacts.source_map,
            pc_to_idx: &impl_artifacts.pc_to_idx,
            source_paths: &impl_artifacts.source_paths,
            source_contents: &impl_artifacts.source_contents,
            storage_layout: proxy_storage,
            solidity_ast: impl_artifacts.solidity_ast.as_ref(),
        })
    }
}

impl Default for ContractRegistry {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source_map::SourceMap;

    fn make_artifacts(name: &str) -> ContractArtifacts {
        ContractArtifacts {
            name: name.to_string(),
            source_map: SourceMap::parse("0:10:0"),
            runtime_bytecode: vec![0x60, 0x00, 0x56], // PUSH1 0x00 JUMP
            pc_to_idx: vec![0, 0, 1, 2],
            source_paths: vec![PathBuf::from(format!("{}.sol", name))],
            source_contents: vec![format!("// {}", name)],
            storage_layout: None,
            solidity_ast: None,
            source_match: None,
        }
    }

    #[test]
    fn source_match_markers_serialize_as_their_names() {
        for (marker, name) in [
            (SourceMatch::Full, "full"),
            (SourceMatch::Partial, "partial"),
            (SourceMatch::KeptMismatch, "kept-mismatch"),
        ] {
            assert_eq!(marker.as_str(), name);
            assert_eq!(
                serde_json::to_value(marker).expect("a marker serializes"),
                serde_json::Value::String(name.to_string())
            );
        }
    }

    #[test]
    fn test_contract_registry() {
        let addr_a: Address = "0x1111111111111111111111111111111111111111"
            .parse()
            .unwrap();
        let addr_b: Address = "0x2222222222222222222222222222222222222222"
            .parse()
            .unwrap();
        let addr_unknown: Address = "0x9999999999999999999999999999999999999999"
            .parse()
            .unwrap();

        let mut registry = ContractRegistry::new();
        registry.register(addr_a, make_artifacts("ContractA"));
        registry.register(addr_b, make_artifacts("ContractB"));

        // Exact lookup
        assert_eq!(
            registry.get(&addr_a).map(|a| &a.name),
            Some(&"ContractA".to_string())
        );
        assert_eq!(
            registry.get(&addr_b).map(|a| &a.name),
            Some(&"ContractB".to_string())
        );

        // An unknown address has no artifacts, never those of another one.
        assert!(registry.get(&addr_unknown).is_none());
    }

    #[test]
    fn test_registry_no_default() {
        let addr_a: Address = "0x1111111111111111111111111111111111111111"
            .parse()
            .unwrap();
        let addr_unknown: Address = "0x9999999999999999999999999999999999999999"
            .parse()
            .unwrap();

        let mut registry = ContractRegistry::new();
        registry.register(addr_a, make_artifacts("ContractA"));

        // No default set — unknown address returns None
        assert!(registry.get(&addr_unknown).is_none());
    }

    #[test]
    fn test_delegatecall_view() {
        let proxy_addr: Address = "0x1111111111111111111111111111111111111111"
            .parse()
            .unwrap();
        let impl_addr: Address = "0x2222222222222222222222222222222222222222"
            .parse()
            .unwrap();

        let storage_json = r#"{
            "storage": [
                {"astId": 1, "contract": "Proxy", "label": "counter", "offset": 0, "slot": "0", "type": "t_uint256"}
            ],
            "types": {
                "t_uint256": {"encoding": "inplace", "label": "uint256", "numberOfBytes": "32"}
            }
        }"#;

        let mut proxy_artifacts = make_artifacts("Proxy");
        proxy_artifacts.storage_layout =
            Some(crate::storage_layout::StorageLayout::from_json(storage_json).unwrap());

        let impl_artifacts = make_artifacts("Implementation");

        let mut registry = ContractRegistry::new();
        registry.register(proxy_addr, proxy_artifacts);
        registry.register(impl_addr, impl_artifacts);

        // DelegateCall view: implementation source + proxy storage
        let view = registry.get_delegatecall(&impl_addr, &proxy_addr).unwrap();

        // Source paths come from the implementation
        assert_eq!(view.source_paths[0], PathBuf::from("Implementation.sol"));

        // Storage layout comes from the proxy
        let layout = view.storage_layout.unwrap();
        assert_eq!(layout.storage[0].label, "counter");

        // Unknown implementation returns None
        let unknown_addr: Address = "0x9999999999999999999999999999999999999999"
            .parse()
            .unwrap();
        assert!(
            registry
                .get_delegatecall(&unknown_addr, &proxy_addr)
                .is_none()
        );
    }
}
