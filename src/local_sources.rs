//! Sources of a local project for [`crate::onchain`]: which contract of the
//! project runs at an address, decided by its deployed code alone.
//!
//! A project is a Foundry project (`out/`), a Hardhat project
//! (`artifacts/build-info/`), a standard-JSON compiler input or build-info
//! file, or Solidity files compiled with solc's default settings. The first
//! three name their compiler settings, which are used as they are.
//!
//! Names, addresses and deployment order never decide anything: a contract is
//! used only when its compiled code is the code at the address, by the rules of
//! [`crate::onchain::deployed_code_matches_recompile`]. Nothing here uses the
//! network.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use alloy::primitives::Address;
use eyre::{Context, Result};
use serde_json::{Value, json};

use crate::contract_registry::{ContractArtifacts, SourceMatch};
use crate::onchain::{compare_recompile, partial_match_caveat, resolve_solc_for_version};
use crate::source_fetcher::{
    byte_ranges, has_metadata_hash, immutable_ranges, metadata_section_entries,
    nest_metadata_settings, run_standard_json, solidity_ast_of, source_names_by_id,
    standard_json_errors, strip_cbor_metadata_len,
};
use crate::source_map::{SourceMap, build_pc_to_instruction_index};
use crate::storage_layout::StorageLayout;

/// More Solidity files than this in one folder is not one project's sources.
const MAX_SOLIDITY_FILES: usize = 2000;

/// Folders that hold no sources of the project itself.
const SKIPPED_FOLDERS: [&str; 6] = [
    "node_modules",
    "out",
    "artifacts",
    "cache",
    "target",
    "dist",
];

/// A local project whose contracts can be matched with deployed code.
pub struct LocalSources {
    /// The path the caller named.
    path: PathBuf,
    /// The folder that source names are relative to.
    folder: PathBuf,
    units: Vec<Unit>,
    /// One result per unit and compiler, because the contracts of a
    /// transaction come from the same few compilations.
    compiled: Mutex<HashMap<(usize, String), Arc<Compilation>>>,
}

impl std::fmt::Debug for LocalSources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LocalSources({})", self.path.display())
    }
}

/// One compilation of the project.
struct Unit {
    /// The file or folder it was read from, for messages.
    origin: PathBuf,
    /// The folder that source names are relative to.
    root: PathBuf,
    input: Input,
    /// The compiler release the project names, if it names one.
    solc_version: Option<String>,
    /// The runtime codes the project's build wrote, where it wrote them. A
    /// unit that has none with the deployed code isn't compiled.
    built: Option<Vec<Code>>,
}

enum Input {
    /// A complete standard-JSON compiler input. The second value maps source
    /// names to names on disk where the two differ (Hardhat 3).
    StandardJson(Value, BTreeMap<String, String>),
    /// The metadata of one built contract. Its sources are read from disk.
    Metadata(Value),
    /// Solidity files, relative to the root.
    Files(Vec<String>),
}

/// The runtime code of one contract as solc emits it.
#[derive(Clone)]
struct Code {
    /// Without the metadata section, and with zeros for library addresses.
    code: Vec<u8>,
    metadata: Vec<u8>,
    immutables: Vec<(usize, usize)>,
    /// For each library, where its address goes.
    libraries: Vec<Vec<(usize, usize)>>,
}

struct Candidate {
    /// Name of the contract's file, as solc knows it.
    file: String,
    code: Code,
    artifacts: ContractArtifacts,
    /// Index of `file` in the sources of `artifacts`.
    file_index: usize,
}

#[derive(Default)]
struct Compilation {
    candidates: Vec<Candidate>,
    /// What went wrong, in words for the user.
    problems: Vec<String>,
}

/// The contract that runs at an address.
pub struct LocalContract {
    /// `file:Name`.
    pub label: String,
    pub artifacts: ContractArtifacts,
    /// The contract's own file among the sources of `artifacts`.
    pub file_index: usize,
    /// Whether the deployed code equals the compiled code including the hash
    /// in its metadata section, so that names and comments are the same too.
    pub full: bool,
    /// What is not certain when the match isn't full, in words for the user.
    pub caveat: Option<String>,
}

/// The answer for one address.
pub enum LocalMatch {
    One(Box<LocalContract>),
    /// No contract has the deployed code. The notes say why a contract that
    /// may have been meant was not used.
    None {
        compared: usize,
        notes: Vec<String>,
    },
    /// Several contracts have it equally, as `file:Name`.
    Several(Vec<String>),
}

