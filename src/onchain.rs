//! The on-chain recording route: a real transaction on a live EVM network
//! to a CodeTracer CTFS container.
//!
//! # Why this module exists
//!
//! Both halves of this route were already in the repository and nothing
//! joined them:
//!
//! * [`crate::replay::replay_transaction`] pins a fork at the target block's
//!   PARENT, replays the preceding transactions in order to rebuild the
//!   prestate, then replays the target transaction under
//!   [`crate::inspector::CodeTracerInspector`].  That is the
//!   `replay-preceding` prestate strategy: it asks the endpoint for archive
//!   reads and for no tracer at all.
//! * [`crate::recorder::EvmRecorder`] drives the Nim CTFS `TraceWriter`, but
//!   its input is a slice of `debug_traceTransaction` structLogs.
//!
//! The inspector's [`ExecutionData`] and the recorder's [`StructLog`] are
//! two shapes for the same thing, so the join is
//! [`execution_data_to_struct_logs`] plus the orchestration below.  Nothing
//! here needs `debug_traceTransaction`, which is what makes the route
//! usable: the public endpoints that serve mainnet archive state at depth
//! refuse the struct-log tracer, in two distinct refusal classes
//! (`-32601` absent, and `-32602`/403 policy).
//!
//! # Source resolution is best-effort, and says so
//!
//! A mainnet address has no local `.sol` file.  Verified source is
//! recovered from Sourcify and RECOMPILED, because the `srcmap-runtime`
//! that maps a PC back to a source span is a compiler output, not something
//! Sourcify serves.  Two things can go wrong and both are reported rather
//! than papered over:
//!
//! 1. The recompile needs the solc release the contract was verified with.
//!    [`resolve_solc_for_version`] looks for it; if only a different solc is
//!    available the recompile fails and the address stays unmapped.
//! 2. A recompile that SUCCEEDS can still produce a source map that does not
//!    describe the deployed code (wrong optimizer settings, different solc
//!    patch level, libraries).  Wrong line attributions are worse than
//!    none, so the recompiled runtime bytecode is checked against
//!    `eth_getCode` at the target block and mismatching artifacts are
//!    dropped unless the caller passes `allow_source_mismatch`.
//!
//! # Why an unverified address still produces a recording
//!
//! The recorder emits a step only where a source map resolves the PC to a
//! source location, so an address with no artifacts contributes NO steps.
//! Measured: the first mainnet container, written for an unverified
//! contract, held exactly the ONE step `TraceWriter::start` emits against a
//! replay that captured 556 — a container a reader opens and that is not a
//! recording of anything.
//!
//! So an address without usable verified source gets a DISASSEMBLY listing
//! of its deployed bytecode (see [`disassemble`]) plus a source map
//! pointing each instruction at its own line of that listing.  That is a
//! source file built from the bytecode itself, and it makes "recorded at
//! EVM-opcode granularity" true rather than aspirational: every opcode the
//! replay stepped through has somewhere to point.  `disassembly_fallback`
//! turns it off, for a caller who wants verified source or nothing.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use alloy::primitives::{Address, TxHash};
use alloy::providers::Provider;
use eyre::{Context, Result};

use crate::contract_registry::{ContractArtifacts, ContractRegistry, SourceMatch};
use crate::inspector::ExecutionData;
use crate::local_sources::{LocalMatch, LocalSources};
use crate::recorder::EvmRecorder;
use crate::replay::{
    ReplayOptions, ReplayedTransaction, build_provider, replay_block, replay_transaction_detailed,
};
use crate::revert_decode;
use crate::source_fetcher;
use crate::source_map::{SourceMap, build_pc_to_instruction_index};
use crate::storage_state;
use crate::structlog::StructLog;
use codetracer_trace_writer_nim::NimTraceReaderHandle;

/// Hard cap on how many distinct addresses the route will ask Sourcify
/// about.  A single mainnet transaction can touch dozens of addresses (a
/// router hop through several pools); each one is an HTTP round trip plus a
/// solc invocation, and the ones that matter for source attribution are the
/// entry point and the handful of frames beneath it.
///
/// It caps LOOKUPS and nothing else. Every executed address still gets its
/// disassembly listing, because the recorder emits a step only where a listing
/// or a source map resolves the PC: when the cap also bounded the address list,
/// the steps a transaction ran in its ninth and later contracts were silently
/// missing from a container whose receipt still matched (mainnet block
/// 22,500,000: 7 of 21 transactions at the cap, one of them 16,156 steps of
/// 30,367).
pub const DEFAULT_MAX_SOURCE_LOOKUPS: usize = 8;

/// Chain ids that development nodes use: 31337 (Anvil, Hardhat) and 1337
/// (Ganache, `geth --dev`). An address there means nothing to anybody else, so
/// Sourcify is never asked about one.
const LOCAL_CHAIN_IDS: [u64; 2] = [31337, 1337];

// ---------------------------------------------------------------------------
// ExecutionData -> structLogs
// ---------------------------------------------------------------------------

/// Convert the inspector's captured steps into the structLog shape
/// [`EvmRecorder::record_from_structlog_multi_contract`] consumes.
///
/// Field-by-field, and what each one costs:
///
/// | structLog field | source |
/// |---|---|
/// | `pc`, `op`, `depth`, `stack` | captured directly by the inspector |
/// | `memory` | captured by the inspector when built with `with_memory_capture`, re-encoded as 32-byte hex words (geth's `enableMemory` shape) |
/// | `memory_size` | captured directly |
/// | `gas` | gas remaining before the opcode, as geth samples it |
/// | `gas_cost` | DERIVED: `gas[i] - gas[i+1]` while the depth is unchanged, else 0 |
/// | `storage`, `return_data`, `refund_counter`, `error` | `None` |
///
/// The four `None` fields are not read by the recorder — its SLOAD / SSTORE
/// decoding works off the stack, and revert reasons come from the
/// transaction's own return data, not from a per-step field.  They are left
/// unset rather than zero-filled so a future reader cannot mistake a
/// placeholder for a measurement.
///
/// `gas_cost` is derived rather than captured because the inspector's
/// `step` hook runs before the opcode is priced; across a frame boundary
/// the difference is not a cost at all, so it is reported as 0 there.
pub fn execution_data_to_struct_logs(data: &ExecutionData) -> Vec<StructLog> {
    let mut out = Vec::with_capacity(data.steps.len());
    for (i, step) in data.steps.iter().enumerate() {
        let gas_cost = match data.steps.get(i + 1) {
            Some(next) if next.depth == step.depth => step.gas.saturating_sub(next.gas),
            _ => 0,
        };
        out.push(StructLog {
            pc: step.pc as u64,
            op: step.opcode_name.clone().into(),
            gas: step.gas,
            gas_cost,
            depth: step.depth,
            error: None,
            stack: Some(step.stack.clone()),
            return_data: None,
            memory: step.memory.as_deref().map(encode_memory_words),
            memory_size: Some(step.memory_size as u64),
            storage: None,
            refund_counter: None,
        });
    }
    out
}

/// Re-encode raw EVM memory as the 32-byte big-endian hex words geth's
/// structLogger emits (and which `decode_struct_log_memory` parses back).
///
/// A trailing partial word is zero-padded on the right, which is what the
/// EVM's own word-addressed memory means: memory beyond `size` reads as
/// zero.
fn encode_memory_words(memory: &[u8]) -> Vec<String> {
    let mut words = Vec::with_capacity(memory.len().div_ceil(32));
    for chunk in memory.chunks(32) {
        let mut buf = [0u8; 32];
        buf[..chunk.len()].copy_from_slice(chunk);
        words.push(alloy::hex::encode(buf));
    }
    words
}

// ---------------------------------------------------------------------------
// solc selection
// ---------------------------------------------------------------------------

/// Pick a solc binary able to reproduce `full_version` (e.g.
/// `"0.8.28+commit.7893614a"`).
///
/// Search order, first hit wins:
///
/// 1. `SOLC_PATH` — an explicit choice by the caller always wins, even if it
///    is the wrong version; the recompile then fails loudly with solc's own
///    diagnostics, which is more useful than a silent substitution.
/// 2. `solc-<semver>` on `PATH` (the solc-select / nixpkgs multi-version
///    naming).
/// 3. `<svm>/<semver>/solc-<semver>` (foundry's svm layout — populated if
///    the machine has ever built a project pinned to that release), where
///    `<svm>` is `~/.svm` or, on newer installations, `svm` in the user's data
///    folder.
/// 4. `solc`.
///
/// Returns the command plus whether it was chosen BECAUSE of the version or
/// merely as the fallback, so the caller can say which happened.
pub fn resolve_solc_for_version(full_version: &str) -> (String, bool) {
    if let Ok(explicit) = std::env::var("SOLC_PATH")
        && !explicit.is_empty()
    {
        return (explicit, false);
    }

    let semver = source_fetcher::semver_prefix(full_version);
    if semver.is_empty() {
        return ("solc".to_string(), false);
    }

    let versioned = format!("solc-{semver}");
    if let Some(found) = which_on_path(&versioned) {
        return (found, true);
    }

    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        let data = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share"));
        for svm in [
            home.join(".svm"),
            data.join("svm"),
            home.join("Library/Application Support/svm"),
        ] {
            let found = svm.join(semver).join(&versioned);
            if found.is_file() {
                return (found.to_string_lossy().into_owned(), true);
            }
        }
    }

    ("solc".to_string(), false)
}

/// Locate `name` on `PATH`, returning the full path when it is an existing
/// file.  Deliberately not `which(1)`: this runs inside a recorder that must
/// behave identically on a Nix shell and on a packaged install, and shelling
/// out to a tool that may not be installed is one more thing to diagnose.
fn which_on_path(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Disassembly fallback
// ---------------------------------------------------------------------------

/// A disassembly listing of `bytecode`, plus a source map that points each
/// instruction at its own line of that listing.
///
/// This is what makes an unverified address traceable.  The recorder emits a
/// step only where the source map resolves a PC, so an address with no
/// artifacts contributes nothing; a listing is a source file the PCs can
/// resolve INTO, built from the deployed bytecode itself rather than
/// recovered from anywhere.
pub struct Disassembly {
    /// The listing text, one instruction per line.
    pub listing: String,
    /// A solc-shaped source map string: one `s:l:f:j:m` entry per
    /// instruction, in instruction order, pointing at that instruction's
    /// line in `listing`.
    pub source_map_raw: String,
    /// Number of instructions decoded.
    pub instructions: usize,
}

/// Disassemble EVM runtime bytecode into a listing and a matching source
/// map.
///
/// Each line is `<pc hex>  <MNEMONIC>` with the immediate appended for
/// `PUSH1`..`PUSH32`, so the listing reads as a program and a step's line
/// number identifies the instruction unambiguously.  Unknown opcode bytes
/// are rendered as `UNKNOWN_0x..` rather than skipped: they occupy a PC the
/// replay can step onto (data appended after a terminating instruction is
/// routinely not valid code), and a missing line would shift every line
/// after it.
///
/// The source map's entry for instruction `i` has `offset` = the byte offset
/// of line `i` in the listing and `length` = that line's length, which is
/// exactly how solc encodes a span; `SourceMap::resolve_pc` then turns it
/// into (line, column) with no special case anywhere else.
pub fn disassemble(bytecode: &[u8]) -> Disassembly {
    use revm::state::bytecode::opcode::OpCode;

    let mut listing = String::new();
    let mut entries: Vec<String> = Vec::new();
    let mut pc = 0usize;

    while pc < bytecode.len() {
        let opcode = bytecode[pc];
        let mnemonic = match OpCode::new(opcode) {
            Some(op) => format!("{op}"),
            None => format!("UNKNOWN_0x{opcode:02X}"),
        };
        // PUSH1 = 0x60 .. PUSH32 = 0x7f carry their immediate inline.
        let immediate_len = if (0x60..=0x7f).contains(&opcode) {
            (opcode - 0x60 + 1) as usize
        } else {
            0
        };
        let mut line = format!("{pc:#06x}  {mnemonic}");
        if immediate_len > 0 {
            let end = (pc + 1 + immediate_len).min(bytecode.len());
            let immediate = &bytecode[(pc + 1).min(bytecode.len())..end];
            line.push_str(&format!(" 0x{}", alloy::hex::encode(immediate)));
        }

        let offset = listing.len();
        entries.push(format!("{}:{}:0:-:0", offset, line.len()));
        listing.push_str(&line);
        listing.push('\n');

        pc += 1 + immediate_len;
    }

    Disassembly {
        listing,
        source_map_raw: entries.join(";"),
        instructions: entries.len(),
    }
}

/// Build [`ContractArtifacts`] for `address` from its deployed bytecode
/// alone, using [`disassemble`].
///
/// `source_paths` carries a relative name; `materialise_sources` writes the
/// listing under the trace directory and rewrites the path to where it
/// landed, the same way it does for recovered Solidity.
fn disassembly_artifacts(address: Address, bytecode: &[u8]) -> (ContractArtifacts, usize) {
    let disassembly = disassemble(bytecode);
    let artifacts = ContractArtifacts {
        name: format!("{address:#x}"),
        source_map: SourceMap::parse(&disassembly.source_map_raw),
        runtime_bytecode: bytecode.to_vec(),
        pc_to_idx: build_pc_to_instruction_index(bytecode),
        source_paths: vec![PathBuf::from(format!("{address:#x}.evmasm"))],
        source_contents: vec![disassembly.listing],
        storage_layout: None,
        solidity_ast: None,
        source_match: None,
    };
    (artifacts, disassembly.instructions)
}

// ---------------------------------------------------------------------------
// Public result / options
// ---------------------------------------------------------------------------

/// What happened to one address's source lookup.  Every executed address
/// gets a row, including the ones that failed, so the caller can print a
/// ledger instead of a success count.
#[derive(Debug, Clone)]
pub struct SourceLookup {
    pub address: Address,
    pub outcome: SourceOutcome,
    /// When the address ended up without verified source, how many
    /// instructions the disassembly listing registered in its place — the
    /// thing that keeps the container a recording rather than a header.
    /// `None` when verified source was used, or when the fallback was off.
    pub disassembly_instructions: Option<usize>,
}

/// The outcome of a single Sourcify lookup + recompile + bytecode check.
#[derive(Debug, Clone)]
pub enum SourceOutcome {
    /// Verified source recovered, recompiled, and the recompiled runtime
    /// bytecode agrees with `eth_getCode` at the target block.
    Mapped {
        contract_name: String,
        source_files: usize,
        /// A full match: the deployed code is the recompile byte for byte,
        /// its metadata section included (immutable values masked).
        /// Otherwise a partial match: the two differ only in the hash values
        /// of their metadata sections, or have none (see [`compare_recompile`]).
        full: bool,
        /// Whether the deployed code has a hash of its sources.
        has_hash: bool,
        /// Bytes of common prefix between recompiled and deployed code.
        prefix_match: usize,
        /// Length of the deployed runtime bytecode.
        deployed_len: usize,
        /// Whether the recompile produced a Solidity AST and a storage layout. With the
        /// source map, these are what Chain-Support-Matrix §1.2a's level B requires.
        ast: bool,
        storage_layout: bool,
    },
    /// Sourcify has no verified match for the address.
    NotVerified,
    /// Recompiled, but the result does not describe the deployed code.
    /// Dropped unless `allow_source_mismatch` was set.
    BytecodeMismatch {
        /// Why the recompile was not accepted.
        reason: String,
        prefix_match: usize,
        recompiled_len: usize,
        deployed_len: usize,
        kept: bool,
    },
    /// Sourcify answered but the artifacts could not be produced (usually a
    /// solc version the machine does not have).  Carries the error chain.
    RecompileFailed { reason: String, solc: String },
    /// A contract creation's initcode, which no address holds while it runs:
    /// disassembled from the bytes the frame actually executed, and keyed by
    /// [`initcode_address`].
    Initcode { bytes: usize },
    /// The address has no code at the target block (an EOA or a
    /// self-destructed contract); nothing to look up.
    NoCode,
    /// The deployed code is that of one contract of the local sources.
    LocalMapped {
        /// `file:Name`.
        contract: String,
        source_files: usize,
        /// Whether the deployed code is the compiled code including a hash of
        /// the sources in its metadata section.
        full: bool,
        /// What is not certain when it is not full.
        caveat: Option<String>,
    },
    /// No contract of the local sources has the deployed code.
    LocalUnmatched {
        /// Contracts compared.
        compared: usize,
        /// Why a contract that may have been meant was not used.
        notes: Vec<String>,
    },
    /// Several contracts of the local sources have the deployed code, so none
    /// of them is used.
    LocalAmbiguous { contracts: Vec<String> },
    /// Not asked of Sourcify because the chain is a local development chain.
    LocalChain { chain_id: u64 },
    /// Not asked of Sourcify because `max_source_lookups` addresses already
    /// were. Its disassembly listing is registered all the same, so its steps
    /// are in the container at instruction level.
    LookupCapped { limit: usize },
}

impl SourceOutcome {
    /// The marker of how this address's registered recompile compares with its deployed
    /// code: [`SourceMatch::Full`] or [`SourceMatch::Partial`] for
    /// [`SourceOutcome::Mapped`], and [`SourceMatch::KeptMismatch`] for a
    /// [`SourceOutcome::BytecodeMismatch`] that was kept. `None` when no recompile was
    /// registered for the address.
    pub fn source_match(&self) -> Option<SourceMatch> {
        match self {
            SourceOutcome::Mapped { full: true, .. }
            | SourceOutcome::LocalMapped { full: true, .. } => Some(SourceMatch::Full),
            SourceOutcome::Mapped { full: false, .. }
            | SourceOutcome::LocalMapped { full: false, .. } => Some(SourceMatch::Partial),
            SourceOutcome::BytecodeMismatch { kept: true, .. } => Some(SourceMatch::KeptMismatch),
            SourceOutcome::BytecodeMismatch { kept: false, .. }
            | SourceOutcome::NotVerified
            | SourceOutcome::RecompileFailed { .. }
            | SourceOutcome::Initcode { .. }
            | SourceOutcome::NoCode
            | SourceOutcome::LocalUnmatched { .. }
            | SourceOutcome::LocalAmbiguous { .. }
            | SourceOutcome::LocalChain { .. }
            | SourceOutcome::LookupCapped { .. } => None,
        }
    }
}

/// What is not certain when code equals the deployed code, but not a hash of the
/// sources in it.
pub fn partial_match_caveat(has_hash: bool) -> &'static str {
    if has_hash {
        "only the metadata hash differs, so names, comments and line numbers can be different"
    } else {
        "it has no metadata hash, so names, comments and line numbers could not be checked"
    }
}

