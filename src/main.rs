//! CLI entry point for the CodeTracer EVM recorder.
//!
//! Two entry points, one for a local program and one for a live network:
//!
//! * `record` compiles a Solidity file, deploys it to a local Anvil node,
//!   calls a specified function, fetches the `debug_traceTransaction`
//!   structlogs, processes them through the EVM recorder pipeline, and
//!   writes the trace output files.
//! * `trace-onchain` traces a transaction that is already on a live EVM
//!   network, by replaying it against archive state rather than by asking
//!   for a tracer.  See [`codetracer_evm_recorder::onchain`].
//!
//! # Usage
//!
//! ```text
//! codetracer-evm-recorder record <solidity-file> \
//!     --out-dir <output-dir> \
//!     [--function <name|signature>] \
//!     [--contract <name|file:Name>]
//!
//! codetracer-evm-recorder trace-onchain <tx-hash> \
//!     --rpc-url <archive-endpoint> \
//!     --out-dir <output-dir>
//! ```
//!
//! The recorder always writes a canonical CodeTracer multi-stream CTFS
//! `.ct` bundle (see `Recorder-CLI-Conventions.md` §4 in
//! `codetracer-specs`). Human-readable conversion of CTFS traces is the
//! job of `ct print` (shipped with `codetracer-trace-format-nim`).
//!
//! The `record` subcommand will:
//! 1. Compile `<solidity-file>` with `solc --combined-json`.
//! 2. Spin up a local Anvil node (with `--steps-tracing`).
//! 3. Deploy the contract named like the source file, the only
//!    deployable contract, or the one named by `--contract`.
//! 4. Call `--function` (a name or a full signature). When the flag is
//!    omitted, default to `run`, or the first non-constructor function
//!    if `run` is not present.
//! 5. Fetch `debug_traceTransaction` structlogs.
//! 6. Run the [`EvmRecorder`] pipeline.
//! 7. Write the CTFS bundle into `--out-dir`.
//! 8. Copy the source file into `--out-dir` so the db-backend can resolve
//!    source paths when the trace is loaded.
//!
//! # Environment variables
//!
//! * `CODETRACER_EVM_RECORDER_OUT_DIR` — fallback for `--out-dir` when the
//!   flag is not given. The CLI flag always wins.
//! * `CODETRACER_EVM_RECORDER_DISABLED` — set to `1` or `true` to skip
//!   recording entirely. The recorder still validates inputs but does not
//!   spin up Anvil (nor contact any endpoint) and writes no trace artefacts.
//! * `CODETRACER_EVM_RECORDER_RPC_URL` — fallback for `trace-onchain`'s
//!   `--rpc-url`. The CLI flag always wins.
//!
//! # Deprecated flags
//!
//! * `--trace-dir` — legacy alias for `--out-dir`. Still accepted (so
//!   existing scripts keep working) but emits a one-line stderr
//!   deprecation note. New callers should use `--out-dir` / `-o`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;

use alloy::network::TransactionBuilder;
use alloy::primitives::Address;
use alloy::providers::Provider;
use alloy::providers::ProviderBuilder;
use clap::{Parser, Subcommand};
use eyre::{Context, Result};

use codetracer_evm_recorder::contract_registry::{ContractArtifacts, ContractRegistry};
use codetracer_evm_recorder::local_sources;
use codetracer_evm_recorder::onchain;
use codetracer_evm_recorder::recorder::{self, EvmRecorder};
use codetracer_evm_recorder::revert_decode;
use codetracer_evm_recorder::solidity_ast::SolidityAst;
use codetracer_evm_recorder::source_map::{self, SourceMap};
use codetracer_evm_recorder::storage_layout::StorageLayout;
use codetracer_evm_recorder::storage_state;
use codetracer_evm_recorder::structlog::StructLog;
use codetracer_evm_recorder::trace_fetcher;
use codetracer_evm_recorder::yul_compile;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Environment variable used as a fallback for `--out-dir` when the CLI
/// flag is omitted.  Convention: see `Recorder-CLI-Conventions.md` §5.
const ENV_OUT_DIR: &str = "CODETRACER_EVM_RECORDER_OUT_DIR";

/// Environment variable that, when set to `1`/`true`, disables tracing
/// entirely — the recorder runs as a pass-through (no Anvil spin-up, no
/// output written).  Convention: §5.
const ENV_DISABLED: &str = "CODETRACER_EVM_RECORDER_DISABLED";

/// Environment variable used as a fallback for `trace-onchain`'s
/// `--rpc-url`.  Convention: §5.
const ENV_RPC_URL: &str = "CODETRACER_EVM_RECORDER_RPC_URL";

// ---------------------------------------------------------------------------
// CLI definition
// ---------------------------------------------------------------------------

/// CodeTracer EVM recorder — record Solidity/EVM execution traces.
///
/// Traces are always written in the canonical CTFS multi-stream format.
/// To convert a recorded `.ct` bundle to JSON / text for inspection, use
/// `ct print` from `codetracer-trace-format-nim`.
#[derive(Debug, Parser)]
#[command(
    name = "codetracer-evm-recorder",
    version,
    about = "Record EVM smart-contract execution traces for CodeTracer (CTFS-only). \
             Use `ct print` from codetracer-trace-format-nim for human-readable conversion.",
    long_about = "Record EVM smart-contract execution traces for CodeTracer.\n\
                  \n\
                  Output is always written in the canonical CodeTracer CTFS\n\
                  multi-stream format. Use `ct print` (shipped with the\n\
                  codetracer-trace-format-nim sibling) to convert a recorded\n\
                  `.ct` bundle to JSON or other human-readable forms.\n\
                  \n\
                  Environment variables:\n\
                    CODETRACER_EVM_RECORDER_OUT_DIR    fallback for --out-dir\n\
                    CODETRACER_EVM_RECORDER_DISABLED   set to 1/true to skip recording"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Compile and record a Solidity source file.
    ///
    /// Compiles the contract with `solc`, deploys it to a temporary local
    /// Anvil node, calls the specified entry-point function, and writes the
    /// CodeTracer CTFS bundle to `--out-dir`.
    Record(RecordArgs),

    /// Trace a transaction that is already on a live EVM network.
    ///
    /// Pins a fork at the target block's PARENT, replays the preceding
    /// transactions in the block to rebuild the prestate, then replays the
    /// target transaction under the CodeTracer inspector and writes the
    /// CTFS bundle to `--out-dir`.  This is the `replay-preceding`
    /// prestate strategy: the endpoint must serve ARCHIVE state at depth
    /// (balance, nonce, code, storage), and needs no `debug_*` or
    /// `trace_*` method at all.
    ///
    /// Verified source is recovered from Sourcify where it is available
    /// and the matching solc release can be found; where it is not, the
    /// transaction is still recorded at EVM-opcode granularity and the
    /// per-address outcome is printed.
    #[command(name = "trace-onchain")]
    TraceOnchain(TraceOnchainArgs),

    /// Trace EVERY transaction of one block on a live EVM network.
    ///
    /// Pins a fork at the block's parent and replays the block once, in
    /// order, recording each transaction into its own container in
    /// `--out-dir` as it goes. The prestate is `trace-onchain`'s
    /// (`replay-preceding`), paid once per block instead of once per
    /// transaction. Prints one line per transaction and writes
    /// `<out-dir>/block-<number>.json` accounting for every transaction the
    /// block holds: recorded, not recorded (with the reason), or not reached
    /// because an earlier transaction could not be executed.
    #[command(name = "trace-block")]
    TraceBlock(TraceBlockArgs),
}

#[derive(Debug, clap::Args)]
struct TraceBlockArgs {
    /// The block number to trace.
    block: u64,
    /// As for `trace-onchain`.
    #[arg(long, value_name = "URL")]
    rpc_url: Option<String>,
    /// As for `trace-onchain`.
    #[arg(short = 'o', long)]
    out_dir: Option<PathBuf>,
    /// As for `trace-onchain`.
    #[arg(long)]
    skip_source_fetch: bool,
    /// As for `trace-onchain`; `derive` derives each container's id from
    /// its own transaction.
    #[arg(long, value_name = "UUID|derive")]
    recording_id: Option<String>,
    /// As for `trace-onchain`.
    #[arg(long, value_name = "N", default_value_t = onchain::DEFAULT_MAX_SOURCE_LOOKUPS)]
    max_source_lookups: usize,
    /// As for `trace-onchain`.
    #[arg(long)]
    no_memory: bool,
}

#[derive(Debug, clap::Args)]
struct TraceOnchainArgs {
    /// Hash of the transaction to trace (`0x`-prefixed, 32 bytes).
    tx_hash: String,

    /// JSON-RPC endpoint serving ARCHIVE state for the target block's
    /// parent.
    ///
    /// Falls back to the `CODETRACER_EVM_RECORDER_RPC_URL` environment
    /// variable when the flag is omitted.
    #[arg(long, value_name = "URL")]
    rpc_url: Option<String>,

    /// Directory where the trace files will be written.
    ///
    /// Falls back to the `CODETRACER_EVM_RECORDER_OUT_DIR` environment
    /// variable when the flag is omitted.
    #[arg(short = 'o', long)]
    out_dir: Option<PathBuf>,

    /// Take the sources from this local project instead of Sourcify.
    ///
    /// Names a Foundry or Hardhat project that has been built, a standard-JSON
    /// compiler input or build-info file, or a `.sol` file or folder that solc
    /// compiles with its default settings. A contract's lines are shown only
    /// where its compiled code is the code deployed at the address; an address
    /// that no contract or several contracts match is reported and recorded at
    /// EVM-opcode granularity. Sourcify is not contacted.
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with_all = ["allow_source_mismatch", "max_source_lookups"]
    )]
    local_sources: Option<PathBuf>,

    /// Record at EVM-opcode granularity without contacting Sourcify.
    ///
    /// Useful when the endpoint is the only network dependency wanted, or
    /// when every address in the transaction is known to be unverified.
    #[arg(long)]
    skip_source_fetch: bool,

    /// The container's recording id: a UUIDv7, or `derive` to build one from
    /// the block timestamp and the transaction hash.
    ///
    /// Omitted, the writer mints a fresh id and every run's bytes differ.
    /// `derive` makes two runs over the same inputs write the same container,
    /// which a producer needs when it publishes the container at a URL derived
    /// from the inputs (BlockTracer's chain snapshots).
    #[arg(long, value_name = "UUID|derive")]
    recording_id: Option<String>,

    /// Keep recompiled artifacts whose bytecode disagrees with the code
    /// deployed at the target block.
    ///
    /// Off by default: a source map that does not describe the deployed
    /// bytecode attributes steps to the wrong source lines, which is worse
    /// than leaving the address unmapped.
    #[arg(long)]
    allow_source_mismatch: bool,

    /// Maximum number of distinct addresses to look up on Sourcify.
    ///
    /// Bounds the lookups only: every executed address still gets its
    /// disassembly listing, so the cap never costs a step.
    #[arg(long, value_name = "N", default_value_t = onchain::DEFAULT_MAX_SOURCE_LOOKUPS)]
    max_source_lookups: usize,

    /// Do not capture the executing frame's memory at every step.
    ///
    /// Memory capture is the dominant cost of a replay; without it the
    /// recorder cannot decode `string` / `bytes` values or `LOG*`
    /// payloads, so this trades fidelity for time and memory.
    #[arg(long)]
    no_memory: bool,

    /// Do not register a disassembly listing for addresses without usable
    /// verified source.
    ///
    /// The recorder emits a step only where a source map resolves the PC,
    /// so WITHOUT the listing an unverified address contributes no steps at
    /// all and the container holds only its header step.  Pass this when
    /// you want verified source or nothing.
    #[arg(long)]
    no_disassembly_fallback: bool,
}

#[derive(Debug, clap::Args)]
struct RecordArgs {
    /// Path to the Solidity source file (.sol).
    solidity_file: PathBuf,

    /// Directory where the trace files will be written.
    ///
    /// The directory will be created if it does not exist.  A canonical
    /// CTFS `.ct` bundle is written here, alongside a copy of the source
    /// file so the db-backend can resolve source paths when the trace is
    /// loaded.
    ///
    /// Falls back to the `CODETRACER_EVM_RECORDER_OUT_DIR` environment
    /// variable when the flag is omitted.
    #[arg(short = 'o', long)]
    out_dir: Option<PathBuf>,

    /// Deprecated alias for `--out-dir`.  Still accepted so existing
    /// scripts keep working; emits a one-line stderr deprecation note
    /// when used.  Will be removed in a future release.
    #[arg(long, hide = true, value_name = "PATH")]
    trace_dir: Option<PathBuf>,

    /// Name of the contract to deploy.
    ///
    /// When omitted, the recorder deploys the contract whose name matches
    /// the source-file stem. If no contract has that name and exactly one
    /// deployable contract is present, that contract is used. Interfaces,
    /// libraries, and abstract contracts are not deployable. When several
    /// deployable contracts remain, `--contract` is required. A unique
    /// bare name is accepted; when two files declare the same name, pass
    /// `file:Name`.
    #[arg(long, value_name = "NAME|FILE:NAME")]
    contract: Option<String>,

    /// Function to call: a bare name (`pick`) or a full signature
    /// (`pick(uint256)`).
    ///
    /// When omitted, defaults to `run`. If a function named `run` does not
    /// exist in the ABI, the first non-constructor function is used
    /// instead. An explicit name that is missing or overloaded is an
    /// error; pass the full signature to choose an overload.
    #[arg(long, value_name = "NAME|SIGNATURE")]
    function: Option<String>,