impl LocalSources {
    /// Find the compilations of the project at `path`.
    pub fn open(path: &Path) -> Result<Self> {
        let found = path
            .canonicalize()
            .with_context(|| format!("local sources not found: {}", path.display()))?;
        let mut units = Vec::new();
        if found.is_dir() {
            let foundry = found.join("foundry.toml");
            let hardhat = found.join("artifacts").join("build-info");
            if foundry.is_file() {
                units.extend(foundry_units(&found, &foundry)?);
            }
            if hardhat.is_dir() {
                units.extend(hardhat_units(&found, &hardhat)?);
            }
            let has_hardhat_config = std::fs::read_dir(&found)?.flatten().any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("hardhat.config.")
            });
            if units.is_empty() {
                // Its settings are only in its build, so compiling the files
                // with other settings would match nothing.
                if foundry.is_file() || has_hardhat_config {
                    return Err(eyre::eyre!(
                        "the project at {} has no build output; build it first (`forge build` \
                        or `hardhat compile`)",
                        found.display()
                    ));
                }
                let mut files = Vec::new();
                find_solidity_files(&found, &found, &mut files)?;
                files.sort();
                if files.is_empty() {
                    return Err(eyre::eyre!("no Solidity files in {}", found.display()));
                }
                units.push(Unit::of_files(found.clone(), found.clone(), files));
            }
        } else if found.extension().is_some_and(|e| e == "json") {
            let here = found.parent().unwrap_or(Path::new("/"));
            let root = std::env::current_dir().unwrap_or_else(|_| here.to_path_buf());
            units.push(standard_json_unit(&found, &root)?);
        } else if found.extension().is_some_and(|e| e == "sol") {
            // solc names a file as it is given, so a path below the working
            // directory gets the name that `solc <path>` gives it.
            let root = std::env::current_dir()
                .and_then(|d| d.canonicalize())
                .ok()
                .filter(|d| found.starts_with(d))
                .or_else(|| found.parent().map(Path::to_path_buf))
                .unwrap_or_else(|| PathBuf::from("/"));
            let name = source_name(found.strip_prefix(&root).unwrap_or(&found));
            units.push(Unit::of_files(found.clone(), root, vec![name]));
        } else {
            return Err(eyre::eyre!(
                "local sources must be a project folder, a .sol file, or a standard-JSON or \
                build-info file: {}",
                path.display()
            ));
        }
        Ok(Self {
            folder: units[0].root.clone(),
            path: found,
            units,
            compiled: Mutex::default(),
        })
    }

    /// The folder that the project's source names are relative to.
    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// Find the contract whose compiled code is `deployed`, the code at `address`.
    pub fn find(&self, address: Address, deployed: &[u8]) -> LocalMatch {
        let mut compared = 0usize;
        let mut notes: Vec<String> = Vec::new();
        let mut matches: Vec<LocalContract> = Vec::new();
        let mut identities: Vec<(String, PathBuf, String)> = Vec::new();
        let deployed_version = solc_version_of(deployed);

        for (index, unit) in self.units.iter().enumerate() {
            if let Some(built) = &unit.built {
                compared += built.len();
                if !built
                    .iter()
                    .any(|code| code.describes(address, deployed).is_some())
                {
                    continue;
                }
            }
            let compilation = self.compile(index, deployed_version.as_deref());
            let before = matches.len();
            for candidate in &compilation.candidates {
                if unit.built.is_none() {
                    compared += 1;
                }
                let Some(full) = candidate.code.describes(address, deployed) else {
                    continue;
                };
                // One contract can be in several compilations of a project.
                let identity = (
                    candidate.artifacts.name.clone(),
                    candidate.artifacts.source_paths[candidate.file_index].clone(),
                    candidate.artifacts.source_contents[candidate.file_index].clone(),
                );
                if let Some(known) = identities.iter().position(|i| *i == identity) {
                    matches[known].full |= full;
                    continue;
                }
                identities.push(identity);
                let mut artifacts = candidate.artifacts.clone();
                artifacts.source_match = Some(if full {
                    SourceMatch::Full
                } else {
                    SourceMatch::Partial
                });
                matches.push(LocalContract {
                    label: format!("{}:{}", candidate.file, candidate.artifacts.name),
                    artifacts,
                    file_index: candidate.file_index,
                    full,
                    caveat: None,
                });
            }
            for problem in &compilation.problems {
                if !notes.contains(problem) {
                    notes.push(problem.clone());
                }
            }
            if unit.built.is_some() && matches.len() == before && compilation.problems.is_empty() {
                notes.push(format!(
                    "the build output {} has this code, but compiling its sources again gives \
                    other code",
                    unit.origin.display()
                ));
            }
            if unit.built.is_none()
                && let (Some(deployed), Some(used)) = (
                    &deployed_version,
                    compilation
                        .candidates
                        .iter()
                        .find_map(|c| solc_version_of_section(&c.code.metadata)),
                )
                && *deployed != used
            {
                notes.push(format!(
                    "the deployed code is from solc {deployed}, the local sources were compiled \
                    with solc {used}"
                ));
            }
        }

        if matches.iter().any(|m| m.full) {
            matches.retain(|m| m.full);
        }
        match matches.len() {
            0 => LocalMatch::None { compared, notes },
            1 => {
                let mut found = matches.remove(0);
                if !found.full {
                    let mut caveat = partial_match_caveat(has_metadata_hash(deployed)).to_string();
                    for note in notes {
                        caveat.push_str(&format!("; {note}"));
                    }
                    found.caveat = Some(caveat);
                }
                LocalMatch::One(Box::new(found))
            }
            _ => LocalMatch::Several(matches.into_iter().map(|m| m.label).collect()),
        }
    }

    fn compile(&self, index: usize, deployed_version: Option<&str>) -> Arc<Compilation> {
        let unit = &self.units[index];
        let version = unit.solc_version.as_deref().or(deployed_version);
        let (solc, _) = resolve_solc_for_version(version.unwrap_or_default());
        let key = (index, solc);
        if let Some(known) = self.compiled.lock().unwrap().get(&key) {
            return known.clone();
        }
        let compilation = Arc::new(unit.compile(&key.1));
        self.compiled
            .lock()
            .unwrap()
            .insert(key, compilation.clone());
        compilation
    }
}

