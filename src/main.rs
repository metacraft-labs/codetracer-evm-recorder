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

use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;

use alloy::network::TransactionBuilder;
use alloy::primitives::Address;
use alloy::providers::Provider;
use alloy::providers::ProviderBuilder;
use clap::{Parser, Subcommand};
use eyre::{Context, Result};

use codetracer_evm_recorder::onchain;
use codetracer_evm_recorder::recorder::EvmRecorder;
use codetracer_evm_recorder::revert_decode;
use codetracer_evm_recorder::solidity_ast::SolidityAst;
use codetracer_evm_recorder::source_map::SourceMap;
use codetracer_evm_recorder::storage_layout::StorageLayout;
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
        "{} executed step(s) resolved to verified source and {} to a disassembly listing",
        recording.steps_on_source, recording.steps_on_listing,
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
            } else {
                "partial match, the metadata hash differs"
            },
            if *ast { "AST" } else { "no AST" },
            if *storage_layout {
                "storage layout"
            } else {
                "no storage layout"
            }
        ),
        O::NotVerified => "no usable verified source".to_string(),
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
            "abi,bin,bin-runtime,srcmap-runtime,storage-layout,ast",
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
    let solidity_ast = SolidityAst::from_combined_json(&compiled_json_str)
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
        select_contract(contracts, &compiled, file_stem, args.contract.as_deref())?;

    // Extract the contract name for use as the recorder's program label.
    let contract_name = contract_key.split(':').next_back().unwrap_or(file_stem);

    let deploy_bytecode_hex = contract_json["bin"]
        .as_str()
        .ok_or_else(|| eyre::eyre!("missing 'bin' in contract JSON for {}", contract_key))?;

    let runtime_bytecode_hex = contract_json["bin-runtime"].as_str().ok_or_else(|| {
        eyre::eyre!(
            "missing 'bin-runtime' in contract JSON for {}",
            contract_key
        )
    })?;

    let source_map_raw = contract_json["srcmap-runtime"].as_str().ok_or_else(|| {
        eyre::eyre!(
            "missing 'srcmap-runtime' in contract JSON for {}",
            contract_key
        )
    })?;

    let storage_layout_json = &contract_json["storage-layout"];

    // Parse source map
    let source_map = SourceMap::parse(source_map_raw);

    // Parse storage layout (may be absent for contracts with no storage)
    let storage_layout: Option<StorageLayout> = if storage_layout_json.is_null()
        || storage_layout_json.as_object().is_none_or(|o| o.is_empty())
    {
        None
    } else {
        serde_json::from_value(storage_layout_json.clone())
            .context("failed to parse storage-layout from solc output")
            .ok()
    };

    // Decode bytecode bytes
    let runtime_bytecode = alloy::hex::decode(runtime_bytecode_hex)
        .context("invalid runtime bytecode hex from solc")?;

    // Read the source file content for the recorder
    let source_contents = std::fs::read_to_string(&source_path)
        .with_context(|| format!("failed to read source file: {}", source_path.display()))?;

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
    // 8. Copy the source file into the trace directory
    //
    // The db-backend resolves source paths from trace_paths.json relative to
    // the trace workdir. By writing and copying the source file into
    // out_dir we ensure the path remains valid even when the caller moves
    // the trace around.
    // -----------------------------------------------------------------------
    let source_filename = source_path
        .file_name()
        .ok_or_else(|| eyre::eyre!("source path has no filename component"))?;
    let source_copy_path = out_dir.join(source_filename);
    std::fs::copy(&source_path, &source_copy_path).with_context(|| {
        format!(
            "failed to copy source file into trace dir: {} -> {}",
            source_path.display(),
            source_copy_path.display()
        )
    })?;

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

    let source_path_ref: &Path = source_path.as_path();
    recorder
        .record_from_structlog(
            struct_logs,
            &source_map,
            &runtime_bytecode,
            &[source_path_ref],
            &[source_contents.as_str()],
            storage_layout.as_ref(),
            Some(&solidity_ast),
        )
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
    let source_copy_path = out_dir.join(source_filename);
    std::fs::copy(source_path, &source_copy_path).with_context(|| {
        format!(
            "failed to copy source file into trace dir: {} -> {}",
            source_path.display(),
            source_copy_path.display()
        )
    })?;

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

    let source_path_ref: &Path = source_path;
    recorder
        .record_from_structlog(
            struct_logs,
            &yul_out.runtime_source_map,
            &runtime_bytecode,
            &[source_path_ref],
            &[source_contents.as_str()],
            None,
            None,
        )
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

/// Largest fixed-array length whose default value is materialised.
/// Larger arrays are refused with a limit error instead of being allocated.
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

/// Check that a type can receive a default without building its value.
///
/// Dynamic arrays only need the element type to be supported: the default
/// is empty, so a huge inner fixed array is never allocated.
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
/// Interfaces, libraries, and abstract contracts are skipped. Several
/// remaining candidates produce an error that lists them.
fn select_contract<'a>(
    contracts: &'a serde_json::Map<String, serde_json::Value>,
    compiled: &serde_json::Value,
    file_stem: &str,
    requested: Option<&str>,
) -> Result<(&'a String, &'a serde_json::Value)> {
    let kinds = contract_kinds_from_ast(compiled);
    let mut deployable: Vec<(&String, &serde_json::Value)> = contracts
        .iter()
        .filter(|(key, json)| contract_is_deployable(key, json, &kinds))
        .collect();
    deployable.sort_by(|a, b| contract_name_of(a.0).cmp(contract_name_of(b.0)));

    if let Some(name) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        let matches: Vec<(&String, &serde_json::Value)> = contracts
            .iter()
            .filter(|(key, _)| contract_matches_request(key, name))
            .collect();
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

fn list_contract_names(contracts: &[(&String, &serde_json::Value)]) -> String {
    contracts
        .iter()
        .map(|(key, _)| contract_label(key))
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