/// What the recording itself says about an address whose source is not
/// certain, as the label and text of an event. `None` when there is nothing to
/// add: the source is certain, or the steps are visibly opcodes and no contract
/// had to be chosen.
fn source_note(lookup: &SourceLookup) -> Option<(&'static str, String)> {
    let address = lookup.address;
    match &lookup.outcome {
        SourceOutcome::LocalMapped {
            contract,
            caveat: Some(caveat),
            ..
        } => Some((
            "SourceMatch",
            format!(
                "{address} is shown with the source of {contract}: it has the deployed code, {caveat}"
            ),
        )),
        SourceOutcome::Mapped {
            contract_name,
            full: false,
            has_hash,
            ..
        } => Some((
            "SourceMatch",
            format!(
                "{address} is shown with the source of {contract_name}: it has the deployed \
                code, {}",
                partial_match_caveat(*has_hash)
            ),
        )),
        SourceOutcome::BytecodeMismatch {
            reason, kept: true, ..
        } => Some((
            "SourceMatch",
            format!(
                "{address} is shown with a source that does not give the deployed code \
                ({reason}), so its lines may be wrong"
            ),
        )),
        // Without a listing each call says that it has no steps.
        SourceOutcome::LocalAmbiguous { contracts }
            if lookup.disassembly_instructions.is_some() =>
        {
            Some((
                "NoSource",
                format!(
                    "{address} is shown as opcodes: {} contracts have its code equally ({}), so \
                none is used",
                    contracts.len(),
                    contracts.join(", ")
                ),
            ))
        }
        _ => None,
    }
}

/// The per-address source-match ledger of one recording: one
/// `{"address": "0x…", "sourceMatch": "full" | "partial" | "kept-mismatch"}`
/// object for every looked-up address whose recompile was registered, in
/// lookup order. An address kept despite a mismatch is listed as
/// `"kept-mismatch"`, so it is never mistaken for a mapped one.
pub fn source_match_ledger(lookups: &[SourceLookup]) -> serde_json::Value {
    lookups
        .iter()
        .filter_map(|lookup| {
            lookup.outcome.source_match().map(|marker| {
                serde_json::json!({
                    "address": format!("{:#x}", lookup.address),
                    "sourceMatch": marker,
                })
            })
        })
        .collect()
}

/// Inputs to [`record_onchain_transaction`].
#[derive(Debug, Clone)]
pub struct OnchainOptions {
    /// JSON-RPC endpoint.  Must serve ARCHIVE state at the target block's
    /// parent — balance, nonce, code and storage at depth.  It does NOT
    /// need any `debug_*` or `trace_*` method.
    pub rpc_url: String,
    /// The transaction to trace.
    pub tx_hash: TxHash,
    /// Directory the CTFS container and the recovered sources go into.
    pub out_dir: PathBuf,
    /// Skip Sourcify entirely and record at EVM-opcode granularity.
    pub skip_source_fetch: bool,
    /// Take sources from this project and from nowhere else: with it, Sourcify
    /// is not asked about any address.
    pub local_sources: Option<Arc<LocalSources>>,
    /// Keep recompiled artifacts whose bytecode disagrees with the deployed
    /// code.  Off by default: a misaligned source map attributes steps to
    /// the wrong lines, which is worse than no attribution.
    pub allow_source_mismatch: bool,
    /// Cap on distinct addresses looked up; see
    /// [`DEFAULT_MAX_SOURCE_LOOKUPS`].
    pub max_source_lookups: usize,
    /// Capture the executing frame's memory at every step.  On by default
    /// for this route: without it the recorder cannot decode `string` /
    /// `bytes` values or `LOG*` payloads.
    pub capture_memory: bool,
    /// For an address with no usable verified source, register a
    /// disassembly listing of its deployed bytecode and map every PC to
    /// the listing line for that instruction.
    ///
    /// On by default, and NOT cosmetic.  The recorder emits a step only
    /// where a source map resolves the PC to a source location, so an
    /// address with no artifacts contributes NO steps at all — a container
    /// written for an unverified mainnet contract held exactly the one step
    /// `TraceWriter::start` emits, against a replay that captured 556.
    /// "Recorded at EVM-opcode granularity" has to be made true by giving
    /// the opcodes somewhere to point.
    pub disassembly_fallback: bool,
    /// The container's `recording_id`.  `None` lets the writer mint a fresh
    /// UUIDv7, which is the default and makes every run's bytes differ.
    /// `Some(RecordingId::Derive)` builds one from the block and the
    /// transaction (see [`derived_recording_id`]), so two runs over the same
    /// inputs write the same container: a producer that publishes the
    /// container at an input-derived URL needs exactly that.
    pub recording_id: Option<RecordingId>,
}

/// How the container's `recording_id` is chosen when it is not minted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordingId {
    /// Use this UUIDv7 verbatim; the writer validates it.
    Pinned(String),
    /// Derive it from the block timestamp and the transaction hash.
    Derive,
}

/// The address a creation frame's initcode is registered under: the last 20 bytes
/// of `keccak256(initcode)`.
///
/// NOT the created contract's address, and deliberately: a factory that creates a
/// contract and then calls it in the same transaction runs the initcode and then the
/// RUNTIME code, and keying both by the created address would attribute runtime steps
/// to initcode lines, which is worse than leaving them unmapped.  Two creations with
/// the same initcode share a listing, which is right because they ran the same code.
/// The recorder computes the same address for a nested CREATE / CREATE2 from the
/// creating step's memory, so the frame and the registry agree without any side table.
pub fn initcode_address(init_code: &[u8]) -> Address {
    Address::from_slice(&alloy::primitives::keccak256(init_code)[12..])
}

/// The initcodes a replay executed, by [`initcode_address`]: the transaction's own input
/// when it is a creation, and every CREATE / CREATE2 frame's.
fn executed_initcodes(
    replayed: &ReplayedTransaction,
) -> BTreeMap<Address, alloy::primitives::Bytes> {
    let mut out = BTreeMap::new();
    if replayed.to.is_none() {
        out.insert(initcode_address(&replayed.input), replayed.input.clone());
    }
    for call in &replayed.execution.calls {
        if let Some(code) = &call.init_code {
            out.insert(initcode_address(code), code.clone());
        }
    }
    out
}