impl Unit {
    fn of_files(origin: PathBuf, root: PathBuf, files: Vec<String>) -> Self {
        Self {
            origin,
            root,
            input: Input::Files(files),
            solc_version: None,
            built: None,
        }
    }

    fn compile(&self, solc: &str) -> Compilation {
        let no_names = BTreeMap::new();
        match &self.input {
            Input::StandardJson(input, names) => {
                self.collect(solc, input.clone(), names, None).into()
            }
            Input::Metadata(metadata) => match input_of_metadata(metadata, &self.root) {
                Ok((input, target)) => self.collect(solc, input, &no_names, Some(&target)).into(),
                Err(problem) => Compilation {
                    problems: vec![problem],
                    ..Compilation::default()
                },
            },
            Input::Files(files) => {
                let input_of = |files: &[String]| {
                    let sources: serde_json::Map<String, Value> = files
                        .iter()
                        .map(|f| (f.clone(), json!({ "urls": [f] })))
                        .collect();
                    json!({ "language": "Solidity", "sources": sources })
                };
                let together = self.collect(solc, input_of(files), &no_names, None);
                if together.is_ok() || files.len() == 1 {
                    return together.into();
                }
                // One file that doesn't compile must not hide the others.
                let mut all = Compilation::default();
                for file in files {
                    let one =
                        self.collect(solc, input_of(std::slice::from_ref(file)), &no_names, None);
                    let one = Compilation::from(one);
                    all.candidates.extend(one.candidates);
                    all.problems.extend(one.problems);
                }
                all
            }
        }
    }