    /// Optional caller address (`0x...` hex) used as the `from` account
    /// for the function-call transaction.
    ///
    /// Anvil pre-funds 10 deterministic accounts and signs for any of
    /// them when a transaction's `from` field is set; passing a non-zero
    /// account here lets test fixtures exercise access-control failure
    /// paths (e.g. `onlyOwner` modifiers) where the deployer
    /// (`accounts[0]`) is the contract owner and a different signer must
    /// trigger the revert.
    ///
    /// Aliases: `--caller` (kept for symmetry with revert-handling
    /// nomenclature).  Both flags accept the same canonical EIP-55 hex
    /// representation.
    ///
    /// When omitted the deploy account (`accounts[0]`) is used as the
    /// caller, preserving historical behaviour.
    #[arg(long, alias = "caller", value_name = "ADDRESS")]
    from: Option<String>,

    /// Optional `value` (wei) attached to the function-call transaction.
    ///
    /// Required for exercising `payable` dispatcher checks.  When the
    /// value is non-zero AND the target function is `nonpayable`, the
    /// solc-generated dispatcher inserts a `CALLVALUE != 0 → revert`
    /// guard BEFORE any user code runs; the recorder must surface
    /// that revert as a distinct `EventLogKind::Error` io_event.
    ///
    /// Defaults to `0` (no ETH attached), preserving historical
    /// behaviour.  Accepts decimal (e.g. `100`) or `0x`-prefixed hex.
    #[arg(long, value_name = "WEI", default_value = "0")]
    value: String,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Resolve the effective output directory:
///   1. `--out-dir` if given on the CLI.
///   2. `--trace-dir` (deprecated alias) if given on the CLI; emits a
///      one-line stderr deprecation note.
///   3. `CODETRACER_EVM_RECORDER_OUT_DIR` env var.
///   4. Returns an error if none of the above is set (this recorder has
///      no usable default since trace dirs typically need to live next
///      to other CodeTracer artefacts; the convention default
///      `./ct-traces/` would also be acceptable but the EVM recorder
///      historically required an explicit path so we keep that contract).
fn resolve_out_dir(
    cli_out_dir: Option<PathBuf>,
    cli_trace_dir: Option<PathBuf>,
) -> Result<PathBuf> {
    if let Some(path) = cli_out_dir {
        return Ok(path);
    }
    if let Some(path) = cli_trace_dir {
        eprintln!("warning: --trace-dir is deprecated, use --out-dir");
        return Ok(path);
    }
    if let Some(value) = std::env::var_os(ENV_OUT_DIR)
        && !value.is_empty()
    {
        return Ok(PathBuf::from(value));
    }
    Err(eyre::eyre!(
        "no output directory specified: pass --out-dir <PATH> (or set {ENV_OUT_DIR})"
    ))
}

/// Whether the recorder is disabled via env var.  When true, the CLI
/// must execute in pass-through mode without emitting any trace
/// artefacts.  The EVM recorder doesn't run a separate target subprocess
/// (it spins up Anvil, deploys, and calls the contract itself), so
/// "disabled" simply means "don't emit any trace artefacts and skip the
/// Anvil round-trip".
fn recording_disabled() -> bool {
    match std::env::var(ENV_DISABLED) {
        Ok(value) => {
            let v = value.trim();
            v == "1" || v.eq_ignore_ascii_case("true")
        }
        Err(_) => false,
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Record(args) => record(args).await,
        Commands::TraceOnchain(args) => trace_onchain(args).await,
        Commands::TraceBlock(args) => trace_block(args).await,
    }
}

// ---------------------------------------------------------------------------
// `trace-onchain` implementation
// ---------------------------------------------------------------------------

/// Execute the `trace-onchain` subcommand: a real transaction on a live EVM
/// network to a CTFS container in `--out-dir`.
///
/// The work is in [`onchain::record_onchain_transaction`]; this function
/// resolves the CLI surface and prints the ledger — including the addresses
/// whose source could NOT be recovered, because a container recorded at
/// opcode granularity and one recorded with source attribution are
/// different artefacts and the caller has to be able to tell which it got.
async fn trace_onchain(args: TraceOnchainArgs) -> Result<()> {
    let tx_hash = alloy::primitives::TxHash::from_str(args.tx_hash.trim()).with_context(|| {
        format!(
            "not a valid 0x-prefixed 32-byte transaction hash: {}",
            args.tx_hash
        )
    })?;

    if recording_disabled() {
        eprintln!(
            "{ENV_DISABLED} is set; skipping trace recording (no output written, no endpoint contacted)."
        );
        return Ok(());
    }

    let rpc_url = resolve_rpc_url(args.rpc_url.clone())?;
    let out_dir = resolve_out_dir(args.out_dir.clone(), None)?;

    let mut options = onchain::OnchainOptions::new(rpc_url.clone(), tx_hash, &out_dir);
    options.local_sources = args
        .local_sources
        .as_deref()
        .map(local_sources::LocalSources::open)
        .transpose()?
        .map(std::sync::Arc::new);
    options.skip_source_fetch = args.skip_source_fetch;
    options.recording_id = args.recording_id.as_deref().map(|v| {
        if v == "derive" {
            onchain::RecordingId::Derive
        } else {
            onchain::RecordingId::Pinned(v.to_string())
        }
    });
    options.allow_source_mismatch = args.allow_source_mismatch;
    options.max_source_lookups = args.max_source_lookups;
    options.capture_memory = !args.no_memory;
    options.disassembly_fallback = !args.no_disassembly_fallback;

    eprintln!("Replaying {tx_hash} from {rpc_url}");
    eprintln!("  prestate strategy: replay-preceding (fork pinned at the parent block)");

    let recording = onchain::record_onchain_transaction(&options).await?;

    eprint!("{}", render_recording(&recording));
    Ok(())
}

/// The report `trace-onchain` prints for one recording, as text.
///
/// One function for both commands, because BlockTracer's producer parses these lines (status,
/// gas, the captured shape, the entry point, the per-address listing census): `trace-block`
/// writes the same text beside each container, so the producer reads a block capture exactly
/// as it reads a single one.
fn render_recording(recording: &onchain::OnchainRecording) -> String {
    use std::fmt::Write as _;
    let local = recording
        .source_lookups
        .iter()
        .any(|l| matches!(l.outcome, onchain::SourceOutcome::LocalMapped { .. }));
    let mut out = String::new();
    let _ = writeln!(
        out,
        "chain {} block {} tx index {} ({} preceding transaction(s) replayed), hardfork {}",
        recording.chain_id,
        recording.block_number,
        recording.tx_index,
        recording.preceding_replayed,
        recording.spec_id,
    );
    let _ = writeln!(
        out,
        "entry point {}, status {}, gas used {}",
        recording.entry_point,
        if recording.succeeded {
            "ok"
        } else {
            "reverted"
        },
        recording.gas_used,
    );
    let _ = writeln!(
        out,
        "captured {} step(s), {} call(s), {} log(s); frame memory {}",
        recording.step_count,
        recording.call_count,
        recording.log_count,
        if recording.memory_captured {
            "captured"
        } else {
            "NOT captured (--no-memory)"
        },
    );

    let _ = writeln!(
        out,
        "source attribution: {} of {} address(es) mapped{}",
        recording.mapped_addresses,
        recording.source_lookups.len(),
        if recording.unverified_kept_addresses > 0 {
            format!(
                "; {} more kept despite a bytecode mismatch (--allow-source-mismatch)",
                recording.unverified_kept_addresses
            )
        } else {
            String::new()
        },
    );
    for lookup in &recording.source_lookups {
        let mut line = format!("  {} {}", lookup.address, describe_source(&lookup.outcome));
        if let Some(marker) = lookup.outcome.source_match() {
            line.push_str(&format!(" [source match: {}]", marker.as_str()));
        }
        if let Some(instructions) = lookup.disassembly_instructions {
            line.push_str(&format!(
                "; registered a {instructions}-instruction disassembly listing, \
                 so its opcodes are navigable"
            ));
        }
        let _ = writeln!(out, "{line}");
    }

    let _ = writeln!(
        out,
        "Container {} ({} bytes); reopened through the current reader, which sees {} step(s)",
        recording.container_path.display(),
        recording.container_bytes,
        recording.container_steps_read_back,
    );
    let _ = writeln!(
        out,
        "{} executed step(s) ran where no listing or source map was registered, and are not in the container",
        recording.steps_without_artifacts,
    );
    let _ = writeln!(
        out,
        "{} executed step(s) ran at a PC the registered code has no instruction at, so it describes other code",
        recording.steps_off_code,
    );
    let _ = writeln!(
        out,
        "{} executed step(s) resolved to {} source and {} to a disassembly listing",
        recording.steps_on_source,
        if local { "local" } else { "verified" },
        recording.steps_on_listing,
    );
    let _ = writeln!(out, "Trace written to {}", recording.out_dir.display());
    out
}

/// Execute the `trace-block` subcommand. See [`onchain::record_onchain_block`].
async fn trace_block(args: TraceBlockArgs) -> Result<()> {
    if recording_disabled() {
        eprintln!(
            "{ENV_DISABLED} is set; skipping trace recording (no output written, no endpoint contacted)."
        );
        return Ok(());
    }
    let rpc_url = resolve_rpc_url(args.rpc_url.clone())?;
    let out_dir = resolve_out_dir(args.out_dir.clone(), None)?;
    let mut options =
        onchain::OnchainOptions::new(rpc_url.clone(), alloy::primitives::TxHash::ZERO, &out_dir);
    options.skip_source_fetch = args.skip_source_fetch;
    options.max_source_lookups = args.max_source_lookups;
    options.capture_memory = !args.no_memory;
    if args.recording_id.as_deref() == Some("derive") {
        options.recording_id = Some(onchain::RecordingId::Derive);
    } else if args.recording_id.is_some() {
        // One pinned id for many containers would give them all one identity.
        return Err(eyre::eyre!(
            "trace-block takes `--recording-id derive` or nothing: one pinned id cannot name \
             every container of a block"
        ));
    }

    eprintln!("Replaying block {} from {rpc_url}", args.block);
    eprintln!("  prestate strategy: replay-preceding, the block replayed once in order");
    let outcomes = onchain::record_onchain_block(&options, args.block).await?;

    let mut rows = Vec::with_capacity(outcomes.len());
    let (mut recorded, mut not_recorded, mut not_reached) = (0usize, 0usize, 0usize);
    for (index, (tx_hash, outcome)) in outcomes.iter().enumerate() {
        let row = match outcome {
            onchain::BlockTxOutcome::Recorded(rec) => {
                recorded += 1;
                // The same report `trace-onchain` prints, beside the container, so a consumer
                // that parses one recording's report reads each of a block's the same way.
                let report_path = rec.container_path.with_extension("log");
                std::fs::write(&report_path, render_recording(rec))
                    .with_context(|| format!("cannot write {}", report_path.display()))?;
                eprintln!(
                    "tx {index} {tx_hash} recorded {} ({} bytes, {} steps read back, status {})",
                    rec.container_path.display(),
                    rec.container_bytes,
                    rec.container_steps_read_back,
                    if rec.succeeded { "ok" } else { "reverted" },
                );
                serde_json::json!({
                    "index": index, "txHash": format!("{tx_hash}"), "outcome": "recorded",
                    "container": rec.container_path.file_name().map(|n| n.to_string_lossy().to_string()),
                    "containerBytes": rec.container_bytes,
                    "stepsReadBack": rec.container_steps_read_back,
                    "stepsWithoutArtifacts": rec.steps_without_artifacts,
                    "stepsOffCode": rec.steps_off_code,
                    "stepsOnSource": rec.steps_on_source,
                    "stepsOnListing": rec.steps_on_listing,
                    "succeeded": rec.succeeded, "gasUsed": rec.gas_used,
                    "logs": rec.log_count, "calls": rec.call_count,
                    // Addresses whose recompile describes the deployed code, and only those.
                    "mappedAddresses": rec.mapped_addresses,
                    // Addresses whose recompile does NOT describe the deployed code but was
                    // kept under --allow-source-mismatch; never counted in mappedAddresses.
                    "unverifiedKeptAddresses": rec.unverified_kept_addresses,
                    // Every address whose recompile was registered, with how it compares
                    // with the deployed code: "full", "partial" or "kept-mismatch".
                    "sourceMatches": onchain::source_match_ledger(&rec.source_lookups),
                    "lookedUpAddresses": rec.source_lookups.len(),
                    "report": report_path.file_name().map(|n| n.to_string_lossy().to_string()),
                })
            }
            onchain::BlockTxOutcome::NotRecorded(reason) => {
                not_recorded += 1;
                eprintln!("tx {index} {tx_hash} not recorded: {reason}");
                serde_json::json!({"index": index, "txHash": format!("{tx_hash}"),
                                   "outcome": "not-recorded", "reason": reason})
            }
            onchain::BlockTxOutcome::NotReached(reason) => {
                not_reached += 1;
                eprintln!("tx {index} {tx_hash} not reached: {reason}");
                serde_json::json!({"index": index, "txHash": format!("{tx_hash}"),
                                   "outcome": "not-reached", "reason": reason})
            }
        };
        rows.push(row);
    }
    let summary = serde_json::json!({
        "block": args.block,
        "transactions": outcomes.len(),
        "recorded": recorded,
        "notRecorded": not_recorded,
        "notReached": not_reached,
        "rows": rows,
    });
    let summary_path = out_dir.join(format!("block-{}.json", args.block));
    std::fs::write(&summary_path, serde_json::to_string_pretty(&summary)?)
        .with_context(|| format!("cannot write {}", summary_path.display()))?;
    eprintln!(
        "block {}: {} transaction(s): {recorded} recorded, {not_recorded} not recorded, \
         {not_reached} not reached; ledger at {}",
        args.block,
        outcomes.len(),
        summary_path.display()
    );
    Ok(())
}

/// One-line rendering of a per-address source-resolution outcome.
fn describe_source(outcome: &onchain::SourceOutcome) -> String {
    use onchain::SourceOutcome as O;
    match outcome {
        O::Mapped {
            contract_name,
            source_files,
            full,
            has_hash,
            prefix_match,
            deployed_len,
            ast,
            storage_layout,
        } => format!(
            "mapped as {contract_name} ({source_files} source file(s)); {}: \
             recompiled code matches the first {prefix_match} of {deployed_len} deployed bytes; \
             source map, {}, {}",
            if *full {
                "full match"
            } else if *has_hash {
                "partial match, the metadata hash differs"
            } else {
                "partial match, the code has no metadata hash"
            },
            if *ast { "AST" } else { "no AST" },
            if *storage_layout {
                "storage layout"
            } else {
                "no storage layout"
            }
        ),
        O::NotVerified => "no usable verified source".to_string(),
        O::LocalMapped {
            contract,
            source_files,
            caveat,
            ..
        } => {
            let mut text = format!(
                "local source {contract} ({source_files} source file(s)); its compiled code is \
                the deployed code"
            );
            if let Some(caveat) = caveat {
                text.push_str(&format!(", {caveat}"));
            }
            text
        }
        O::LocalUnmatched { compared, notes } => {
            let mut text = format!(
                "NO LOCAL SOURCE: none of the {compared} compiled contract(s) in the local \
                 sources has the deployed code"
            );
            for note in notes {
                text.push_str(&format!("; {note}"));
            }
            text
        }
        O::LocalAmbiguous { contracts } => format!(
            "NO LOCAL SOURCE: {} contracts have the deployed code equally ({}), so none is used",
            contracts.len(),
            contracts.join(", ")
        ),
        O::LocalChain { chain_id } => format!(
            "not looked up on Sourcify: chain {chain_id} is a local development chain \
             (name the project with --local-sources)"
        ),
        O::LookupCapped { limit } => format!(
            "not looked up on Sourcify: {limit} address(es) already were (--max-source-lookups)"
        ),
        O::BytecodeMismatch {
            reason,
            prefix_match,
            recompiled_len,
            deployed_len,
            kept,
        } => format!(
            "RECOMPILE DOES NOT DESCRIBE THE DEPLOYED CODE \
             ({reason}; common prefix {prefix_match} B; recompiled {recompiled_len} B, \
             deployed {deployed_len} B) — {}",
            if *kept {
                "kept anyway (--allow-source-mismatch): source lines may be wrong"
            } else {
                "dropped"
            }
        ),
        O::RecompileFailed { reason, solc } => {
            if solc.is_empty() {
                format!("source unavailable: {reason}")
            } else {
                format!("source unavailable (solc `{solc}`): {reason}")
            }
        }
        O::Initcode { bytes } => format!(
            "contract-creation initcode ({bytes} bytes), keyed by its keccak256; no deployed code to verify"
        ),
        O::NoCode => "no code at the target block (EOA or self-destructed)".to_string(),
    }
}

/// Resolve the effective JSON-RPC endpoint:
///   1. `--rpc-url` if given on the CLI.
///   2. `CODETRACER_EVM_RECORDER_RPC_URL` env var.
///   3. An error.  There is no default endpoint on purpose: which endpoint
///      is used decides whether the archive reads this route depends on are
///      served at all, so it is the caller's measured choice and not a
///      value this binary should pick for them.
fn resolve_rpc_url(cli_rpc_url: Option<String>) -> Result<String> {
    if let Some(url) = cli_rpc_url.filter(|u| !u.trim().is_empty()) {
        return Ok(url);
    }
    if let Ok(value) = std::env::var(ENV_RPC_URL)
        && !value.trim().is_empty()
    {
        return Ok(value);
    }
    Err(eyre::eyre!(
        "no JSON-RPC endpoint specified: pass --rpc-url <URL> (or set {ENV_RPC_URL}). \
         The endpoint must serve ARCHIVE state at the target block's parent; it does \
         not need any debug_* or trace_* method."
    ))
}

// ---------------------------------------------------------------------------
// `record` implementation
// ---------------------------------------------------------------------------

/// Execute the `record` subcommand.
async fn record(args: RecordArgs) -> Result<()> {
    let source_path = args
        .solidity_file
        .canonicalize()
        .with_context(|| format!("source file not found: {}", args.solidity_file.display()))?;

    if recording_disabled() {
        eprintln!(
            "{ENV_DISABLED} is set; skipping trace recording (no output written, Anvil not spawned)."
        );
        return Ok(());
    }

    let out_dir_path = resolve_out_dir(args.out_dir.clone(), args.trace_dir.clone())?;
    let out_dir = &out_dir_path;
    std::fs::create_dir_all(out_dir)
        .with_context(|| format!("cannot create output dir: {}", out_dir.display()))?;

    // Pure-Yul (.yul) files take a different compile path: solc's
    // `--strict-assembly` mode rejects the `--combined-json` invocation
    // used for Solidity files, so we shell out to a dedicated
    // assembly-mode invocation, synthesize a runtime source map from
    // the resulting `--asm-json` document, and run the recorder
    // pipeline with no ABI dispatch (calls go through with empty
    // calldata) and no Solidity AST or storage layout.  See
    // `yul_compile.rs` for the asm-json -> SourceMap conversion.
    let is_yul = source_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("yul"))
        .unwrap_or(false);
    if is_yul {
        return record_yul(args, &source_path, out_dir).await;
    }