/// A valid UUIDv7 (RFC 9562) that is a function of the transaction alone.
///
/// The 48-bit time field is the block timestamp in milliseconds, so the id
/// still sorts by when the transaction ran, which is what the Glossary asks a
/// recording id to do.  The 74 "random" bits are the leading bits of the
/// transaction hash.  Two recordings of one transaction therefore share an
/// id, and that is the point: they record the same execution.
pub fn derived_recording_id(block_timestamp_secs: u64, tx_hash: &TxHash) -> String {
    let ms = block_timestamp_secs.saturating_mul(1000) & 0xFFFF_FFFF_FFFF;
    let h = tx_hash.as_slice();
    let mut b = [0u8; 16];
    b[..6].copy_from_slice(&ms.to_be_bytes()[2..]);
    b[6] = 0x70 | (h[0] & 0x0f);
    b[7] = h[1];
    b[8] = 0x80 | (h[2] & 0x3f);
    b[9..].copy_from_slice(&h[3..10]);
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

impl OnchainOptions {
    /// Options for tracing `tx_hash` from `rpc_url` into `out_dir`, with the
    /// defaults this route is meant to run with.
    pub fn new(rpc_url: impl Into<String>, tx_hash: TxHash, out_dir: impl Into<PathBuf>) -> Self {
        Self {
            rpc_url: rpc_url.into(),
            tx_hash,
            out_dir: out_dir.into(),
            skip_source_fetch: false,
            local_sources: None,
            allow_source_mismatch: false,
            max_source_lookups: DEFAULT_MAX_SOURCE_LOOKUPS,
            capture_memory: true,
            disassembly_fallback: true,
            recording_id: None,
        }
    }
}

/// What [`record_onchain_transaction`] did, for the caller to report.
#[derive(Debug)]
pub struct OnchainRecording {
    pub chain_id: u64,
    pub block_number: u64,
    pub tx_index: usize,
    pub preceding_replayed: usize,
    pub spec_id: String,
    pub entry_point: Address,
    pub succeeded: bool,
    pub gas_used: u64,
    pub step_count: usize,
    pub call_count: usize,
    pub log_count: usize,
    pub memory_captured: bool,
    pub source_lookups: Vec<SourceLookup>,
    /// Addresses whose recompile describes the deployed code
    /// ([`SourceOutcome::Mapped`]). A recompile kept despite a mismatch is
    /// not counted here but in `unverified_kept_addresses`.
    pub mapped_addresses: usize,
    /// Addresses whose recompile does NOT describe the deployed code but
    /// was registered anyway, because `allow_source_mismatch` was set
    /// ([`SourceOutcome::BytecodeMismatch`] with `kept`). Their source lines
    /// may be wrong.
    pub unverified_kept_addresses: usize,
    pub out_dir: PathBuf,
    /// Path of the container that was written.
    pub container_path: PathBuf,
    /// Size of that container in bytes.
    pub container_bytes: u64,
    /// Steps the CURRENT reader sees after reopening the container.
    ///
    /// The route reopens what it wrote, through
    /// `codetracer_trace_writer_nim::NimTraceReaderHandle` — the same
    /// structured `ct_reader_*` FFI the db-backend consumes.  A container a
    /// current reader cannot open is not a recording, so this is part of
    /// the route rather than a check someone has to remember to run.
    pub container_steps_read_back: u64,
    /// Executed steps that ran where no listing or source map was registered, and
    /// are therefore not in the container. See
    /// [`EvmRecorder::steps_without_artifacts`]; 0 unless `--no-disassembly-fallback`.
    pub steps_without_artifacts: u64,
    /// Executed steps at a PC the frame's registered code does not have as an
    /// instruction. See [`EvmRecorder::steps_off_code`]; 0 in a correct recording.
    pub steps_off_code: u64,
    /// Executed steps that resolved to verified source, and to a disassembly listing. See
    /// [`EvmRecorder::steps_on_source_and_listing`].
    pub steps_on_source: u64,
    pub steps_on_listing: u64,
}

// ---------------------------------------------------------------------------
// The route
// ---------------------------------------------------------------------------

/// Trace one real on-chain transaction into a CTFS container in
/// `options.out_dir`.
///
/// Steps: replay the transaction against archive state (prestate strategy
/// `replay-preceding`), convert the inspector's output to structLogs,
/// recover what verified source is recoverable, materialise it next to the
/// container so the db-backend can resolve paths, then run the recorder's
/// multi-contract path and finalise.
pub async fn record_onchain_transaction(options: &OnchainOptions) -> Result<OnchainRecording> {
    std::fs::create_dir_all(&options.out_dir)
        .with_context(|| format!("cannot create output dir: {}", options.out_dir.display()))?;

    // ------------------------------------------------------------------ //
    // 1. Replay against archive state.                                    //
    // ------------------------------------------------------------------ //
    let replayed: ReplayedTransaction = replay_transaction_detailed(
        &options.rpc_url,
        options.tx_hash,
        ReplayOptions {
            capture_memory: options.capture_memory,
        },
    )
    .await
    .with_context(|| {
        format!(
            "replay of {} against {} failed",
            options.tx_hash, options.rpc_url
        )
    })?;

    record_replayed(options, options.tx_hash, &replayed).await
}

/// What [`record_onchain_block`] did with each transaction of a block.
#[derive(Debug)]
pub enum BlockTxOutcome {
    /// A container was written and reopened.
    Recorded(Box<OnchainRecording>),
    /// The transaction was replayed but not recorded; the reason says why
    /// (a plain value transfer has no execution, for one).
    NotRecorded(String),
    /// The replay stopped at an earlier transaction, so this one was never
    /// executed: its prestate would have been wrong.
    NotReached(String),
}

/// Record every transaction of `block_number` into `options.out_dir`, one
/// container each, replaying the block once ([`replay_block`]).
///
/// `options.tx_hash` is ignored; each container is named and identified by
/// its own transaction.  Returns one outcome per transaction, in block
/// order, so the caller can account for every transaction the block holds.
pub async fn record_onchain_block(
    options: &OnchainOptions,
    block_number: u64,
) -> Result<Vec<(TxHash, BlockTxOutcome)>> {
    std::fs::create_dir_all(&options.out_dir)
        .with_context(|| format!("cannot create output dir: {}", options.out_dir.display()))?;
    let outcomes: std::cell::RefCell<Vec<(TxHash, BlockTxOutcome)>> =
        std::cell::RefCell::new(Vec::new());
    let summary = replay_block(
        &options.rpc_url,
        block_number,
        ReplayOptions {
            capture_memory: options.capture_memory,
        },
        |replayed| {
            let tx_hash = replayed.tx_hash;
            let outcomes = &outcomes;
            async move {
                let outcome = match record_replayed(options, tx_hash, &replayed).await {
                    Ok(rec) => BlockTxOutcome::Recorded(Box::new(rec)),
                    Err(e) => BlockTxOutcome::NotRecorded(format!("{e:#}")),
                };
                outcomes.borrow_mut().push((tx_hash, outcome));
                Ok(())
            }
        },
    )
    .await
    .with_context(|| {
        format!(
            "replay of block {block_number} against {} failed",
            options.rpc_url
        )
    })?;
    let mut outcomes = outcomes.into_inner();
    if let Some((index, reason)) = &summary.stopped {
        for tx_hash in summary.tx_hashes.iter().skip(*index) {
            outcomes.push((
                *tx_hash,
                BlockTxOutcome::NotReached(format!(
                    "the replay stopped at index {index}: {reason}"
                )),
            ));
        }
    }
    Ok(outcomes)
}

/// Steps 2-6 of the route, for a transaction that has already been replayed.
async fn record_replayed(
    options: &OnchainOptions,
    tx_hash: TxHash,
    replayed: &ReplayedTransaction,
) -> Result<OnchainRecording> {
    if replayed.execution.is_empty() {
        return Err(eyre::eyre!(
            "the replay of {} captured 0 EVM steps — a plain value transfer to an \
             account with no code has no execution to trace",
            tx_hash
        ));
    }

    // A contract creation has no `to`; the recorder's registry is keyed by
    // address and the created address is not known until the frame returns,
    // so the entry point is reported as the zero address and the creation
    // records unmapped.
    let entry_point = replayed
        .to
        .unwrap_or_else(|| initcode_address(&replayed.input));
    let initcodes = executed_initcodes(replayed);

    // ------------------------------------------------------------------ //
    // 2. Convert to the structLog shape the recorder consumes.            //
    // ------------------------------------------------------------------ //
    let struct_logs = execution_data_to_struct_logs(&replayed.execution);

    // ------------------------------------------------------------------ //
    // 3. Recover verified source for the addresses that executed.         //
    // ------------------------------------------------------------------ //
    let addresses = executed_addresses(replayed);
    let mut sourcify_lookups = 0usize;
    let mut registry = ContractRegistry::new();
    let mut lookups = Vec::with_capacity(addresses.len());
    let mut mapped = 0usize;
    let mut unverified_kept = 0usize;
    let mut opening_source = None;
    let mut keys = Vec::with_capacity(addresses.len());

    // Same provider construction as the replay, so these reads get the same
    // rate-limit retry.
    let provider = build_provider(&options.rpc_url)?;
    for address in &addresses {
        // A creation's initcode is disassembled from the bytes the frame ran: there is
        // no deployed code to fetch and no verified source to look up for it.
        if let Some(code) = initcodes.get(address) {
            let instructions = options.disassembly_fallback.then(|| {
                let (artifacts, n) = disassembly_artifacts(*address, code);
                registry.register(*address, artifacts);
                n
            });
            keys.push(*address);
            lookups.push(SourceLookup {
                address: *address,
                outcome: SourceOutcome::Initcode { bytes: code.len() },
                disassembly_instructions: instructions,
            });
            continue;
        }
        // One address can run different code: a call that fails also takes back the
        // contracts it created, and the next one created gets the same address.
        let ran = replayed.ran_code.get(address);
        let ran = ran.map(Vec::as_slice).unwrap_or_default();
        let codes: Vec<ExecutedCode> = match ran {
            [] | [_] => vec![ExecutedCode {
                key: *address,
                address: *address,
                code: ran.first().map(|(_, code)| code.clone()),
            }],
            several => several
                .iter()
                .map(|(step, code)| ExecutedCode {
                    key: registry.other_code(*step, *address),
                    address: *address,
                    code: Some(code.clone()),
                })
                .collect(),
        };
        for executed in codes {
            keys.push(executed.key);
            if let Some(local) = &options.local_sources {
                let (outcome, disassembly_instructions, file_index) = resolve_local_source(
                    &provider,
                    executed,
                    replayed.block_number,
                    options,
                    local,
                    &mut registry,
                )
                .await;
                if *address == entry_point {
                    opening_source = file_index;
                }
                if counts_as_mapped(&outcome) {
                    mapped += 1;
                }
                lookups.push(SourceLookup {
                    address: *address,
                    outcome,
                    disassembly_instructions,
                });
                continue;
            }
            let lookup_allowed = sourcify_lookups < options.max_source_lookups;
            if lookup_allowed {
                sourcify_lookups += 1;
            }
            let (outcome, disassembly_instructions) = resolve_source_for_address(
                &provider,
                executed,
                replayed.chain_id,
                replayed.block_number,
                options,
                lookup_allowed,
                &mut registry,
            )
            .await;
            if counts_as_mapped(&outcome) {
                mapped += 1;
            }
            if kept_unverified(&outcome) {
                unverified_kept += 1;
            }
            lookups.push(SourceLookup {
                address: *address,
                outcome,
                disassembly_instructions,
            });
        }
    }

    // ------------------------------------------------------------------ //
    // 4. Materialise the recovered sources next to the container, and     //
    //    point the artifacts at them.                                     //
    // ------------------------------------------------------------------ //
    let project = options.local_sources.as_ref().map(|local| local.folder());
    materialise_sources(&mut registry, &keys, &options.out_dir, project)?;
    // Beside each initcode listing, the bytes and their keccak256, so a consumer can key
    // the listing by the code it describes without hashing it again.
    for (address, code) in &initcodes {
        let dir = options
            .out_dir
            .join("sources")
            .join(format!("{address:#x}"));
        if !dir.exists() {
            continue;
        }
        let record = serde_json::json!({
            "keccak256": format!("{:#x}", alloy::primitives::keccak256(code)),
            "bytes": code.len(),
            "hex": format!("{code}"),
        });
        std::fs::write(
            dir.join(format!("{address:#x}.initcode.json")),
            serde_json::to_string_pretty(&record)?,
        )?;
    }

    // ------------------------------------------------------------------ //
    // 5. Record.                                                          //
    // ------------------------------------------------------------------ //
    // `metadata.program` carries the transaction identity rather than a
    // file path: there is no local program here, and the cross-recorder
    // path-as-program convention has nothing to name.  The chain id and
    // block are included so a container is self-describing without its
    // sidecar.
    //
    // Only `-` separates the parts.  The Nim writer names the container
    // `<program>.ct`, and `:` is not a legal filename character on Windows
    // — which this recorder is packaged for (see `packaging/scoop`,
    // `packaging/chocolatey`).
    let program_label = format!(
        "evm-{}-{}-{}",
        replayed.chain_id, tx_hash, replayed.block_number
    );
    let recording_id = match &options.recording_id {
        None => None,
        Some(RecordingId::Pinned(id)) => Some(id.clone()),
        Some(RecordingId::Derive) => Some(derived_recording_id(replayed.block_timestamp, &tx_hash)),
    };
    let mut recorder =
        EvmRecorder::with_recording_id(&program_label, &options.out_dir, recording_id.as_deref())
            .context("failed to create EvmRecorder")?;
    recorder
        .initialize()
        .context("failed to initialize EvmRecorder")?;

    if let Some(index) = opening_source {
        recorder.set_opening_source(index);
    }
    recorder.set_source_notes(lookups.iter().filter_map(source_note).collect());

    // Arrays and structs are shown whole, so load the elements that the
    // transaction doesn't touch. The state before the block is the state before
    // the transaction only for the first one; for a later one these elements
    // stay "not known".
    if options.local_sources.is_some() && replayed.tx_index == 0 {
        let before = replayed.block_number.saturating_sub(1);
        let mut initial_storage = Vec::new();
        for (address, slot) in storage_state::slots_to_load(&struct_logs, &registry) {
            let value = provider
                .get_storage_at(address, slot)
                .number(before)
                .await
                .with_context(|| format!("eth_getStorageAt failed for {address} slot {slot}"))?;
            initial_storage.push(((address, slot), value));
        }
        recorder.set_initial_storage(initial_storage);
    }

    recorder
        .record_from_structlog_multi_contract(&struct_logs, &registry, entry_point)
        .context("recorder failed to process the replayed structlogs")?;
    let steps_without_artifacts = recorder.steps_without_artifacts();
    let steps_off_code = recorder.steps_off_code();
    let (steps_on_source, steps_on_listing) = recorder.steps_on_source_and_listing();

    if !replayed.succeeded {
        let decoded = revert_decode::decode_revert_with_registry(
            &replayed.output,
            &revert_decode::CustomErrorRegistry::default(),
        );
        recorder.register_revert(decoded.kind, &decoded.message);
    }

    recorder
        .finalize()
        .context("failed to finalize EvmRecorder")?;

    // ------------------------------------------------------------------ //
    // 6. Reopen what was written, through a current reader.               //
    // ------------------------------------------------------------------ //
    // The Nim writer names the container `<out_dir>/<program>.ct`.
    let container_path = options.out_dir.join(format!("{program_label}.ct"));
    let container_bytes = std::fs::metadata(&container_path)
        .with_context(|| {
            format!(
                "the recorder reported success but wrote no container at {}",
                container_path.display()
            )
        })?
        .len();
    let reader = NimTraceReaderHandle::open(
        container_path
            .to_str()
            .ok_or_else(|| eyre::eyre!("container path is not valid UTF-8"))?,
    )
    .map_err(|e| {
        eyre::eyre!(
            "the container at {} was written but the current reader refused it: {e}",
            container_path.display()
        )
    })?;
    let container_steps_read_back = reader.step_count();
    if container_steps_read_back == 0 {
        return Err(eyre::eyre!(
            "the container at {} opened but the reader sees 0 steps, while the \
             replay captured {} — the container is not a recording of this \
             transaction",
            container_path.display(),
            replayed.execution.steps.len(),
        ));
    }

    Ok(OnchainRecording {
        chain_id: replayed.chain_id,
        block_number: replayed.block_number,
        tx_index: replayed.tx_index,
        preceding_replayed: replayed.preceding_replayed,
        spec_id: format!("{:?}", replayed.spec_id),
        entry_point,
        succeeded: replayed.succeeded,
        gas_used: replayed.gas_used,
        step_count: replayed.execution.steps.len(),
        call_count: replayed.execution.calls.len(),
        log_count: replayed.execution.logs.len(),
        memory_captured: options.capture_memory,
        source_lookups: lookups,
        mapped_addresses: mapped,
        unverified_kept_addresses: unverified_kept,
        out_dir: options.out_dir.clone(),
        container_path,
        container_bytes,
        container_steps_read_back,
        steps_without_artifacts,
        steps_off_code,
        steps_on_source,
        steps_on_listing,
    })
}

/// Whether an address's outcome counts towards [`OnchainRecording::mapped_addresses`]:
/// only a recompile that describes the deployed code does.
fn counts_as_mapped(outcome: &SourceOutcome) -> bool {
    matches!(
        outcome,
        SourceOutcome::Mapped { .. } | SourceOutcome::LocalMapped { .. }
    )
}

/// Whether an address's outcome counts towards
/// [`OnchainRecording::unverified_kept_addresses`].
fn kept_unverified(outcome: &SourceOutcome) -> bool {
    matches!(outcome, SourceOutcome::BytecodeMismatch { kept: true, .. })
}

/// What Sourcify and solc made of one address: no verified source, a failure with its reason,
/// or the recompiled artifacts with the immutable ranges to mask and the metadata section
/// solc appended to them.
#[derive(Clone)]
enum Compiled {
    NotVerified,
    Failed {
        reason: String,
        solc: String,
    },
    Ok {
        artifacts: Box<ContractArtifacts>,
        immutables: Vec<(usize, usize)>,
        metadata_section: Vec<u8>,
    },
}

/// ONE FETCH AND ONE RECOMPILE PER ADDRESS PER PROCESS. `trace-block` resolves the contracts
/// of every transaction in a block, and a block's transactions run the same contracts again
/// and again (a token, a router, a pool): fetching and recompiling each one per transaction
/// made a block with source lookups on cost a solc run for every (transaction, contract) pair.
/// Keyed by `(chain_id, address)`, the key Sourcify verifies under; the bytecode comparison
/// against the code at the target block still runs for every lookup.
static COMPILED: std::sync::OnceLock<std::sync::Mutex<HashMap<(u64, Address), Compiled>>> =
    std::sync::OnceLock::new();

async fn compile_cached(chain_id: u64, address: Address) -> Compiled {
    let cache = COMPILED.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    if let Some(hit) = cache
        .lock()
        .ok()
        .and_then(|m| m.get(&(chain_id, address)).cloned())
    {
        return hit;
    }
    let compiled = compile_uncached(chain_id, address).await;
    if let Ok(mut m) = cache.lock() {
        m.insert((chain_id, address), compiled.clone());
    }
    compiled
}

async fn compile_uncached(chain_id: u64, address: Address) -> Compiled {
    let bundle = match source_fetcher::fetch_sourcify_files(chain_id, address).await {
        Ok(Some(bundle)) => bundle,
        Ok(None) => return Compiled::NotVerified,
        Err(err) => {
            return Compiled::Failed {
                reason: format!("Sourcify lookup failed: {err:#}"),
                solc: String::new(),
            };
        }
    };
    // Choose the solc that can reproduce the verified artifacts.
    let full_version = bundle
        .metadata_json
        .as_deref()
        .and_then(|m| source_fetcher::parse_metadata_settings(m).ok())
        .map(|s| s.solc_version)
        .unwrap_or_default();
    let (solc, version_matched) = resolve_solc_for_version(&full_version);
    match source_fetcher::compile_sourcify_bundle_with_immutables(&bundle, &solc, None) {
        Ok(recompile) => Compiled::Ok {
            artifacts: Box::new(recompile.artifacts),
            immutables: recompile.immutables,
            metadata_section: recompile.metadata_section,
        },
        Err(err) => Compiled::Failed {
            reason: format!(
                "recompile with `{solc}` failed (contract was verified with \
                 `{full_version}`; a version-specific binary was \
                 {}): {err:#}",
                if version_matched {
                    "found"
                } else {
                    "NOT found, so this is the fallback solc"
                }
            ),
            solc,
        },
    }
}

/// The delegate an EIP-7702 designator (`0xef0100 ‖ address`, 23 bytes) points at, or
/// `None` for any other code.
pub fn delegation_target(code: &[u8]) -> Option<Address> {
    (code.len() == 23 && code[..3] == [0xef, 0x01, 0x00]).then(|| Address::from_slice(&code[3..]))
}

/// The distinct addresses whose code executed, entry point first, every one of
/// them: see [`DEFAULT_MAX_SOURCE_LOOKUPS`] for why this list is never capped.
///
/// Order matters: the entry point's artifacts decide the container's main
/// source path, so it is looked up first and the lookup cap can only cost
/// deeper frames their verified source, never their steps.
fn executed_addresses(replayed: &ReplayedTransaction) -> Vec<Address> {
    let mut ordered: Vec<Address> = Vec::new();
    let mut seen: BTreeSet<Address> = BTreeSet::new();

    let entry = replayed
        .to
        .unwrap_or_else(|| initcode_address(&replayed.input));
    if seen.insert(entry) {
        ordered.push(entry);
    }
    for call in &replayed.execution.calls {
        let executed = match &call.init_code {
            Some(code) => initcode_address(code),
            // The code that RAN, not the context it ran in. Keyed by `target`, a
            // DELEGATECALL's implementation was never listed, so every step it ran
            // resolved against nothing and was dropped: 489 of the 1,424 traced
            // transactions in BlockTracer's pinned mainnet windows had fewer steps in
            // their container than the replay captured.
            None => call.code_address,
        };
        if executed != Address::ZERO && seen.insert(executed) {
            ordered.push(executed);
        }
    }
    ordered
}

/// Code that the replay ran, to find a source for.
struct ExecutedCode {
    /// What the registry gets its artifacts under.
    key: Address,
    address: Address,
    /// The code itself. `None` when the replay did not see it.
    code: Option<alloy::primitives::Bytes>,
}

impl From<Address> for ExecutedCode {
    fn from(address: Address) -> Self {
        Self {
            key: address,
            address,
            code: None,
        }
    }
}

/// The code that ran, and the address that holds it, which is another one for an EIP-7702
/// account. An error is the outcome to report instead.
///
/// The chain is asked for the state after the block. A contract may be gone then or have been
/// replaced, so the code itself is taken from the replay.
async fn running_code<P: Provider>(
    provider: &P,
    executed: &ExecutedCode,
    block_number: u64,
) -> Result<(alloy::primitives::Bytes, Address), SourceOutcome> {
    let on_chain = code_after_block(provider, executed.address, block_number).await;
    match (&executed.code, on_chain) {
        (Some(code), Ok((_, holder))) => Ok((code.clone(), holder)),
        (Some(code), Err(_)) => Ok((code.clone(), executed.address)),
        (None, on_chain) => on_chain,
    }
}

/// [`running_code`] as the chain has it after `block_number`.
async fn code_after_block<P: Provider>(
    provider: &P,
    address: Address,
    block_number: u64,
) -> Result<(alloy::primitives::Bytes, Address), SourceOutcome> {
    let deployed = match provider
        .get_code_at(address)
        .block_id(block_number.into())
        .await
    {
        Ok(code) => code,
        Err(err) => {
            // Without the deployed code there is no bytecode check and no
            // listing to fall back to, so this address stays unmapped.
            return Err(SourceOutcome::RecompileFailed {
                reason: format!("eth_getCode at block {block_number} failed: {err}"),
                solc: String::new(),
            });
        }
    };
    if deployed.is_empty() {
        return Err(SourceOutcome::NoCode);
    }

    // AN EIP-7702 ACCOUNT HOLDS A DESIGNATOR, NOT THE CODE IT RUNS. Its code is the 23 bytes
    // `0xef0100 ‖ delegate`, and a call to it executes the DELEGATE's code in the account's
    // context. Listing the designator resolved every step against 7 instructions: PCs past
    // them were dropped and PCs inside them named instructions that never ran (mainnet block
    // 22,500,000: 378 steps captured, 5 in the container). So the delegate's code is listed,
    // and looked up on Sourcify, under the ACCOUNT's address, which is where the frame is keyed.
    match delegation_target(&deployed) {
        None => Ok((deployed, address)),
        Some(delegate) => match provider
            .get_code_at(delegate)
            .block_id(block_number.into())
            .await
        {
            Ok(code) if !code.is_empty() => Ok((code, delegate)),
            Ok(_) => Err(SourceOutcome::NoCode),
            Err(err) => Err(SourceOutcome::RecompileFailed {
                reason: format!(
                    "eth_getCode for {address}'s EIP-7702 delegate {delegate} at \
                     block {block_number} failed: {err}"
                ),
                solc: String::new(),
            }),
        },
    }
}

/// Resolve one address with the local project's contracts, or register its disassembly
/// listing. The third value is the matched contract's own file among its sources.
async fn resolve_local_source<P: Provider>(
    provider: &P,
    executed: ExecutedCode,
    block_number: u64,
    options: &OnchainOptions,
    local: &LocalSources,
    registry: &mut ContractRegistry,
) -> (SourceOutcome, Option<usize>, Option<usize>) {
    let address = executed.key;
    let (deployed, source_address) = match running_code(provider, &executed, block_number).await {
        Ok(code) => code,
        Err(outcome) => return (outcome, None, None),
    };
    let outcome = match local.find(source_address, &deployed) {
        LocalMatch::One(found) => {
            let outcome = SourceOutcome::LocalMapped {
                contract: found.label,
                source_files: found.artifacts.source_paths.len(),
                full: found.full,
                caveat: found.caveat,
            };
            registry.register(address, found.artifacts);
            return (outcome, None, Some(found.file_index));
        }
        LocalMatch::None { compared, notes } => SourceOutcome::LocalUnmatched { compared, notes },
        LocalMatch::Several(contracts) => SourceOutcome::LocalAmbiguous { contracts },
    };
    let instructions = options.disassembly_fallback.then(|| {
        let (artifacts, instructions) = disassembly_artifacts(address, &deployed);
        registry.register(address, artifacts);
        instructions
    });
    if let SourceOutcome::LocalAmbiguous { contracts } = &outcome
        && instructions.is_none()
    {
        registry.register_unknown(
            address,
            format!(
                "{} contracts have the code at {} equally ({}), so its steps are not recorded",
                contracts.len(),
                executed.address,
                contracts.join(", ")
            ),
        );
    }
    (outcome, instructions, None)
}

/// Resolve one address's artifacts: verified source where it is usable, a
/// disassembly listing otherwise, and register whichever won.
///
/// Returns the lookup outcome plus the instruction count of the disassembly
/// listing when the fallback was what got registered, so the caller can say
/// which kind of recording this address contributed.
async fn resolve_source_for_address<P: Provider>(
    provider: &P,
    executed: impl Into<ExecutedCode>,
    chain_id: u64,
    block_number: u64,
    options: &OnchainOptions,
    lookup_allowed: bool,
    registry: &mut ContractRegistry,
) -> (SourceOutcome, Option<usize>) {
    let executed = executed.into();
    let address = executed.key;
    let (deployed, source_address) = match running_code(provider, &executed, block_number).await {
        Ok(code) => code,
        Err(outcome) => return (outcome, None),
    };

    // Registers the disassembly listing and reports how many instructions it
    // holds.  Used for every path below that does not end in usable verified
    // source.
    let fall_back = |registry: &mut ContractRegistry| -> Option<usize> {
        if !options.disassembly_fallback {
            return None;
        }
        let (artifacts, instructions) = disassembly_artifacts(address, &deployed);
        registry.register(address, artifacts);
        Some(instructions)
    };

    if options.skip_source_fetch {
        let instructions = fall_back(registry);
        return (SourceOutcome::NotVerified, instructions);
    }
    if LOCAL_CHAIN_IDS.contains(&chain_id) {
        let instructions = fall_back(registry);
        return (SourceOutcome::LocalChain { chain_id }, instructions);
    }
    if !lookup_allowed {
        let instructions = fall_back(registry);
        return (
            SourceOutcome::LookupCapped {
                limit: options.max_source_lookups,
            },
            instructions,
        );
    }

    let (mut artifacts, immutables, metadata_section) =
        match compile_cached(chain_id, source_address).await {
            Compiled::NotVerified => {
                let instructions = fall_back(registry);
                return (SourceOutcome::NotVerified, instructions);
            }
            Compiled::Failed { reason, solc } => {
                let instructions = fall_back(registry);
                return (
                    SourceOutcome::RecompileFailed { reason, solc },
                    instructions,
                );
            }
            Compiled::Ok {
                artifacts,
                immutables,
                metadata_section,
            } => (*artifacts, immutables, metadata_section),
        };

    let RecompileComparison {
        prefix_match,
        describes_deployed,
        full,
        mismatch,
    } = compare_recompile(
        &artifacts.runtime_bytecode,
        &metadata_section,
        &deployed,
        &immutables,
    );

    if describes_deployed {
        artifacts.source_match = Some(if full {
            SourceMatch::Full
        } else {
            SourceMatch::Partial
        });
        let outcome = SourceOutcome::Mapped {
            contract_name: artifacts.name.clone(),
            source_files: artifacts.source_paths.len(),
            full,
            has_hash: crate::source_fetcher::has_metadata_hash(&deployed),
            prefix_match,
            deployed_len: deployed.len(),
            ast: artifacts.solidity_ast.is_some(),
            storage_layout: artifacts.storage_layout.is_some(),
        };
        registry.register(address, artifacts);
        return (outcome, None);
    }

    let recompiled_len = artifacts.runtime_bytecode.len();
    let mut instructions = None;
    if options.allow_source_mismatch {
        artifacts.source_match = Some(SourceMatch::KeptMismatch);
        registry.register(address, artifacts);
    } else {
        instructions = fall_back(registry);
    }
    (
        SourceOutcome::BytecodeMismatch {
            reason: mismatch.unwrap_or_default(),
            prefix_match,
            recompiled_len,
            deployed_len: deployed.len(),
            kept: options.allow_source_mismatch,
        },
        instructions,
    )
}

/// How a recompile compares with the code deployed at the address it was
/// compiled for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecompileComparison {
    /// Bytes of common prefix between the recompile (without its metadata
    /// section) and the deployed code, with the deployed code's immutable
    /// values masked.
    pub(crate) prefix_match: usize,
    /// Whether the recompile's artifacts (source map, AST, storage layout)
    /// describe the deployed code, so the address may be mapped with them.
    pub(crate) describes_deployed: bool,
    /// Whether the match is full rather than partial (see
    /// [`compare_recompile`]). False when `describes_deployed` is.
    pub(crate) full: bool,
    /// Why the recompile does not describe the deployed code. `None` exactly
    /// when `describes_deployed` is true.
    pub(crate) mismatch: Option<String>,
}