    /// Compile `input` and collect its contracts that have runtime code.
    /// `target` limits them to one, as `(file, name)`.
    fn collect(
        &self,
        solc: &str,
        mut input: Value,
        disk_names: &BTreeMap<String, String>,
        target: Option<&(String, String)>,
    ) -> Result<Vec<Candidate>, String> {
        if let Some(root) = input.as_object_mut() {
            let settings = root.entry("settings").or_insert_with(|| json!({}));
            if let Some(settings) = settings.as_object_mut() {
                settings.remove("stopAfter");
                settings.insert(
                    "outputSelection".into(),
                    json!({ "*": {
                        "*": ["evm.deployedBytecode", "storageLayout"],
                        "": ["ast"]
                    } }),
                );
            }
        }
        let mut args: Vec<OsString> = Vec::new();
        let packages = self.root.join("node_modules");
        let reads_files = input["sources"]
            .as_object()
            .is_some_and(|s| s.values().any(|v| v.get("content").is_none()));
        if reads_files {
            args.extend(["--base-path".into(), self.root.clone().into()]);
            if packages.is_dir() {
                args.extend(["--include-path".into(), packages.clone().into()]);
            }
            args.extend(["--allow-paths".into(), self.root.clone().into()]);
        }
        let failed = |e: String| format!("{} did not compile: {e}", self.origin.display());
        let out = run_standard_json(solc, &args, &input).map_err(|e| failed(format!("{e:#}")))?;
        let errors = standard_json_errors(&out);
        if !errors.is_empty() {
            // The message and the place, without the excerpt of the source.
            let errors: Vec<String> = errors
                .iter()
                .map(|e| {
                    e.lines()
                        .take(2)
                        .map(str::trim)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .collect();
            return Err(failed(errors.join(" | ")));
        }

        let names = source_names_by_id(&out).map_err(|e| failed(format!("{e:#}")))?;
        let mut paths = Vec::with_capacity(names.len());
        let mut contents = Vec::with_capacity(names.len());
        for name in &names {
            let on_disk = disk_names.get(name).unwrap_or(name);
            let file = [self.root.join(on_disk), packages.join(on_disk)]
                .into_iter()
                .find(|p| p.is_file());
            let read = file.as_ref().and_then(|p| std::fs::read_to_string(p).ok());
            let given = input["sources"][name]["content"].as_str();
            let content = match given.or(read.as_deref()) {
                Some(content) => content.to_string(),
                None => return Err(failed(format!("source {name} can't be read"))),
            };
            // The path of the file on disk only while that is what was compiled.
            let same = read.as_deref() == Some(content.as_str());
            paths.push(match file {
                Some(file) if same => file,
                _ => PathBuf::from(name),
            });
            contents.push(content);
        }
        let ast = solidity_ast_of(&out, &input);

        let mut found = Vec::new();
        for (file, by_name) in out["contracts"].as_object().into_iter().flatten() {
            let Some(file_index) = names.iter().position(|n| n == file) else {
                continue;
            };
            for (name, contract) in by_name.as_object().into_iter().flatten() {
                if target.is_some_and(|(f, n)| f != file || n != name) {
                    continue;
                }
                let bytecode = &contract["evm"]["deployedBytecode"];
                let source_map = bytecode["sourceMap"].as_str().unwrap_or_default();
                let Some(code) = Code::of(contract, bytecode) else {
                    continue;
                };
                if source_map.is_empty() {
                    continue;
                }
                let mut storage_layout: Option<StorageLayout> = contract
                    .get("storageLayout")
                    .and_then(|v| serde_json::from_value(v.clone()).ok());
                if let Some(layout) = storage_layout.as_mut() {
                    layout.qualify_equal_names(&out["sources"]);
                }
                found.push(Candidate {
                    file: file.clone(),
                    artifacts: ContractArtifacts {
                        name: name.clone(),
                        source_map: SourceMap::parse(source_map),
                        pc_to_idx: build_pc_to_instruction_index(&code.code),
                        runtime_bytecode: code.code.clone(),
                        source_paths: paths.clone(),
                        source_contents: contents.clone(),
                        storage_layout,
                        solidity_ast: ast.clone(),
                        source_match: None,
                    },
                    code,
                    file_index,
                });
            }
        }
        Ok(found)
    }
}

impl From<Result<Vec<Candidate>, String>> for Compilation {
    fn from(result: Result<Vec<Candidate>, String>) -> Self {
        match result {
            Ok(candidates) => Self {
                candidates,
                problems: Vec::new(),
            },
            Err(problem) => Self {
                candidates: Vec::new(),
                problems: vec![problem],
            },
        }
    }
}

impl Code {
    /// Read the runtime code of a contract from its `deployedBytecode`, as
    /// standard JSON and Foundry's artifacts have it. `None` for a contract
    /// without code, such as an interface.
    fn of(contract: &Value, bytecode: &Value) -> Option<Self> {
        let hex = bytecode["object"].as_str()?;
        let mut hex = hex.strip_prefix("0x").unwrap_or(hex).as_bytes().to_vec();
        let libraries: Vec<Vec<(usize, usize)>> = bytecode["linkReferences"]
            .as_object()
            .into_iter()
            .flat_map(|files| files.values())
            .flat_map(|by_name| by_name.as_object().into_iter().flatten())
            .map(|(name, ranges)| byte_ranges(Some(&json!({ name: ranges }))))
            .collect();
        for (start, length) in libraries.iter().flatten() {
            hex.get_mut(start * 2..(start + length) * 2)?.fill(b'0');
        }
        let mut code = alloy::hex::decode(&hex).ok()?;
        let metadata = code.split_off(strip_cbor_metadata_len(&code));
        let mut immutables = immutable_ranges(contract);
        if immutables.is_empty() {
            immutables = byte_ranges(bytecode.get("immutableReferences"));
        }
        (!code.is_empty()).then_some(Self {
            code,
            metadata,
            immutables,
            libraries,
        })
    }

    /// Whether `deployed`, the code at `address`, is this code: `Some(true)`
    /// when the metadata sections are equal too, and have a hash.
    ///
    /// Two things are unknown until deployment besides immutables. Both are
    /// addresses, so they are taken from the deployed code, at the places solc
    /// reports, and everything else is compared:
    ///
    /// - the address of each library, which must be the same at all its places
    ///   and be the operand of a PUSH20;
    /// - a library's own address, with which its code begins
    ///   (`PUSH20 <address> ADDRESS EQ`), and which must be `address`.
    fn describes(&self, address: Address, deployed: &[u8]) -> Option<bool> {
        const PUSH20: u8 = 0x73;
        const OWN_ADDRESS_CHECK: [u8; 2] = [0x30, 0x14];
        let mut linked = self.code.clone();
        let instructions = build_pc_to_instruction_index(&self.code);
        for places in &self.libraries {
            let mut library: Option<&[u8]> = None;
            for &(start, length) in places {
                let push = start.checked_sub(1)?;
                let starts_instruction = push == 0
                    || instructions.get(push).copied() != instructions.get(push - 1).copied();
                if length != 20 || self.code.get(push) != Some(&PUSH20) || !starts_instruction {
                    return None;
                }
                let value = deployed.get(start..start + length)?;
                if *library.get_or_insert(value) != value {
                    return None;
                }
                linked
                    .get_mut(start..start + length)?
                    .copy_from_slice(value);
            }
        }
        if linked.len() > 23
            && linked[0] == PUSH20
            && linked[1..21] == [0u8; 20]
            && linked[21..23] == OWN_ADDRESS_CHECK
            && deployed.get(1..21) == Some(address.as_slice())
        {
            linked[1..21].copy_from_slice(address.as_slice());
        }
        let comparison = compare_recompile(&linked, &self.metadata, deployed, &self.immutables);
        comparison.describes_deployed.then_some(comparison.full)
    }
}

/// One unit per contract artifact in the `out` folder of a Foundry project.
fn foundry_units(root: &Path, config: &Path) -> Result<Vec<Unit>> {
    let config = std::fs::read_to_string(config)?;
    let out = config
        .lines()
        .filter_map(|line| line.split_once('='))
        .find(|(key, _)| key.trim() == "out")
        .and_then(|(_, value)| value.split(['"', '\'']).nth(1))
        .unwrap_or("out");
    let mut units = Vec::new();
    let mut folders = vec![root.join(out)];
    while let Some(folder) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if entry.file_name() != "build-info" {
                    folders.push(path);
                }
                continue;
            }
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            let artifact = read_json(&path)?;
            let Some(code) = Code::of(&Value::Null, &artifact["deployedBytecode"]) else {
                continue;
            };
            let metadata: Option<Value> = artifact["rawMetadata"]
                .as_str()
                .and_then(|raw| serde_json::from_str(raw).ok())
                .or_else(|| artifact.get("metadata").filter(|m| m.is_object()).cloned());
            let Some(metadata) = metadata else {
                continue;
            };
            units.push(Unit {
                origin: path,
                root: root.to_path_buf(),
                solc_version: metadata["compiler"]["version"].as_str().map(str::to_string),
                input: Input::Metadata(metadata),
                built: Some(vec![code]),
            });
        }
    }
    units.sort_by(|a, b| a.origin.cmp(&b.origin));
    Ok(units)
}