    // -----------------------------------------------------------------------
    // 1. Compile the Solidity file with solc
    // -----------------------------------------------------------------------
    let solc_cmd = std::env::var("SOLC_PATH").unwrap_or_else(|_| "solc".to_string());
    let compile_output = Command::new(&solc_cmd)
        .args([
            "--combined-json",
            "abi,bin,bin-runtime,srcmap,srcmap-runtime,storage-layout,ast,metadata",
            "--no-cbor-metadata",
            source_path.to_str().unwrap(),
        ])
        .output()
        .with_context(|| format!("failed to run solc ({})", solc_cmd))?;

    if !compile_output.status.success() {
        return Err(eyre::eyre!(
            "solc compilation failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&compile_output.stdout),
            String::from_utf8_lossy(&compile_output.stderr)
        ));
    }

    let compiled_json_str = String::from_utf8(compile_output.stdout.clone())
        .context("solc output is not valid UTF-8")?;
    let compiled: serde_json::Value =
        serde_json::from_str(&compiled_json_str).context("solc output is not valid JSON")?;

    // Parse the Solidity AST for local variable extraction.
    // The combined-json output includes AST data in a "sources" key that
    // SolidityAst::from_combined_json knows how to parse.
    let solidity_ast = SolidityAst::from_combined_json(
        &compiled_json_str,
        codetracer_evm_recorder::locals::CompilerSettings::InMetadata,
    )
    .context("failed to parse Solidity AST from solc output")?;

    // -----------------------------------------------------------------------
    // 2. Select the contract to deploy
    //
    // solc --combined-json keys look like "path/to/File.sol:ContractName".
    // Prefer `--contract`, then a deployable contract named like the file,
    // then the only deployable contract. Several remaining candidates are
    // an error that lists them.
    // -----------------------------------------------------------------------
    let contracts = compiled["contracts"]
        .as_object()
        .ok_or_else(|| eyre::eyre!("unexpected solc output: missing 'contracts' object"))?;

    let file_stem = source_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Contract");

    let (contract_key, contract_json) =
        select_contract(contracts, &compiled, &source_path, args.contract.as_deref())?;

    // Extract the contract name for use as the recorder's program label.
    let contract_name = contract_key.split(':').next_back().unwrap_or(file_stem);

    let deploy_bytecode_hex = contract_json["bin"]
        .as_str()
        .ok_or_else(|| eyre::eyre!("missing 'bin' in contract JSON for {}", contract_key))?;

    if contract_json["bin-runtime"].as_str().is_none() {
        return Err(eyre::eyre!(
            "missing 'bin-runtime' in contract JSON for {}",
            contract_key
        ));
    }
    if contract_json["srcmap-runtime"].as_str().is_none() {
        return Err(eyre::eyre!(
            "missing 'srcmap-runtime' in contract JSON for {}",
            contract_key
        ));
    }

    // Every source of the compilation, in solc's numbering: the source
    // map's file_index is that number, so a missing import would attribute
    // the imported file's steps to whichever file happened to sit at 0.
    let CompilationSources {
        names: source_names,
        paths: source_paths,
        contents: source_contents,
    } = compilation_sources_in_solc_order(&compiled, &source_path)?;

    // Artifacts for every contract solc emitted, so CREATE / CALL /
    // DELEGATECALL frames can switch maps with the code that is running.
    // Contracts whose bytecode still holds a library placeholder are kept
    // as undecoded entries and skipped unless a frame actually needs them.
    let mut compiled_contracts = compiled_contracts_from_json(contracts, &compiled["sources"])?;
    attach_immutable_references(
        &solc_cmd,
        &source_names,
        &source_contents,
        &mut compiled_contracts,
    )?;

    // -----------------------------------------------------------------------
    // 3. Determine which function to call
    //
    // The ABI is an array of objects with "type" (function/constructor/event).
    // solc --combined-json outputs the ABI as a JSON array directly in the
    // value (not as a JSON-encoded string), so we accept both forms for
    // forward compatibility.
    // We look for a function matching `args.function`, then fall back to the
    // first non-constructor function.
    // -----------------------------------------------------------------------
    let abi_value = &contract_json["abi"];
    let abi: Vec<serde_json::Value> = if let Some(s) = abi_value.as_str() {
        // Older solc versions serialise the ABI as a JSON string inside the
        // combined-json output. Parse it.
        serde_json::from_str(s).context("failed to parse ABI JSON string")?
    } else if let Some(arr) = abi_value.as_array() {
        // Modern solc versions embed the ABI array directly.
        arr.clone()
    } else {
        return Err(eyre::eyre!(
            "missing or unexpected 'abi' format in contract JSON for {}",
            contract_key
        ));
    };

    // Build the canonical function signature (`name(t1,t2,...)`) from
    // the ABI entry so we can compute the correct selector AND
    // auto-encode default arguments for simple primitive parameter
    // lists.  This lets the CLI invoke parameterised functions like
    // `setValue(uint256)` directly from a fixture, which is required
    // to drive access-control failure paths (e.g. the `onlyOwner`
    // modifier test) where the wrapped function takes a parameter.
    let (call_signature, encoded_args) =
        build_call_signature_and_args(&abi, args.function.as_deref())?;
    eprintln!(
        "Calling function: {} on contract {}",
        call_signature, contract_name
    );

    let selector = &alloy::primitives::keccak256(call_signature.as_bytes())[..4];
    let mut call_input = Vec::with_capacity(4 + encoded_args.len());
    call_input.extend_from_slice(selector);
    call_input.extend_from_slice(&encoded_args);

    // Determine constructor arguments (encode them if needed)
    let constructor_args = encode_constructor_args(&abi, contract_name)?;

    // -----------------------------------------------------------------------
    // 4. Spin up a local Anvil node
    //
    // `--steps-tracing` is required for debug_traceTransaction to return
    // non-empty structLogs in Foundry/Anvil >= 1.5.0.
    // -----------------------------------------------------------------------
    let anvil = codetracer_evm_recorder::anvil_node::spawn(
        alloy::node_bindings::Anvil::new().arg("--steps-tracing"),
    )?;
    let rpc_url = anvil.endpoint();