/// The deployed code with the bytes of every immutable range set to zero.
///
/// Immutable values are set at deployment and are zero in a recompile, so
/// they are masked in the deployed code before the comparison, as Sourcify
/// masks them. [`compare_recompile`] masks only ranges that
/// [`check_immutable_ranges`] accepted; a range that runs past the end of
/// the code is nonetheless cut at the end.
fn mask_immutables(deployed: &[u8], immutables: &[(usize, usize)]) -> Vec<u8> {
    let mut masked = deployed.to_vec();
    for &(start, len) in immutables {
        let end = start.saturating_add(len).min(masked.len());
        if start < end {
            masked[start..end].fill(0);
        }
    }
    masked
}

/// The opcode of PUSH32, whose 32-byte operand is where solc places an
/// immutable value. See <https://www.evm.codes/#7f>.
const PUSH32: u8 = 0x7f;

/// Check the immutable ranges solc reported for a recompile before any of
/// them is masked, because masking a range makes the comparison skip it.
///
/// solc writes each immutable value as the operand of a PUSH32 (see
/// <https://docs.soliditylang.org/en/latest/contracts.html#constant-and-immutable-state-variables>),
/// so every range `(start, length)` must be exactly that operand: 32 bytes
/// long, inside the recompile's code (not its metadata section) and inside
/// the deployed code, right after a PUSH32 opcode that starts an
/// instruction of the recompile (not a 0x7f inside another PUSH's data),
/// all zero in the recompile, and disjoint from every other range. Returns
/// the first violation found.
///
/// solc leaves an immutable's operand zero in the runtime code it emits and
/// the constructor writes the value at deployment, so the recompile's bytes
/// in a range are never a value to compare: a range that is not zero there
/// is refused, so that no byte the recompile holds is left uncompared.
fn check_immutable_ranges(
    recompiled: &[u8],
    deployed_len: usize,
    immutables: &[(usize, usize)],
) -> Result<(), String> {
    // Which bytes of the recompile start an instruction: every byte but
    // the data of a PUSH1..PUSH32 (0x60..=0x7f, 1 to 32 data bytes).
    let mut starts_instruction = vec![false; recompiled.len()];
    let mut pc = 0usize;
    while pc < recompiled.len() {
        starts_instruction[pc] = true;
        let opcode = recompiled[pc];
        pc += 1;
        if (0x60..=PUSH32).contains(&opcode) {
            pc += usize::from(opcode - 0x5f);
        }
    }

    for &(start, len) in immutables {
        let range = format!("immutable range {start}+{len}");
        if len != 32 {
            return Err(format!("{range} is not 32 bytes long"));
        }
        let past_the_code = start
            .checked_add(len)
            .is_none_or(|end| end > recompiled.len() || end > deployed_len);
        if past_the_code {
            return Err(format!(
                "{range} runs past the code ({} recompiled bytes without metadata, \
                 {deployed_len} deployed bytes)",
                recompiled.len()
            ));
        }
        let operand_of_push32 =
            start > 0 && recompiled[start - 1] == PUSH32 && starts_instruction[start - 1];
        if !operand_of_push32 {
            return Err(format!(
                "{range} is not the operand of a PUSH32 instruction in the recompile"
            ));
        }
        // In bounds: `start + len` is at most `recompiled.len()` by now.
        if recompiled[start..start + len].iter().any(|&byte| byte != 0) {
            return Err(format!("{range} is not zero in the recompile"));
        }
    }

    let mut sorted = immutables.to_vec();
    sorted.sort_unstable();
    for pair in sorted.windows(2) {
        let ((a_start, a_len), (b_start, b_len)) = (pair[0], pair[1]);
        // Both are 32-byte, in-bounds ranges by now, so the sum cannot overflow.
        if b_start < a_start + a_len {
            return Err(format!(
                "immutable ranges {a_start}+{a_len} and {b_start}+{b_len} overlap"
            ));
        }
    }
    Ok(())
}

/// Whether `deployed` is the recompile after masking immutable values.
/// Shared with `record`, which matches a pre-deployed contract the same way.
pub fn deployed_code_matches_recompile(
    recompiled: &[u8],
    recompiled_metadata: &[u8],
    deployed: &[u8],
    immutables: &[(usize, usize)],
) -> bool {
    compare_recompile(recompiled, recompiled_metadata, deployed, immutables).describes_deployed
}

/// Compare a recompile with the code deployed at its address, after
/// masking `immutables` (byte ranges as `(start, length)`, as solc reports
/// them for the recompile) in the deployed code.
///
/// `recompiled` is solc's runtime code without its metadata section, and
/// `recompiled_metadata` is that section, as
/// [`source_fetcher::strip_cbor_metadata_len`] cut it off solc's output:
/// the one INVALID byte newer releases put first, the CBOR map, and the
/// map's length as two big-endian bytes. See
/// <https://docs.soliditylang.org/en/latest/metadata.html#encoding-of-the-metadata-hash-in-the-bytecode>.
/// It is empty when solc appended no metadata.
///
/// The recompile describes the deployed code in exactly two cases:
///
/// 1. **Full match**: the masked deployed code is `recompiled` followed by
///    `recompiled_metadata`, byte for byte. When that section has no hash of
///    the sources, the match is partial all the same: another contract with
///    other names and comments can have equal code.
/// 2. **Partial match**: the masked deployed code is `recompiled` followed
///    by a metadata section other than `recompiled_metadata`, where
///    - the deployed section is the one its last two bytes declare, cut
///      where [`source_fetcher::strip_cbor_metadata_len`] cuts it (with the
///      INVALID byte before it, when there is one);
///    - both sections have the same length and declare the same map
///      length, so the deployed section is no longer than the recompile's
///      own; and
///    - both decode strictly as solc's CBOR map
///      ([`source_fetcher::is_strict_metadata_section`]): one map, nothing
///      after it, filling the declared length exactly; and
///    - both maps have the same shape
///      ([`source_fetcher::metadata_section_shape`]): the same keys, in the
///      same order, with values of the same types and the same lengths; and
///    - every entry whose key is not a hash key
///      ([`source_fetcher::METADATA_HASH_KEYS`]: `ipfs`, `bzzr0`, `bzzr1`)
///      has the same value bytes in both maps, so a different compiler
///      version (`solc`) or flag (`experimental`) is no match.
///
///    The metadata hash covers the source files' names and settings that do
///    not change the code, so two builds of the same code can differ there,
///    but its length and the entries solc writes are fixed by the same
///    settings. Without these rules, the bytes a partial match leaves
///    uncompared could be anything a two-byte length can declare. With
///    them, the only bytes left uncompared are the contents of the deployed
///    map's hash values.
///
/// Anything else is not accepted: an empty recompile, one that is merely a
/// prefix of the deployed code or longer than it, a `recompiled_metadata`
/// that is not what [`source_fetcher::strip_cbor_metadata_len`] would cut
/// off `recompiled` followed by it, and a recompile whose immutable ranges
/// fail [`check_immutable_ranges`]. The ranges are never inside either
/// metadata section, so the sections are compared unmasked. The recompile's
/// own bytes are never masked: [`check_immutable_ranges`] requires them to
/// be zero inside every range. So every byte of the deployed code is
/// compared with the recompile, is inside a checked range, or, in a partial
/// match only, is inside the value of a hash key of the metadata map.
pub(crate) fn compare_recompile(
    recompiled: &[u8],
    recompiled_metadata: &[u8],
    deployed: &[u8],
    immutables: &[(usize, usize)],
) -> RecompileComparison {
    if let Err(reason) = check_immutable_ranges(recompiled, deployed.len(), immutables) {
        return RecompileComparison {
            prefix_match: common_prefix_len(recompiled, deployed),
            describes_deployed: false,
            full: false,
            mismatch: Some(reason),
        };
    }
    let compared = mask_immutables(deployed, immutables);
    let prefix_match = common_prefix_len(recompiled, &compared);
    let verdict = match_recompile(
        recompiled,
        recompiled_metadata,
        deployed,
        &compared,
        prefix_match,
    );
    RecompileComparison {
        prefix_match,
        describes_deployed: verdict.is_ok(),
        full: verdict == Ok(true) && crate::source_fetcher::has_metadata_hash(deployed),
        mismatch: verdict.err(),
    }
}

/// The rule of [`compare_recompile`], once the immutable ranges are checked
/// and masked into `compared`: `Ok(true)` for a full match, `Ok(false)` for
/// a partial one, and the reason otherwise.
fn match_recompile(
    recompiled: &[u8],
    recompiled_metadata: &[u8],
    deployed: &[u8],
    compared: &[u8],
    prefix_match: usize,
) -> Result<bool, String> {
    use crate::source_fetcher::{
        METADATA_HASH_KEYS, MetadataEntryShape, is_metadata_hash_key, metadata_section_entries,
        strip_cbor_metadata_len,
    };

    if recompiled.is_empty() {
        return Err("the recompile has no runtime code".to_string());
    }
    if !recompiled_metadata.is_empty() {
        let whole = [recompiled, recompiled_metadata].concat();
        if strip_cbor_metadata_len(&whole) != recompiled.len() {
            return Err(
                "the recompile's metadata section is not the one its runtime code declares"
                    .to_string(),
            );
        }
    }
    if prefix_match != recompiled.len() {
        return Err(if recompiled.len() > deployed.len() {
            format!(
                "the recompile is longer than the deployed code ({} > {} bytes)",
                recompiled.len(),
                deployed.len()
            )
        } else {
            format!("the recompile differs from the deployed code at byte {prefix_match}")
        });
    }
    if compared[recompiled.len()..] == *recompiled_metadata {
        return Ok(true);
    }

    // The deployed code without its declared metadata section, or all of it
    // when it declares none. Read from the code as deployed: the length
    // bytes are not an immutable, and masking must not move the cut.
    let code_len = strip_cbor_metadata_len(deployed);
    if code_len == deployed.len() {
        return Err(format!(
            "the recompile ends at byte {} of {} deployed bytes, which declare no metadata section",
            recompiled.len(),
            deployed.len()
        ));
    }
    if recompiled.len() != code_len {
        return Err(format!(
            "the recompile ends at byte {}, the deployed code's metadata section starts at byte {code_len}",
            recompiled.len()
        ));
    }
    let deployed_metadata = &deployed[code_len..];
    if deployed_metadata.len() != recompiled_metadata.len()
        || deployed_metadata.last_chunk::<2>() != recompiled_metadata.last_chunk::<2>()
    {
        return Err(format!(
            "the deployed metadata section ({} bytes) and the recompile's ({} bytes) differ in layout",
            deployed_metadata.len(),
            recompiled_metadata.len()
        ));
    }
    let Some(deployed_entries) = metadata_section_entries(deployed_metadata) else {
        return Err("the deployed metadata section does not decode as solc's CBOR map".to_string());
    };
    let Some(recompiled_entries) = metadata_section_entries(recompiled_metadata) else {
        return Err(
            "the recompile's metadata section does not decode as solc's CBOR map".to_string(),
        );
    };
    let deployed_shape: Vec<MetadataEntryShape<'_>> =
        deployed_entries.iter().map(|entry| entry.shape).collect();
    let recompiled_shape: Vec<MetadataEntryShape<'_>> =
        recompiled_entries.iter().map(|entry| entry.shape).collect();
    if deployed_shape != recompiled_shape {
        return Err(format!(
            "the deployed metadata map's entries differ from the recompile's in their keys, \
             order, value types or value lengths: {{{}}} against {{{}}}",
            describe_metadata_shape(&deployed_shape),
            describe_metadata_shape(&recompiled_shape)
        ));
    }
    // The shapes are equal, so the entries pair up key by key.
    for (deployed_entry, recompiled_entry) in deployed_entries.iter().zip(&recompiled_entries) {
        let key = deployed_entry.shape.key;
        if !is_metadata_hash_key(key) && deployed_entry.value != recompiled_entry.value {
            return Err(format!(
                "the deployed metadata map's {key:?} value differs from the recompile's: \
                 {:02x?} against {:02x?}; only the values of {} may differ",
                deployed_entry.value,
                recompiled_entry.value,
                METADATA_HASH_KEYS.join(", ")
            ));
        }
    }
    Ok(false)
}