/// One unit per compilation in the `artifacts/build-info` folder of a Hardhat project.
fn hardhat_units(root: &Path, build_info: &Path) -> Result<Vec<Unit>> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(build_info)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            name.ends_with(".json") && !name.ends_with(".output.json")
        })
        .collect();
    files.sort();
    files
        .iter()
        .map(|file| standard_json_unit(file, root))
        .collect()
}

/// A standard-JSON compiler input, or a build-info file that contains one.
fn standard_json_unit(file: &Path, root: &Path) -> Result<Unit> {
    let mut json = read_json(file)?;
    let names = json["userSourceNameMap"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(user, input)| Some((input.as_str()?.to_string(), user.clone())))
        .collect();
    let solc_version = json["solcLongVersion"]
        .as_str()
        .or_else(|| json["solcVersion"].as_str())
        .map(str::to_string);
    // Hardhat 3 writes the compiler's output to a file beside the input.
    let output = match json.get_mut("output").map(Value::take) {
        Some(output) => Some(output),
        None => {
            let beside = file.with_extension("output.json");
            beside
                .is_file()
                .then(|| read_json(&beside))
                .transpose()?
                .map(|mut o| match o.get_mut("output") {
                    Some(inner) => inner.take(),
                    None => o,
                })
        }
    };
    let built = output
        .as_ref()
        .and_then(|o| o["contracts"].as_object())
        .map(|files| {
            files
                .values()
                .flat_map(|by_name| by_name.as_object().into_iter().flatten())
                .filter_map(|(_, c)| Code::of(c, &c["evm"]["deployedBytecode"]))
                .collect()
        });
    let input = match json.get_mut("input") {
        Some(input) => input.take(),
        None => json,
    };
    if input["sources"].as_object().is_none_or(|s| s.is_empty()) {
        return Err(eyre::eyre!(
            "{} has no compiler input with sources",
            file.display()
        ));
    }
    Ok(Unit {
        origin: file.to_path_buf(),
        root: root.to_path_buf(),
        input: Input::StandardJson(input, names),
        solc_version,
        built,
    })
}