    let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);
    let accounts = provider.get_accounts().await?;
    let deploy_from = accounts[0];

    // Resolve the caller address for the function-call transaction.
    //
    // The deploy transaction always runs from `accounts[0]` (so the
    // contract's `owner = msg.sender` constructors pin the owner to a
    // stable, well-known address).  The function-call transaction's
    // caller is whatever `--from` was set to, defaulting to the deploy
    // account.  Passing a different address from anvil's pre-funded
    // accounts lets test fixtures hit access-control failure paths
    // (e.g. the `onlyOwner` modifier in `Modifier.sol`).
    let call_from: Address = match args.from.as_deref() {
        Some(s) => Address::from_str(s)
            .with_context(|| format!("--from is not a valid 0x-prefixed hex address: {s}"))?,
        None => deploy_from,
    };

    // -----------------------------------------------------------------------
    // 5. Deploy the contract
    // -----------------------------------------------------------------------
    let deploy_data = {
        let mut bytes = alloy::hex::decode(deploy_bytecode_hex)
            .context("invalid deploy bytecode hex from solc")?;
        // Append ABI-encoded constructor arguments if any
        bytes.extend_from_slice(&constructor_args);
        alloy::primitives::Bytes::from(bytes)
    };

    let deploy_tx = alloy::rpc::types::TransactionRequest::default()
        .from(deploy_from)
        .with_deploy_code(deploy_data);

    let deploy_pending = provider
        .send_transaction(deploy_tx)
        .await
        .context("failed to send deploy transaction")?;
    let deploy_receipt = deploy_pending
        .get_receipt()
        .await
        .context("failed to get deploy receipt")?;
    let contract_address = deploy_receipt
        .contract_address
        .ok_or_else(|| eyre::eyre!("deploy transaction produced no contract address"))?;

    eprintln!("Deployed {} at {}", contract_name, contract_address);

    // -----------------------------------------------------------------------
    // 6. Call the target function
    //
    // We deliberately set an explicit `gas_limit` so anvil mines the
    // transaction even when it reverts.  Without `gas` set, alloy's
    // `send_transaction` runs `eth_estimateGas` first; on a reverting
    // call (`require(false, "...")`, `revert("...")`, panics)
    // estimation fails and the JSON-RPC call returns an error before
    // the transaction is ever included in a block — so no
    // `debug_traceTransaction` data is available, and the recorder
    // cannot capture the structlog up to the REVERT opcode.
    //
    // By pinning `gas_limit` to the block gas limit we let anvil
    // include the transaction; the receipt comes back with
    // `status == false`, but the structlog is fully populated and we
    // can surface the revert reason as an `EventLogKind::Error`
    // io_event (see step 7 / 9 below).  This matches the cross-recorder
    // expectation captured in the
    // `test_require_revert_failing_path_emits_error_event` test.
    // -----------------------------------------------------------------------
    let call_value = parse_value_wei(&args.value)
        .with_context(|| format!("--value is not a valid wei amount: {}", args.value))?;
    let call_tx = alloy::rpc::types::TransactionRequest::default()
        .from(call_from)
        .to(contract_address)
        .with_input(alloy::primitives::Bytes::from(call_input))
        .value(call_value)
        .gas_limit(30_000_000);

    let call_pending = provider
        .send_transaction(call_tx)
        .await
        .context("failed to send function call transaction")?;
    let call_receipt = call_pending
        .get_receipt()
        .await
        .context("failed to get function call receipt")?;
    let tx_hash = call_receipt.transaction_hash;
    let tx_succeeded = call_receipt.status();

    eprintln!(
        "Transaction: {:?} (status={})",
        tx_hash,
        if tx_succeeded { "ok" } else { "reverted" }
    );

    // -----------------------------------------------------------------------
    // 7. Fetch debug_traceTransaction structlogs
    // -----------------------------------------------------------------------
    let frame = trace_fetcher::fetch_struct_logs(&rpc_url, tx_hash)
        .await
        .context("failed to fetch structlogs via debug_traceTransaction")?;

    let struct_logs = trace_fetcher::extract_struct_logs(&frame);

    eprintln!("Fetched {} struct log entries", struct_logs.len());

    if struct_logs.is_empty() {
        return Err(eyre::eyre!(
            "debug_traceTransaction returned no structlogs — \
             ensure anvil was started with --steps-tracing"
        ));
    }

    // -----------------------------------------------------------------------
    // 8. Copy every compilation source into the trace directory
    //
    // The db-backend resolves source paths from trace_paths.json relative to
    // the trace workdir. By writing and copying the source files into
    // out_dir we ensure the path remains valid even when the caller moves
    // the trace around.  Each source gets its own path under the output
    // folder, including imports that live outside the recorded file.
    // -----------------------------------------------------------------------
    copy_compilation_sources(out_dir, &source_paths)?;
    let source_filename = source_path
        .file_name()
        .ok_or_else(|| eyre::eyre!("source path has no filename component"))?;

    // -----------------------------------------------------------------------
    // 9. Process through the recorder and write trace output
    //
    // `metadata.program` carries the source-file path the user passed in
    // (per cross-recorder convention captured in
    // `metacraft-specs/policies/recorder-test-requirements.md` §1), NOT
    // the contract name.  Pre-2026-05 the EVM recorder labelled the
    // trace with `contract_name` — that was an EVM-only deviation from
    // the path-as-program convention used by the PHP / Ruby / Python /
    // Cardano / TON recorders, and surfaced as the
    // `test_control_flow_metadata_program_is_source_path` bug.
    // -----------------------------------------------------------------------
    let program_label = source_path.to_string_lossy();
    let mut recorder =
        EvmRecorder::new(&program_label, out_dir).context("failed to create EvmRecorder")?;
    recorder
        .initialize()
        .context("failed to initialize EvmRecorder")?;

    // Register the entry contract's runtime artifacts, then every CREATE
    // initcode and every CALL / DELEGATECALL / STATICCALL target the
    // structlogs actually ran.  Unknown addresses stay unregistered: the
    // multi-contract recorder then emits no step for them rather than
    // attributing their PCs to a known file.
    let mut registry = ContractRegistry::new();
    let compiled_entry = compiled_contracts
        .iter()
        .find(|c| c.key == *contract_key)
        .ok_or_else(|| {
            eyre::eyre!("compiled artifacts missing for entry contract {contract_name}")
        })?;
    if !compiled_entry.decoded {
        return Err(eyre::eyre!(
            "entry contract {contract_name} has unlinked library bytecode and cannot be recorded"
        ));
    }
    let entry_artifacts =
        compiled_entry.runtime_artifacts(&source_paths, &source_contents, Some(&solidity_ast))?;
    registry.register(contract_address, entry_artifacts);
    let mut frame_sources = FrameSources {
        contracts: &compiled_contracts,
        source_paths: &source_paths,
        source_contents: &source_contents,
        solidity_ast: &solidity_ast,
        created: created_contracts(&compiled["sources"]),
        reported: Default::default(),
    };
    // The constructor may have created contracts that the function calls. When
    // two contracts have the same code, only the constructor's own run tells
    // which one is at which address.
    if has_contracts_with_one_code(&compiled_contracts) {
        let deployment =
            trace_fetcher::fetch_struct_logs(&rpc_url, deploy_receipt.transaction_hash)
                .await
                .context("failed to fetch the structlogs of the deployment")?;
        let mut before = ContractRegistry::new();
        // No address that code can name: a call to the zero address must not
        // find the constructor.
        let constructor = Address::from_word(alloy::primitives::keccak256(
            "the constructor of the deployment",
        ));
        before.register(constructor, frame_sources.creation(compiled_entry)?);
        register_executed_frames(
            &mut before,
            &mut frame_sources,
            constructor,
            trace_fetcher::extract_struct_logs(&deployment),
            &provider,
        )
        .await?;
        for (address, artifacts) in before.into_deployed() {
            if registry.get(&address).is_none() {
                registry.register(address, artifacts);
            }
        }
    }
    register_executed_frames(
        &mut registry,
        &mut frame_sources,
        contract_address,
        struct_logs,
        &provider,
    )
    .await?;

    // Arrays and structs are shown whole, so load the elements that the
    // function doesn't touch: the constructor may have written them.
    let before_call = call_receipt
        .block_number
        .unwrap_or_default()
        .saturating_sub(1);
    let mut initial_storage = Vec::new();
    for (address, slot) in storage_state::slots_to_load(struct_logs, &registry) {
        let value = provider
            .get_storage_at(address, slot)
            .number(before_call)
            .await
            .with_context(|| format!("eth_getStorageAt failed for {address} slot {slot}"))?;
        initial_storage.push(((address, slot), value));
    }
    recorder.set_initial_storage(initial_storage);

    recorder
        .record_from_structlog_multi_contract(struct_logs, &registry, contract_address)
        .context("recorder failed to process structlogs")?;

    // -----------------------------------------------------------------------
    // 9b. Surface revert reason for failed transactions
    //
    // For a reverting tx (`require(false, "msg")`, `revert("msg")`,
    // `Panic(uint256)`, custom errors, ...) `frame.failed` is true and
    // `frame.return_value` carries the ABI-encoded revert payload.  We
    // decode the payload and emit an `EventLogKind::Error` io_event so
    // consumers see the reason alongside the partial structlog (the
    // structlog is already faithfully captured up to the REVERT
    // opcode by step 9 above).
    //
    // Without this step the .ct bundle would still be produced but the
    // user would have no way to tell *why* the transaction reverted —
    // they'd only see execution stop mid-function.  The
    // `test_require_revert_failing_path_emits_error_event` test pins
    // this contract.
    // -----------------------------------------------------------------------
    if frame.failed || !tx_succeeded {
        // Build a custom-error registry from the contract ABI so
        // typed `revert Foo(arg1, arg2)` payloads surface as
        // `Foo(name1=val1, name2=val2)` instead of opaque hex.
        let registry = revert_decode::CustomErrorRegistry::from_abi(&abi);
        let decoded = revert_decode::decode_revert_with_registry(&frame.return_value, &registry);
        eprintln!(
            "Transaction reverted: {} ({})",
            decoded.message, decoded.kind
        );
        recorder.register_revert(decoded.kind, &decoded.message);
    }

    recorder
        .finalize()
        .context("failed to finalize EvmRecorder")?;

    eprintln!("Trace written to {}", out_dir.display());
    eprintln!("  {}", source_filename.to_string_lossy());

    Ok(())
}

/// Pure-Yul recorder path.
///
/// Mirrors [`record`] but with a dedicated compile + dispatch
/// pipeline:
///
///   1. Compile via `solc --strict-assembly --bin --asm-json` (see
///      `yul_compile.rs`).
///   2. Spin up a transient anvil node with `--steps-tracing`.
///   3. Deploy the constructor bytecode (the outer `object` that
///      copies the runtime to memory and RETURNs it).
///   4. Fetch the deployed runtime bytecode via `eth_getCode` -- this
///      is what executes for every call regardless of calldata, and
///      what the synthesized source map is indexed against.
///   5. Send a single transaction with empty calldata (Yul has no
///      ABI dispatcher and no selector).
///   6. Run the EVM recorder with the synthesized source map and
///      `None` for the Solidity AST / storage layout.
///
/// The strict pin in
/// `tests/test_programs_via_ct_print_full.rs::test_yul_pure_via_ct_print_full`
/// asserts that Yul function calls (`function foo(...) -> r`) surface
/// as nested call frames via the source map's [in]/[out] jump-type
/// markers, and that the on-chain return value matches the
/// arithmetic the Yul program performs.
async fn record_yul(args: RecordArgs, source_path: &Path, out_dir: &Path) -> Result<()> {
    // -----------------------------------------------------------------------
    // 1. Compile the Yul source file with solc --strict-assembly
    // -----------------------------------------------------------------------
    let solc_cmd = std::env::var("SOLC_PATH").unwrap_or_else(|_| "solc".to_string());
    let yul_out = yul_compile::compile_yul(&solc_cmd, source_path)?;

    let source_contents = std::fs::read_to_string(source_path)
        .with_context(|| format!("failed to read source file: {}", source_path.display()))?;

    // The Yul object name is the file stem (matches the
    // `object "Name" { ... }` declaration by convention).  Used as
    // the contract label in stderr breadcrumbs.
    let object_name = source_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("YulObject");

    // -----------------------------------------------------------------------
    // 2. Spin up a local Anvil node
    // -----------------------------------------------------------------------
    let anvil = codetracer_evm_recorder::anvil_node::spawn(
        alloy::node_bindings::Anvil::new().arg("--steps-tracing"),
    )?;
    let rpc_url = anvil.endpoint();

    let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);
    let accounts = provider.get_accounts().await?;
    let deploy_from = accounts[0];

    let call_from: Address = match args.from.as_deref() {
        Some(s) => Address::from_str(s)
            .with_context(|| format!("--from is not a valid 0x-prefixed hex address: {s}"))?,
        None => deploy_from,
    };

    eprintln!("Calling Yul object {object_name} (no ABI dispatcher; empty calldata)");

    // -----------------------------------------------------------------------
    // 3. Deploy the contract
    // -----------------------------------------------------------------------
    let deploy_data = alloy::primitives::Bytes::from(yul_out.deploy_bytecode.clone());
    let deploy_tx = alloy::rpc::types::TransactionRequest::default()
        .from(deploy_from)
        .with_deploy_code(deploy_data);

    let deploy_pending = provider
        .send_transaction(deploy_tx)
        .await
        .context("failed to send Yul deploy transaction")?;
    let deploy_receipt = deploy_pending
        .get_receipt()
        .await
        .context("failed to get Yul deploy receipt")?;
    let contract_address = deploy_receipt
        .contract_address
        .ok_or_else(|| eyre::eyre!("Yul deploy transaction produced no contract address"))?;

    eprintln!("Deployed Yul object {object_name} at {contract_address}");

    // -----------------------------------------------------------------------
    // 4. Fetch the deployed runtime bytecode
    //
    // Pure-Yul objects don't expose `bin-runtime` from solc's
    // assembly mode (`solc --strict-assembly --bin-runtime` is
    // rejected with `not supported in assembler mode`), so we read
    // the deployed bytecode straight off the chain.  This is what
    // the synthesized source map is indexed against.
    // -----------------------------------------------------------------------
    let runtime_bytecode_bytes = provider.get_code_at(contract_address).await?;
    let runtime_bytecode: Vec<u8> = runtime_bytecode_bytes.to_vec();
    if runtime_bytecode.is_empty() {
        return Err(eyre::eyre!(
            "deployed Yul object has no runtime bytecode (eth_getCode returned 0 bytes)"
        ));
    }

    // -----------------------------------------------------------------------
    // 5. Call the contract with empty calldata
    // -----------------------------------------------------------------------
    let call_value = parse_value_wei(&args.value)
        .with_context(|| format!("--value is not a valid wei amount: {}", args.value))?;
    let call_tx = alloy::rpc::types::TransactionRequest::default()
        .from(call_from)
        .to(contract_address)
        .with_input(alloy::primitives::Bytes::new())
        .value(call_value)
        .gas_limit(30_000_000);

    let call_pending = provider
        .send_transaction(call_tx)
        .await
        .context("failed to send Yul function call transaction")?;
    let call_receipt = call_pending
        .get_receipt()
        .await
        .context("failed to get Yul function call receipt")?;
    let tx_hash = call_receipt.transaction_hash;
    let tx_succeeded = call_receipt.status();

    eprintln!(
        "Transaction: {:?} (status={})",
        tx_hash,
        if tx_succeeded { "ok" } else { "reverted" }
    );

    // -----------------------------------------------------------------------
    // 6. Fetch debug_traceTransaction structlogs
    // -----------------------------------------------------------------------
    let frame = trace_fetcher::fetch_struct_logs(&rpc_url, tx_hash)
        .await
        .context("failed to fetch structlogs via debug_traceTransaction")?;
    let struct_logs = trace_fetcher::extract_struct_logs(&frame);
    eprintln!("Fetched {} struct log entries", struct_logs.len());
    if struct_logs.is_empty() {
        return Err(eyre::eyre!(
            "debug_traceTransaction returned no structlogs -- ensure anvil was started with --steps-tracing"
        ));
    }

    // -----------------------------------------------------------------------
    // 7. Copy the source file into the trace directory
    // -----------------------------------------------------------------------
    let source_filename = source_path
        .file_name()
        .ok_or_else(|| eyre::eyre!("source path has no filename component"))?;
    copy_compilation_sources(out_dir, &[source_path.to_path_buf()])?;

    // -----------------------------------------------------------------------
    // 8. Process through the recorder and write trace output
    //
    // Pure-Yul has no Solidity AST and no storage-layout document, so
    // we pass `None` for both.  Internal-call resolution still works
    // because the source map's [in]/[out] jump-type markers drive the
    // recorder's call-frame tracking even without an AST.
    // -----------------------------------------------------------------------
    let program_label = source_path.to_string_lossy();
    let mut recorder =
        EvmRecorder::new(&program_label, out_dir).context("failed to create EvmRecorder")?;
    recorder
        .initialize()
        .context("failed to initialize EvmRecorder")?;

    // The source map is that of this object's code. Contracts it creates or
    // calls are not in the registry, so they get no steps.
    let mut registry = ContractRegistry::new();
    registry.register(
        contract_address,
        ContractArtifacts {
            name: object_name.to_string(),
            source_map: yul_out.runtime_source_map,
            pc_to_idx: codetracer_evm_recorder::source_map::build_pc_to_instruction_index(
                &runtime_bytecode,
            ),
            runtime_bytecode,
            source_paths: vec![source_path.to_path_buf()],
            source_contents: vec![source_contents],
            storage_layout: None,
            solidity_ast: None,
            source_match: None,
        },
    );
    recorder
        .record_from_structlog_multi_contract(struct_logs, &registry, contract_address)
        .context("recorder failed to process structlogs")?;

    if frame.failed || !tx_succeeded {
        let registry = revert_decode::CustomErrorRegistry::default();
        let decoded = revert_decode::decode_revert_with_registry(&frame.return_value, &registry);
        eprintln!(
            "Transaction reverted: {} ({})",
            decoded.message, decoded.kind
        );
        recorder.register_revert(decoded.kind, &decoded.message);
    }

    recorder
        .finalize()
        .context("failed to finalize EvmRecorder")?;

    eprintln!("Trace written to {}", out_dir.display());
    eprintln!("  {}", source_filename.to_string_lossy());

    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Build the canonical function call signature (e.g. `setValue(uint256)`)