/// A metadata map's shape for a mismatch reason, such as
/// `"ipfs": bytes(34), "solc": bytes(3)`. Keys are quoted and escaped as
/// Rust debug strings, since they come from the deployed code.
fn describe_metadata_shape(shape: &[source_fetcher::MetadataEntryShape<'_>]) -> String {
    use crate::source_fetcher::MetadataValueType;

    shape
        .iter()
        .map(|entry| match entry.value_type {
            MetadataValueType::Bytes => format!("{:?}: bytes({})", entry.key, entry.value_len),
            MetadataValueType::Text => format!("{:?}: text({})", entry.key, entry.value_len),
            MetadataValueType::Bool => format!("{:?}: bool", entry.key),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Length of the common prefix of two byte strings.
fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
}

/// Write every registered contract's recovered sources under
/// `out_dir/sources/` and rewrite the artifacts' `source_paths` to point
/// there.
///
/// Sourcify reports repo-relative paths like
/// `/contracts/full_match/1/0x…/sources/Token.sol`, which exist nowhere on
/// this machine.  The db-backend resolves a trace's source paths from the
/// container's own `paths` stream, so the files have to exist — and the
/// order of `source_paths` has to be preserved exactly, because the source
/// map's `file_index` indexes into it.
///
/// Files of a local project (`project`) are copied too, but the artifacts keep
/// their own paths, so that an editor opens the project's file.
fn materialise_sources(
    registry: &mut ContractRegistry,
    addresses: &[Address],
    out_dir: &Path,
    project: Option<&Path>,
) -> Result<()> {
    let sources_root = out_dir.join("sources");
    for address in addresses {
        let Some(artifacts) = registry.get_mut(address) else {
            continue;
        };
        let per_contract = sources_root.join(format!("{address:#x}"));
        let mut rewritten: Vec<PathBuf> = Vec::with_capacity(artifacts.source_paths.len());
        for (index, original) in artifacts.source_paths.iter().enumerate() {
            let own_file = project.is_some() && original.is_absolute();
            let name = project
                .and_then(|f| original.strip_prefix(f).ok())
                .unwrap_or(original);
            let target = per_contract.join(sanitise_source_path(name, index));
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("cannot create source dir: {}", parent.display()))?;
            }
            let contents = artifacts
                .source_contents
                .get(index)
                .map(String::as_str)
                .unwrap_or("");
            std::fs::write(&target, contents)
                .with_context(|| format!("cannot write source file: {}", target.display()))?;
            rewritten.push(if own_file { original.clone() } else { target });
        }
        artifacts.source_paths = rewritten;
    }
    Ok(())
}

/// Turn a Sourcify repo-relative path into a safe relative path under the
/// trace directory.
///
/// Leading separators and `..` components are dropped — a remote service
/// names these files, and a path it supplies must not be able to select a
/// write target outside the trace directory.  A path that sanitises to
/// nothing falls back to `source_<index>.sol`, which keeps the `file_index`
/// correspondence intact.
fn sanitise_source_path(original: &Path, index: usize) -> PathBuf {
    let mut safe = PathBuf::new();
    for component in original.components() {
        if let std::path::Component::Normal(part) = component
            && part != ".."
        {
            safe.push(part);
        }
    }
    if safe.as_os_str().is_empty() {
        safe.push(format!("source_{index}.sol"));
    }
    safe
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inspector::StepData;
    use alloy::primitives::U256;

    #[test]
    fn a_create_frame_is_keyed_by_its_initcode_in_the_recorder_and_the_registry() {
        // The recorder rebuilds a CREATE frame's initcode from the creating step's memory;
        // the registry hashes the bytes the inspector captured. They must agree, or the
        // frame's steps find no artifacts and record as `<unknown>`, which is the defect
        // the first whole-block capture (mainnet block 4,370,100) showed.
        let init: Vec<u8> = (0u8..70).collect();
        let mut memory = vec![0u8; 8];
        memory.extend_from_slice(&init);
        let words: Vec<String> = memory
            .chunks(32)
            .map(|c| {
                let mut w = [0u8; 32];
                w[..c.len()].copy_from_slice(c);
                alloy::hex::encode(w)
            })
            .collect();
        let log = |stack: Vec<U256>, memory: Option<Vec<String>>| {
            let mut l: crate::structlog::StructLog = serde_json::from_value(serde_json::json!({
                "pc": 0, "op": "CREATE", "gas": 0, "gasCost": 0, "depth": 1
            }))
            .unwrap();
            l.stack = Some(stack);
            l.memory = memory;
            l
        };
        // Stack bottom-to-top: size, offset, value (value on top).
        let create = log(
            vec![U256::from(init.len()), U256::from(8), U256::ZERO],
            Some(words.clone()),
        );
        let expected = initcode_address(&init);
        assert_eq!(
            crate::recorder::create_frame_address(Some(&create)),
            expected
        );
        // Bytes past memory's end read as zero, as the EVM expands memory for the copy.
        let past = log(
            vec![U256::from(init.len() + 5), U256::from(8), U256::ZERO],
            Some(words),
        );
        let mut padded = init.clone();
        padded.extend_from_slice(&[0u8; 5]);
        assert_eq!(
            crate::recorder::create_frame_address(Some(&past)),
            initcode_address(&padded)
        );
        // CONTROL: without memory there is nothing to hash, and the placeholder stays.
        let blind = log(
            vec![U256::from(init.len()), U256::from(8), U256::ZERO],
            None,
        );
        assert_eq!(
            crate::recorder::create_frame_address(Some(&blind)),
            Address::ZERO
        );
        assert_ne!(expected, Address::ZERO);
    }

    #[test]
    fn derived_recording_id_is_a_uuidv7_of_the_transaction() {
        // The mainnet USDT transfer BlockTracer publishes, block 26,083,328.
        let tx: TxHash = "0xf6998cac9f5d2843729743b866bdc4b09bd119774bbec5e56f69f8819f2b71aa"
            .parse()
            .unwrap();
        let ts = 1_760_000_000u64;
        let id = derived_recording_id(ts, &tx);
        assert_eq!(
            id,
            derived_recording_id(ts, &tx),
            "a function of its inputs"
        );
        let parts: Vec<&str> = id.split('-').collect();
        assert_eq!(
            parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
            vec![8, 4, 4, 4, 12]
        );
        assert!(parts[2].starts_with('7'), "version nibble is 7: {id}");
        assert!(
            matches!(parts[3].as_bytes()[0], b'8' | b'9' | b'a' | b'b'),
            "RFC 9562 variant: {id}"
        );
        // The time field is the block's, in milliseconds.
        let ms = u64::from_str_radix(&format!("{}{}", parts[0], parts[1]), 16).unwrap();
        assert_eq!(ms, ts * 1000);
        // CONTROL: another transaction or another block gives another id.
        let other: TxHash = "0x0000000000000000000000000000000000000000000000000000000000000001"
            .parse()
            .unwrap();
        assert_ne!(derived_recording_id(ts, &other), id);
        assert_ne!(derived_recording_id(ts + 12, &tx), id);
    }

    fn step(pc: usize, op: &str, depth: u64, gas: u64, memory: Option<Vec<u8>>) -> StepData {
        StepData {
            pc,
            opcode: 0x00,
            opcode_name: op.to_string(),
            depth,
            stack: vec![U256::from(1u64), U256::from(2u64)],
            memory_size: memory.as_ref().map(|m| m.len()).unwrap_or(0),
            gas,
            memory,
        }
    }

    #[test]
    fn struct_logs_carry_every_field_the_recorder_reads() {
        let data = ExecutionData {
            steps: vec![
                step(0, "PUSH1", 1, 1000, Some(vec![0xaa; 32])),
                step(2, "MSTORE", 1, 997, Some(vec![0xaa; 32])),
            ],
            ..ExecutionData::default()
        };
        let logs = execution_data_to_struct_logs(&data);
        assert_eq!(logs.len(), 2);

        assert_eq!(logs[0].pc, 0);
        assert_eq!(logs[0].op.as_ref(), "PUSH1");
        assert_eq!(logs[0].depth, 1);
        assert_eq!(logs[0].gas, 1000);
        // Same depth, so the cost is the gas difference to the next step.
        assert_eq!(logs[0].gas_cost, 3);
        assert_eq!(
            logs[0].stack.as_deref(),
            Some(&[U256::from(1u64), U256::from(2u64)][..])
        );
        assert_eq!(
            logs[0].memory.as_deref(),
            Some(
                &["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()][..]
            )
        );
        assert_eq!(logs[0].memory_size, Some(32));
        assert_eq!(logs[0].storage, None);
        assert_eq!(logs[0].return_data, None);
        assert_eq!(logs[0].refund_counter, None);
        assert_eq!(logs[0].error, None);

        // Last step has no successor, so no cost can be derived.
        assert_eq!(logs[1].gas_cost, 0);
    }

    #[test]
    fn gas_cost_is_not_derived_across_a_frame_boundary() {
        // Step 0 is the CALL at depth 1; step 1 is the callee's first
        // opcode at depth 2 with its own, much smaller, gas budget.  The
        // difference between the two is not an opcode cost.
        let data = ExecutionData {
            steps: vec![
                step(10, "CALL", 1, 100_000, None),
                step(0, "PUSH1", 2, 2_300, None),
            ],
            ..ExecutionData::default()
        };
        let logs = execution_data_to_struct_logs(&data);
        assert_eq!(logs[0].gas_cost, 0);
    }

    #[test]
    fn a_partial_memory_word_is_right_padded_with_zeroes() {
        // The EVM's memory is word-addressed; bytes past `size` read as
        // zero, so a 33-byte memory is two words and the second is
        // 0x01 followed by 31 zero bytes.
        let words = encode_memory_words(&[vec![0xff; 32], vec![0x01]].concat());
        assert_eq!(words.len(), 2);
        assert_eq!(
            words[0],
            "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
        );
        assert_eq!(
            words[1],
            "0100000000000000000000000000000000000000000000000000000000000000"
        );
    }

    #[test]
    fn memory_is_absent_rather_than_empty_when_it_was_not_captured() {
        // An absent `memory` and an empty `memory` mean different things:
        // "not captured" versus "the frame's memory is zero bytes long".
        // The conversion must not collapse them.
        let data = ExecutionData {
            steps: vec![
                step(0, "STOP", 1, 10, None),
                step(0, "STOP", 1, 10, Some(vec![])),
            ],
            ..ExecutionData::default()
        };
        let logs = execution_data_to_struct_logs(&data);
        assert_eq!(logs[0].memory, None);
        assert_eq!(logs[1].memory, Some(vec![]));
    }

    #[test]
    fn a_disassembly_listing_has_one_line_per_instruction() {
        // PUSH1 0x80, PUSH1 0x40, MSTORE, STOP — 4 instructions over 7
        // bytes, so an instruction count equal to the byte count would be
        // wrong.
        let bytecode = vec![0x60, 0x80, 0x60, 0x40, 0x52, 0x00];
        let d = disassemble(&bytecode);
        assert_eq!(d.instructions, 4);
        let lines: Vec<&str> = d.listing.lines().collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], "0x0000  PUSH1 0x80");
        assert_eq!(lines[1], "0x0002  PUSH1 0x40");
        assert_eq!(lines[2], "0x0004  MSTORE");
        assert_eq!(lines[3], "0x0005  STOP");
    }

    #[test]
    fn every_pc_resolves_to_its_own_instruction_line() {
        // This is the property the whole fallback exists for: the recorder
        // emits a step only where the source map RESOLVES a PC, so each
        // instruction's PC must land on its own listing line.
        let bytecode = vec![0x60, 0x80, 0x60, 0x40, 0x52, 0x00];
        let d = disassemble(&bytecode);
        let source_map = SourceMap::parse(&d.source_map_raw);
        let pc_to_idx = build_pc_to_instruction_index(&bytecode);
        let listing = d.listing.clone();
        let contents = [listing.as_str()];

        let resolved: Vec<u32> = [0usize, 2, 4, 5]
            .iter()
            .map(|&pc| {
                source_map
                    .resolve_pc(pc, &pc_to_idx, &contents)
                    .unwrap_or_else(|| panic!("pc {pc} must resolve"))
                    .line
            })
            .collect();
        assert_eq!(
            resolved,
            vec![1, 2, 3, 4],
            "the four instruction PCs must map to the four listing lines in order"
        );
    }

    #[test]
    fn an_unknown_opcode_byte_still_occupies_a_line() {
        // Bytes appended after a terminating instruction are routinely not
        // valid code, and the replay can step onto them.  Skipping one
        // would shift every line after it, so the mapping has to keep the
        // slot.
        let bytecode = vec![0x00, 0x0c, 0x5b];
        let d = disassemble(&bytecode);
        assert_eq!(d.instructions, 3);
        let lines: Vec<&str> = d.listing.lines().collect();
        assert_eq!(lines[1], "0x0001  UNKNOWN_0x0C");
        assert_eq!(lines[2], "0x0002  JUMPDEST");
    }

    #[test]
    fn a_truncated_push_immediate_does_not_panic_or_lose_the_instruction() {
        // PUSH32 with no immediate bytes at all — the tail of a contract
        // whose code was cut, which `eth_getCode` can legitimately return.
        let bytecode = vec![0x7f];
        let d = disassemble(&bytecode);
        assert_eq!(d.instructions, 1);
        assert_eq!(d.listing.lines().next().unwrap(), "0x0000  PUSH32 0x");
    }

    #[test]
    fn an_eip7702_designator_names_its_delegate_and_nothing_else_does() {
        let mut code = vec![0xef, 0x01, 0x00];
        code.extend_from_slice(&[0x80u8; 20]);
        assert_eq!(delegation_target(&code), Some(Address::from([0x80u8; 20])));
        // Controls: one byte longer, a different prefix, and ordinary code are not designators.
        let mut longer = code.clone();
        longer.push(0x00);
        assert_eq!(delegation_target(&longer), None);
        let mut other = code.clone();
        other[2] = 0x01;
        assert_eq!(delegation_target(&other), None);
        assert_eq!(delegation_target(&[0x60, 0x80, 0x60, 0x40]), None);
    }

    #[test]
    fn disassembly_artifacts_carry_the_deployed_bytecode_and_one_source() {
        let bytecode = vec![0x60, 0x01, 0x00];
        let address = Address::from([0x11u8; 20]);
        let (artifacts, instructions) = disassembly_artifacts(address, &bytecode);
        assert_eq!(instructions, 2);
        assert_eq!(artifacts.runtime_bytecode, bytecode);
        assert_eq!(artifacts.source_paths.len(), 1);
        assert_eq!(artifacts.source_contents.len(), 1);
        assert_eq!(
            artifacts.source_paths[0],
            PathBuf::from("0x1111111111111111111111111111111111111111.evmasm")
        );
        // No storage layout or AST can be recovered from bytecode, and
        // claiming either would be a fabrication.
        assert!(artifacts.storage_layout.is_none());
        assert!(artifacts.solidity_ast.is_none());
    }

    #[test]
    fn a_sourcify_absolute_path_is_confined_to_the_trace_directory() {
        let safe = sanitise_source_path(
            Path::new("/contracts/full_match/1/0xabc/sources/Token.sol"),
            0,
        );
        assert_eq!(
            safe,
            PathBuf::from("contracts/full_match/1/0xabc/sources/Token.sol")
        );
        assert!(safe.is_relative());
    }

    #[test]
    fn a_dot_dot_escape_in_a_remote_path_is_dropped() {
        let safe = sanitise_source_path(Path::new("/../../etc/passwd"), 3);
        assert_eq!(safe, PathBuf::from("etc/passwd"));
    }

    #[test]
    fn an_empty_remote_path_falls_back_to_its_file_index() {
        // The fallback must keep one entry per index: the source map's
        // file_index indexes into source_paths positionally.
        let safe = sanitise_source_path(Path::new("/"), 2);
        assert_eq!(safe, PathBuf::from("source_2.sol"));
    }

    #[test]
    fn a_no_cbor_metadata_recompile_is_a_prefix_of_the_deployed_code() {
        // solc is invoked with --no-cbor-metadata, so a correct recompile
        // is shorter than the deployed code by the metadata solc appends.
        let recompiled = vec![0x60, 0x80, 0x60, 0x40];
        let deployed = vec![0x60, 0x80, 0x60, 0x40, 0xa2, 0x64];
        assert_eq!(common_prefix_len(&recompiled, &deployed), 4);
        assert_eq!(
            common_prefix_len(&recompiled, &deployed),
            recompiled.len().min(deployed.len())
        );
    }

    #[test]
    fn a_different_contract_is_not_a_prefix() {
        let recompiled = vec![0x60, 0x80, 0x60, 0x40];
        let deployed = vec![0x60, 0x80, 0x52, 0x34];
        assert_eq!(common_prefix_len(&recompiled, &deployed), 2);
        assert_ne!(
            common_prefix_len(&recompiled, &deployed),
            recompiled.len().min(deployed.len())
        );
    }

    #[test]
    fn solc_path_overrides_the_version_search() {
        // Covers the precedence rule, not the filesystem: an explicit
        // SOLC_PATH is honoured verbatim and reported as NOT
        // version-matched, so the caller can say the recompile ran under a
        // binary it did not choose.
        //
        // Single test for the env var: `std::env::set_var` is process-wide
        // and Rust runs tests in threads, so two tests mutating SOLC_PATH
        // would race.
        let previous = std::env::var_os("SOLC_PATH");
        unsafe { std::env::set_var("SOLC_PATH", "/opt/custom/solc") };
        let (cmd, matched) = resolve_solc_for_version("0.8.28+commit.7893614a");
        assert_eq!(cmd, "/opt/custom/solc");
        assert!(!matched);

        unsafe { std::env::remove_var("SOLC_PATH") };
        let (fallback, fallback_matched) = resolve_solc_for_version("0.4.18+commit.9cf6e910");
        // No `solc-0.4.18` is expected on a test machine; the point is that
        // the fallback is reported as a fallback rather than as a match.
        if !fallback_matched {
            assert_eq!(fallback, "solc");
        }

        match previous {
            Some(value) => unsafe { std::env::set_var("SOLC_PATH", value) },
            None => unsafe { std::env::remove_var("SOLC_PATH") },
        }
    }

    /// Which recompiles are taken as describing the deployed code.
    ///
    /// A recompile is accepted only when it equals the deployed code apart
    /// from the metadata section the code declares (and the immutable values
    /// set at deployment). The fixtures below spell out the deployed code
    /// byte by byte, so each test states exactly where the recompile ends
    /// relative to that section.
    ///
    /// The two `resolve_source_for_address` tests run the real resolution
    /// path against a real anvil node over real HTTP. The one thing they
    /// supply is the recompile itself, placed in the per-process compile
    /// cache that the path consults first: producing it for real needs a
    /// Sourcify lookup over the network and a matching solc binary, and the
    /// behaviour under test begins only after the recompile exists.
    mod recompile_match {
        use super::*;
        use alloy::providers::ext::AnvilApi;

        /// Runtime code of a small contract, ending in a STOP.
        const CODE: [u8; 12] = [
            0x60, 0x80, 0x60, 0x40, 0x52, 0x34, 0x80, 0x15, 0x60, 0x0f, 0x57, 0x00,
        ];

        /// A metadata section as solc 0.8 appends it: a CBOR map
        /// `{"ipfs": <34 bytes>, "solc": <3 bytes>}`, then the map's length as
        /// two big-endian bytes. See
        /// https://docs.soliditylang.org/en/latest/metadata.html#encoding-of-the-metadata-hash-in-the-bytecode
        fn metadata_section() -> Vec<u8> {
            let mut section = vec![0xa2, 0x64, b'i', b'p', b'f', b's', 0x58, 0x22];
            section.extend_from_slice(&[0x12; 34]);
            section.extend_from_slice(&[0x64, b's', b'o', b'l', b'c', 0x43, 0x00, 0x08, 0x1c]);
            let map_len = section.len() as u16;
            section.extend_from_slice(&map_len.to_be_bytes());
            section
        }

        /// `code`, then the INVALID byte solc 0.8 puts before the metadata,
        /// then the metadata section: the layout of deployed code.
        fn with_metadata(code: &[u8]) -> Vec<u8> {
            let mut deployed = code.to_vec();
            deployed.push(0xfe);
            deployed.extend_from_slice(&metadata_section());
            deployed
        }

        /// The length of the trailing metadata section `code` declares (the
        /// CBOR map plus its two length bytes), computed here independently
        /// of the code under test: the last two bytes give the map's length,
        /// the map must fit, and it must start with a CBOR map header.
        fn declared_section_len(code: &[u8]) -> Option<usize> {
            let [.., hi, lo] = code else {
                return None;
            };
            let map_len = u16::from_be_bytes([*hi, *lo]) as usize;
            let total = map_len + 2;
            (map_len > 0
                && total <= code.len()
                && (0xa0..=0xbf).contains(&code[code.len() - total]))
            .then_some(total)
        }

        /// What the recompile path cuts off solc's output of `code` as its
        /// metadata: the declared section, with the INVALID byte before it
        /// when there is one, or nothing when `code` declares no section.
        /// Found with [`declared_section_len`], independently of the code
        /// under test.
        fn metadata_tail(code: &[u8]) -> &[u8] {
            let Some(section) = declared_section_len(code) else {
                return &[];
            };
            let start = code.len() - section;
            if start > 0 && code[start - 1] == 0xfe {
                &code[start - 1..]
            } else {
                &code[start..]
            }
        }

        /// A CBOR map laid out as [`metadata_section`]'s, with an `ipfs`
        /// value of `hash_len` bytes, each `hash`. `hash_len` must take the
        /// one-byte length form (24 to 255), as 34 does.
        fn solc_map(hash: u8, hash_len: usize) -> Vec<u8> {
            assert!((24..=255).contains(&hash_len));
            let mut map = vec![0xa2, 0x64, b'i', b'p', b'f', b's', 0x58, hash_len as u8];
            map.extend_from_slice(&vec![hash; hash_len]);
            map.extend_from_slice(&[0x64, b's', b'o', b'l', b'c', 0x43, 0x00, 0x08, 0x1c]);
            map
        }

        /// `map` followed by its length as two big-endian bytes.
        fn section_of(map: &[u8]) -> Vec<u8> {
            let mut section = map.to_vec();
            section.extend_from_slice(&(map.len() as u16).to_be_bytes());
            section
        }

        /// The INVALID separator, then `section`.
        fn separated(section: &[u8]) -> Vec<u8> {
            let mut tail = vec![0xfe];
            tail.extend_from_slice(section);
            tail
        }

        /// `code` followed by `tail` (a metadata section, with or without
        /// its separator).
        fn followed_by(code: &[u8], tail: &[u8]) -> Vec<u8> {
            let mut out = code.to_vec();
            out.extend_from_slice(tail);
            out
        }

        /// The same layout as [`metadata_section`], with a different hash:
        /// the section of the same source compiled into different metadata.
        fn other_metadata_section() -> Vec<u8> {
            let other = section_of(&solc_map(0x34, 34));
            assert_eq!(section_of(&solc_map(0x12, 34)), metadata_section());
            assert_eq!(other.len(), metadata_section().len());
            assert_ne!(other, metadata_section());
            other
        }

        #[test]
        fn a_recompile_that_stops_short_of_the_metadata_section_is_not_accepted() {
            let deployed = with_metadata(&CODE);
            let section = declared_section_len(&deployed).expect("the fixture declares a section");
            assert_eq!(section, metadata_section().len());
            // Where the contract's code ends: before the INVALID byte and the section.
            let code_end = deployed.len() - section - 1;
            assert_eq!(code_end, CODE.len());
            // Three bytes short (the last opcodes dropped), one byte short, and
            // one byte into the metadata section.
            for cut in [code_end - 3, code_end - 1, code_end + 2] {
                let recompiled = &deployed[..cut];
                // Each recompile agrees with every deployed byte it has, so only
                // where it ends can tell it apart from a correct one.
                assert!(!recompiled.is_empty());
                assert!(deployed.starts_with(recompiled));
                let rest = deployed.len() - cut;
                assert!(
                    rest != section && rest != section + 1,
                    "cut {cut} leaves exactly the metadata section"
                );
                let comparison =
                    compare_recompile(recompiled, metadata_tail(&deployed), &deployed, &[]);
                assert_eq!(comparison.prefix_match, cut);
                assert!(
                    !comparison.describes_deployed,
                    "a recompile of {cut} of {} deployed bytes was accepted",
                    deployed.len()
                );
            }
        }

        #[test]
        fn a_strict_prefix_of_code_without_a_metadata_section_is_not_accepted() {
            let deployed = CODE.to_vec();
            // The last two bytes (0x5700) declare more than the code holds.
            assert_eq!(declared_section_len(&deployed), None);
            for cut in [1, 8, CODE.len() - 1] {
                let recompiled = &deployed[..cut];
                assert!(deployed.starts_with(recompiled));
                assert!(recompiled.len() < deployed.len());
                let comparison = compare_recompile(recompiled, &[], &deployed, &[]);
                assert_eq!(comparison.prefix_match, cut);
                assert!(
                    !comparison.describes_deployed,
                    "the first {cut} of {} bytes were accepted",
                    deployed.len()
                );
            }
        }

        #[test]
        fn an_empty_recompile_is_not_accepted() {
            // With a metadata section, without one, and code that is nothing
            // BUT a metadata section, where an empty recompile is exactly what
            // remains once the section is set aside.
            let only_section = metadata_section();
            assert_eq!(
                declared_section_len(&only_section),
                Some(only_section.len())
            );
            for deployed in [with_metadata(&CODE), CODE.to_vec(), only_section] {
                assert!(!deployed.is_empty());
                let comparison = compare_recompile(&[], metadata_tail(&deployed), &deployed, &[]);
                assert_eq!(comparison.prefix_match, 0);
                assert!(
                    !comparison.describes_deployed,
                    "an empty recompile was accepted for {} deployed bytes",
                    deployed.len()
                );
            }
        }

        #[test]
        fn a_recompile_longer_than_the_deployed_code_is_not_accepted() {
            for deployed in [CODE.to_vec(), with_metadata(&CODE)] {
                let mut recompiled = deployed.clone();
                recompiled.push(0x5b);
                // The deployed code is a prefix of the recompile, so only the
                // recompile's extra byte tells them apart.
                assert!(recompiled.starts_with(&deployed));
                assert_eq!(recompiled.len(), deployed.len() + 1);
                let comparison = compare_recompile(&recompiled, &[], &deployed, &[]);
                assert_eq!(comparison.prefix_match, deployed.len());
                assert!(
                    !comparison.describes_deployed,
                    "a {}-byte recompile was accepted for {} deployed bytes",
                    recompiled.len(),
                    deployed.len()
                );
            }
        }

        #[test]
        fn a_recompile_ending_where_the_declared_metadata_section_starts_is_accepted() {
            // solc 0.8: the INVALID byte, then the section.
            let deployed = with_metadata(&CODE);
            let section = declared_section_len(&deployed).expect("the fixture declares a section");
            assert_eq!(deployed.len(), CODE.len() + 1 + section);
            assert_eq!(deployed[CODE.len()], 0xfe);
            let comparison = compare_recompile(&CODE, metadata_tail(&deployed), &deployed, &[]);
            assert_eq!(comparison.prefix_match, CODE.len());
            assert!(comparison.describes_deployed);

            // Older releases: the section directly after the code.
            let mut older = CODE.to_vec();
            older.extend_from_slice(&metadata_section());
            assert_eq!(declared_section_len(&older), Some(older.len() - CODE.len()));
            let comparison = compare_recompile(&CODE, metadata_tail(&older), &older, &[]);
            assert_eq!(comparison.prefix_match, CODE.len());
            assert!(comparison.describes_deployed);
        }

        #[test]
        fn an_identical_recompile_is_accepted() {
            for deployed in [CODE.to_vec(), with_metadata(&CODE)] {
                let comparison = compare_recompile(&deployed, &[], &deployed, &[]);
                assert_eq!(comparison.prefix_match, deployed.len());
                assert!(comparison.describes_deployed);
            }
        }

        #[test]
        fn immutable_values_are_masked_before_the_comparison() {
            // PUSH32 <immutable> PUSH1 0 MSTORE STOP: zero in the recompile,
            // set at deployment.
            let mut recompiled = vec![0x7f];
            recompiled.extend_from_slice(&[0u8; 32]);
            recompiled.extend_from_slice(&[0x60, 0x00, 0x52, 0x00]);
            let mut deployed_code = recompiled.clone();
            deployed_code[1..33].fill(0xab);
            let deployed = with_metadata(&deployed_code);
            let immutables = [(1usize, 32usize)];

            let masked = compare_recompile(
                &recompiled,
                metadata_tail(&deployed),
                &deployed,
                &immutables,
            );
            assert_eq!(masked.prefix_match, recompiled.len());
            assert!(masked.describes_deployed);

            // Without the mask the same recompile differs at the first
            // immutable byte, so the acceptance above is the mask's doing.
            let unmasked = compare_recompile(&recompiled, metadata_tail(&deployed), &deployed, &[]);
            assert_eq!(unmasked.prefix_match, 1);
            assert!(!unmasked.describes_deployed);
        }

        #[test]
        fn a_recompile_cut_right_after_the_separator_is_not_accepted() {
            let deployed = with_metadata(&CODE);
            let recompiled = &deployed[..CODE.len() + 1];
            assert_eq!(recompiled.last(), Some(&0xfe));
            let rest = &deployed[CODE.len() + 1..];
            assert_eq!(rest, metadata_section().as_slice());
            // Without a metadata section of its own, and with the deployed
            // section as its own: then recompile and metadata together are
            // the deployed code byte for byte, and only where the recompile
            // was cut tells it apart from a correct one.
            for metadata in [&[][..], rest] {
                assert!(metadata.is_empty() || followed_by(recompiled, metadata) == deployed);
                let comparison = compare_recompile(recompiled, metadata, &deployed, &[]);
                assert_eq!(comparison.prefix_match, recompiled.len());
                assert!(
                    !comparison.describes_deployed,
                    "a recompile ending in the separator, with {} metadata bytes, was accepted",
                    metadata.len()
                );
            }
        }

        #[test]
        fn a_declared_metadata_length_of_zero_is_not_accepted() {
            let deployed = followed_by(&CODE, &[0xfe, 0x00, 0x00]);
            assert_eq!(declared_section_len(&deployed), None);
            assert!(deployed.starts_with(&CODE));
            for metadata in [&[][..], &[0xfe, 0x00, 0x00][..]] {
                assert!(metadata.is_empty() || followed_by(&CODE, metadata) == deployed);
                let comparison = compare_recompile(&CODE, metadata, &deployed, &[]);
                assert_eq!(comparison.prefix_match, CODE.len());
                assert!(
                    !comparison.describes_deployed,
                    "a zero-length metadata section was set aside (recompile metadata {metadata:?})"
                );
            }
        }

        #[test]
        fn a_padded_metadata_section_is_not_accepted() {
            // The deployed section declares 55 bytes: a well-formed 51-byte
            // map, then four bytes that belong to no CBOR item.
            let mut padded_map = solc_map(0x12, 34);
            assert_eq!(padded_map.len(), 51);
            padded_map.extend_from_slice(&[0x00; 4]);
            let deployed_tail = separated(&section_of(&padded_map));
            let deployed = followed_by(&CODE, &deployed_tail);
            assert_eq!(
                declared_section_len(&deployed),
                Some(padded_map.len() + 2),
                "the padding is inside the declared section"
            );
            // The recompile's own section is a well-formed map of the same
            // 55 bytes, so the two sections agree in length and layout.
            let own_tail = separated(&section_of(&solc_map(0x34, 38)));
            assert_eq!(own_tail.len(), deployed_tail.len());
            assert_eq!(
                own_tail[own_tail.len() - 2..],
                deployed_tail[deployed_tail.len() - 2..]
            );

            let comparison = compare_recompile(&CODE, &own_tail, &deployed, &[]);
            assert_eq!(comparison.prefix_match, CODE.len());
            assert!(
                !comparison.describes_deployed,
                "a metadata section with bytes after its CBOR map was set aside"
            );
        }

        #[test]
        fn a_metadata_section_that_is_not_cbor_is_not_accepted() {
            let own_tail = separated(&metadata_section());
            let well_formed = solc_map(0x12, 34);
            // A map header, then bytes that are no CBOR item at all.
            let mut garbage = vec![0xa2];
            garbage.extend_from_slice(&[0xff; 50]);
            // A map header announcing three entries where there are two.
            let mut short = well_formed.clone();
            short[0] = 0xa3;
            for map in [garbage, short] {
                assert_eq!(map.len(), well_formed.len());
                let deployed_tail = separated(&section_of(&map));
                assert_eq!(deployed_tail.len(), own_tail.len());
                let deployed = followed_by(&CODE, &deployed_tail);
                assert_eq!(declared_section_len(&deployed), Some(map.len() + 2));

                let comparison = compare_recompile(&CODE, &own_tail, &deployed, &[]);
                assert_eq!(comparison.prefix_match, CODE.len());
                assert!(
                    !comparison.describes_deployed,
                    "a metadata section that does not decode was set aside: {map:02x?}"
                );
            }
        }

        #[test]
        fn a_metadata_section_of_another_length_than_the_recompiles_is_not_accepted() {
            let short_tail = separated(&metadata_section());
            let long_tail = separated(&section_of(&solc_map(0x34, 40)));
            assert_ne!(short_tail.len(), long_tail.len());
            // (deployed tail, the recompile's own): a longer deployed section,
            // a shorter one, and a recompile that carries none at all.
            for (deployed_tail, own_tail) in [
                (&long_tail, &short_tail[..]),
                (&short_tail, &long_tail[..]),
                (&short_tail, &[][..]),
            ] {
                let deployed = followed_by(&CODE, deployed_tail);
                assert_eq!(metadata_tail(&deployed), deployed_tail.as_slice());
                let comparison = compare_recompile(&CODE, own_tail, &deployed, &[]);
                assert_eq!(comparison.prefix_match, CODE.len());
                assert!(
                    !comparison.describes_deployed,
                    "a {}-byte deployed metadata section was set aside against the \
                     recompile's own {}-byte one",
                    deployed_tail.len(),
                    own_tail.len()
                );
            }
        }

        #[test]
        fn a_recompile_equal_including_its_metadata_section_is_accepted() {
            // solc 0.8, with the separator, and older releases without it.
            for own_tail in [separated(&metadata_section()), metadata_section()] {
                let deployed = followed_by(&CODE, &own_tail);
                assert_eq!(metadata_tail(&deployed), own_tail.as_slice());
                let comparison = compare_recompile(&CODE, &own_tail, &deployed, &[]);
                assert_eq!(comparison.prefix_match, CODE.len());
                assert!(comparison.describes_deployed);
                assert!(
                    comparison.full,
                    "an exact recompile was taken as a partial match"
                );
                assert_eq!(comparison.mismatch, None);
            }
        }

        #[test]
        fn a_recompile_differing_only_in_an_equal_length_metadata_section_is_accepted() {
            let deployed = with_metadata(&CODE);
            let own_tail = separated(&other_metadata_section());
            assert_eq!(own_tail.len(), metadata_tail(&deployed).len());
            assert_ne!(own_tail.as_slice(), metadata_tail(&deployed));
            let comparison = compare_recompile(&CODE, &own_tail, &deployed, &[]);
            assert_eq!(comparison.prefix_match, CODE.len());
            assert!(comparison.describes_deployed);
            assert!(
                !comparison.full,
                "a recompile with other metadata was taken as a full match"
            );
            assert_eq!(comparison.mismatch, None);
        }

        /// Deployed code that is [`CODE`], the INVALID byte, and a section
        /// holding `deployed_map`, with the recompile's own metadata (the
        /// INVALID byte and [`metadata_section`]): `(deployed, own_tail)`.
        ///
        /// The guards establish that the deployed section passes every
        /// partial-match rule but the comparison of the two maps' shapes: it
        /// is not the recompile's own, it has the same length and declares
        /// the same map length, and both sections decode strictly. Under
        /// those rules alone such a recompile is a partial match.
        fn deployed_with_map(deployed_map: &[u8], what: &str) -> (Vec<u8>, Vec<u8>) {
            let own_tail = separated(&metadata_section());
            let deployed_tail = separated(&section_of(deployed_map));
            assert_eq!(
                deployed_map.len(),
                solc_map(0x12, 34).len(),
                "{what}: the fixture's map is not as long as the recompile's"
            );
            assert_eq!(deployed_tail.len(), own_tail.len());
            assert_eq!(
                deployed_tail[deployed_tail.len() - 2..],
                own_tail[own_tail.len() - 2..]
            );
            assert_ne!(deployed_tail, own_tail);
            assert!(
                crate::source_fetcher::is_strict_metadata_section(&deployed_tail),
                "{what}: the fixture's section does not decode strictly"
            );
            assert!(crate::source_fetcher::is_strict_metadata_section(&own_tail));
            let deployed = followed_by(&CODE, &deployed_tail);
            assert_eq!(metadata_tail(&deployed), deployed_tail.as_slice());
            (deployed, own_tail)
        }

        /// Asserts that a recompile is refused against [`deployed_with_map`]
        /// of `deployed_map`, and refused for the shape of the deployed map.
        fn assert_shape_refused(deployed_map: &[u8], what: &str) {
            let (deployed, own_tail) = deployed_with_map(deployed_map, what);
            let comparison = compare_recompile(&CODE, &own_tail, &deployed, &[]);
            assert_eq!(comparison.prefix_match, CODE.len());
            assert!(
                !comparison.describes_deployed,
                "{what}: a deployed metadata map of another shape was accepted as a partial match"
            );
            assert!(
                comparison
                    .mismatch
                    .as_deref()
                    .is_some_and(|reason| reason.contains("metadata map's entries differ")),
                "{what}: refused for another reason: {:?}",
                comparison.mismatch
            );
        }

        #[test]
        fn a_metadata_map_with_a_renamed_key_is_not_accepted() {
            // {"ipfx": <34 bytes>, "solc": <3 bytes>}: one key byte differs.
            let mut map = solc_map(0x12, 34);
            assert_eq!(&map[1..6], &[0x64, b'i', b'p', b'f', b's']);
            map[5] = b'x';
            assert_shape_refused(&map, "a renamed key");
        }

        #[test]
        fn a_metadata_map_with_a_value_of_another_type_is_not_accepted() {
            // {"ipfs": <34 bytes>, "solc": <3-byte text>}: the head of the
            // `solc` value says text (major type 3) instead of bytes (major
            // type 2), over the same three bytes, which are valid UTF-8.
            let mut map = solc_map(0x12, 34);
            let head = map.len() - 4;
            assert_eq!(&map[head..], &[0x43, 0x00, 0x08, 0x1c]);
            map[head] = 0x63;
            assert_shape_refused(&map, "a value of another type");
        }

        #[test]
        fn a_metadata_map_with_its_keys_swapped_is_not_accepted() {
            // {"solc": <3 bytes>, "ipfs": <34 bytes>}: the same two entries,
            // in the other order.
            let own = solc_map(0x12, 34);
            // The map header, the `ipfs` entry (5 + 2 + 34 bytes) and the
            // `solc` entry (5 + 4 bytes).
            let (ipfs, solc) = own[1..].split_at(41);
            assert_eq!(&ipfs[..5], &[0x64, b'i', b'p', b'f', b's']);
            assert_eq!(&solc[..5], &[0x64, b's', b'o', b'l', b'c']);
            assert_eq!(solc.len(), 9);
            let swapped = [&own[..1], solc, ipfs].concat();
            assert_shape_refused(&swapped, "swapped keys");
        }

        #[test]
        fn a_metadata_map_with_values_of_other_lengths_is_not_accepted() {
            // {"ipfs": <33 bytes>, "solc": <4 bytes>}: one byte moved from
            // the first value to the second, so the map's length is kept.
            let mut map = vec![0xa2, 0x64, b'i', b'p', b'f', b's', 0x58, 0x21];
            map.extend_from_slice(&[0x12; 33]);
            map.extend_from_slice(&[0x64, b's', b'o', b'l', b'c', 0x44, 0x00, 0x08, 0x1c, 0x00]);
            assert_shape_refused(&map, "values of other lengths");
        }

        /// `map` (laid out as [`solc_map`]'s) with its `solc` value replaced
        /// by the three bytes of `version`.
        fn with_version(map: &[u8], version: [u8; 3]) -> Vec<u8> {
            let mut map = map.to_vec();
            let head = map.len() - 4;
            assert_eq!(
                &map[head - 5..head + 1],
                &[0x64, b's', b'o', b'l', b'c', 0x43],
                "the map does not end in a 3-byte `solc` value"
            );
            map[head + 1..].copy_from_slice(&version);
            map
        }

        /// A CBOR map `{key: <32 bytes, each hash>, "solc": <3 bytes>}`, as
        /// solc writes it with a Swarm hash (`bzzr0`, `bzzr1`). `key` must
        /// be shorter than 24 bytes.
        fn swarm_map(key: &str, hash: u8) -> Vec<u8> {
            assert!(key.len() < 24);
            let mut map = vec![0xa2, 0x60 + key.len() as u8];
            map.extend_from_slice(key.as_bytes());
            map.extend_from_slice(&[0x58, 0x20]);
            map.extend_from_slice(&[hash; 32]);
            map.extend_from_slice(&[0x64, b's', b'o', b'l', b'c', 0x43, 0x00, 0x08, 0x1c]);
            map
        }

        /// A CBOR map `{"ipfs": <34 bytes, each hash>, "experimental":
        /// experimental, "solc": <3 bytes>}`, as solc writes it for code
        /// that uses an experimental feature.
        fn flagged_map(hash: u8, experimental: bool) -> Vec<u8> {
            let mut map = vec![0xa3, 0x64, b'i', b'p', b'f', b's', 0x58, 0x22];
            map.extend_from_slice(&[hash; 34]);
            map.push(0x6c);
            map.extend_from_slice(b"experimental");
            map.push(if experimental { 0xf5 } else { 0xf4 });
            map.extend_from_slice(&[0x64, b's', b'o', b'l', b'c', 0x43, 0x00, 0x08, 0x1c]);
            map
        }

        /// Deployed code that is [`CODE`], the INVALID byte and a section
        /// holding `deployed_map`, with the recompile's own metadata (the
        /// INVALID byte and a section holding `own_map`): `(deployed,
        /// own_tail)`.
        ///
        /// The guards establish that the two maps pass every partial-match
        /// rule but the comparison of their values: the sections differ,
        /// have the same length and declare the same map length, both
        /// decode strictly, and both maps have the same shape. Comparing
        /// keys, order, value types and value lengths alone, such a
        /// recompile is a partial match.
        fn same_shape_maps(deployed_map: &[u8], own_map: &[u8], what: &str) -> (Vec<u8>, Vec<u8>) {
            use crate::source_fetcher::{is_strict_metadata_section, metadata_section_shape};

            let own_tail = separated(&section_of(own_map));
            let deployed_tail = separated(&section_of(deployed_map));
            assert_eq!(
                deployed_tail.len(),
                own_tail.len(),
                "{what}: the fixture's sections differ in length"
            );
            assert_eq!(
                deployed_tail[deployed_tail.len() - 2..],
                own_tail[own_tail.len() - 2..]
            );
            assert_ne!(
                deployed_tail, own_tail,
                "{what}: the fixture's maps are equal"
            );
            assert!(
                is_strict_metadata_section(&deployed_tail),
                "{what}: the fixture's deployed section does not decode strictly"
            );
            assert!(
                is_strict_metadata_section(&own_tail),
                "{what}: the fixture's own section does not decode strictly"
            );
            assert_eq!(
                metadata_section_shape(&deployed_tail),
                metadata_section_shape(&own_tail),
                "{what}: the fixture's maps differ in shape"
            );
            let deployed = followed_by(&CODE, &deployed_tail);
            assert_eq!(metadata_tail(&deployed), deployed_tail.as_slice());
            (deployed, own_tail)
        }

        /// Asserts that a recompile with `own_map` is refused against
        /// [`same_shape_maps`] of `deployed_map`, and refused for the value
        /// of `key`.
        fn assert_value_refused(deployed_map: &[u8], own_map: &[u8], key: &str, what: &str) {
            let (deployed, own_tail) = same_shape_maps(deployed_map, own_map, what);
            let comparison = compare_recompile(&CODE, &own_tail, &deployed, &[]);
            assert_eq!(comparison.prefix_match, CODE.len());
            assert!(
                !comparison.describes_deployed,
                "{what}: a deployed metadata map whose {key:?} value differs was accepted as \
                 a partial match"
            );
            assert!(
                comparison
                    .mismatch
                    .as_deref()
                    .is_some_and(|reason| reason.contains(&format!("{key:?} value differs"))),
                "{what}: refused for another reason: {:?}",
                comparison.mismatch
            );
        }

        /// Asserts that a recompile with `own_map` is a partial match
        /// against [`same_shape_maps`] of `deployed_map`.
        fn assert_partial_match(deployed_map: &[u8], own_map: &[u8], what: &str) {
            let (deployed, own_tail) = same_shape_maps(deployed_map, own_map, what);
            let comparison = compare_recompile(&CODE, &own_tail, &deployed, &[]);
            assert_eq!(comparison.prefix_match, CODE.len());
            assert!(
                comparison.describes_deployed,
                "{what}: a deployed metadata map differing only in its hash was refused: {:?}",
                comparison.mismatch
            );
            assert!(
                !comparison.full,
                "{what}: a recompile with another hash was taken as a full match"
            );
            assert_eq!(comparison.mismatch, None);
        }

        #[test]
        fn a_metadata_map_with_another_compiler_version_is_not_accepted() {
            // The recompile's {"ipfs": <34 bytes>, "solc": 0.8.28}, against
            // a deployed map built by 0.8.30: with the same hash, and with
            // another hash as well.
            let own = solc_map(0x12, 34);
            assert_eq!(&own[own.len() - 3..], &[0x00, 0x08, 0x1c]);
            for (deployed, what) in [
                (
                    with_version(&solc_map(0x12, 34), [0x00, 0x08, 0x1e]),
                    "another compiler version, the same hash",
                ),
                (
                    with_version(&solc_map(0x56, 34), [0x00, 0x08, 0x1e]),
                    "another compiler version and another hash",
                ),
            ] {
                assert_value_refused(&deployed, &own, "solc", what);
            }
        }

        #[test]
        fn a_metadata_map_differing_only_in_a_boolean_is_not_accepted() {
            // {"ipfs": <34 bytes>, "experimental": true|false, "solc": ...}:
            // the same hash and version, the flag flipped, both ways.
            for (deployed, own, what) in [
                (true, false, "experimental: true against false"),
                (false, true, "experimental: false against true"),
            ] {
                assert_value_refused(
                    &flagged_map(0x12, deployed),
                    &flagged_map(0x12, own),
                    "experimental",
                    what,
                );
            }
        }

        #[test]
        fn a_metadata_map_differing_in_a_key_that_is_not_a_hash_key_is_not_accepted() {
            // {"ipfx": <34 bytes>, "solc": ...} in both maps, with other
            // 34-byte values: only the values of `ipfs`, `bzzr0` and `bzzr1`
            // may differ, whatever a key's value looks like.
            let renamed = |hash| {
                let mut map = solc_map(hash, 34);
                assert_eq!(&map[1..6], &[0x64, b'i', b'p', b'f', b's']);
                map[5] = b'x';
                map
            };
            assert_value_refused(&renamed(0x56), &renamed(0x12), "ipfx", "a key named ipfx");
        }

        #[test]
        fn a_metadata_map_differing_only_in_its_hash_is_a_partial_match() {
            assert_partial_match(&solc_map(0x56, 34), &solc_map(0x12, 34), "ipfs");
            assert_partial_match(
                &swarm_map("bzzr0", 0x56),
                &swarm_map("bzzr0", 0x12),
                "bzzr0",
            );
            assert_partial_match(
                &swarm_map("bzzr1", 0x56),
                &swarm_map("bzzr1", 0x12),
                "bzzr1",
            );
            // The same flag in both maps: only the hash differs.
            assert_partial_match(
                &flagged_map(0x56, true),
                &flagged_map(0x12, true),
                "ipfs, with the same flag",
            );
        }

        #[test]
        fn a_recompile_metadata_section_not_declared_by_its_own_length_is_not_accepted() {
            // The recompile's own section, with length bytes declaring one
            // byte less, or one byte more, than its map. The deployed code
            // is the recompile followed by that section byte for byte, so
            // only the check of the recompile's own section refuses it.
            let map = solc_map(0x12, 34);
            for declared in [map.len() - 1, map.len() + 1] {
                let mut own_tail = separated(&map);
                own_tail.extend_from_slice(&(declared as u16).to_be_bytes());
                let deployed = followed_by(&CODE, &own_tail);
                assert_eq!(
                    declared_section_len(&deployed),
                    None,
                    "the fixture's length bytes declare a section"
                );
                let comparison = compare_recompile(&CODE, &own_tail, &deployed, &[]);
                assert_eq!(comparison.prefix_match, CODE.len());
                assert!(
                    !comparison.describes_deployed,
                    "a recompile whose metadata section declares {declared} map bytes of {} \
                     was accepted",
                    map.len()
                );
                assert!(
                    comparison.mismatch.as_deref().is_some_and(
                        |reason| reason.contains("not the one its runtime code declares")
                    ),
                    "refused for another reason: {:?}",
                    comparison.mismatch
                );
            }
        }

        #[test]
        fn a_recompile_metadata_section_that_does_not_decode_is_not_a_partial_match() {
            // The recompile's own section is declared correctly but holds a
            // map with four bytes after it; the deployed section is the
            // well-formed solc map of the same length.
            let mut padded = solc_map(0x12, 30);
            padded.extend_from_slice(&[0x00; 4]);
            let own_tail = separated(&section_of(&padded));
            let deployed = with_metadata(&CODE);
            let deployed_tail = metadata_tail(&deployed);
            assert_eq!(own_tail.len(), deployed_tail.len());
            assert_eq!(
                own_tail[own_tail.len() - 2..],
                deployed_tail[deployed_tail.len() - 2..]
            );
            assert_ne!(own_tail.as_slice(), deployed_tail);
            // It is the section the recompile's code followed by it declares.
            assert_eq!(
                metadata_tail(&followed_by(&CODE, &own_tail)),
                own_tail.as_slice()
            );
            assert!(!crate::source_fetcher::is_strict_metadata_section(
                &own_tail
            ));
            assert!(crate::source_fetcher::is_strict_metadata_section(
                deployed_tail
            ));

            let comparison = compare_recompile(&CODE, &own_tail, &deployed, &[]);
            assert_eq!(comparison.prefix_match, CODE.len());
            assert!(
                !comparison.describes_deployed,
                "a recompile whose own metadata section does not decode was accepted"
            );
            assert!(
                comparison.mismatch.as_deref().is_some_and(
                    |reason| reason.contains("recompile's metadata section does not decode")
                ),
                "refused for another reason: {:?}",
                comparison.mismatch
            );
        }

        /// `PUSH32 <32 zero bytes>`, `PUSH1 0`, `MSTORE`, `STOP`: a recompile
        /// holding one immutable, at bytes 1 to 32.
        fn one_immutable() -> Vec<u8> {
            let mut code = vec![0x7f];
            code.extend_from_slice(&[0u8; 32]);
            code.extend_from_slice(&[0x60, 0x00, 0x52, 0x00]);
            code
        }

        /// `recompiled` with `value` written over `start..start + len`: the
        /// code as deployed, with that range set at deployment.
        fn set_at_deployment(recompiled: &[u8], start: usize, len: usize, value: u8) -> Vec<u8> {
            let mut deployed = recompiled.to_vec();
            deployed[start..start + len].fill(value);
            deployed
        }

        /// Runs `compare_recompile` for a recompile whose deployed code
        /// differs from it only inside `immutables`, first without masking
        /// (to show the ranges are what an acceptance would rest on), then
        /// with `immutables`, and asserts that the ranges are refused.
        fn assert_ranges_refused(
            recompiled: &[u8],
            deployed: &[u8],
            immutables: &[(usize, usize)],
            what: &str,
        ) {
            let metadata = metadata_tail(deployed);
            let unmasked = compare_recompile(recompiled, metadata, deployed, &[]);
            assert!(
                !unmasked.describes_deployed,
                "{what}: the fixture differs from its recompile outside the ranges' reach"
            );
            let comparison = compare_recompile(recompiled, metadata, deployed, immutables);
            assert!(
                !comparison.describes_deployed,
                "{what}: immutable ranges {immutables:?} were masked and the recompile accepted"
            );
            assert!(
                comparison
                    .mismatch
                    .as_deref()
                    .is_some_and(|reason| reason.contains("immutable range")),
                "{what}: refused for another reason: {:?}",
                comparison.mismatch
            );
        }

        #[test]
        fn an_immutable_range_not_32_bytes_long_is_not_accepted() {
            // 31 bytes: the deployed code sets only those 31.
            let recompiled = one_immutable();
            let deployed = with_metadata(&set_at_deployment(&recompiled, 1, 31, 0xab));
            assert_ranges_refused(&recompiled, &deployed, &[(1, 31)], "a 31-byte range");

            // 33 bytes: the range also covers the opcode after the operand,
            // which differs between the recompile (STOP) and the deployed
            // code (JUMPDEST).
            let mut recompiled = vec![0x7f];
            recompiled.extend_from_slice(&[0u8; 32]);
            recompiled.push(0x00);
            let mut code = set_at_deployment(&recompiled, 1, 32, 0xab);
            code[33] = 0x5b;
            let deployed = with_metadata(&code);
            assert_ranges_refused(&recompiled, &deployed, &[(1, 33)], "a 33-byte range");
        }

        #[test]
        fn an_immutable_range_past_the_end_of_the_code_is_not_accepted() {
            // PUSH1 0, then a PUSH32 whose operand the code cuts off after 16
            // bytes; the range is the full 32.
            let mut recompiled = vec![0x60, 0x00, 0x7f];
            recompiled.extend_from_slice(&[0u8; 16]);
            let code = set_at_deployment(&recompiled, 3, 16, 0xab);
            assert!(3 + 32 > code.len());
            // Past the end of the deployed code, and, with a metadata
            // section, into that section.
            assert_ranges_refused(
                &recompiled,
                &code,
                &[(3, 32)],
                "a range past the code's end",
            );
            let deployed = with_metadata(&code);
            assert!(3 + 32 <= deployed.len());
            assert_ranges_refused(
                &recompiled,
                &deployed,
                &[(3, 32)],
                "a range into the metadata section",
            );
        }

        #[test]
        fn overlapping_immutable_ranges_are_not_accepted() {
            // Two ranges overlap only when they are the same range: the
            // operand of one PUSH32 is all zeros in the recompile, so no
            // other PUSH32 opcode can start inside it.
            let recompiled = one_immutable();
            let deployed = with_metadata(&set_at_deployment(&recompiled, 1, 32, 0xab));
            assert_ranges_refused(
                &recompiled,
                &deployed,
                &[(1, 32), (1, 32)],
                "a repeated range",
            );
        }

        #[test]
        fn an_immutable_range_not_after_a_push32_is_not_accepted() {
            // After a JUMPDEST.
            let mut after_jumpdest = vec![0x5b];
            after_jumpdest.extend_from_slice(&[0u8; 32]);
            after_jumpdest.push(0x00);
            // After a 0x7f that is PUSH2's data, not an opcode.
            let mut in_push_data = vec![0x61, 0x00, 0x7f];
            in_push_data.extend_from_slice(&[0u8; 32]);
            in_push_data.push(0x00);
            assert_eq!(in_push_data[2], 0x7f);
            // At the very start, with nothing before it.
            let mut at_start = vec![0u8; 32];
            at_start.push(0x00);
            for (recompiled, start, what) in [
                (after_jumpdest, 1, "a range after a JUMPDEST"),
                (in_push_data, 3, "a range after PUSH2 data"),
                (at_start, 0, "a range at byte 0"),
            ] {
                let deployed = with_metadata(&set_at_deployment(&recompiled, start, 32, 0xab));
                assert_ranges_refused(&recompiled, &deployed, &[(start, 32)], what);
            }
        }

        #[test]
        fn valid_immutable_ranges_are_accepted() {
            // Two PUSH32 operands, then PUSH1 0, MSTORE, STOP.
            let mut recompiled = vec![0x7f];
            recompiled.extend_from_slice(&[0u8; 32]);
            recompiled.push(0x7f);
            recompiled.extend_from_slice(&[0u8; 32]);
            recompiled.extend_from_slice(&[0x60, 0x00, 0x52, 0x00]);
            let code = set_at_deployment(&recompiled, 1, 32, 0xab);
            let deployed = with_metadata(&set_at_deployment(&code, 34, 32, 0xcd));
            let metadata = metadata_tail(&deployed);
            assert!(!compare_recompile(&recompiled, metadata, &deployed, &[]).describes_deployed);
            // In either order.
            for immutables in [[(1, 32), (34, 32)], [(34, 32), (1, 32)]] {
                let comparison = compare_recompile(&recompiled, metadata, &deployed, &immutables);
                assert_eq!(comparison.prefix_match, recompiled.len());
                assert!(
                    comparison.describes_deployed,
                    "valid ranges {immutables:?} were refused"
                );
            }
        }

        #[test]
        fn an_immutable_range_that_is_not_zero_in_the_recompile_is_not_accepted() {
            // The recompile holds 0xab in its immutable's operand, where solc
            // emits zeros, and the deployed code holds 0xab or 0xcd there.
            let zeroed = one_immutable();
            let recompiled = set_at_deployment(&zeroed, 1, 32, 0xab);
            for value in [0xab, 0xcd] {
                let deployed = with_metadata(&set_at_deployment(&zeroed, 1, 32, value));
                let metadata = metadata_tail(&deployed);
                // A zero recompile is accepted against the same deployed
                // code with the range masked, so the range itself is valid
                // and only the recompile's own bytes in it can decide.
                let zero = compare_recompile(&zeroed, metadata, &deployed, &[(1, 32)]);
                assert!(zero.describes_deployed, "{value:#x}: {:?}", zero.mismatch);

                let comparison = compare_recompile(&recompiled, metadata, &deployed, &[(1, 32)]);
                assert!(
                    !comparison.describes_deployed,
                    "{value:#x}: a recompile holding non-zero bytes in an immutable range \
                     was accepted"
                );
                assert!(
                    comparison
                        .mismatch
                        .as_deref()
                        .is_some_and(|reason| reason.contains("is not zero in the recompile")),
                    "{value:#x}: refused for another reason: {:?}",
                    comparison.mismatch
                );
            }
        }

        #[test]
        fn a_kept_mismatch_is_not_counted_as_mapped() {
            let mapped = SourceOutcome::Mapped {
                contract_name: "Recompiled".to_string(),
                source_files: 1,
                full: true,
                has_hash: true,
                prefix_match: CODE.len(),
                deployed_len: CODE.len(),
                ast: false,
                storage_layout: false,
            };
            let mismatch = |kept| SourceOutcome::BytecodeMismatch {
                reason: "the recompile differs from the deployed code at byte 3".to_string(),
                prefix_match: 3,
                recompiled_len: CODE.len() - 3,
                deployed_len: CODE.len(),
                kept,
            };
            let (dropped, kept) = (mismatch(false), mismatch(true));
            assert!(counts_as_mapped(&mapped));
            assert!(!counts_as_mapped(&dropped));
            assert!(
                !counts_as_mapped(&kept),
                "a recompile kept despite a mismatch was counted as mapped"
            );
            assert!(
                kept_unverified(&kept),
                "a recompile kept despite a mismatch was not counted as kept"
            );
            assert!(!kept_unverified(&mapped));
            assert!(!kept_unverified(&dropped));
        }

        #[test]
        fn each_outcome_has_its_own_source_match_marker_in_the_ledger() {
            let mapped = |full| SourceOutcome::Mapped {
                contract_name: "Recompiled".to_string(),
                source_files: 1,
                full,
                has_hash: true,
                prefix_match: CODE.len(),
                deployed_len: CODE.len(),
                ast: false,
                storage_layout: false,
            };
            let mismatch = |kept| SourceOutcome::BytecodeMismatch {
                reason: "the recompile differs from the deployed code at byte 3".to_string(),
                prefix_match: 3,
                recompiled_len: CODE.len() - 3,
                deployed_len: CODE.len(),
                kept,
            };
            let outcomes = [
                (mapped(true), Some(SourceMatch::Full)),
                (mapped(false), Some(SourceMatch::Partial)),
                (mismatch(true), Some(SourceMatch::KeptMismatch)),
                (mismatch(false), None),
                (SourceOutcome::NotVerified, None),
                (
                    SourceOutcome::RecompileFailed {
                        reason: "no solc".to_string(),
                        solc: String::new(),
                    },
                    None,
                ),
                (SourceOutcome::Initcode { bytes: 3 }, None),
                (SourceOutcome::NoCode, None),
                (SourceOutcome::LookupCapped { limit: 1 }, None),
            ];
            let mut lookups = Vec::new();
            for (index, (outcome, marker)) in outcomes.into_iter().enumerate() {
                assert_eq!(outcome.source_match(), marker, "{outcome:?}");
                lookups.push(SourceLookup {
                    address: Address::from([index as u8 + 1; 20]),
                    outcome,
                    disassembly_instructions: None,
                });
            }
            // Only the three registered recompiles are listed, each with its
            // own marker, in lookup order.
            assert_eq!(
                source_match_ledger(&lookups),
                serde_json::json!([
                    {"address": format!("{:#x}", Address::from([1u8; 20])), "sourceMatch": "full"},
                    {"address": format!("{:#x}", Address::from([2u8; 20])), "sourceMatch": "partial"},
                    {"address": format!("{:#x}", Address::from([3u8; 20])), "sourceMatch": "kept-mismatch"},
                ])
            );
        }

        /// Place `runtime_bytecode`, with `metadata_section` cut off it, in
        /// the compile cache as the recompile of `address` on `chain_id`,
        /// where `resolve_source_for_address` finds it before it would ask
        /// Sourcify.
        fn seed_recompile(
            chain_id: u64,
            address: Address,
            runtime_bytecode: Vec<u8>,
            metadata_section: Vec<u8>,
        ) {
            let artifacts = ContractArtifacts {
                name: "Recompiled".to_string(),
                source_map: SourceMap::parse(""),
                pc_to_idx: build_pc_to_instruction_index(&runtime_bytecode),
                runtime_bytecode,
                source_paths: vec![PathBuf::from("Recompiled.sol")],
                source_contents: vec![String::new()],
                storage_layout: None,
                solidity_ast: None,
                source_match: None,
            };
            COMPILED
                .get_or_init(|| std::sync::Mutex::new(HashMap::new()))
                .lock()
                .expect("the compile cache lock is not poisoned")
                .insert(
                    (chain_id, address),
                    Compiled::Ok {
                        artifacts: Box::new(artifacts),
                        immutables: Vec::new(),
                        metadata_section,
                    },
                );
        }

        /// A fresh anvil node with `code` at `address` in a mined block.
        /// Returns the node (which stops when dropped) and the block whose
        /// state holds the code.
        async fn chain_with_code(
            address: Address,
            code: &[u8],
        ) -> (alloy::node_bindings::AnvilInstance, u64) {
            chain_with_codes(&[(address, code)]).await
        }

        /// A fresh anvil node with each `(address, code)` pair's code at its
        /// address in a mined block. Returns the node (which stops when
        /// dropped) and the block whose state holds the code.
        async fn chain_with_codes(
            codes: &[(Address, &[u8])],
        ) -> (alloy::node_bindings::AnvilInstance, u64) {
            let anvil_on_path = std::process::Command::new("anvil")
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            assert!(
                anvil_on_path,
                "anvil is not on PATH: this test resolves against a real chain and \
                 must not be silently skipped; run it inside `nix develop`"
            );
            // Not the id of a local node: verified source is for public chains.
            let anvil = crate::anvil_node::spawn(alloy::node_bindings::Anvil::new().chain_id(1))
                .expect("anvil should start");
            let provider = build_provider(&anvil.endpoint()).expect("provider for anvil");
            for &(address, code) in codes {
                provider
                    .anvil_set_code(address, alloy::primitives::Bytes::copy_from_slice(code))
                    .await
                    .expect("anvil_setCode");
            }
            provider
                .anvil_mine(Some(1), None)
                .await
                .expect("anvil_mine");
            let block = provider.get_block_number().await.expect("block number");
            for &(address, code) in codes {
                let served = provider
                    .get_code_at(address)
                    .block_id(block.into())
                    .await
                    .expect("eth_getCode");
                assert_eq!(
                    served.to_vec(),
                    code.to_vec(),
                    "the chain serves the code it was given"
                );
            }
            (anvil, block)
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_short_recompile_is_neither_mapped_nor_registered() {
            let address = Address::from([0x5au8; 20]);
            let deployed = with_metadata(&CODE);
            let (anvil, block) = chain_with_code(address, &deployed).await;
            let provider = build_provider(&anvil.endpoint()).expect("provider for anvil");
            let short = CODE[..CODE.len() - 3].to_vec();
            assert!(deployed.starts_with(&short));
            seed_recompile(
                anvil.chain_id(),
                address,
                short.clone(),
                metadata_tail(&deployed).to_vec(),
            );

            let mut options = OnchainOptions::new(anvil.endpoint(), TxHash::ZERO, PathBuf::new());
            options.disassembly_fallback = false;
            let mut registry = ContractRegistry::new();
            let (outcome, listing) = resolve_source_for_address(
                &provider,
                address,
                anvil.chain_id(),
                block,
                &options,
                true,
                &mut registry,
            )
            .await;
            assert!(
                matches!(
                    outcome,
                    SourceOutcome::BytecodeMismatch {
                        kept: false,
                        recompiled_len,
                        deployed_len,
                        ..
                    } if recompiled_len == short.len() && deployed_len == deployed.len()
                ),
                "unexpected outcome: {outcome:?}"
            );
            assert!(listing.is_none());
            assert!(registry.get(&address).is_none());

            // Kept on request, and still reported as a mismatch, not as mapped.
            options.allow_source_mismatch = true;
            let mut kept_registry = ContractRegistry::new();
            let (outcome, _) = resolve_source_for_address(
                &provider,
                address,
                anvil.chain_id(),
                block,
                &options,
                true,
                &mut kept_registry,
            )
            .await;
            assert!(
                matches!(outcome, SourceOutcome::BytecodeMismatch { kept: true, .. }),
                "unexpected outcome: {outcome:?}"
            );
            assert_eq!(
                kept_registry
                    .get(&address)
                    .map(|a| a.runtime_bytecode.as_slice()),
                Some(short.as_slice())
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_recompile_matching_up_to_the_metadata_section_is_mapped_and_registered() {
            let address = Address::from([0x5bu8; 20]);
            let deployed = with_metadata(&CODE);
            let (anvil, block) = chain_with_code(address, &deployed).await;
            let provider = build_provider(&anvil.endpoint()).expect("provider for anvil");
            // The same code with other metadata: a partial match.
            seed_recompile(
                anvil.chain_id(),
                address,
                CODE.to_vec(),
                separated(&other_metadata_section()),
            );

            let options = OnchainOptions::new(anvil.endpoint(), TxHash::ZERO, PathBuf::new());
            let mut registry = ContractRegistry::new();
            let (outcome, listing) = resolve_source_for_address(
                &provider,
                address,
                anvil.chain_id(),
                block,
                &options,
                true,
                &mut registry,
            )
            .await;
            assert!(
                matches!(
                    outcome,
                    SourceOutcome::Mapped {
                        full: false,
                        prefix_match,
                        deployed_len,
                        ..
                    } if prefix_match == CODE.len() && deployed_len == deployed.len()
                ),
                "unexpected outcome: {outcome:?}"
            );
            assert!(listing.is_none());
            assert_eq!(
                registry
                    .get(&address)
                    .map(|a| a.runtime_bytecode.as_slice()),
                Some(CODE.as_slice())
            );
        }

        /// Equal code says nothing about names and comments. Only a hash of the
        /// sources in the metadata section does, and solc can leave it out.
        #[tokio::test(flavor = "multi_thread")]
        async fn verified_source_of_code_without_a_metadata_hash_is_a_partial_match() {
            // `{"solc": 0.8.28}`, as with `bytecodeHash: none`, and no section.
            let without_hash =
                separated(&[0xa1, 0x64, b's', b'o', b'l', b'c', 0x43, 0, 8, 28, 0, 10]);
            for (n, section) in [(0x61u8, without_hash), (0x62, Vec::new())] {
                let address = Address::from([n; 20]);
                let deployed = [CODE.as_slice(), &section].concat();
                let (anvil, block) = chain_with_code(address, &deployed).await;
                let provider = build_provider(&anvil.endpoint()).expect("provider for anvil");
                seed_recompile(anvil.chain_id(), address, CODE.to_vec(), section);
                let options = OnchainOptions::new(anvil.endpoint(), TxHash::ZERO, PathBuf::new());
                let mut registry = ContractRegistry::new();
                let (outcome, listing) = resolve_source_for_address(
                    &provider,
                    address,
                    anvil.chain_id(),
                    block,
                    &options,
                    true,
                    &mut registry,
                )
                .await;
                assert_eq!(
                    outcome.source_match(),
                    Some(SourceMatch::Partial),
                    "{outcome:?}"
                );
                let lookup = SourceLookup {
                    address,
                    outcome,
                    disassembly_instructions: listing,
                };
                let (label, text) = source_note(&lookup).expect("a note");
                assert_eq!(label, "SourceMatch");
                assert!(text.contains("has no metadata hash"), "{text}");
            }
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn each_registered_recompile_carries_its_source_match() {
            let deployed = with_metadata(&CODE);
            let full = Address::from([0x5cu8; 20]);
            let partial = Address::from([0x5du8; 20]);
            let kept = Address::from([0x5eu8; 20]);
            let code: &[u8] = &deployed;
            let (anvil, block) =
                chain_with_codes(&[(full, code), (partial, code), (kept, code)]).await;
            let provider = build_provider(&anvil.endpoint()).expect("provider for anvil");
            // The recompile with the deployed code's own metadata, with
            // other metadata, and cut short.
            seed_recompile(
                anvil.chain_id(),
                full,
                CODE.to_vec(),
                metadata_tail(&deployed).to_vec(),
            );
            seed_recompile(
                anvil.chain_id(),
                partial,
                CODE.to_vec(),
                separated(&other_metadata_section()),
            );
            seed_recompile(
                anvil.chain_id(),
                kept,
                CODE[..CODE.len() - 3].to_vec(),
                metadata_tail(&deployed).to_vec(),
            );

            let mut options = OnchainOptions::new(anvil.endpoint(), TxHash::ZERO, PathBuf::new());
            options.allow_source_mismatch = true;
            let mut registry = ContractRegistry::new();
            let mut lookups = Vec::new();
            for (address, marker) in [
                (full, SourceMatch::Full),
                (partial, SourceMatch::Partial),
                (kept, SourceMatch::KeptMismatch),
            ] {
                let (outcome, listing) = resolve_source_for_address(
                    &provider,
                    address,
                    anvil.chain_id(),
                    block,
                    &options,
                    true,
                    &mut registry,
                )
                .await;
                assert!(listing.is_none(), "{address}: a listing was registered");
                assert_eq!(
                    outcome.source_match(),
                    Some(marker),
                    "{address}: {outcome:?}"
                );
                assert_eq!(
                    registry.get(&address).map(|a| a.source_match),
                    Some(Some(marker)),
                    "{address}: the registered artifacts carry another marker"
                );
                lookups.push(SourceLookup {
                    address,
                    outcome,
                    disassembly_instructions: listing,
                });
            }
            assert_eq!(
                source_match_ledger(&lookups),
                serde_json::json!([
                    {"address": format!("{full:#x}"), "sourceMatch": "full"},
                    {"address": format!("{partial:#x}"), "sourceMatch": "partial"},
                    {"address": format!("{kept:#x}"), "sourceMatch": "kept-mismatch"},
                ])
            );
        }
    }
}