/// The compiler input a contract's metadata describes, with the sources as they
/// are on disk now, and the contract as `(file, name)`. An error says which
/// source is not the one the project was built from.
fn input_of_metadata(metadata: &Value, root: &Path) -> Result<(Value, (String, String)), String> {
    let mut sources = serde_json::Map::new();
    for (name, entry) in metadata["sources"].as_object().into_iter().flatten() {
        let content = std::fs::read_to_string(root.join(name)).map_err(|e| {
            format!("source {name}, of which the project was built, can't be read: {e}")
        })?;
        let hash = format!("{:#x}", alloy::primitives::keccak256(content.as_bytes()));
        if entry["keccak256"].as_str().is_some_and(|h| h != hash) {
            return Err(format!(
                "{name} changed after the build that made this code"
            ));
        }
        sources.insert(name.clone(), json!({ "content": content }));
    }
    let mut settings = metadata["settings"].clone();
    let target = settings["compilationTarget"]
        .as_object()
        .and_then(|t| t.iter().next())
        .and_then(|(file, name)| Some((file.clone(), name.as_str()?.to_string())))
        .ok_or("the build output doesn't name its contract")?;
    nest_metadata_settings(&mut settings);
    let language = metadata["language"].as_str().unwrap_or("Solidity");
    Ok((
        json!({ "language": language, "sources": sources, "settings": settings }),
        target,
    ))
}

fn find_solidity_files(root: &Path, folder: &Path, files: &mut Vec<String>) -> Result<()> {
    let entries = std::fs::read_dir(folder)
        .with_context(|| format!("cannot read folder: {}", folder.display()))?;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let kind = entry.file_type()?;
        let path = entry.path();
        if kind.is_dir() {
            if !name.starts_with('.') && !SKIPPED_FOLDERS.contains(&name.as_str()) {
                find_solidity_files(root, &path, files)?;
            }
        } else if kind.is_file() && name.ends_with(".sol") {
            files.push(source_name(path.strip_prefix(root).unwrap_or(&path)));
            if files.len() > MAX_SOLIDITY_FILES {
                return Err(eyre::eyre!(
                    "more than {MAX_SOLIDITY_FILES} Solidity files in {}; name the project's own \
                    folder",
                    root.display()
                ));
            }
        }
    }
    Ok(())
}

/// A path as solc spells it: with `/` on every system.
fn source_name(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn read_json(path: &Path) -> Result<Value> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("{} is not JSON", path.display()))
}

/// The solc release a code's metadata section names, such as `0.8.28`.
fn solc_version_of(code: &[u8]) -> Option<String> {
    solc_version_of_section(&code[strip_cbor_metadata_len(code)..])
}

fn solc_version_of_section(section: &[u8]) -> Option<String> {
    let entries = metadata_section_entries(section)?;
    let solc = entries.iter().find(|e| e.shape.key == "solc")?;
    match solc.value {
        [major, minor, patch] => Some(format!("{major}.{minor}.{patch}")),
        _ => None,
    }
}