/// and the ABI-encoded calldata args for the requested function.
///
/// `requested` is `None` when `--function` was omitted: the recorder then
/// defaults to `run`, or to the first non-constructor function if `run` is
/// absent. An explicit name or signature must match exactly one ABI entry.
/// For parameterised functions we synthesise sensible defaults for the
/// shapes the CLI currently encodes (see [`default_sol_value`]); anything
/// else returns an error asking the caller to provide a no-argument
/// entry-point function.
///
/// This generality matters because some test fixtures need to hit the
/// failing branch of a guarded function (e.g. an `onlyOwner` modifier
/// guarding `setValue(uint256)`) rather than wrapping it in a
/// parameterless wrapper — the failing-modifier test
/// (`test_modifier_failing_path_emits_error_event`) relies on this.
fn build_call_signature_and_args(
    abi: &[serde_json::Value],
    requested: Option<&str>,
) -> Result<(String, Vec<u8>)> {
    let entry = resolve_function_entry(abi, requested)?;
    let function_name = entry
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("<unknown>");

    let inputs: &[serde_json::Value] = entry
        .get("inputs")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[]);

    let type_list: Vec<String> = inputs.iter().map(abi_param_type).collect();
    let signature = format!("{}({})", function_name, type_list.join(","));

    let mut values = Vec::with_capacity(type_list.len());
    for (idx, ty) in type_list.iter().enumerate() {
        let parsed = parse_abi_type(ty).map_err(|e| {
            eyre::eyre!(
                "function `{}` parameter #{} has type `{}` for which the CLI \
                 cannot synthesise a default value ({e}); pass a parameterless \
                 wrapper as the entry-point",
                function_name,
                idx,
                ty
            )
        })?;
        let value = default_sol_value(&parsed).map_err(|e| {
            eyre::eyre!(
                "function `{}` parameter #{} has type `{}` for which the CLI \
                 cannot synthesise a default value ({e}); pass a parameterless \
                 wrapper as the entry-point",
                function_name,
                idx,
                ty
            )
        })?;
        values.push(value);
    }
    let encoded = alloy::dyn_abi::DynSolValue::Tuple(values).abi_encode_params();
    Ok((signature, encoded))
}

/// Canonical ABI type of one function parameter, expanding tuples.
fn abi_param_type(param: &serde_json::Value) -> String {
    let ty = param.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if ty == "tuple" || ty.starts_with("tuple[") {
        let inner = param
            .get("components")
            .and_then(|v| v.as_array())
            .map(|components| {
                components
                    .iter()
                    .map(abi_param_type)
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .unwrap_or_default();
        let suffix = ty.strip_prefix("tuple").unwrap_or("");
        format!("({inner}){suffix}")
    } else {
        ty.to_string()
    }
}

fn parse_abi_type(ty: &str) -> Result<alloy::dyn_abi::DynSolType> {
    let normalised = if ty == "address payable" {
        "address"
    } else {
        ty
    };
    alloy::dyn_abi::DynSolType::parse(normalised).map_err(|e| eyre::eyre!("{e}"))
}

/// Resolve `--function` against the contract ABI.
///
/// `None` keeps the historical default (`run`, otherwise the first
/// function). `Some` requires a unique name or an exact signature.
fn resolve_function_entry<'a>(
    abi: &'a [serde_json::Value],
    requested: Option<&str>,
) -> Result<&'a serde_json::Value> {
    let functions: Vec<&serde_json::Value> = abi
        .iter()
        .filter(|item| item.get("type").and_then(|v| v.as_str()) == Some("function"))
        .collect();

    if functions.is_empty() {
        return Err(eyre::eyre!(
            "contract ABI has no callable functions to record"
        ));
    }

    let requested = match requested {
        Some(value) => value.trim(),
        None => {
            let run_matches: Vec<_> = functions
                .iter()
                .copied()
                .filter(|item| item.get("name").and_then(|v| v.as_str()) == Some("run"))
                .collect();
            return match run_matches.as_slice() {
                [only] => Ok(*only),
                [] => {
                    let first_name = functions[0]
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let first_matches: Vec<_> = functions
                        .iter()
                        .copied()
                        .filter(|item| {
                            item.get("name").and_then(|v| v.as_str()) == Some(first_name)
                        })
                        .collect();
                    match first_matches.as_slice() {
                        [only] => Ok(*only),
                        many => Err(eyre::eyre!(
                            "function `{first_name}` is overloaded; matching signatures: {}",
                            join_signatures(many)
                        )),
                    }
                }
                many => Err(eyre::eyre!(
                    "function `run` is overloaded; matching signatures: {}",
                    join_signatures(many)
                )),
            };
        }
    };

    if requested.is_empty() {
        return Err(eyre::eyre!(
            "empty --function; available functions: {}",
            join_signatures(&functions)
        ));
    }

    if requested.contains('(') {
        let wanted = canonical_signature(requested);
        let matches: Vec<_> = functions
            .iter()
            .copied()
            .filter(|item| canonical_signature(&abi_function_signature(item)) == wanted)
            .collect();
        return match matches.as_slice() {
            [only] => Ok(*only),
            [] => Err(eyre::eyre!(
                "unknown function `{requested}`; available functions: {}",
                join_signatures(&functions)
            )),
            many => Err(eyre::eyre!(
                "function `{requested}` is ambiguous; matching signatures: {}",
                join_signatures(many)
            )),
        };
    }

    let matches: Vec<_> = functions
        .iter()
        .copied()
        .filter(|item| item.get("name").and_then(|v| v.as_str()) == Some(requested))
        .collect();
    match matches.as_slice() {
        [only] => Ok(*only),
        [] => Err(eyre::eyre!(
            "unknown function `{requested}`; available functions: {}",
            join_signatures(&functions)
        )),
        many => Err(eyre::eyre!(
            "function `{requested}` is overloaded; matching signatures: {}",
            join_signatures(many)
        )),
    }
}

fn abi_function_signature(item: &serde_json::Value) -> String {
    let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let types: Vec<String> = item
        .get("inputs")
        .and_then(|v| v.as_array())
        .map(|inputs| inputs.iter().map(abi_param_type).collect())
        .unwrap_or_default();
    format!("{}({})", name, types.join(","))
}

fn canonical_signature(signature: &str) -> String {
    signature.chars().filter(|c| !c.is_whitespace()).collect()
}

fn join_signatures(entries: &[&serde_json::Value]) -> String {
    let mut signatures: Vec<String> = entries
        .iter()
        .map(|item| abi_function_signature(item))
        .collect();
    signatures.sort();
    signatures.dedup();
    signatures.join(", ")
}

/// Parse a `--value` argument into a `U256` wei amount.
///
/// Accepts decimal (`100`) or `0x`-prefixed hex (`0x64`).  Empty
/// strings are treated as zero so the CLI default `--value 0`
/// preserves the historical no-value-attached behaviour.
fn parse_value_wei(s: &str) -> Result<alloy::primitives::U256> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(alloy::primitives::U256::ZERO);
    }
    if let Some(rest) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        Ok(alloy::primitives::U256::from_str_radix(rest, 16)
            .with_context(|| format!("invalid hex value: {s}"))?)
    } else {
        Ok(alloy::primitives::U256::from_str_radix(trimmed, 10)
            .with_context(|| format!("invalid decimal value: {s}"))?)
    }
}

/// Longest fixed array that gets a default value. A longer one is refused with
/// a message that names this limit.
const MAX_DEFAULT_FIXED_ARRAY_LEN: usize = 256;

/// Default ABI value for types the CLI can synthesise.
///
/// Scalars keep the historical defaults: `uint*` / `int*` use `7`, `bool`
/// is false, `address` is the zero address, and `bytesN` is zero.
/// Dynamic arrays default to empty after a type-only check of the element
/// type; fixed arrays default to `N` copies of the element default when
/// `N` is within [`MAX_DEFAULT_FIXED_ARRAY_LEN`].
fn default_sol_value(ty: &alloy::dyn_abi::DynSolType) -> Result<alloy::dyn_abi::DynSolValue> {
    use alloy::dyn_abi::{DynSolType, DynSolValue};
    match ty {
        DynSolType::Bool => Ok(DynSolValue::Bool(false)),
        DynSolType::Uint(bits) => Ok(DynSolValue::Uint(alloy::primitives::U256::from(7), *bits)),
        DynSolType::Int(bits) => {
            let value = alloy::primitives::I256::try_from(7i64)
                .map_err(|e| eyre::eyre!("cannot build default int value: {e}"))?;
            Ok(DynSolValue::Int(value, *bits))
        }
        DynSolType::Address => Ok(DynSolValue::Address(alloy::primitives::Address::ZERO)),
        DynSolType::FixedBytes(size) => Ok(DynSolValue::FixedBytes(
            alloy::primitives::B256::ZERO,
            *size,
        )),
        DynSolType::Array(inner) => {
            default_type_supported(inner)?;
            Ok(DynSolValue::Array(Vec::new()))
        }
        DynSolType::FixedArray(inner, len) => {
            if *len > MAX_DEFAULT_FIXED_ARRAY_LEN {
                return Err(eyre::eyre!(
                    "fixed array length {len} exceeds the default-value limit of {MAX_DEFAULT_FIXED_ARRAY_LEN}"
                ));
            }
            let element = default_sol_value(inner)?;
            Ok(DynSolValue::FixedArray(vec![element; *len]))
        }
        other => Err(eyre::eyre!("unsupported type `{other}`")),
    }
}

/// Check that a type can receive a default value.
///
/// Dynamic arrays only need the element type to be supported: the default
/// is empty, so the length of an inner fixed array does not matter.
fn default_type_supported(ty: &alloy::dyn_abi::DynSolType) -> Result<()> {
    use alloy::dyn_abi::DynSolType;
    match ty {
        DynSolType::Bool
        | DynSolType::Uint(_)
        | DynSolType::Int(_)
        | DynSolType::Address
        | DynSolType::FixedBytes(_) => Ok(()),
        DynSolType::Array(inner) | DynSolType::FixedArray(inner, _) => {
            default_type_supported(inner)
        }
        other => Err(eyre::eyre!("unsupported type `{other}`")),
    }
}

/// Select the compiled contract to deploy.
///
/// `--contract` wins when given. Otherwise a deployable contract named
/// like the source file is used, then the only deployable contract.
/// Contracts of the recorded file come before those of its imports: an
/// import may hold a contract with the name of the recorded file.
/// Interfaces, libraries, and abstract contracts are skipped. Several
/// remaining candidates produce an error that lists them.
fn select_contract<'a>(
    contracts: &'a serde_json::Map<String, serde_json::Value>,
    compiled: &serde_json::Value,
    recorded_file: &Path,
    requested: Option<&str>,
) -> Result<(&'a String, &'a serde_json::Value)> {
    let kinds = contract_kinds_from_ast(compiled);
    let mut deployable: Vec<(&String, &serde_json::Value)> = contracts
        .iter()
        .filter(|(key, json)| contract_is_deployable(key, json, &kinds))
        .collect();
    deployable.sort_by(|a, b| contract_name_of(a.0).cmp(contract_name_of(b.0)));

    if let Some(name) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        // The full path of a file names one contract, even when another
        // file's path ends in the same way.
        let mut matches: Vec<(&String, &serde_json::Value)> = contracts
            .iter()
            .filter(|(key, _)| contract_is_exactly(key, name, recorded_file))
            .collect();
        if matches.is_empty() {
            matches = contracts
                .iter()
                .filter(|(key, _)| contract_matches_request(key, name))
                .collect();
        }
        match matches.as_slice() {
            [found] => {
                if contract_is_deployable(found.0, found.1, &kinds) {
                    return Ok(*found);
                }
                return Err(eyre::eyre!(
                    "contract `{name}` is not deployable (interfaces, libraries, \
                     and abstract contracts cannot be recorded); deployable contracts: {}",
                    list_contract_names(&deployable)
                ));
            }
            [] => {
                return Err(eyre::eyre!(
                    "unknown contract `{name}`; deployable contracts: {}",
                    list_contract_names(&deployable)
                ));
            }
            many => {
                return Err(eyre::eyre!(
                    "contract `{name}` is ambiguous; matching contracts: {}",
                    list_contract_names(many)
                ));
            }
        }
    }

    let in_recorded_file: Vec<_> = deployable
        .iter()
        .copied()
        .filter(|(key, _)| {
            resolve_solc_source_path(contract_file_of(key), recorded_file)
                .is_ok_and(|path| path == recorded_file)
        })
        .collect();
    if !in_recorded_file.is_empty() {
        deployable = in_recorded_file;
    }
    let file_stem = recorded_file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Contract");

    if let Some(found) = deployable
        .iter()
        .copied()
        .find(|(key, _)| contract_name_of(key) == file_stem)
    {
        return Ok(found);
    }

    match deployable.as_slice() {
        [only] => Ok(*only),
        [] => Err(eyre::eyre!(
            "no deployable contracts found in solc output \
             (interfaces, libraries, and abstract contracts cannot be recorded)"
        )),
        many => Err(eyre::eyre!(
            "several deployable contracts and none named `{file_stem}`; \
             pass --contract <NAME>. Candidates: {}",
            list_contract_names(many)
        )),
    }
}

fn contract_name_of(key: &str) -> &str {
    key.split(':').next_back().unwrap_or(key)
}

fn contract_file_of(key: &str) -> &str {
    key.rsplit_once(':').map(|(file, _)| file).unwrap_or(key)
}

/// `file:Name` label used in diagnostics and in `--contract file:Name`.
fn contract_label(key: &str) -> String {
    let file = contract_file_of(key);
    let name = contract_name_of(key);
    let base = Path::new(file)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(file);
    format!("{base}:{name}")
}

/// Whether `requested` is the whole `file:Name` of the contract `key`, as
/// solc writes it or as a path that leads to the same file.
fn contract_is_exactly(key: &str, requested: &str, recorded_file: &Path) -> bool {
    if key == requested {
        return true;
    }
    let Some((file, name)) = requested.rsplit_once(':') else {
        return false;
    };
    name == contract_name_of(key)
        && Path::new(file).canonicalize().is_ok_and(|wanted| {
            resolve_solc_source_path(contract_file_of(key), recorded_file)
                .is_ok_and(|path| path == wanted)
        })
}

fn contract_matches_request(key: &str, requested: &str) -> bool {
    if requested.contains(':') {
        key == requested
            || key.ends_with(&format!("/{requested}"))
            || key.ends_with(&format!("\\{requested}"))
            || contract_label(key) == requested
    } else {
        contract_name_of(key) == requested
    }
}

/// The candidates of an error message, each written so that `--contract`
/// accepts it: with the file's name, or its path when two would look alike.
fn list_contract_names(contracts: &[(&String, &serde_json::Value)]) -> String {
    let labels: Vec<String> = contracts
        .iter()
        .map(|(key, _)| contract_label(key))
        .collect();
    contracts
        .iter()
        .zip(&labels)
        .map(|((key, _), label)| {
            if labels.iter().filter(|other| *other == label).count() > 1 {
                key.as_str()
            } else {
                label.as_str()
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn contract_is_deployable(
    key: &str,
    json: &serde_json::Value,
    kinds: &std::collections::HashMap<String, ContractKind>,
) -> bool {
    if let Some(kind) = kinds.get(key)
        && (kind.abstract_contract || kind.kind != "contract")
    {
        return false;
    }
    json.get("bin")
        .and_then(|v| v.as_str())
        .is_some_and(|bin| !bin.is_empty())
}

#[derive(Debug, Clone)]
struct ContractKind {
    kind: String,
    abstract_contract: bool,
}

fn contract_kinds_from_ast(
    compiled: &serde_json::Value,
) -> std::collections::HashMap<String, ContractKind> {
    let mut kinds = std::collections::HashMap::new();
    let Some(sources) = compiled.get("sources").and_then(|v| v.as_object()) else {
        return kinds;
    };
    for (file, source) in sources {
        let Some(nodes) = source
            .get("AST")
            .and_then(|ast| ast.get("nodes"))
            .and_then(|v| v.as_array())
        else {
            continue;
        };
        for node in nodes {
            if node.get("nodeType").and_then(|v| v.as_str()) != Some("ContractDefinition") {
                continue;
            }
            let Some(name) = node.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            kinds.insert(
                format!("{file}:{name}"),
                ContractKind {
                    kind: node
                        .get("contractKind")
                        .and_then(|v| v.as_str())
                        .unwrap_or("contract")
                        .to_string(),
                    abstract_contract: node
                        .get("abstract")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                },
            );
        }
    }
    kinds
}

/// Encode default constructor arguments for well-known patterns.
///
/// Solidity constructors with primitive arguments are ABI-encoded as packed
/// 32-byte big-endian integers. This function handles the common pattern of a
/// single `uint256` argument (e.g. `constructor(uint256 a)`) by providing a
/// sensible default value (`10`).
///
/// For constructors with no arguments or unknown/complex signatures, an empty
/// byte slice is returned and deployment proceeds without extra calldata.
///
/// # Limitations
///
/// Full ABI encoding for arbitrary constructor signatures is outside the scope
/// of the CLI. If the contract's constructor requires non-trivial arguments,
/// encoding will fail with a descriptive error.
fn encode_constructor_args(abi: &[serde_json::Value], contract_name: &str) -> Result<Vec<u8>> {
    // Find the constructor entry in the ABI, if any.
    let constructor = abi
        .iter()
        .find(|item| item.get("type").and_then(|v| v.as_str()) == Some("constructor"));

    let constructor = match constructor {
        None => return Ok(vec![]), // no constructor => no args needed
        Some(c) => c,
    };

    let inputs = constructor
        .get("inputs")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[]);

    if inputs.is_empty() {
        return Ok(vec![]); // default (no-arg) constructor
    }

    // For a single uint256 argument we use a default value of 10,
    // which matches the canonical flow-test contract pattern.
    if inputs.len() == 1 {
        let type_str = inputs[0].get("type").and_then(|v| v.as_str()).unwrap_or("");
        if parse_abi_type(type_str)
            .ok()
            .is_some_and(|ty| matches!(ty, alloy::dyn_abi::DynSolType::Uint(_)))
        {
            // ABI-encode a single uint256(10): 32-byte big-endian
            let mut encoded = vec![0u8; 32];
            encoded[31] = 10;
            return Ok(encoded);
        }
    }

    Err(eyre::eyre!(
        "constructor for {} has {} argument(s) with types that the CLI cannot \
         automatically encode. Please simplify the constructor or provide a \
         no-argument factory function.",
        contract_name,
        inputs.len()
    ))
}

// ---------------------------------------------------------------------------
// Multi-source / multi-contract artifacts for `record`
// ---------------------------------------------------------------------------

/// One contract emitted by `solc --combined-json`.
struct CompiledContract {
    /// Combined-json key, `"path/to/File.sol:ContractName"`.
    key: String,
    name: String,
    creation_bytecode: Vec<u8>,
    runtime_bytecode: Vec<u8>,
    creation_source_map: SourceMap,
    runtime_source_map: SourceMap,
    storage_layout: Option<StorageLayout>,
    /// Runtime immutable ranges `(start, length)` from solc, empty when the
    /// contract has none. Used to match deployed code whose immutables were
    /// filled in at construction.
    immutables: Vec<(usize, usize)>,
    /// False when the hex still contains a library placeholder `__$...$__`
    /// or otherwise could not be decoded. Such a contract is skipped unless
    /// it is the one being recorded.
    decoded: bool,
}

impl CompiledContract {
    fn runtime_artifacts(
        &self,
        source_paths: &[PathBuf],
        source_contents: &[String],
        solidity_ast: Option<&SolidityAst>,
    ) -> Result<ContractArtifacts> {
        artifacts_from_code(
            &self.name,
            &self.runtime_bytecode,
            self.runtime_source_map.clone(),
            source_paths,
            source_contents,
            self.storage_layout.clone(),
            solidity_ast,
        )
    }

    fn creation_artifacts(
        &self,
        source_paths: &[PathBuf],
        source_contents: &[String],
        solidity_ast: Option<&SolidityAst>,
    ) -> Result<ContractArtifacts> {
        artifacts_from_code(
            &self.name,
            &self.creation_bytecode,
            self.creation_source_map.clone(),
            source_paths,
            source_contents,
            self.storage_layout.clone(),
            solidity_ast,
        )
    }
}

fn artifacts_from_code(
    name: &str,
    bytecode: &[u8],
    source_map: SourceMap,
    source_paths: &[PathBuf],
    source_contents: &[String],
    storage_layout: Option<StorageLayout>,
    solidity_ast: Option<&SolidityAst>,
) -> Result<ContractArtifacts> {
    Ok(ContractArtifacts {
        name: name.to_string(),
        source_map,
        runtime_bytecode: bytecode.to_vec(),
        pc_to_idx: source_map::build_pc_to_instruction_index(bytecode),
        source_paths: source_paths.to_vec(),
        source_contents: source_contents.to_vec(),
        storage_layout,
        solidity_ast: solidity_ast.cloned(),
        source_match: None,
    })
}

/// Every source of a compilation, in the order of solc's source ids.
struct CompilationSources {
    /// The names solc uses, as in the `file:Name` keys of its contracts.
    names: Vec<String>,
    paths: Vec<PathBuf>,
    contents: Vec<String>,
}

impl CompilationSources {
    fn only(path: &Path) -> Result<Self> {
        let contents = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read source file: {}", path.display()))?;
        Ok(Self {
            names: vec![path.to_string_lossy().into_owned()],
            paths: vec![path.to_path_buf()],
            contents: vec![contents],
        })
    }
}

/// Sources of the compilation, ordered by solc's source id.
///
/// Combined-json `sources.<path>.id` is the `file_index` the source map
/// uses.  A compilation with imports therefore has more than one entry,
/// and the recorded file is not necessarily id 0.
fn compilation_sources_in_solc_order(
    compiled: &serde_json::Value,
    main_source: &Path,
) -> Result<CompilationSources> {
    let Some(sources) = compiled.get("sources").and_then(|v| v.as_object()) else {
        return CompilationSources::only(main_source);
    };

    let mut by_id: Vec<(u64, String)> = sources
        .iter()
        .filter_map(|(path, s)| {
            s.get("id")
                .and_then(|v| v.as_u64())
                .map(|id| (id, path.clone()))
        })
        .collect();
    if by_id.is_empty() {
        // solc 0.8.19 and older omit `sources.<path>.id`. `sourceList` is
        // the source-map order on those releases.
        if let Some(list) = compiled.get("sourceList").and_then(|v| v.as_array()) {
            by_id = list
                .iter()
                .enumerate()
                .filter_map(|(id, v)| v.as_str().map(|p| (id as u64, p.to_string())))
                .collect();
        }
    }
    if by_id.is_empty() {
        if sources.len() > 1 {
            return Err(eyre::eyre!(
                "solc combined-json listed {} sources but neither source ids nor sourceList; \
                 refusing to record only {}",
                sources.len(),
                main_source.display()
            ));
        }
        return CompilationSources::only(main_source);
    }
    by_id.sort_by_key(|(id, _)| *id);

    let mut source_paths = Vec::with_capacity(by_id.len());
    let mut source_contents = Vec::with_capacity(by_id.len());
    for (_, key) in &by_id {
        let path = resolve_solc_source_path(key, main_source)?;
        let contents = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read source file: {}", path.display()))?;
        source_paths.push(path);
        source_contents.push(contents);
    }
    Ok(CompilationSources {
        names: by_id.into_iter().map(|(_, name)| name).collect(),
        paths: source_paths,
        contents: source_contents,
    })
}

fn resolve_solc_source_path(key: &str, main_source: &Path) -> Result<PathBuf> {
    let candidate = PathBuf::from(key);
    if candidate.is_absolute() && candidate.exists() {
        return candidate
            .canonicalize()
            .with_context(|| format!("source file not found: {}", candidate.display()));
    }
    // solc names sources relative to the working directory (or `--base-path`).
    // Resolving the bare file name beside the recorded file turns
    // `src/lib/Lib.sol` into `src/Lib.sol` when both exist.
    if candidate.exists() {
        return candidate
            .canonicalize()
            .with_context(|| format!("source file not found: {}", candidate.display()));
    }
    if let Some(parent) = main_source.parent() {
        let joined = parent.join(&candidate);
        if joined.exists() {
            return joined
                .canonicalize()
                .with_context(|| format!("source file not found: {}", joined.display()));
        }
    }
    Err(eyre::eyre!(
        "compilation source {key} could not be resolved from {}",
        main_source.display()
    ))
}

fn compiled_contracts_from_json(
    contracts: &serde_json::Map<String, serde_json::Value>,
    sources: &serde_json::Value,
) -> Result<Vec<CompiledContract>> {
    let mut out = Vec::new();
    for (key, contract_json) in contracts {
        let name = key.split(':').next_back().unwrap_or(key).to_string();
        let creation_hex = contract_json["bin"].as_str().unwrap_or("");
        let runtime_hex = contract_json["bin-runtime"].as_str().unwrap_or("");
        if creation_hex.is_empty() && runtime_hex.is_empty() {
            continue;
        }
        // An unused import can still emit a contract that calls a public
        // library. solc leaves `__$...$__` in that bytecode until the
        // library is linked; decoding every contract up front would abort
        // a recording that never runs the unused one.
        let placeholder = bytecode_has_library_placeholder(creation_hex)
            || bytecode_has_library_placeholder(runtime_hex);
        let creation_bytecode = if creation_hex.is_empty() || placeholder {
            Vec::new()
        } else {
            alloy::hex::decode(creation_hex).unwrap_or_default()
        };
        let runtime_bytecode = if runtime_hex.is_empty() || placeholder {
            Vec::new()
        } else {
            alloy::hex::decode(runtime_hex).unwrap_or_default()
        };
        let decoded = !placeholder
            && (creation_hex.is_empty() || !creation_bytecode.is_empty())
            && (runtime_hex.is_empty() || !runtime_bytecode.is_empty());
        if !decoded {
            out.push(CompiledContract {
                key: key.clone(),
                name,
                creation_bytecode: Vec::new(),
                runtime_bytecode: Vec::new(),
                creation_source_map: SourceMap::parse(""),
                runtime_source_map: SourceMap::parse(""),
                storage_layout: None,
                immutables: Vec::new(),
                decoded: false,
            });
            continue;
        }
        if creation_bytecode.is_empty() && runtime_bytecode.is_empty() {
            continue;
        }
        let creation_source_map =
            SourceMap::parse(contract_json["srcmap"].as_str().unwrap_or_default());
        let runtime_source_map =
            SourceMap::parse(contract_json["srcmap-runtime"].as_str().unwrap_or_default());
        let storage_layout_json = &contract_json["storage-layout"];
        let mut storage_layout: Option<StorageLayout> = if storage_layout_json.is_null()
            || storage_layout_json.as_object().is_none_or(|o| o.is_empty())
        {
            None
        } else {
            serde_json::from_value(storage_layout_json.clone()).ok()
        };
        if let Some(layout) = storage_layout.as_mut() {
            layout.qualify_equal_names(sources);
        }
        out.push(CompiledContract {
            key: key.clone(),
            name,
            creation_bytecode,
            runtime_bytecode,
            creation_source_map,
            runtime_source_map,
            storage_layout,
            immutables: Vec::new(),
            decoded: true,
        });
    }
    Ok(out)
}

/// The list of the copies that an earlier recording made in an output folder,
/// with a [`copy_mark`] of each, so that they can be told from files of the
/// user.
const SOURCE_COPIES: &str = ".codetracer-source-copies.json";

/// What tells a copy that the recorder made from any other file: its contents,
/// and what this file system says about the file itself. The second part can't
/// be known in advance, so a list that came with somebody else's project never
/// fits a file here. A copy that was edited, moved or restored doesn't fit
/// either, and is kept. The number of the file system is left out, because it
/// can change when that is mounted again.
fn copy_mark(file: &Path, contents: &[u8]) -> std::io::Result<String> {
    let metadata = file.symlink_metadata()?;
    #[cfg(unix)]
    let itself = {
        use std::os::unix::fs::MetadataExt;
        format!(
            "{}:{}.{:09}",
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec()
        )
    };
    #[cfg(windows)]
    let itself = {
        use std::os::windows::fs::MetadataExt;
        format!(
            "{}:{}",
            metadata.creation_time(),
            metadata.last_write_time()
        )
    };
    Ok(format!(
        "{itself}:{:#x}",
        alloy::primitives::keccak256(contents)
    ))
}

/// Copy every compilation source into `out_dir`, preserving the path of
/// each import relative to the recorded file's directory.
///
/// The folder may be the project itself, so nothing of the user's is
/// overwritten: a source that already is where its copy would go stays as it
/// is, and any other file there is replaced only when it is an unchanged copy
/// from an earlier recording. Otherwise this is an error, and nothing at all
/// is copied.
fn copy_compilation_sources(out_dir: &Path, source_paths: &[PathBuf]) -> Result<()> {
    let root = out_dir
        .canonicalize()
        .with_context(|| format!("output folder not found: {}", out_dir.display()))?;
    let list = root.join(SOURCE_COPIES);
    if list.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
        return Err(eyre::eyre!("{} is a link", list.display()));
    }
    let mut copies: std::collections::BTreeMap<String, String> = std::fs::read(&list)
        .ok()
        .and_then(|json| serde_json::from_slice(&json).ok())
        .unwrap_or_default();

    let mut to_write = Vec::new();
    for (path, relative) in source_paths.iter().zip(unique_copy_relatives(source_paths)) {
        let contents = std::fs::read(path)
            .with_context(|| format!("failed to read source file: {}", path.display()))?;
        let dest = root.join(&relative);
        let refuse = |why: &str| {
            eyre::eyre!(
                "refusing to copy the source {} to {}: {why}, or choose another output folder.",
                path.display(),
                dest.display()
            )
        };
        // A link among the folders above it could lead out of the output folder.
        let existing = dest
            .ancestors()
            .skip(1)
            .find(|folder| folder.symlink_metadata().is_ok());
        let inside = existing
            .and_then(|folder| folder.canonicalize().ok())
            .is_some_and(|folder| folder.starts_with(&root));
        if !dest.starts_with(&root) || !inside {
            return Err(refuse("that is outside the output folder. Remove the link"));
        }
        let name = relative.to_string_lossy().into_owned();
        if dest.symlink_metadata().is_ok() {
            // Also true for a link to the source, and for a second name of it.
            if dest.canonicalize().ok() == path.canonicalize().ok() {
                continue;
            }
            let there = std::fs::read(&dest).map_err(|e| {
                refuse(&format!(
                    "something is there that can't be read ({e}). Remove it"
                ))
            })?;
            if there == contents {
                continue;
            }
            let is_link = dest.symlink_metadata().is_ok_and(|m| m.is_symlink());
            let mark = copy_mark(&dest, &there).ok();
            if is_link || mark.is_none() || copies.get(&name) != mark.as_ref() {
                return Err(refuse(
                    "a different file is there, and it is not known to be an unchanged copy \
                    from an earlier recording. If it is an old copy, delete it",
                ));
            }
        }
        to_write.push((name, dest, contents));
    }
    if to_write.is_empty() {
        return Ok(());
    }
    for (name, dest, contents) in &to_write {
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("cannot create source copy directory: {}", parent.display())
            })?;
        }
        // A new file in its place, so that another name of the old one keeps
        // its contents.
        if dest.symlink_metadata().is_ok() {
            std::fs::remove_file(dest)
                .with_context(|| format!("cannot replace source copy: {}", dest.display()))?;
        }
        std::fs::write(dest, contents)
            .with_context(|| format!("failed to write source copy: {}", dest.display()))?;
        let mark = copy_mark(dest, contents)
            .with_context(|| format!("cannot read source copy: {}", dest.display()))?;
        copies.insert(name.clone(), mark);
    }
    // A new file here too: the old one could have another name elsewhere.
    if list.symlink_metadata().is_ok() {
        std::fs::remove_file(&list)
            .with_context(|| format!("cannot replace {}", list.display()))?;
    }
    std::fs::write(&list, serde_json::to_vec_pretty(&copies)?)
        .with_context(|| format!("cannot write {}", list.display()))
}

/// Relative paths under the output folder, one per source, never leaving it.
/// Files that share a basename (`../a/IERC20.sol` and `../b/IERC20.sol`) keep
/// the directories that distinguish them.
fn unique_copy_relatives(source_paths: &[PathBuf]) -> Vec<PathBuf> {
    let canonical: Vec<PathBuf> = source_paths
        .iter()
        .map(|p| p.canonicalize().unwrap_or_else(|_| p.clone()))
        .collect();
    let ancestor = common_ancestor(&canonical);
    canonical
        .iter()
        .map(|path| {
            let relative = ancestor
                .as_ref()
                .and_then(|base| path.strip_prefix(base).ok())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| {
                    path.file_name()
                        .map(PathBuf::from)
                        .unwrap_or_else(|| PathBuf::from("source.sol"))
                });
            sanitize_relative(&relative)
        })
        .collect()
}

/// The deepest folder that holds all `paths`.
fn common_ancestor(paths: &[PathBuf]) -> Option<PathBuf> {
    let mut iter = paths.iter();
    let mut ancestor = iter.next()?.parent()?.to_path_buf();
    for path in iter {
        while !path.starts_with(&ancestor) {
            if !ancestor.pop() {
                return None;
            }
        }
    }
    if ancestor.as_os_str().is_empty() {
        None
    } else {
        Some(ancestor)
    }
}

fn sanitize_relative(relative: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in relative.components() {
        match component {
            std::path::Component::Normal(part) => out.push(part),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => out.push("__up"),
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {}
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("source.sol")
    } else {
        out
    }
}

/// The contracts whose creation code `initcode` starts with. More than one
/// when they have the same code.
fn match_creation_contracts<'a>(
    initcode: &[u8],
    contracts: &'a [CompiledContract],
) -> Vec<&'a CompiledContract> {
    let mut found: Vec<&CompiledContract> = contracts
        .iter()
        .filter(|c| {
            c.decoded
                && !c.creation_bytecode.is_empty()
                && initcode.starts_with(&c.creation_bytecode)
        })
        .collect();
    let longest = found.iter().map(|c| c.creation_bytecode.len()).max();
    found.retain(|c| Some(c.creation_bytecode.len()) == longest);
    found
}

/// The contracts whose runtime code is `code`. More than one when they have
/// the same code.
fn match_runtime_contracts<'a>(
    code: &[u8],
    contracts: &'a [CompiledContract],
) -> Vec<&'a CompiledContract> {
    // Deployed code with immutables differs from solc's runtime image.
    // Reuse the on-chain comparison, which masks those ranges first.
    let code_len = codetracer_evm_recorder::source_fetcher::strip_cbor_metadata_len(code);
    let metadata = &code[code_len..];
    contracts
        .iter()
        .filter(|c| {
            if !c.decoded || c.runtime_bytecode.is_empty() {
                return false;
            }
            c.runtime_bytecode == code
                || onchain::deployed_code_matches_recompile(
                    &c.runtime_bytecode,
                    metadata,
                    code,
                    &c.immutables,
                )
                || onchain::deployed_code_matches_recompile(
                    &c.runtime_bytecode,
                    &[],
                    code,
                    &c.immutables,
                )
        })
        .collect()
}

/// Whether two contracts can't be told apart by their code.
fn has_contracts_with_one_code(contracts: &[CompiledContract]) -> bool {
    contracts.iter().enumerate().any(|(i, a)| {
        a.decoded
            && !a.runtime_bytecode.is_empty()
            && contracts[i + 1..]
                .iter()
                .any(|b| b.runtime_bytecode == a.runtime_bytecode)
    })
}

/// Which contract each `new` expression of a compilation creates: the
/// `file:Name` key by the expression's file index and offset.
fn created_contracts(sources: &serde_json::Value) -> HashMap<(i32, i32), String> {
    fn walk(
        node: &serde_json::Value,
        file: &str,
        contracts: &mut HashMap<u64, String>,
        creations: &mut Vec<((i32, i32), u64)>,
    ) {
        match node {
            serde_json::Value::Array(nodes) => {
                for node in nodes {
                    walk(node, file, contracts, creations);
                }
            }
            serde_json::Value::Object(fields) => {
                match fields.get("nodeType").and_then(|t| t.as_str()) {
                    Some("ContractDefinition") => {
                        if let (Some(id), Some(name)) = (node["id"].as_u64(), node["name"].as_str())
                        {
                            contracts.insert(id, format!("{file}:{name}"));
                        }
                    }
                    Some("FunctionCall") => {
                        // The code of `(new X)(...)` begins at the parenthesis.
                        let mut called = &node["expression"];
                        loop {
                            called = match called["nodeType"].as_str() {
                                Some("FunctionCallOptions") => &called["expression"],
                                Some("TupleExpression") => &called["components"][0],
                                _ => break,
                            };
                        }
                        // `offset:length:file`
                        let mut place = node["src"]
                            .as_str()
                            .unwrap_or_default()
                            .split(':')
                            .map(|n| n.parse::<i32>().ok());
                        if let (Some(Some(offset)), Some(Some(file)), Some(id)) = (
                            place.next(),
                            place.nth(1),
                            (called["nodeType"] == "NewExpression")
                                .then(|| called["typeName"]["referencedDeclaration"].as_u64())
                                .flatten(),
                        ) {
                            creations.push(((file, offset), id));
                        }
                    }
                    _ => {}
                }
                for field in fields.values() {
                    walk(field, file, contracts, creations);
                }
            }
            _ => {}
        }
    }
    let mut contracts = HashMap::new();
    let mut creations = Vec::new();
    for (file, source) in sources.as_object().into_iter().flatten() {
        walk(&source["AST"], file, &mut contracts, &mut creations);
    }
    creations
        .into_iter()
        .filter_map(|(place, id)| Some((place, contracts.get(&id)?.clone())))
        .collect()
}

fn bytecode_has_library_placeholder(hex: &str) -> bool {
    hex.contains("__$")
}

/// Fill [`CompiledContract::immutables`] from a standard-json compile of the
/// same sources. Combined-json does not report immutable references.
///
/// The sources keep the names solc gave them, so every import resolves as it
/// did before, and contracts are matched by `file:Name`: two files may declare
/// contracts of one name with different immutables.
fn attach_immutable_references(
    solc_cmd: &str,
    source_names: &[String],
    source_contents: &[String],
    contracts: &mut [CompiledContract],
) -> Result<()> {
    if contracts.iter().all(|c| !c.decoded) {
        return Ok(());
    }
    let mut sources = serde_json::Map::new();
    for (name, contents) in source_names.iter().zip(source_contents) {
        sources.insert(name.clone(), serde_json::json!({ "content": contents }));
    }
    let input = serde_json::json!({
        "language": "Solidity",
        "sources": sources,
        "settings": {
            "metadata": { "appendCBOR": false },
            "outputSelection": {
                "*": { "*": ["evm.deployedBytecode.immutableReferences"] }
            }
        }
    });
    let mut child = Command::new(solc_cmd)
        .arg("--standard-json")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to run solc --standard-json ({solc_cmd})"))?;
    {
        use std::io::Write;
        let stdin = child
            .stdin
            .as_mut()
            .ok_or_else(|| eyre::eyre!("solc standard-json stdin missing"))?;
        stdin
            .write_all(input.to_string().as_bytes())
            .context("failed to write solc standard-json input")?;
    }
    let output = child
        .wait_with_output()
        .context("solc --standard-json did not finish")?;
    if !output.status.success() {
        return Err(eyre::eyre!(
            "solc --standard-json failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let compiled: serde_json::Value =
        serde_json::from_slice(&output.stdout).context("solc standard-json is not JSON")?;
    let Some(file_contracts) = compiled.get("contracts").and_then(|v| v.as_object()) else {
        return Ok(());
    };
    for compiled_contract in contracts.iter_mut().filter(|c| c.decoded) {
        let Some(refs) = file_contracts
            .get(contract_file_of(&compiled_contract.key))
            .and_then(|named| named.get(&compiled_contract.name))
            .and_then(|entry| entry.pointer("/evm/deployedBytecode/immutableReferences"))
            .and_then(|v| v.as_object())
        else {
            continue;
        };
        let mut immutables = Vec::new();
        for ranges in refs.values() {
            for r in ranges.as_array().into_iter().flatten() {
                if let (Some(start), Some(length)) = (
                    r.get("start").and_then(|v| v.as_u64()),
                    r.get("length").and_then(|v| v.as_u64()),
                ) {
                    immutables.push((start as usize, length as usize));
                }
            }
        }
        compiled_contract.immutables = immutables;
    }
    Ok(())
}

fn stack_address(stack: &[alloy::primitives::U256], from_top: usize) -> Address {
    stack
        .get(stack.len().wrapping_sub(from_top))
        .map(|v| {
            let bytes = v.to_be_bytes::<32>();
            Address::from_slice(&bytes[12..])
        })
        .unwrap_or(Address::ZERO)
}

/// Finds the compiled contract behind the code that each frame runs.
struct FrameSources<'a> {
    contracts: &'a [CompiledContract],
    source_paths: &'a [PathBuf],
    source_contents: &'a [String],
    solidity_ast: &'a SolidityAst,
    /// See [`created_contracts`].
    created: HashMap<(i32, i32), String>,
    /// What was said about code that several contracts have, once for each.
    reported: std::collections::BTreeSet<String>,
}

/// Which contract a code belongs to: one, none that is known, or several,
/// with what to tell the user.
enum CodeMatch<'a> {
    One(&'a CompiledContract),
    None,
    Several(String),
}

impl<'a> CodeMatch<'a> {
    /// The artifacts that `of` makes for the one contract.
    fn artifacts(
        &self,
        of: impl Fn(&CompiledContract) -> Result<ContractArtifacts>,
    ) -> Result<Result<ContractArtifacts, Option<String>>> {
        Ok(match self {
            Self::One(contract) => Ok(of(contract)?),
            Self::None => Err(None),
            Self::Several(message) => Err(Some(message.clone())),
        })
    }
}

impl<'a> FrameSources<'a> {
    /// The one contract of `candidates`. With several, showing the lines of
    /// either would be a guess.
    fn only(&mut self, candidates: &[&'a CompiledContract], what: &str) -> CodeMatch<'a> {
        match candidates {
            [] => return CodeMatch::None,
            [one] => return CodeMatch::One(one),
            _ => {}
        }
        let names: Vec<&str> = candidates.iter().map(|c| c.key.as_str()).collect();
        let message = format!(
            "{what} is the same for {}, so its steps are not recorded",
            names.join(" and ")
        );
        if self.reported.insert(message.clone()) {
            eprintln!("warning: {message}");
        }
        CodeMatch::Several(message)
    }

    fn runtime(&self, contract: &CompiledContract) -> Result<ContractArtifacts> {
        contract.runtime_artifacts(
            self.source_paths,
            self.source_contents,
            Some(self.solidity_ast),
        )
    }

    fn creation(&self, contract: &CompiledContract) -> Result<ContractArtifacts> {
        contract.creation_artifacts(
            self.source_paths,
            self.source_contents,
            Some(self.solidity_ast),
        )
    }

    /// The contract that the CREATE at `log` creates, running in the code of
    /// `creator`. Among several with this code it is the one that the `new`
    /// expression at this place names.
    fn created_by(
        &mut self,
        log: &StructLog,
        creator: Option<&ContractArtifacts>,
    ) -> CodeMatch<'a> {
        let Some(initcode) = recorder::create_frame_initcode(Some(log)) else {
            return CodeMatch::None;
        };
        let candidates = match_creation_contracts(&initcode, self.contracts);
        if candidates.len() > 1
            && let Some(creator) = creator
            && let Some(entry) = creator
                .source_map
                .get_entry_for_pc(log.pc as usize, &creator.pc_to_idx)
            && let Some(key) = self.created.get(&(entry.file_index, entry.offset))
            && let Some(named) = candidates.iter().find(|c| c.key == *key)
        {
            return CodeMatch::One(named);
        }
        self.only(&candidates, "the code of a created contract")
    }
}

/// Register artifacts for every CREATE / CREATE2 / CALL / DELEGATECALL /
/// STATICCALL frame the structlogs entered, starting in the code registered
/// for `entry`.
///
/// CREATE frames carry the creation source map and are keyed by their step.
/// The deployed address, once CREATE returns, has the runtime map from that
/// step on, until the call that created it fails.  A call whose address has no
/// matching compilation artifact is left unregistered.
async fn register_executed_frames<P: Provider>(
    registry: &mut ContractRegistry,
    sources: &mut FrameSources<'_>,
    entry: Address,
    struct_logs: &[StructLog],
    provider: &P,
) -> Result<()> {
    /// A CREATE / CREATE2 frame, with the contract whose initcode it runs.
    struct Creation<'a>(CodeMatch<'a>);
    struct Frame<'a> {
        /// The registry key of the frame's code.
        key: Address,
        creation: Option<Creation<'a>>,
        /// How many creations there were before the frame.
        mark: usize,
    }
    let mut prev_depth = 1u64;
    let mut frames = vec![Frame {
        key: entry,
        creation: None,
        mark: 0,
    }];
    // Addresses of the contracts created so far, without those undone.
    let mut created: Vec<Address> = Vec::new();

    for (i, log) in struct_logs.iter().enumerate() {
        let Some(prev_log) = i.checked_sub(1).and_then(|p| struct_logs.get(p)) else {
            continue;
        };
        if log.depth > prev_depth {
            let (key, creation) = match prev_log.op.as_ref() {
                "CREATE" | "CREATE2" => {
                    let creator = frames.last().and_then(|frame| registry.get(&frame.key));
                    let contract = sources.created_by(prev_log, creator);
                    // Not the hash of the initcode, which another contract with
                    // this code would share.
                    let key = Address::from_word(alloy::primitives::keccak256(
                        format!("creation at step {}", i - 1).as_bytes(),
                    ));
                    let artifacts = contract.artifacts(|c| sources.creation(c))?;
                    registry.register_creation(i - 1, key, artifacts);
                    (key, Some(Creation(contract)))
                }
                "CALL" | "CALLCODE" | "DELEGATECALL" | "STATICCALL" => {
                    let address = prev_log
                        .stack
                        .as_ref()
                        .map(|s| stack_address(s, 2))
                        .unwrap_or(Address::ZERO);
                    // The node only tells what is there after the transaction.
                    if !registry.is_deployment(&address) {
                        register_runtime_if_known(registry, sources, provider, address).await?;
                    }
                    (registry.code_key(i, address), None)
                }
                _ => (Address::ZERO, None),
            };
            frames.push(Frame {
                key,
                creation,
                mark: created.len(),
            });
        } else if log.depth < prev_depth {
            // The caller's stack ends with the result of the call: zero when
            // it failed, and otherwise the new address for a creation. Frames
            // inside it that ended at the same step failed with it.
            let result = log
                .stack
                .as_ref()
                .and_then(|s| s.last())
                .copied()
                .unwrap_or_default();
            let mut ended = None;
            for _ in log.depth..prev_depth {
                ended = frames.pop();
            }
            let Some(ended) = ended else {
                continue;
            };
            if result.is_zero() {
                for address in created.drain(ended.mark..) {
                    registry.undo_deployment(i, address);
                }
            } else if let Some(Creation(contract)) = ended.creation {
                let contract = match contract {
                    // No compiled constructor is this one, as for a proxy that
                    // assembly builds. The code it returned can still be known.
                    CodeMatch::None if prev_log.op == "RETURN" => {
                        let code = recorder::decode_revert_opcode_payload(
                            prev_log.stack.as_deref(),
                            prev_log.memory.as_ref(),
                        );
                        let candidates = match_runtime_contracts(&code, sources.contracts);
                        sources.only(&candidates, "the code of a created contract")
                    }
                    contract => contract,
                };
                let artifacts = contract.artifacts(|c| sources.runtime(c))?;
                let address = stack_address(&[result], 1);
                registry.register_deployment(i, address, artifacts);
                created.push(address);
            }
        }
        prev_depth = log.depth;
    }

    Ok(())
}

async fn register_runtime_if_known<P: Provider>(
    registry: &mut ContractRegistry,
    sources: &mut FrameSources<'_>,
    provider: &P,
    address: Address,
) -> Result<()> {
    if address == Address::ZERO || registry.get(&address).is_some() {
        return Ok(());
    }
    let code = provider
        .get_code_at(address)
        .await
        .with_context(|| format!("eth_getCode failed for {address}"))?;
    let candidates = match_runtime_contracts(code.as_ref(), sources.contracts);
    match sources.only(&candidates, &format!("the code at {address}")) {
        CodeMatch::One(compiled) => registry.register(address, sources.runtime(compiled)?),
        CodeMatch::None => {}
        CodeMatch::Several(reason) => registry.register_unknown(address, reason),
    }
    Ok(())
}
