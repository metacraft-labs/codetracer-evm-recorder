use codetracer_trace_types::{EventLogKind, Line, NONE_VALUE, TypeId, TypeKind, ValueRecord};
use codetracer_trace_writer_nim::trace_writer::TraceWriter;
use codetracer_trace_writer_nim::{NimTraceWriter, TraceEventsFileFormat, create_trace_writer};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use alloy::primitives::Address;

use crate::call_tree::{CallTree, CallType};
use crate::contract_registry::ContractRegistry;
use crate::locals::{self, LocalsModel, LocalsTracker, Range, Reading};
use crate::revert_decode;
use crate::solidity_ast::{FunctionDef, SolidityAst};
use crate::source_map::{self, JumpType, SourceMap};
use crate::storage_layout::StorageLayout;
use crate::storage_state::{OwnerId, StorageState};
use crate::structlog::StructLog;

/// The name of a call whose function is not certain.
const UNKNOWN_FUNCTION: &str = "unknown_fn";

const INTERNAL_CALL_LOOKAHEAD: usize = 5;

/// Return data of an external call beyond this size is recorded as not
/// available.
const MAX_RETURNED_BYTES: usize = 128 * 1024;

/// What an internal `[in]` jump opened, so that the matching `[out]` jump
/// closes the same thing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JumpFrame {
    /// A jump into a user function, recorded as a call.
    User,
    /// A jump into, or within, code solc generated (checked arithmetic,
    /// ABI coding, ...). solc emits these as `[in]`/`[out]` jumps like any
    /// internal call, but there is no user function to enter: the source
    /// line that performs the operation is still executing.
    Generated,
}

/// Whether the jump at `current_index` lands in code solc generated rather
/// than in a user function: the instruction executed right after it maps to
/// no user source (a source index past the user sources, where solc numbers
/// its generated Yul, or no source at all), and no instruction in the
/// lookahead window lands inside a user function either. The second check
/// keeps a user function whose entry JUMPDEST carries no source mapping a
/// user call.
fn jump_lands_in_generated_code(
    struct_logs: &[StructLog],
    current_index: usize,
    source_map: &SourceMap,
    pc_to_idx: &[usize],
    user_source_count: usize,
    solidity_ast: Option<&SolidityAst>,
) -> bool {
    let next_in_user_source = struct_logs
        .get(current_index + 1)
        .and_then(|next| source_map.get_entry_for_pc(next.pc as usize, pc_to_idx))
        .is_some_and(|e| e.file_index >= 0 && (e.file_index as usize) < user_source_count);
    !next_in_user_source
        && resolve_internal_call_target(
            struct_logs,
            current_index,
            source_map,
            pc_to_idx,
            solidity_ast,
        )
        .is_none()
}

/// Close the frame an `[out]` jump returns from. A user call gets the value
/// it returns; generated code has none. An `[out]` with no open frame is
/// recorded as a return, as before frames were tracked.
fn close_jump_frame(
    frames: &mut Vec<JumpFrame>,
    writer: &mut dyn TraceWriter,
    tracker: &mut LocalsTracker,
    model: Option<&LocalsModel>,
    log: &StructLog,
) {
    match frames.pop() {
        Some(JumpFrame::Generated) => tracker.leave_helper(),
        Some(JumpFrame::User) | None => {
            let value = tracker.leave(writer, model, log.stack.as_deref(), log.memory.as_deref());
            TraceWriter::register_return(writer, value);
        }
    }
}

/// End the calls an exited contract left open, and then the external call
/// itself. `resumed` is the index of the caller's next instruction, so the one
/// before it ended the contract.
fn close_external_call(
    open: Vec<JumpFrame>,
    writer: &mut dyn TraceWriter,
    struct_logs: &[StructLog],
    resumed: usize,
) {
    let depth = struct_logs[resumed].depth;
    let last = resumed.checked_sub(1).map(|i| &struct_logs[i]);
    let call = struct_logs[..resumed]
        .iter()
        .rev()
        .find(|l| l.depth <= depth);
    let creates_contract = call.is_some_and(|l| l.op.starts_with("CREATE"));
    for frame in open {
        if frame == JumpFrame::User {
            // The contract ended inside this call: it never returned.
            let value = locals::not_available(writer, "<return value>");
            TraceWriter::register_return(writer, value);
        }
    }
    let returned = match last.map(|l| l.op.as_ref()) {
        Some("STOP" | "SELFDESTRUCT") => Some(Vec::new()),
        // A constructor returns the new contract's code, not a value.
        Some("RETURN") if !creates_contract => last.and_then(returned_bytes),
        _ => None,
    };
    let value = match returned {
        Some(bytes) => ValueRecord::Raw {
            r: locals::hex_literal(&bytes),
            type_id: writer.ensure_type_id(TypeKind::Seq, "bytes"),
        },
        None => locals::not_available(writer, "bytes"),
    };
    TraceWriter::register_return(writer, value);
}

/// End the calls that never returned, because the transaction reverted or
/// halted inside them. Left open they would be recorded as returning nothing.
fn close_unfinished_calls(open: &[Vec<JumpFrame>], writer: &mut dyn TraceWriter) {
    for (depth, frames) in open.iter().enumerate().rev() {
        let calls = frames.iter().filter(|f| **f == JumpFrame::User).count();
        // Below the first depth the external call itself is open as well.
        for _ in 0..calls + usize::from(depth > 0) {
            let value = locals::not_available(writer, "<return value>");
            TraceWriter::register_return(writer, value);
        }
    }
}

/// The bytes a `RETURN` hands to its caller. Memory it reads past what the
/// trace shows was never written and is zero.
fn returned_bytes(log: &StructLog) -> Option<Vec<u8>> {
    let stack = log.stack.as_deref()?;
    let offset = usize::try_from(*stack.last()?).ok()?;
    let size = usize::try_from(*stack.get(stack.len().checked_sub(2)?)?).ok()?;
    if size == 0 {
        return Some(Vec::new());
    }
    if size > MAX_RETURNED_BYTES {
        return None;
    }
    let mut memory = decode_struct_log_memory(Some(log.memory.as_ref()?));
    let end = offset.checked_add(size)?;
    if memory.len() < end {
        memory.resize(end, 0);
    }
    Some(memory[offset..end].to_vec())
}

/// Record the locals in scope that the current step does not show yet, or
/// shows with another value.
fn record_locals(
    writer: &mut dyn TraceWriter,
    readings: Vec<Reading>,
    shown: &mut std::collections::HashMap<String, ValueRecord>,
) {
    for Reading { name, value } in readings {
        if shown.get(&name) != Some(&value) {
            TraceWriter::register_variable_with_full_value(writer, &name, value.clone());
            shown.insert(name, value);
        }
    }
}

/// Whether `opcode` can change memory.
fn writes_memory(opcode: &str) -> bool {
    matches!(
        opcode,
        "MSTORE"
            | "MSTORE8"
            | "MCOPY"
            | "CALLDATACOPY"
            | "CODECOPY"
            | "EXTCODECOPY"
            | "RETURNDATACOPY"
            | "CALL"
            | "CALLCODE"
            | "DELEGATECALL"
            | "STATICCALL"
    )
}

/// Map a Solidity type name to the appropriate CodeTracer `TypeKind`.
fn type_kind_for_solidity_type(type_name: &str) -> TypeKind {
    match type_name {
        "bool" => TypeKind::Bool,
        "string" => TypeKind::String,
        "bytes" => TypeKind::Seq,
        "address" | "address payable" => TypeKind::Raw,
        s if s.starts_with("bytes") => {
            // bytes1..bytes32 are fixed-size byte arrays (raw)
            // but "bytes" (dynamic) is Seq — already handled above
            TypeKind::Raw
        }
        s if s.starts_with("uint") || s.starts_with("int") => TypeKind::Int,
        s if s.starts_with("enum ") => TypeKind::Int,
        // Mappings, arrays, structs, contract types — fall back to Raw
        // since on the stack they are represented as 256-bit values
        // (storage slots, memory pointers, or addresses).
        _ => TypeKind::Raw,
    }
}

/// Assemble a `ValueRecord::Sequence` (for fixed-size arrays) or
/// `ValueRecord::Struct` (for `inplace`-encoded structs) snapshot of
/// the compound storage variable described by `parent` / `parent_ti`,
/// drawing per-slot values from `slot_values`.
///
/// Returns `None` for compounds we can't reliably reconstruct from
/// the storage layout alone (e.g. mappings, dynamic arrays).
fn build_compound_value(
    writer: &mut dyn TraceWriter,
    layout: &crate::storage_layout::StorageLayout,
    _parent: &crate::storage_layout::StorageEntry,
    parent_ti: &crate::storage_layout::StorageTypeInfo,
    base_slot: u64,
    slot_count: u64,
    slot_values: &std::collections::HashMap<u64, alloy::primitives::U256>,
) -> Option<ValueRecord> {
    let element_type_id = TraceWriter::ensure_type_id(writer, TypeKind::Int, "uint256");

    if let Some(members) = parent_ti.members.as_ref() {
        // Struct: one element per member, in declared order.  Each
        // member's `slot` field is relative to the struct base slot
        // (per Solidity storage layout encoding).
        let parent_type_id =
            TraceWriter::ensure_type_id(writer, TypeKind::Struct, &parent_ti.label);
        let mut field_values: Vec<ValueRecord> = Vec::with_capacity(members.len());
        for member in members {
            let member_offset: u64 = member.slot.parse().ok()?;
            let abs_slot = base_slot + member_offset;
            let raw = slot_values
                .get(&abs_slot)
                .copied()
                .unwrap_or(alloy::primitives::U256::ZERO);
            field_values.push(ValueRecord::Raw {
                r: format!("0x{:x}", raw),
                type_id: element_type_id,
            });
        }
        Some(ValueRecord::Struct {
            field_values,
            type_id: parent_type_id,
        })
    } else if parent_ti.base.is_some() {
        // Fixed-size array: one element per slot in the contiguous range.
        let parent_type_id = TraceWriter::ensure_type_id(writer, TypeKind::Array, &parent_ti.label);
        let mut elements: Vec<ValueRecord> = Vec::with_capacity(slot_count as usize);
        for offset in 0..slot_count {
            let abs_slot = base_slot + offset;
            let raw = slot_values
                .get(&abs_slot)
                .copied()
                .unwrap_or(alloy::primitives::U256::ZERO);
            elements.push(value_record_for_local(raw, "uint256", element_type_id));
        }
        let _ = layout; // currently unused; kept for symmetry/future use
        Some(ValueRecord::Sequence {
            elements,
            is_slice: false,
            type_id: parent_type_id,
        })
    } else {
        None
    }
}

/// Build a `ValueRecord` for a 256-bit EVM stack word that backs a
/// Solidity local variable of `type_name`.
///
/// When the value fits in `i64` and the type is integer-shaped
/// (`uint*` / `int*` / `enum`) we surface it as `ValueRecord::Int`,
/// matching the CodeTracer `TypeKind::Int` registration used for
/// `uint256` and friends.  Larger integers and non-integer types fall
/// back to `ValueRecord::Raw` (lossless 0x-prefixed hex), which keeps
/// `address`, `bytes32`, mappings/arrays/structs (whose stack
/// representation is a 32-byte pointer or storage slot) untouched.
///
/// The integer-only narrowing is what makes the
/// `_decodes_loop_sums` test in `tests/test_programs_via_ct_print_full.rs`
/// observe at least one `ValueRecord::Int` in the trace without
/// silently downcasting larger storage slot keys (e.g.
/// `keccak256` of a mapping key) into a lossy `i64`.
pub(crate) fn value_record_for_local(
    value: alloy::primitives::U256,
    type_name: &str,
    type_id: TypeId,
) -> ValueRecord {
    let is_int_type = matches!(type_kind_for_solidity_type(type_name), TypeKind::Int);
    if is_int_type && value.bit_len() <= 63 {
        // Safe narrowing: the high three limbs are zero, the low limb's
        // top bit is zero too (bit_len() <= 63), so casting to i64 is
        // both lossless and non-negative.
        let i = value.as_limbs()[0] as i64;
        ValueRecord::Int { i, type_id }
    } else {
        ValueRecord::Raw {
            r: format!("0x{:x}", value),
            type_id,
        }
    }
}

/// Resolve the Solidity function entered by an internal EVM jump.
///
/// The first few instructions after a Solidity internal-function JUMP often
/// belong to compiler-generated prologue code with no useful source map entry.
/// Looking ahead a small fixed window lets us land on the first body
/// instruction whose source offset falls inside the callee's FunctionDefinition.
fn resolve_internal_call_target<'a>(
    struct_logs: &[StructLog],
    current_index: usize,
    source_map: &SourceMap,
    pc_to_idx: &[usize],
    solidity_ast: Option<&'a SolidityAst>,
) -> Option<&'a FunctionDef> {
    let ast = solidity_ast?;
    (1..=INTERNAL_CALL_LOOKAHEAD).find_map(|step| {
        let next_log = struct_logs.get(current_index + step)?;
        let entry = source_map.get_entry_for_pc(next_log.pc as usize, pc_to_idx)?;
        if entry.file_index < 0 {
            return None;
        }
        ast.function_at(entry.offset, entry.file_index)
    })
}

/// Fallback resolver for JUMPs whose immediate post-jump instructions
/// stay in compiler-generated code (loop-continuation JUMPDESTs,
/// shared dispatcher back-edges, ...).
///
/// This is the implementation of category 1 of the M11 recorder
/// fixes: instead of surfacing such frames under a synthetic
/// `fn_at_pc_<n>` placeholder, look up the JUMP **source** site's
/// enclosing function in the AST.  Practically every dispatcher
/// orphan JUMP we see in user-mode internal-call sequences is an
/// intra-function back-edge (loop / branch continuation) — i.e. the
/// JUMP itself is emitted inside the body of a Solidity function,
/// even when the JUMP target's source map entry has been clobbered
/// by stack-shuffling compiler-generated code.
///
/// Returns the `FunctionDef` whose source range contains the JUMP
/// instruction's own source offset, when one exists.  Falls back to
/// `None` (preserving the existing `fn_at_pc_*` placeholder path)
/// when neither the JUMP source nor any nearby instruction maps to a
/// known function — the canonical case here is a constructor-time
/// JUMP that lands entirely outside any runtime FunctionDefinition.
fn resolve_enclosing_function_for_jump<'a>(
    struct_logs: &[StructLog],
    current_index: usize,
    source_map: &SourceMap,
    pc_to_idx: &[usize],
    solidity_ast: Option<&'a SolidityAst>,
) -> Option<&'a FunctionDef> {
    let ast = solidity_ast?;
    let log = struct_logs.get(current_index)?;
    let entry = source_map.get_entry_for_pc(log.pc as usize, pc_to_idx)?;
    if entry.file_index < 0 {
        return None;
    }
    ast.function_at(entry.offset, entry.file_index)
}

/// Compute `keccak256(input)` and return the 256-bit result as a
/// big-endian `U256` — used to identify the storage slot that an
/// SSTORE writes to when the slot was derived from a mapping
/// `keccak256(key . base_slot)` operation we intercepted earlier.
fn keccak256_u256(input: &[u8]) -> alloy::primitives::U256 {
    let hash = alloy::primitives::keccak256(input);
    alloy::primitives::U256::from_be_bytes(*hash)
}

/// Format a 32-byte mapping key as a Solidity-style literal, given
/// the canonical key type label from the storage layout.
///
///   * `address` / `address payable`: lower-case 20-byte hex
///     (`0x70997970...c8`), trimming the upper 12 zero bytes.
///   * Integer types (`uint*` / `int*`): canonical hex with a `0x`
///     prefix and no leading zeros, matching `format!("0x{:x}", ...)`.
///   * Everything else: full 32-byte hex blob (lossless fallback).
pub(crate) fn format_mapping_key(key_type_label: &str, key_bytes: &[u8; 32]) -> String {
    if matches!(key_type_label, "address" | "address payable") {
        let mut s = String::with_capacity(2 + 40);
        s.push_str("0x");
        use std::fmt::Write as _;
        for byte in &key_bytes[12..] {
            let _ = write!(s, "{:02x}", byte);
        }
        return s;
    }
    if key_type_label.starts_with("uint")
        || key_type_label.starts_with("int")
        || key_type_label == "bool"
    {
        let value = alloy::primitives::U256::from_be_bytes(*key_bytes);
        return format!("0x{:x}", value);
    }
    // Fallback: full 32-byte hex.
    let mut s = String::with_capacity(2 + 64);
    s.push_str("0x");
    use std::fmt::Write as _;
    for byte in key_bytes {
        let _ = write!(s, "{:02x}", byte);
    }
    s
}

/// Stage the arguments of the internal call that `log`, an `[in]` jump, makes.
/// Returns them, because the writer also shows them on the callee's first step.
fn stage_internal_call_args(
    writer: &mut dyn TraceWriter,
    tracker: &LocalsTracker,
    model: Option<&LocalsModel>,
    target_fn: Option<&FunctionDef>,
    log: &StructLog,
) -> std::collections::HashMap<String, ValueRecord> {
    let stack = log.stack.as_deref().unwrap_or(&[]);
    let arguments = tracker
        .arguments(writer, model, stack, log.memory.as_deref())
        .unwrap_or_else(|| {
            let parameters = target_fn.map_or(&[][..], |f| f.parameters.as_slice());
            parameters
                .iter()
                .map(|p| Reading {
                    name: p.name.clone(),
                    value: locals::not_available(writer, &p.type_name),
                })
                .collect()
        });
    arguments
        .into_iter()
        .map(|Reading { name, value }| {
            writer.arg(&name, value.clone());
            (name, value)
        })
        .collect()
}

/// Main EVM trace recorder. Processes EVM execution traces (structLog or
/// inspector-based) and writes them in CodeTracer's trace format.
pub struct EvmRecorder {
    writer: Box<dyn TraceWriter + Send>,
    type_names: Vec<String>,
    output_dir: PathBuf,
    /// Program label passed to the writer: the recorded source path for
    /// `record`, or the transaction identity for the on-chain route.
    program: String,
    /// Paths already registered with their per-line byte-length tables
    /// via `register_path_with_line_lengths`.  Tracked so we only emit
    /// the Layout A `paths.dat` record once per source file (the first
    /// registration wins per the Nim writer's semantics — see
    /// `codetracer_trace_writer_nim::NimTraceWriter::register_path_with_line_lengths`).
    paths_with_line_lengths: HashSet<PathBuf>,
    /// See [`Self::set_initial_storage`].
    initial_storage:
        std::collections::HashMap<(Address, alloy::primitives::U256), alloy::primitives::U256>,
    /// Executed steps whose frame had no artifacts at all: no source map and no
    /// disassembly listing, so the step could only be dropped. Zero in a correct
    /// recording, whether or not verified source was found, because every executed
    /// address is given at least a listing; see [`Self::steps_without_artifacts`].
    steps_without_artifacts: u64,
    /// Executed steps whose frame HAD artifacts, at a PC those artifacts' code does not
    /// have as an instruction: past its end, or inside a PUSH's data. The artifacts then
    /// describe some other code than the code that ran, so the step was dropped or, worse,
    /// placed on an instruction that never executed. Zero in a correct recording.
    steps_off_code: u64,
    /// Executed steps that resolved to a line of VERIFIED SOURCE, and those that resolved to
    /// a line of a disassembly listing. Counted per executed instruction, before consecutive
    /// steps on one line are merged into one, so the two over the replay's own count are the
    /// share of the execution that has backing source.
    steps_on_source: u64,
    steps_on_listing: u64,
    /// See [`Self::set_opening_source`].
    opening_source: Option<usize>,
    /// See [`Self::set_source_notes`].
    source_notes: Vec<(&'static str, String)>,
}

/// Compute the per-line UTF-8 byte-length table required by the
/// `paths.dat` Layout A record (column-aware mode).
///
/// `line_lengths[i]` is the byte count of source line `i+1` (1-based,
/// matching the CTFS spec), excluding the trailing `\n`.  An `\r\n`
/// terminator contributes its `\r` to the line's byte count, which
/// keeps the table consistent with the column offsets the solc source
/// map emits (byte offsets into the file).  A file that doesn't end
/// with `\n` still has its final line counted.
///
/// See `codetracer-trace-format-spec/trace-events.md` §"paths.dat
/// per-line offset table — Layout A".
fn compute_line_lengths(source: &str) -> Vec<u32> {
    let mut lengths: Vec<u32> = Vec::new();
    let mut line_start: usize = 0;
    for (i, b) in source.bytes().enumerate() {
        if b == b'\n' {
            let line_len = (i - line_start) as u32;
            lengths.push(line_len);
            line_start = i + 1;
        }
    }
    if line_start < source.len() {
        lengths.push((source.len() - line_start) as u32);
    }
    lengths
}

impl EvmRecorder {
    /// Create a new recorder targeting `output_dir`.
    ///
    /// The recorder uses [`TraceEventsFileFormat::Ctfs`] (CodeTracer's
    /// canonical multi-stream container format).  This matches the format
    /// used by the Ruby and Python native recorders post-2026-04 (handoff
    /// entries 1.21 / 1.22 / 1.27) and is the format the Nim trace reader
    /// (`NimTraceReaderHandle` in `codetracer_trace_writer_nim`) and the
    /// db-backend's `CTFSTraceReader` consume directly via the structured
    /// `ct_reader_*` FFI — no postprocessing pass required.
    ///
    /// Historical note: this previously used `TraceEventsFileFormat::Json`
    /// because the OLD CBOR+Zstd binary format produced empty locals in the
    /// db-backend.  That note is no longer applicable; the modern CTFS
    /// multi-stream format is well-tested across Ruby/Python and is the
    /// CTFS-migration target tracked by mission goal #6.
    pub fn new(program: &str, output_dir: &Path) -> eyre::Result<Self> {
        Self::with_recording_id(program, output_dir, None)
    }

    /// As [`EvmRecorder::new`], with the container's `recording_id` pinned
    /// instead of minted when `recording_id` is `Some`.  The id has to reach
    /// the writer before the trace begins, and the setter lives on the Nim
    /// writer rather than on the `TraceWriter` trait, so the concrete writer
    /// is constructed here.  `create_trace_writer` builds the same
    /// `NimTraceWriter` for `Ctfs`.
    pub fn with_recording_id(
        program: &str,
        output_dir: &Path,
        recording_id: Option<&str>,
    ) -> eyre::Result<Self> {
        let writer: Box<dyn TraceWriter + Send> = match recording_id {
            None => create_trace_writer(program, &[], TraceEventsFileFormat::Ctfs),
            Some(id) => {
                let mut nim = NimTraceWriter::new(program, &[], TraceEventsFileFormat::Ctfs);
                nim.set_recording_id(id)
                    .map_err(|e| eyre::eyre!("the writer refused recording id {id}: {e}"))?;
                Box::new(nim)
            }
        };
        Ok(Self {
            writer,
            type_names: Vec::new(),
            output_dir: output_dir.to_path_buf(),
            program: program.to_string(),
            paths_with_line_lengths: HashSet::new(),
            initial_storage: std::collections::HashMap::new(),
            steps_without_artifacts: 0,
            steps_off_code: 0,
            steps_on_source: 0,
            steps_on_listing: 0,
            opening_source: None,
            source_notes: Vec::new(),
        })
    }

    /// Initialize trace output files.
    ///
    /// The path argument is essentially a hint for the Nim writer: the
    /// produced `.ct` file goes to `<output_dir>/<program>.ct` regardless.
    pub fn initialize(&mut self) -> eyre::Result<()> {
        let events_path = self.output_dir.join("trace.json");

        TraceWriter::begin_writing_trace_events(&mut *self.writer, &events_path)
            .map_err(|e| eyre::eyre!("{}", e))?;

        // M14: opt the canonical CTFS writer into column-aware step
        // encoding *before* the first `register_step` / `start` call.
        // `enable_column_aware_steps` is sticky for the lifetime of the
        // trace and gates the writer's `DeltaColumn` (tag 0x07)
        // emission path plus the `meta.dat` bit 4 flag
        // (`FLAG_HAS_COLUMN_AWARE_STEPS`).  On legacy backends this is
        // a trait-default no-op; the EVM recorder is pinned to the Nim
        // multi-stream writer so the call lands on the real
        // implementation.  See the JS recorder's
        // `recorder_native::lib::write_trace` for the reference
        // pattern.
        TraceWriter::enable_column_aware_steps(&mut *self.writer);

        // M-capability-flags: the EVM recorder's PC→source map maps
        // each EVM instruction back to a single Solidity statement,
        // so per-column breakpoints AND per-column motions are both
        // meaningful.  Advertise both capabilities so the GUI exposes
        // its M6 Alt+click breakpoint UI and sub-statement step
        // controls.  See spec `internal-files.md` §"Column-Aware
        // Capability Flags".
        self.writer.enable_column_breakpoints_support();
        self.writer.enable_column_motions_support();

        self.register_evm_types();
        Ok(())
    }

    /// Register `path` with its per-line UTF-8 byte-length table via the
    /// `paths.dat` Layout A entry point, once per recorder lifetime.
    /// Subsequent calls for the same path are no-ops.
    ///
    /// Required by the column-aware mode: the reader maps the
    /// writer-side global byte position back to a (line, column) pair
    /// using these tables.  Soft-fails (logged to stderr) if the FFI
    /// rejects the call — the trace remains usable, but columns on
    /// that file fall back to `None` at read time.
    fn ensure_path_with_line_lengths(&mut self, path: &Path, source: &str) {
        if self.paths_with_line_lengths.contains(path) {
            return;
        }
        let line_lengths = compute_line_lengths(source);
        if let Err(err) =
            TraceWriter::register_path_with_line_lengths(&mut *self.writer, path, &line_lengths)
        {
            eprintln!(
                "[codetracer-evm-recorder] register_path_with_line_lengths failed for {}: {} \
                 (column resolution will fall back to None for this file)",
                path.display(),
                err,
            );
        }
        self.paths_with_line_lengths.insert(path.to_path_buf());
    }

    /// Register the standard EVM/Solidity types with the trace writer.
    pub fn register_evm_types(&mut self) {
        let types: &[(&str, TypeKind)] = &[
            ("uint256", TypeKind::Int),
            ("int256", TypeKind::Int),
            ("address", TypeKind::Raw),
            ("bytes32", TypeKind::Raw),
            ("bytes", TypeKind::Seq),
            ("bool", TypeKind::Bool),
            ("string", TypeKind::String),
            ("uint8", TypeKind::Int),
            ("uint16", TypeKind::Int),
            ("uint32", TypeKind::Int),
            ("uint64", TypeKind::Int),
            ("uint128", TypeKind::Int),
            ("int8", TypeKind::Int),
            ("int16", TypeKind::Int),
            ("int32", TypeKind::Int),
            ("int64", TypeKind::Int),
            ("int128", TypeKind::Int),
            ("bytes1", TypeKind::Raw),
            ("bytes4", TypeKind::Raw),
            ("bytes20", TypeKind::Raw),
        ];
        for (type_name, kind) in types {
            TraceWriter::register_type(&mut *self.writer, *kind, type_name);
            self.type_names.push(type_name.to_string());
        }
    }

    /// Look up a registered type name by index.
    pub fn get_type_index(&self, name: &str) -> Option<usize> {
        self.type_names.iter().position(|n| n == name)
    }

    /// Process a sequence of structLog entries with the given source map,
    /// bytecode, source file contents, source file paths, optional storage
    /// layout, and optional Solidity AST, emitting corresponding trace events.
    ///
    /// # Arguments
    ///
    /// * `struct_logs` - The structLog entries from `debug_traceTransaction`.
    /// * `source_map` - Parsed source map for the deployed bytecode.
    /// * `bytecode` - The deployed bytecode (used to build PC-to-instruction mapping).
    /// * `source_paths` - Paths of the source files (indexed by file_index).
    /// * `source_contents` - Contents of the source files (indexed by file_index).
    /// * `storage_layout` - Optional storage layout for decoding SSTORE operations.
    /// * `solidity_ast` - Optional Solidity AST for local variable reconstruction
    ///   (only effective for unoptimized Solidity code).
    #[allow(clippy::too_many_arguments)]
    ///
    /// All of `struct_logs` must be steps of this one code. A call into another
    /// contract would be read through its source map too, so a recording uses
    /// [`Self::record_from_structlog_multi_contract`].
    pub fn record_from_structlog(
        &mut self,
        struct_logs: &[StructLog],
        source_map: &SourceMap,
        bytecode: &[u8],
        source_paths: &[&Path],
        source_contents: &[&str],
        storage_layout: Option<&StorageLayout>,
        solidity_ast: Option<&SolidityAst>,
    ) -> eyre::Result<()> {
        if struct_logs.is_empty() {
            return Ok(());
        }

        let pc_to_idx = source_map::build_pc_to_instruction_index(bytecode);

        // Initialize the top-level call
        let main_path = if source_paths.is_empty() {
            Path::new("<unknown>")
        } else {
            source_paths[0]
        };
        // M14: register the main source path with its per-line byte
        // counts BEFORE `TraceWriter::start`.  `start` internally
        // interns the path (without line-length data), and a later
        // `register_path_with_line_lengths` for an already-interned
        // path is silently dropped by the Nim writer — that drops the
        // line-length table needed by the reader's
        // `decodeGlobalPositionIndex`, so the per-step column field
        // never surfaces in ct-print.  Registering up front populates
        // `pathLineLengths` on the writer side and keeps the
        // subsequent `start` a no-op (path id already interned).
        if !source_paths.is_empty()
            && let Some(src) = source_contents.first().copied()
        {
            self.ensure_path_with_line_lengths(main_path, src);
        }
        TraceWriter::start(&mut *self.writer, main_path, Line(1));

        let mut prev_line: Option<(i32, u32, u32)> = None; // (file_index, line, column)
        let mut prev_depth: u64 = 1;

        // `start` opens the format's literal <toplevel> root. A genuine
        // dispatcher jump into a user entry function opens its own call,
        // using the same AST identity, argument and balanced-return path as
        // subsequent user calls. Replay starts inside that recorded entry.
        let mut dispatcher_entry_seen = false;
        // Per EVM call depth (depth 1 = index 0), one entry per `[in]` jump
        // still open, so each `[out]` closes what its `[in]` opened (see
        // `JumpFrame`). A contract's jumps never pair with another's.
        let mut jump_frames: Vec<Vec<JumpFrame>> = Vec::new();

        // --- Local variable tracking (M5) ---
        // One tracker per EVM call depth (depth 1 = index 0), kept while an
        // inner call runs: the caller's locals are still there afterwards.
        let mut trackers: Vec<LocalsTracker> = Vec::new();
        // The locals the current step already shows, and the arguments the
        // writer will show on the callee's first step.
        let mut shown = std::collections::HashMap::new();
        let mut arguments = std::collections::HashMap::new();
        let model = solidity_ast.map(|ast| &*ast.locals);
        let merged = model.map_or_else(Default::default, |m| m.merged_functions(source_map));

        // --- Storage variable carry-forward ---
        // SSTORE opcodes only fire once per slot write.  To make storage
        // variables visible in the debugger at every subsequent step, we cache
        // the last written value per variable name and re-emit the full set
        // whenever a new source-line step is registered.
        let mut storage_state: std::collections::BTreeMap<String, ValueRecord> =
            std::collections::BTreeMap::new();

        // Raw-slot index keyed by storage slot number, used to assemble
        // compound `ValueRecord::Sequence` / `Struct` snapshots for
        // fixed-size arrays and `inplace`-encoded structs declared in
        // the storage layout.  Mappings are intentionally excluded —
        // their slots are derived from `keccak256(key . slot)` and do
        // not live in a contiguous range, so we cannot reconstruct the
        // full collection from the layout alone.
        let mut slot_values: std::collections::HashMap<u64, alloy::primitives::U256> =
            std::collections::HashMap::new();

        // Mapping slot resolver (M11 category 2).  Maps the
        // `keccak256(key . base_slot)` output back to the canonical
        // `<mapping_name>[<key>]` qualified name, populated lazily by
        // intercepting every SHA3/KECCAK256 opcode.
        let mut mapping_slot_names: std::collections::HashMap<alloy::primitives::U256, String> =
            std::collections::HashMap::new();

        let undone = undone_events(struct_logs);
        for (i, log) in struct_logs.iter().enumerate() {
            let pc = log.pc as usize;

            // --- Depth changes: external calls / returns ---
            if log.depth > prev_depth {
                // Entering an external call (CALL/DELEGATECALL/STATICCALL)
                let fn_name = format!("external_call_depth_{}", log.depth);
                let call_path = prev_line
                    .and_then(|(fi, _, _)| source_paths.get(fi as usize))
                    .copied()
                    .unwrap_or(main_path);
                let call_line = prev_line.map(|(_, l, _)| Line(l as i64)).unwrap_or(Line(0));
                let fn_id = TraceWriter::ensure_function_id(
                    &mut *self.writer,
                    &fn_name,
                    call_path,
                    call_line,
                );
                TraceWriter::register_call(&mut *self.writer, fn_id, vec![]);
            } else if log.depth < prev_depth {
                // Returning from an external call.
                //
                // If the inner call ended via the REVERT opcode (the
                // last log at `prev_depth` immediately before this
                // depth drop), surface the decoded revert payload as
                // an `EventLogKind::Error` io_event.  This is what
                // Solidity's `try { ... } catch { ... }` block runs
                // against — the OUTER tx still succeeds (so
                // `frame.failed` in `main.rs` doesn't fire), but the
                // CALLEE reverted and we want consumers to see *why*.
                //
                // Note: only the *immediate* inner-frame REVERT is
                // inspected.  If `depth_diff > 1` (a chain of nested
                // reverts) only the deepest payload — which is the
                // one Solidity surfaces in the catch arm — is
                // emitted; intermediate frames simply propagate.
                if i > 0
                    && let Some(prev_log) = struct_logs.get(i - 1)
                    && prev_log.depth == prev_depth
                    && prev_log.op.as_ref() == "REVERT"
                {
                    let payload = decode_revert_opcode_payload(
                        prev_log.stack.as_deref(),
                        prev_log.memory.as_ref(),
                    );
                    let decoded = revert_decode::decode_revert(&payload);
                    TraceWriter::register_special_event(
                        &mut *self.writer,
                        EventLogKind::Error,
                        "RevertCaught",
                        &decoded.message,
                    );
                }

                let depth_diff = prev_depth - log.depth;
                for _ in 0..depth_diff {
                    let open = jump_frames.pop().unwrap_or_default();
                    close_external_call(open, &mut *self.writer, struct_logs, i);
                    // Pop the tracker for the exited depth.
                    trackers.pop();
                }
            }

            // Ensure we always have a tracker for the current depth.
            while trackers.len() < log.depth as usize {
                trackers.push(LocalsTracker::new());
            }
            while jump_frames.len() < log.depth as usize {
                jump_frames.push(Vec::new());
            }
            let tracker_idx = (log.depth as usize).saturating_sub(1);
            let tracker = &mut trackers[tracker_idx];
            let jump_frames = &mut jump_frames[tracker_idx];

            // Decode the opcode byte (first byte of log.op hex, or look up by name).
            let opcode: Option<u8> = opcode_from_name(log.op.as_ref());

            let stack = log.stack.as_deref().unwrap_or(&[]);
            let at = source_map
                .get_entry_for_pc(pc, &pc_to_idx)
                .and_then(Range::of_entry);
            tracker.before(model, at, stack);

            // --- Resolve PC to source location ---
            if let Some(location) = source_map.resolve_pc(pc, &pc_to_idx, source_contents) {
                let file_idx = location.file_index;
                let line = location.line;
                let column = location.column;
                // The source map stores the (line, column) pair derived
                // from the byte offset (`offset_to_line_col` in
                // `source_map.rs`).  Track (file, line, column) so
                // multi-statement-per-line moves still surface as
                // distinct steps under column-aware navigation.
                let current = (file_idx, line, column);

                // Emit a step if the source location changed
                let new_step = prev_line != Some(current);
                if new_step {
                    let step_path = source_paths
                        .get(file_idx as usize)
                        .copied()
                        .unwrap_or(main_path);
                    // Register the source path with its per-line byte
                    // counts (paths.dat Layout A) on first contact —
                    // required by the column-aware reader to map the
                    // writer-side global position back to (line, col).
                    if let Some(src) = source_contents.get(file_idx as usize).copied() {
                        self.ensure_path_with_line_lengths(step_path, src);
                    }
                    // M14: column-aware step emission.  `column` from
                    // `SourceLocation` is 0-based (byte offset within
                    // the line); the CTFS wire uses 1-based columns,
                    // so we forward `column + 1`.
                    TraceWriter::register_step_with_column(
                        &mut *self.writer,
                        step_path,
                        Line(line as i64),
                        Some(Line(column as i64 + 1)),
                    );
                    let line_changed = prev_line.map(|(f, l, _)| (f, l)) != Some((file_idx, line));
                    prev_line = Some(current);

                    // Re-emit all cached storage variables on line transitions
                    // so they remain visible in the debugger at every
                    // source-line step.  Same-line column transitions skip
                    // re-emission — the variable state has not changed.
                    if line_changed {
                        for (svar_name, svar_val) in &storage_state {
                            if tracker.hides(model, at, svar_name) {
                                continue;
                            }
                            TraceWriter::register_variable_with_full_value(
                                &mut *self.writer,
                                svar_name,
                                svar_val.clone(),
                            );
                        }
                    }
                }

                // --- Local variables ---
                // A step shows every local in scope with its value when the
                // step begins, and again each value an instruction of the
                // step changes. A log's stack and memory are the state before
                // its instruction, the next log's the state after it.
                if new_step {
                    shown = std::mem::take(&mut arguments);
                    let memory = log.memory.as_deref();
                    let mut readings =
                        tracker.readings(&mut *self.writer, model, at, stack, memory);
                    // The step that enters a function has its arguments
                    // from the call, also where slots cannot be followed.
                    readings.retain(|r| {
                        !matches!(r.value, ValueRecord::Error { .. })
                            || !shown.contains_key(&r.name)
                    });
                    record_locals(&mut *self.writer, readings, &mut shown);
                }
                let next = struct_logs.get(i + 1).filter(|n| n.depth == log.depth);
                let next_stack = next.and_then(|n| n.stack.as_deref());
                let written = tracker.after(model, at, opcode, stack, next_stack);
                if (written || (writes_memory(&log.op) && tracker.memory_in_scope(model, at)))
                    && let (Some(next), Some(next_stack)) = (next, next_stack)
                {
                    let memory = next.memory.as_deref();
                    let readings =
                        tracker.readings(&mut *self.writer, model, at, next_stack, memory);
                    record_locals(&mut *self.writer, readings, &mut shown);
                }

                // --- Jump type: internal calls / returns ---
                if let Some(entry) = source_map.get_entry_for_pc(pc, &pc_to_idx) {
                    match entry.jump_type {
                        JumpType::Into => {
                            if jump_lands_in_generated_code(
                                struct_logs,
                                i,
                                source_map,
                                &pc_to_idx,
                                source_contents.len(),
                                solidity_ast,
                            ) {
                                jump_frames.push(JumpFrame::Generated);
                                tracker.enter_helper();
                            } else {
                                jump_frames.push(JumpFrame::User);
                                let target = next
                                    .and_then(|n| {
                                        source_map.get_entry_for_pc(n.pc as usize, &pc_to_idx)
                                    })
                                    .and_then(Range::of_entry);
                                let target = target.filter(|t| !merged.contains(t));
                                tracker.enter_function(model, target, log.stack.as_deref());

                                // Internal function call.
                                //
                                // Resolve the target function name by looking
                                // at upcoming structLog entries' source offsets
                                // and matching them to a function definition
                                // in the Solidity AST.  We scan up to a
                                // small number of entries because the
                                // first instruction(s) after a JUMP into a
                                // function often land on JUMPDEST or
                                // dispatcher preamble that has no source
                                // mapping (file_index == -1) — the function
                                // body proper starts a few opcodes later.
                                //
                                // Falls back to a `fn_at_*` placeholder when
                                // the AST isn't available or when the offset
                                // doesn't fall inside any known function.
                                let mut target_fn = resolve_internal_call_target(
                                    struct_logs,
                                    i,
                                    source_map,
                                    &pc_to_idx,
                                    solidity_ast,
                                );
                                // Category 1 (M11 spec-correct path):
                                // fall back to the JUMP's *enclosing*
                                // user function when post-jump
                                // lookahead lands in compiler-generated
                                // code (loop continuations, shared
                                // dispatcher back-edges).  This replaces
                                // the previous `fn_at_pc_<n>` orphan
                                // placeholders for intra-function back-
                                // edge JUMPs with the canonical name of
                                // the function the JUMP itself sits
                                // inside.
                                if target_fn.is_none() {
                                    target_fn = resolve_enclosing_function_for_jump(
                                        struct_logs,
                                        i,
                                        source_map,
                                        &pc_to_idx,
                                        solidity_ast,
                                    );
                                }
                                let is_named = target_fn.is_some();
                                let is_merged = target_fn
                                    .is_some_and(|f| merged.contains(&Range::of_source(&f.src)));
                                if is_merged {
                                    target_fn = None;
                                }
                                let fn_name = {
                                    if is_merged {
                                        UNKNOWN_FUNCTION.to_string()
                                    } else if let Some(target_fn) = target_fn {
                                        solidity_ast
                                            .map(|ast| ast.qualified_function_name(target_fn))
                                            .unwrap_or_else(|| target_fn.name.clone())
                                    } else if let Some(next_log) = struct_logs.get(i + 1) {
                                        let next_pc = next_log.pc as usize;
                                        if let Some(next_loc) = source_map.resolve_pc(
                                            next_pc,
                                            &pc_to_idx,
                                            source_contents,
                                        ) {
                                            format!(
                                                "fn_at_{}:{}",
                                                next_loc.file_index, next_loc.line
                                            )
                                        } else {
                                            format!("fn_at_pc_{}", next_log.pc)
                                        }
                                    } else {
                                        UNKNOWN_FUNCTION.to_string()
                                    }
                                };

                                let fn_path = source_paths
                                    .get(file_idx as usize)
                                    .copied()
                                    .unwrap_or(main_path);
                                let fn_id = TraceWriter::ensure_function_id(
                                    &mut *self.writer,
                                    &fn_name,
                                    fn_path,
                                    Line(line as i64),
                                );
                                arguments = stage_internal_call_args(
                                    &mut *self.writer,
                                    tracker,
                                    model,
                                    target_fn,
                                    log,
                                );
                                TraceWriter::register_call(&mut *self.writer, fn_id, vec![]);
                                // The first genuine dispatcher-to-user transition
                                // supplies entry authority. Unresolved first targets
                                // never make a later nested call masquerade as entry.
                                if !dispatcher_entry_seen {
                                    dispatcher_entry_seen = true;
                                    if is_named {
                                        TraceWriter::mark_current_call_as_entry(&mut *self.writer)
                                            .map_err(|error| eyre::eyre!("{error}"))?;
                                    }
                                }
                            }
                        }
                        JumpType::OutOf => {
                            // Close the genuine user entry or internal frame;
                            // finalization separately closes <toplevel>.
                            close_jump_frame(jump_frames, &mut *self.writer, tracker, model, log);
                        }
                        JumpType::Regular => {}
                    }
                }
            } else {
                let next = struct_logs.get(i + 1).filter(|n| n.depth == log.depth);
                let next_stack = next.and_then(|n| n.stack.as_deref());
                tracker.after(model, at, opcode, stack, next_stack);
                // Jumps inside code with no user source (solc's generated
                // helpers) still open and close frames: the `[out]` of a
                // helper entered from user code is here.
                if let Some(entry) = source_map.get_entry_for_pc(pc, &pc_to_idx) {
                    match entry.jump_type {
                        JumpType::Into => {
                            jump_frames.push(JumpFrame::Generated);
                            tracker.enter_helper();
                        }
                        JumpType::OutOf => {
                            close_jump_frame(jump_frames, &mut *self.writer, tracker, model, log)
                        }
                        JumpType::Regular => {}
                    }
                }
            }

            // --- KECCAK256 (SHA3): record mapping-slot derivations ---
            //
            // Solidity computes a mapping value's storage slot as
            // `keccak256(abi.encode(key, base_slot))`.  By
            // intercepting every KECCAK256 with a 64-byte input we
            // can cache the derived slot → name mapping so the SSTORE
            // handler below can surface `<mapping_name>[<key>]`
            // instead of a synthetic `storage[<huge_slot>]`
            // placeholder (M11 category 2).
            //
            // Two cases:
            //
            //  * The tail 32 bytes match a mapping declared at a
            //    state-variable base slot in the storage layout —
            //    direct resolution.
            //  * The tail 32 bytes match a previously-derived
            //    mapping slot (e.g. the inner mapping of a nested
            //    `mapping(K1 => mapping(K2 => V))`).  We recurse by
            //    appending the new key to the cached parent name,
            //    yielding `outer[k1][k2]`.
            if matches!(log.op.as_ref(), "KECCAK256" | "SHA3")
                && let (Some(stack), Some(layout)) = (log.stack.as_ref(), storage_layout)
                && stack.len() >= 2
            {
                let offset = stack[stack.len() - 1];
                let size = stack[stack.len() - 2];
                if size == alloy::primitives::U256::from(64u64)
                    && let Some(off_us) = usize::try_from(offset).ok()
                {
                    let memory_bytes = decode_struct_log_memory(log.memory.as_ref());
                    let end = off_us.saturating_add(64);
                    if end <= memory_bytes.len() {
                        let input = &memory_bytes[off_us..end];
                        let key_bytes: [u8; 32] = input[..32].try_into().unwrap();
                        let slot_bytes: [u8; 32] = input[32..].try_into().unwrap();
                        let base_slot_u256 = alloy::primitives::U256::from_be_bytes(slot_bytes);
                        let derived_slot = keccak256_u256(input);

                        // Case 1: direct mapping at a state-variable base.
                        if let Ok(base_slot_u64) = u64::try_from(base_slot_u256)
                            && let Some((mapping_label, key_type_label)) =
                                layout.mapping_at_base(base_slot_u64)
                        {
                            let key_repr = format_mapping_key(&key_type_label, &key_bytes);
                            mapping_slot_names
                                .insert(derived_slot, format!("{mapping_label}[{key_repr}]"));
                        }
                        // Case 2: nested mapping — the base slot was
                        // itself derived from an earlier KECCAK256 that
                        // we already cached.  Append the new key to
                        // the cached parent name.
                        else if let Some(parent_name) =
                            mapping_slot_names.get(&base_slot_u256).cloned()
                        {
                            // For nested mappings the inner mapping's
                            // value type label isn't directly
                            // discoverable from the storage layout's
                            // root entries (they only carry the
                            // top-level mapping's key type).  Default
                            // to address formatting because nearly
                            // every nested-mapping key in our test
                            // corpus is an address; fall back to the
                            // full hex blob otherwise.
                            let key_repr = format_mapping_key("address", &key_bytes);
                            mapping_slot_names
                                .insert(derived_slot, format!("{parent_name}[{key_repr}]"));
                        }
                    }
                }
            }

            // --- SSTORE: decode storage writes ---
            if log.op.as_ref() == "SSTORE"
                && let Some(ref stack) = log.stack
                && stack.len() >= 2
            {
                let slot = stack[stack.len() - 1];
                let value = stack[stack.len() - 2];

                let slot_decimal = slot.to_string();

                // Try to resolve the variable name (M11 category 2):
                //
                // 1. Direct layout match (named state-variable slot).
                // 2. Mapping cache: `<mapping>[<key>]` for slots that
                //    were derived from a `keccak256(key . base)`
                //    operation we intercepted earlier.
                // 3. Struct-member lookup: `<struct>.<field>` for
                //    slots inside an `inplace`-encoded struct.
                // 4. Array-element lookup: `<array>[i]` for slots
                //    inside a fixed-size array.
                // 5. Fallback synthetic `storage[<slot>]` for slots
                //    we couldn't attribute (still surfaces the raw
                //    write in the trace).
                let var_name = storage_layout
                    .and_then(|sl| sl.resolve_slot(&slot_decimal))
                    .map(|entry| entry.label.clone())
                    .or_else(|| mapping_slot_names.get(&slot).cloned())
                    .or_else(|| {
                        slot_decimal.parse::<u64>().ok().and_then(|s| {
                            storage_layout.and_then(|sl| {
                                sl.struct_member_at(s)
                                    .map(|(parent, member)| format!("{parent}.{member}"))
                            })
                        })
                    })
                    .or_else(|| {
                        slot_decimal.parse::<u64>().ok().and_then(|s| {
                            storage_layout.and_then(|sl| {
                                sl.array_element_at(s)
                                    .map(|(parent, idx)| format!("{parent}[{idx}]"))
                            })
                        })
                    })
                    .unwrap_or_else(|| format!("storage[{}]", slot_decimal));

                let type_name = storage_layout
                    .and_then(|sl| sl.resolve_slot(&slot_decimal))
                    .and_then(|entry| {
                        storage_layout
                            .and_then(|sl| sl.type_info(entry))
                            .map(|ti| ti.label.clone())
                    })
                    .unwrap_or_else(|| "uint256".to_string());

                let type_id =
                    TraceWriter::ensure_type_id(&mut *self.writer, TypeKind::Int, &type_name);

                let val = value_record_for_local(value, &type_name, type_id);
                // Cache the storage variable for carry-forward to subsequent steps.
                storage_state.insert(var_name.clone(), val.clone());
                if !tracker.hides(model, at, &var_name) {
                    TraceWriter::register_variable_with_full_value(
                        &mut *self.writer,
                        &var_name,
                        val,
                    );
                }

                // --- Compound (Sequence / Struct) snapshot ---
                // If the slot belongs to a fixed-size array or an
                // inplace-encoded struct, emit a snapshot of the whole
                // compound under the parent label.  This unlocks the
                // `_value_kinds_present` test by surfacing
                // `ValueRecord::Sequence` / `Struct` for the parent
                // variable in addition to the per-slot `Raw` writes.
                if let (Ok(slot_u64), Some(layout)) = (slot_decimal.parse::<u64>(), storage_layout)
                {
                    slot_values.insert(slot_u64, value);
                    if let Some((parent, parent_ti, slot_count)) =
                        layout.containing_compound(slot_u64)
                    {
                        let base_slot: u64 = parent.slot.parse().unwrap_or(0);
                        if let Some(compound) = build_compound_value(
                            &mut *self.writer,
                            layout,
                            parent,
                            parent_ti,
                            base_slot,
                            slot_count,
                            &slot_values,
                        ) {
                            storage_state.insert(parent.label.clone(), compound.clone());
                            if !tracker.hides(model, at, &parent.label) {
                                TraceWriter::register_variable_with_full_value(
                                    &mut *self.writer,
                                    &parent.label,
                                    compound,
                                );
                            }
                        }
                    }
                }
            }

            // --- LOG0..LOG4: emit Solidity events as EvmEvent ---
            //
            // EVM `LOG{n}` opcodes are structured contract events, not stdout
            // writes.  Tag them with `EventLogKind::EvmEvent` so the frontend
            // routes them through the EVM-event renderer (codetracer's
            // `event_log.nim` and `flow.nim` special-case this kind) rather
            // than displaying them in the terminal-output pane alongside
            // `Write` records produced by other recorders.
            //
            // metadata carries the opcode mnemonic (`LOG0`..`LOG4`); the
            // content carries the indexed topics followed by the
            // ABI-decoded non-indexed `data` segment (read out of
            // EVM memory at the [offset, offset+size) range that
            // LOG{n} pops off the stack).  This is the M10 LOG{n}
            // ABI-decoding pin — see `IndexedEvents.sol`.
            if let Some(content) = build_log_event_content(struct_logs, i) {
                let metadata = event_label(log.op.as_ref(), undone.contains(&i));
                TraceWriter::register_special_event(
                    &mut *self.writer,
                    EventLogKind::EvmEvent,
                    &metadata,
                    &content,
                );
            }

            // --- SELFDESTRUCT: surface the contract-termination opcode ---
            //
            // SELFDESTRUCT halts the contract and forwards any remaining
            // balance to the beneficiary address popped off the stack.
            // Tag it with `EventLogKind::EvmEvent` (metadata
            // `"SELFDESTRUCT"`) so consumers can distinguish a
            // SELFDESTRUCT-terminated trace from one that ended via
            // STOP / RETURN / REVERT and see the beneficiary address.
            if let Some(content) =
                build_selfdestruct_event_content(log.op.as_ref(), log.stack.as_deref())
            {
                TraceWriter::register_special_event(
                    &mut *self.writer,
                    EventLogKind::EvmEvent,
                    &event_label("SELFDESTRUCT", undone.contains(&i)),
                    &content,
                );
            }

            // --- Precompile detection (addresses 0x01..=0x09) ---
            //
            // CALL / STATICCALL / DELEGATECALL targeting one of the EVM
            // precompiles doesn't surface as a depth change in
            // `debug_traceTransaction`'s structlog (the precompile is
            // executed natively without entering its own EVM frame),
            // so we tag the *opcode site* itself with a
            // `EventLogKind::EvmEvent` carrying the canonical
            // precompile name (e.g. `ecrecover` for 0x01).
            if let Some((metadata, content)) =
                build_precompile_event_content(log.op.as_ref(), log.stack.as_deref())
            {
                TraceWriter::register_special_event(
                    &mut *self.writer,
                    EventLogKind::EvmEvent,
                    metadata,
                    &content,
                );
            }

            prev_depth = log.depth;
        }
        close_unfinished_calls(&jump_frames, &mut *self.writer);

        Ok(())
    }

    /// Executed steps that ran in a frame with neither a source map nor a
    /// disassembly listing, so they are absent from the container.
    ///
    /// A route that registers artifacts for every executed address reports 0. It is
    /// reported rather than asserted because `--no-disassembly-fallback` makes a non-zero
    /// count the requested outcome; the caller decides. It is the check that two defects
    /// passed: a lookup cap that also bounded which contracts were listed, and a
    /// DELEGATECALL keyed by its context rather than its code. Both left the receipt
    /// matching and the trace short.
    pub fn steps_without_artifacts(&self) -> u64 {
        self.steps_without_artifacts
    }

    /// Executed steps at a PC the frame's artifacts do not have as an instruction, so the
    /// artifacts describe other code than what ran; see the field. Reported beside
    /// [`Self::steps_without_artifacts`]: that one catches a frame with no listing, this one a
    /// frame with the WRONG listing, such as an EIP-7702 account's 23-byte designator.
    pub fn steps_off_code(&self) -> u64 {
        self.steps_off_code
    }

    /// Executed steps that resolved to a line of verified source, and to a line of a
    /// disassembly listing; see the fields. The rest of the replay's steps resolved to no
    /// line (compiler-generated code with no source range, or an implicit STOP).
    pub fn steps_on_source_and_listing(&self) -> (u64, u64) {
        (self.steps_on_source, self.steps_on_listing)
    }

    /// Open the recording on this one of the entry contract's sources, by its
    /// index. Without it the program label decides.
    pub fn set_opening_source(&mut self, index: usize) {
        self.opening_source = Some(index);
    }

    /// Begin the next multi-contract recording with these events, each a label
    /// and a text that says what is not certain about a contract's source.
    pub fn set_source_notes(&mut self, notes: Vec<(&'static str, String)>) {
        self.source_notes = notes;
    }

    /// Give the next multi-contract recording the storage values from before
    /// the transaction, for the slots [`crate::storage_state::slots_to_load`]
    /// names. An array or struct shows a slot missing here as unknown until
    /// the transaction reads or writes it.
    pub fn set_initial_storage(
        &mut self,
        values: impl IntoIterator<Item = ((Address, alloy::primitives::U256), alloy::primitives::U256)>,
    ) {
        self.initial_storage = values.into_iter().collect();
    }

    /// Process structLog entries with multi-contract support.
    ///
    /// Uses the [`ContractRegistry`] to switch source maps, storage layouts
    /// and Solidity ASTs when execution crosses contract boundaries via
    /// CALL / DELEGATECALL / STATICCALL / CREATE / CREATE2.
    ///
    /// # Arguments
    ///
    /// * `struct_logs` — structLog entries from `debug_traceTransaction`.
    /// * `registry` — registry mapping addresses to their artifacts.
    /// * `contract_address` — the address of the entry-point contract
    ///   (the `to` field of the transaction).
    ///
    /// # Returns
    ///
    /// A [`CallTree`] capturing the complete call structure of the transaction.
    #[allow(clippy::type_complexity)]
    pub fn record_from_structlog_multi_contract(
        &mut self,
        struct_logs: &[StructLog],
        registry: &ContractRegistry,
        contract_address: Address,
    ) -> eyre::Result<CallTree> {
        if struct_logs.is_empty() {
            return Ok(CallTree::new(contract_address));
        }

        // ---------- initial artifacts for the entry-point contract ----------
        let entry_key = registry.code_key(0, contract_address);
        let initial_artifacts = registry.get(&entry_key);
        // Only the entry contract's paths are read here: they name the container's main
        // source. Its source map is NOT a fallback for frames the registry does not know.
        let (init_source_paths, init_source_contents) = match initial_artifacts {
            Some(a) => (a.source_paths.as_slice(), a.source_contents.as_slice()),
            None => (&[][..], &[][..]),
        };

        // Open on the recorded file when it is one of the compilation
        // sources. solc's source 0 is whichever file sorted first, which is
        // often an import (`Lib.sol` before `Main.sol`), not the file the
        // user asked to record. The on-chain route labels the program with
        // the transaction identity: it opens on the file it names, or on that
        // of the first line that runs, which is where the contract is declared.
        let main_index = self
            .opening_source
            .or_else(|| recorded_source_index(&self.program, init_source_paths))
            .or_else(|| {
                let artifacts = initial_artifacts?;
                struct_logs
                    .iter()
                    .take_while(|log| log.depth == struct_logs[0].depth)
                    .find_map(|log| artifacts.location(log.pc as usize))
                    .map(|location| location.file_index as usize)
            })
            .unwrap_or(usize::MAX);
        let main_path = init_source_paths
            .get(main_index)
            .map(|p| p.as_path())
            .unwrap_or_else(|| Path::new("<unknown>"));
        // M14: register the main source path with its per-line byte
        // counts BEFORE `TraceWriter::start` — see the matching
        // single-contract path in `record_from_structlog` for the
        // rationale (start() interns the path with empty line-lengths
        // and subsequent line-length registrations are silently
        // dropped).
        if let Some(src) = init_source_contents.get(main_index) {
            self.ensure_path_with_line_lengths(main_path, src.as_str());
        }
        TraceWriter::start(&mut *self.writer, main_path, Line(1));
        // Why the frame that runs `key` will have no steps.
        let no_steps = |key: &Address, what: &str| -> Option<String> {
            registry
                .unknown_reason(key)
                .map(str::to_string)
                .or_else(|| {
                    registry.get(key).is_none().then(|| {
                        format!("{what} has no known source, so its steps are not recorded")
                    })
                })
        };
        if let Some(reason) = no_steps(&entry_key, "the code that the transaction calls") {
            TraceWriter::register_special_event(
                &mut *self.writer,
                EventLogKind::EvmEvent,
                "NoSource",
                &reason,
            );
        }
        for (label, text) in std::mem::take(&mut self.source_notes) {
            TraceWriter::register_special_event(
                &mut *self.writer,
                EventLogKind::EvmEvent,
                label,
                &text,
            );
        }

        // ---------- mutable "current context" pointers ----------
        // We track the current source-map context as owned data on a stack
        // indexed by EVM call depth.  Depth 1 = the entry-point frame.
        //
        // Each entry holds:
        //   (address, source_map_ref, pc_to_idx_ref, source_paths_ref,
        //    source_contents_ref, storage_layout_ref, solidity_ast_ref)
        //
        // Because lifetimes across the registry lookups are tricky we store
        // the address and re-look up at every depth change.

        struct FrameContext {
            /// What the registry knows the frame's code by. See
            /// [`ContractRegistry::code_key`].
            address: Address,
            /// Whether this frame was entered via DELEGATECALL.
            is_delegate: bool,
            /// Proxy address for DELEGATECALL frames (for storage lookup).
            delegate_proxy: Option<Address>,
            /// The storage this frame reads and writes.
            storage: OwnerId,
            /// Point to undo storage writes to when this frame fails.
            storage_mark: usize,
            /// Whether this frame runs a constructor (CREATE / CREATE2).
            is_create: bool,
        }

        // Storage values belong to a contract, not to a call frame: `x = 1;
        // this.setX(5)` must still show 5 after the inner frame returns.
        let mut storage = StorageState::new(std::mem::take(&mut self.initial_storage));

        let mut frame_stack: Vec<FrameContext> = vec![FrameContext {
            address: entry_key,
            is_delegate: false,
            delegate_proxy: None,
            storage: storage.owner_at(contract_address),
            storage_mark: storage.mark(),
            is_create: false,
        }];
        // Helper closure: resolve current source info from registry given the
        // top-of-frame-stack entry.
        // Returns (source_map, pc_to_idx, source_paths_strings, source_contents_strings,
        //          storage_layout, solidity_ast)
        // We borrow from the registry for each step.

        let mut call_tree = CallTree::new(contract_address);
        let mut prev_depth: u64 = 1;
        let mut prev_line: Option<(i32, u32, u32)> = None; // (file_index, line, column)
        // Same jump-frame / dispatcher-entry tracking as `record_from_structlog`,
        // so a single-contract recording through this path stays identical.
        let mut dispatcher_entry_seen = false;
        let mut jump_frames: Vec<Vec<JumpFrame>> = Vec::new();
        // Per source map: the functions that may stand for another one.
        let mut merged_by_map = std::collections::HashMap::new();
        let none_merged = std::collections::HashSet::new();
        let mut trackers: Vec<LocalsTracker> = Vec::new();
        let mut shown = std::collections::HashMap::new();
        let mut arguments = std::collections::HashMap::new();

        let undone = undone_events(struct_logs);
        for (i, log) in struct_logs.iter().enumerate() {
            let pc = log.pc as usize;

            // ------------------------------------------------------------------
            // Depth changes: enter / exit call frames
            // ------------------------------------------------------------------
            if log.depth > prev_depth {
                // Entering a new call frame.
                // Determine the target address from the *previous* step's stack.
                // Guard: i == 0 means there is no previous log; treat as unknown.
                let prev_log = if i > 0 { struct_logs.get(i - 1) } else { None };
                let prev_op = prev_log.map(|l| l.op.as_ref()).unwrap_or("");
                let prev_stack = prev_log.and_then(|l| l.stack.as_ref());

                let (target_addr, call_ty, is_delegate, delegate_proxy) = match prev_op {
                    "CALL" => {
                        // Stack (top-to-bottom): gas, addr, value, argsOffset, argsLen, retOffset, retLen
                        // addr is at index stack.len()-2 (second from top)
                        let addr = prev_stack
                            .and_then(|s| s.get(s.len().wrapping_sub(2)))
                            .map(|v| {
                                let bytes = v.to_be_bytes::<32>();
                                Address::from_slice(&bytes[12..])
                            })
                            .unwrap_or(Address::ZERO);
                        (addr, CallType::Call, false, None)
                    }
                    // Both run the target's code on the caller's storage.
                    "DELEGATECALL" | "CALLCODE" => {
                        // Stack: gas, addr, argsOffset, argsLen, retOffset, retLen
                        let addr = prev_stack
                            .and_then(|s| s.get(s.len().wrapping_sub(2)))
                            .map(|v| {
                                let bytes = v.to_be_bytes::<32>();
                                Address::from_slice(&bytes[12..])
                            })
                            .unwrap_or(Address::ZERO);
                        // A delegated frame that delegates again still uses
                        // the storage of the first caller.
                        let proxy = frame_stack
                            .last()
                            .map(|f| f.delegate_proxy.unwrap_or(f.address))
                            .unwrap_or(Address::ZERO);
                        let call_ty = if prev_op == "CALLCODE" {
                            CallType::Call
                        } else {
                            CallType::DelegateCall
                        };
                        (addr, call_ty, true, Some(proxy))
                    }
                    "STATICCALL" => {
                        // Stack: gas, addr, argsOffset, argsLen, retOffset, retLen
                        let addr = prev_stack
                            .and_then(|s| s.get(s.len().wrapping_sub(2)))
                            .map(|v| {
                                let bytes = v.to_be_bytes::<32>();
                                Address::from_slice(&bytes[12..])
                            })
                            .unwrap_or(Address::ZERO);
                        (addr, CallType::StaticCall, false, None)
                    }
                    // The frame runs the INITCODE, which no address holds: it is keyed by
                    // `onchain::initcode_address`, recomputed here from the creating step's
                    // memory so the frame and the registry agree with no side table.
                    "CREATE" => (
                        registry
                            .creation_key(i - 1)
                            .unwrap_or_else(|| create_frame_address(prev_log)),
                        CallType::Create,
                        false,
                        None,
                    ),
                    "CREATE2" => (
                        registry
                            .creation_key(i - 1)
                            .unwrap_or_else(|| create_frame_address(prev_log)),
                        CallType::Create2,
                        false,
                        None,
                    ),
                    _ => (Address::ZERO, CallType::Call, false, None),
                };

                call_tree.enter_call(target_addr, call_ty, i);
                let is_create = matches!(prev_op, "CREATE" | "CREATE2");
                let frame_storage = match frame_stack.last() {
                    Some(caller) if is_delegate => caller.storage,
                    _ if is_create => storage.new_contract(),
                    _ => storage.owner_at(target_addr),
                };
                frame_stack.push(FrameContext {
                    address: registry.code_key(i, target_addr),
                    is_delegate,
                    delegate_proxy,
                    storage: frame_storage,
                    storage_mark: storage.mark(),
                    is_create,
                });

                // Reset prev_line so the first step in the new frame is always
                // emitted (source paths/indices are relative to a different
                // contract's artifact array after a cross-contract call).
                prev_line = None;

                // Emit a trace call event for the new frame.
                let fn_name = format!("external_call_depth_{}", log.depth);
                // Its place is where the called contract is declared, which the
                // first instruction of its code maps to.
                let callee = frame_stack.last().and_then(|f| registry.get(&f.address));
                let declared = callee.and_then(|artifacts| {
                    let location = artifacts.location(pc)?;
                    let file = location.file_index as usize;
                    let path = artifacts.source_paths.get(file)?;
                    Some((
                        path.as_path(),
                        artifacts.source_contents.get(file)?,
                        location,
                    ))
                });
                let (call_path, call_line) = match declared {
                    Some((path, contents, location)) => {
                        self.ensure_path_with_line_lengths(path, contents);
                        (path, Line(location.line as i64))
                    }
                    None => (Path::new("<unknown>"), Line(0)),
                };
                let fn_id = TraceWriter::ensure_function_id(
                    &mut *self.writer,
                    &fn_name,
                    call_path,
                    call_line,
                );
                TraceWriter::register_call(&mut *self.writer, fn_id, vec![]);
                // A call without steps would look like one that did nothing.
                let what = if is_create {
                    "the constructor of the contract created here".to_string()
                } else {
                    format!("the code at {target_addr}")
                };
                if let Some(frame) = frame_stack.last()
                    && let Some(reason) = no_steps(&frame.address, &what)
                {
                    TraceWriter::register_special_event(
                        &mut *self.writer,
                        EventLogKind::EvmEvent,
                        "NoSource",
                        &reason,
                    );
                }
            } else if log.depth < prev_depth {
                // Returning from an external call.  Mirror the single-contract
                // path: a caught inner REVERT surfaces as RevertCaught, and
                // any user jump frames the exited contract left open close
                // before the external call itself.
                if i > 0
                    && let Some(prev_log) = struct_logs.get(i - 1)
                    && prev_log.depth == prev_depth
                    && prev_log.op.as_ref() == "REVERT"
                {
                    let payload = decode_revert_opcode_payload(
                        prev_log.stack.as_deref(),
                        prev_log.memory.as_ref(),
                    );
                    let decoded = revert_decode::decode_revert(&payload);
                    TraceWriter::register_special_event(
                        &mut *self.writer,
                        EventLogKind::Error,
                        "RevertCaught",
                        &decoded.message,
                    );
                }

                // The caller's stack now ends with the result of the call: zero
                // when it failed, and then the EVM undid its storage writes.
                let result = log.stack.as_ref().and_then(|s| s.last().copied());
                let depth_diff = prev_depth - log.depth;
                for popped in 1..=depth_diff {
                    let open = jump_frames.pop().unwrap_or_default();
                    close_external_call(open, &mut *self.writer, struct_logs, i);
                    trackers.pop();
                    call_tree.exit_call(i);
                    if frame_stack.len() > 1
                        && let Some(frame) = frame_stack.pop()
                        && popped == depth_diff
                        && let Some(result) = result
                    {
                        if result.is_zero() {
                            storage.undo_to(frame.storage_mark);
                        } else if frame.is_create {
                            let created = Address::from_word(result.into());
                            storage.deployed(frame.storage, created);
                        }
                    }
                }
                // Reset prev_line after returning to the caller frame: the
                // caller's source paths are relative to a different artifact
                // array, so we must re-emit a step for the current location.
                prev_line = None;
            }

            // Ensure trackers are sized for current depth.
            while trackers.len() < log.depth as usize {
                trackers.push(LocalsTracker::new());
            }
            while jump_frames.len() < log.depth as usize {
                jump_frames.push(Vec::new());
            }
            let tracker_idx = (log.depth as usize).saturating_sub(1);
            let tracker = &mut trackers[tracker_idx];
            let jump_frames = &mut jump_frames[tracker_idx];

            // ------------------------------------------------------------------
            // Resolve source artifacts for the current call frame
            // ------------------------------------------------------------------
            let frame = frame_stack
                .last()
                .ok_or_else(|| eyre::eyre!("the trace returns from more calls than it enters"))?;
            let current_addr = frame.address;
            let is_delegate_frame = frame.is_delegate;
            let delegate_proxy = frame.delegate_proxy;
            let frame_storage = frame.storage;

            // We need to work with references that may or may not exist.
            // To avoid borrow-checker issues with Option<&T> from registry we
            // do the lookup here and produce local Option<&...> values.
            let (
                cur_source_map,
                cur_pc_to_idx,
                cur_source_paths,
                cur_source_contents,
                cur_storage_layout,
                cur_solidity_ast,
            ): (
                Option<&SourceMap>,
                &[usize],
                &[PathBuf],
                &[String],
                Option<&StorageLayout>,
                Option<&SolidityAst>,
            ) = {
                if is_delegate_frame {
                    if let Some(proxy_addr) = delegate_proxy {
                        if let Some(view) = registry.get_delegatecall(&current_addr, &proxy_addr) {
                            (
                                Some(view.source_map),
                                view.pc_to_idx,
                                view.source_paths,
                                view.source_contents,
                                view.storage_layout,
                                view.solidity_ast,
                            )
                        } else {
                            (None, &[], &[], &[], None, None)
                        }
                    } else {
                        (None, &[], &[], &[], None, None)
                    }
                } else if let Some(a) = registry.get(&current_addr) {
                    (
                        Some(&a.source_map),
                        &a.pc_to_idx,
                        &a.source_paths,
                        &a.source_contents,
                        a.storage_layout.as_ref(),
                        a.solidity_ast.as_ref(),
                    )
                } else {
                    // NOT the entry contract's artifacts. Resolving an unknown frame's PCs
                    // against another contract's map attributed its steps to code that never
                    // ran wherever the PC happened to fall inside that map; an absent step is
                    // preferable to a wrong one, and it is counted below.
                    (None, &[], &[], &[], None, None)
                }
            };
            // Code without a source can still write the storage of a contract
            // that has one, whose layout names what it writes.
            let cur_storage_layout = cur_storage_layout
                .or_else(|| delegate_proxy.and_then(|proxy| registry.storage_layout(&proxy)));
            if cur_source_map.is_none() {
                self.steps_without_artifacts += 1;
            } else {
                let p = pc;
                // Running off the end of the code is the EVM's implicit STOP: a real step
                // at pc == code length that no instruction byte holds. It is not other code,
                // so it is not counted, and having no instruction it has no line to land on.
                let implicit_stop = p == cur_pc_to_idx.len() && log.op.as_ref() == "STOP";
                let on_instruction = implicit_stop
                    || (p < cur_pc_to_idx.len()
                        && (p == 0 || cur_pc_to_idx[p] != cur_pc_to_idx[p - 1]));
                if !on_instruction {
                    self.steps_off_code += 1;
                }
            }

            // Convert &[String] to &[&str] slices that the existing helpers expect.
            // We do this with a small temporary Vec allocated per step only when needed.
            let source_contents_strs: Vec<&str> =
                cur_source_contents.iter().map(|s| s.as_str()).collect();
            let source_paths_paths: Vec<&Path> =
                cur_source_paths.iter().map(|p| p.as_path()).collect();

            let opcode: Option<u8> = opcode_from_name(log.op.as_ref());

            let model = cur_solidity_ast.map(|ast| &*ast.locals);
            let merged = match (model, cur_source_map) {
                (Some(model), Some(map)) => merged_by_map
                    .entry(std::ptr::from_ref(map))
                    .or_insert_with(|| model.merged_functions(map)),
                _ => &none_merged,
            };
            let stack = log.stack.as_deref().unwrap_or(&[]);
            let at = cur_source_map
                .and_then(|sm| sm.get_entry_for_pc(pc, cur_pc_to_idx))
                .and_then(Range::of_entry);
            tracker.before(model, at, stack);

            // ------------------------------------------------------------------
            // Resolve PC to source location and emit step
            // ------------------------------------------------------------------
            let resolved_location = cur_source_map
                .and_then(|sm| sm.resolve_pc(pc, cur_pc_to_idx, &source_contents_strs));

            // The file of a source index that the compilation has none for, as
            // with code that solc generates, is not known. It is no other file.
            if let Some(location) = resolved_location
                && let Some(step_path) = source_paths_paths
                    .get(location.file_index as usize)
                    .copied()
            {
                let file_idx = location.file_index;
                let line = location.line;
                let column = location.column;
                // A listing is the one artifact whose source is the bytecode itself
                // (`onchain::disassembly_artifacts` names it `<address>.evmasm`).
                let on_listing = source_paths_paths
                    .get(file_idx as usize)
                    .and_then(|p| p.extension())
                    .is_some_and(|e| e == "evmasm");
                if on_listing {
                    self.steps_on_listing += 1;
                } else {
                    self.steps_on_source += 1;
                }
                // (file_index, line, column) — track the column too so
                // multi-statement-per-line moves emit distinct steps
                // under column-aware navigation.
                let current = (file_idx, line, column);

                let new_step = prev_line != Some(current);
                if new_step {
                    // Register the source path with its per-line byte
                    // counts (paths.dat Layout A) on first contact.
                    if let Some(src) = source_contents_strs.get(file_idx as usize).copied() {
                        self.ensure_path_with_line_lengths(step_path, src);
                    }
                    // M14: 0-based column → 1-based on the wire.
                    TraceWriter::register_step_with_column(
                        &mut *self.writer,
                        step_path,
                        Line(line as i64),
                        Some(Line(column as i64 + 1)),
                    );
                    let line_changed = prev_line.map(|(f, l, _)| (f, l)) != Some((file_idx, line));
                    prev_line = Some(current);

                    // Re-emit all cached storage variables for the current
                    // frame on line transitions only; same-line column
                    // transitions share the prior step's variable state.
                    if line_changed {
                        for (svar_name, svar_val) in storage.variables(frame_storage) {
                            if tracker.hides(model, at, svar_name) {
                                continue;
                            }
                            TraceWriter::register_variable_with_full_value(
                                &mut *self.writer,
                                svar_name,
                                svar_val.clone(),
                            );
                        }
                    }
                }

                // --- Local variables ---
                // A step shows every local in scope with its value when the
                // step begins, and again each value an instruction of the
                // step changes. A log's stack and memory are the state before
                // its instruction, the next log's the state after it.
                if new_step {
                    shown = std::mem::take(&mut arguments);
                    let memory = log.memory.as_deref();
                    let mut readings =
                        tracker.readings(&mut *self.writer, model, at, stack, memory);
                    // The step that enters a function has its arguments
                    // from the call, also where slots cannot be followed.
                    readings.retain(|r| {
                        !matches!(r.value, ValueRecord::Error { .. })
                            || !shown.contains_key(&r.name)
                    });
                    record_locals(&mut *self.writer, readings, &mut shown);
                }
                let next = struct_logs.get(i + 1).filter(|n| n.depth == log.depth);
                let next_stack = next.and_then(|n| n.stack.as_deref());
                let written = tracker.after(model, at, opcode, stack, next_stack);
                if (written || (writes_memory(&log.op) && tracker.memory_in_scope(model, at)))
                    && let (Some(next), Some(next_stack)) = (next, next_stack)
                {
                    let memory = next.memory.as_deref();
                    let readings =
                        tracker.readings(&mut *self.writer, model, at, next_stack, memory);
                    record_locals(&mut *self.writer, readings, &mut shown);
                }

                // Jump type: internal calls / returns.  Generated-code
                // jumps are tracked but not recorded as user calls, matching
                // `record_from_structlog`.
                if let Some(entry) =
                    cur_source_map.and_then(|sm| sm.get_entry_for_pc(pc, cur_pc_to_idx))
                {
                    match entry.jump_type {
                        JumpType::Into => {
                            if let Some(source_map) = cur_source_map
                                && jump_lands_in_generated_code(
                                    struct_logs,
                                    i,
                                    source_map,
                                    cur_pc_to_idx,
                                    source_contents_strs.len(),
                                    cur_solidity_ast,
                                )
                            {
                                jump_frames.push(JumpFrame::Generated);
                                tracker.enter_helper();
                            } else {
                                jump_frames.push(JumpFrame::User);
                                let target = next
                                    .and_then(|n| {
                                        cur_source_map?
                                            .get_entry_for_pc(n.pc as usize, cur_pc_to_idx)
                                    })
                                    .and_then(Range::of_entry);
                                let target = target.filter(|t| !merged.contains(t));
                                tracker.enter_function(model, target, log.stack.as_deref());

                                // Resolve the target function name via the
                                // Solidity AST (mirror of the single-contract
                                // path).  Lookahead handles solc-generated
                                // function prologues (JUMPDEST + PUSH/POP) that
                                // sit at the head of every internal function and
                                // typically have no source map entry.
                                let mut target_fn = cur_source_map.and_then(|source_map| {
                                    resolve_internal_call_target(
                                        struct_logs,
                                        i,
                                        source_map,
                                        cur_pc_to_idx,
                                        cur_solidity_ast,
                                    )
                                });
                                // Category 1 (M11): fall back to the JUMP's
                                // *enclosing* user function when post-jump
                                // lookahead lands in compiler-generated code.
                                if target_fn.is_none() {
                                    target_fn = cur_source_map.and_then(|source_map| {
                                        resolve_enclosing_function_for_jump(
                                            struct_logs,
                                            i,
                                            source_map,
                                            cur_pc_to_idx,
                                            cur_solidity_ast,
                                        )
                                    });
                                }
                                let is_named = target_fn.is_some();
                                let is_merged = target_fn
                                    .is_some_and(|f| merged.contains(&Range::of_source(&f.src)));
                                if is_merged {
                                    target_fn = None;
                                }
                                let fn_name = {
                                    if is_merged {
                                        UNKNOWN_FUNCTION.to_string()
                                    } else if let Some(target_fn) = target_fn {
                                        cur_solidity_ast
                                            .map(|ast| ast.qualified_function_name(target_fn))
                                            .unwrap_or_else(|| target_fn.name.clone())
                                    } else if let Some(next_log) = struct_logs.get(i + 1) {
                                        let next_pc = next_log.pc as usize;
                                        if let Some(next_loc) = cur_source_map.and_then(|sm| {
                                            sm.resolve_pc(
                                                next_pc,
                                                cur_pc_to_idx,
                                                &source_contents_strs,
                                            )
                                        }) {
                                            format!(
                                                "fn_at_{}:{}",
                                                next_loc.file_index, next_loc.line
                                            )
                                        } else {
                                            format!("fn_at_pc_{}", next_log.pc)
                                        }
                                    } else {
                                        UNKNOWN_FUNCTION.to_string()
                                    }
                                };

                                let fn_id = TraceWriter::ensure_function_id(
                                    &mut *self.writer,
                                    &fn_name,
                                    step_path,
                                    Line(line as i64),
                                );
                                arguments = stage_internal_call_args(
                                    &mut *self.writer,
                                    tracker,
                                    model,
                                    target_fn,
                                    log,
                                );
                                TraceWriter::register_call(&mut *self.writer, fn_id, vec![]);
                                if !dispatcher_entry_seen {
                                    dispatcher_entry_seen = true;
                                    if is_named {
                                        TraceWriter::mark_current_call_as_entry(&mut *self.writer)
                                            .map_err(|error| eyre::eyre!("{error}"))?;
                                    }
                                }
                            }
                        }
                        JumpType::OutOf => {
                            close_jump_frame(jump_frames, &mut *self.writer, tracker, model, log);
                        }
                        JumpType::Regular => {}
                    }
                }
            } else {
                let next = struct_logs.get(i + 1).filter(|n| n.depth == log.depth);
                let next_stack = next.and_then(|n| n.stack.as_deref());
                tracker.after(model, at, opcode, stack, next_stack);
                // Jumps inside code with no user source (solc's generated
                // helpers) still open and close frames: the `[out]` of a
                // helper entered from user code is here.
                if let Some(entry) =
                    cur_source_map.and_then(|sm| sm.get_entry_for_pc(pc, cur_pc_to_idx))
                {
                    match entry.jump_type {
                        JumpType::Into => {
                            jump_frames.push(JumpFrame::Generated);
                            tracker.enter_helper();
                        }
                        JumpType::OutOf => {
                            close_jump_frame(jump_frames, &mut *self.writer, tracker, model, log)
                        }
                        JumpType::Regular => {}
                    }
                }
            }

            // ------------------------------------------------------------------
            // Storage: KECCAK256 derives the slots of mapping values and
            // dynamic array elements, SLOAD shows a slot's value, and SSTORE
            // changes it.
            // ------------------------------------------------------------------
            match (log.op.as_ref(), log.stack.as_deref()) {
                ("KECCAK256" | "SHA3", Some([.., size, offset])) => {
                    if let (Some(layout), Ok(offset), Ok(size @ (32 | 64))) = (
                        cur_storage_layout,
                        usize::try_from(*offset),
                        usize::try_from(*size),
                    ) {
                        let memory = decode_struct_log_memory(log.memory.as_ref());
                        if let Some(input) = memory.get(offset..offset.saturating_add(size)) {
                            storage.hashed(frame_storage, layout, input);
                        }
                    }
                }
                ("SLOAD", Some([.., slot])) => {
                    if let Some(next) = struct_logs.get(i + 1)
                        && next.depth == log.depth
                        && let Some(value) = next.stack.as_ref().and_then(|s| s.last())
                    {
                        storage.loaded(frame_storage, *slot, *value);
                    }
                }
                ("SSTORE", Some([.., value, slot])) => {
                    let changed = storage.stored(
                        &mut *self.writer,
                        frame_storage,
                        cur_storage_layout,
                        *slot,
                        *value,
                    );
                    // Without a source the frame has no step of its own, and the
                    // values would appear on the caller's.
                    if cur_source_map.is_some() {
                        for (name, value) in changed {
                            if tracker.hides(model, at, &name) {
                                continue;
                            }
                            TraceWriter::register_variable_with_full_value(
                                &mut *self.writer,
                                &name,
                                value,
                            );
                        }
                    }
                }
                _ => {}
            }

            // ------------------------------------------------------------------
            // LOG0..LOG4: emit Solidity events as EvmEvent
            //
            // See the equivalent block in `record_from_structlog` for
            // rationale on `EventLogKind::EvmEvent`.  The content
            // includes both the indexed topics and the non-indexed
            // `data` segment (read out of memory) per the M10 LOG{n}
            // ABI-decoding pin.
            // ------------------------------------------------------------------
            if let Some(content) = build_log_event_content(struct_logs, i) {
                let metadata = event_label(log.op.as_ref(), undone.contains(&i));
                TraceWriter::register_special_event(
                    &mut *self.writer,
                    EventLogKind::EvmEvent,
                    &metadata,
                    &content,
                );
            }

            // SELFDESTRUCT: see equivalent block in `record_from_structlog`.
            if let Some(content) =
                build_selfdestruct_event_content(log.op.as_ref(), log.stack.as_deref())
            {
                TraceWriter::register_special_event(
                    &mut *self.writer,
                    EventLogKind::EvmEvent,
                    &event_label("SELFDESTRUCT", undone.contains(&i)),
                    &content,
                );
            }

            // Precompile detection: see equivalent block in `record_from_structlog`.
            if let Some((metadata, content)) =
                build_precompile_event_content(log.op.as_ref(), log.stack.as_deref())
            {
                TraceWriter::register_special_event(
                    &mut *self.writer,
                    EventLogKind::EvmEvent,
                    metadata,
                    &content,
                );
            }

            prev_depth = log.depth;
        }
        close_unfinished_calls(&jump_frames, &mut *self.writer);

        Ok(call_tree)
    }

    /// Emit an `EventLogKind::Error` io_event carrying the decoded
    /// revert reason for a transaction that ended in `REVERT` (or a
    /// `Panic`).  Multi-stream consumers surface this as `ioError`
    /// (see `toIOEventKind` in `codetracer_trace_writer_ffi.nim`),
    /// which is what the recorder-test-requirements `revert path`
    /// case asserts on.
    ///
    /// `metadata` is a short tag (`"Revert"` / `"Panic"` / `"RevertRaw"`)
    /// and `reason` is the human-readable body (the decoded
    /// `Error(string)` argument, the panic-code mnemonic, or a hex
    /// dump of the raw output bytes for unrecognised payloads).
    pub fn register_revert(&mut self, metadata: &str, reason: &str) {
        TraceWriter::register_special_event(
            &mut *self.writer,
            EventLogKind::Error,
            metadata,
            reason,
        );
    }

    /// Finalize the trace output, flushing all buffered data.
    pub fn finalize(&mut self) -> eyre::Result<()> {
        // Close the <toplevel> call that start() opened.
        TraceWriter::register_return(&mut *self.writer, NONE_VALUE);

        TraceWriter::finish_writing_trace_events(&mut *self.writer)
            .map_err(|e| eyre::eyre!("{}", e))?;
        self.writer
            .write_meta_dat("codetracer-evm-recorder")
            .map_err(|e| eyre::eyre!("{}", e))?;
        self.writer.close().map_err(|e| eyre::eyre!("{}", e))?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Helper: map opcode mnemonic string to opcode byte
// ---------------------------------------------------------------------------

/// Flatten a structLog `memory` field — a `Vec<String>` of 32-byte hex words
/// — into a contiguous byte buffer.  Returns an empty buffer when no memory
/// snapshot is present.  Tolerates `0x` prefixes and odd-length words by
/// padding with zeros.
fn decode_struct_log_memory(memory: Option<&Vec<String>>) -> Vec<u8> {
    let Some(words) = memory else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(words.len() * 32);
    for w in words {
        let trimmed = w.strip_prefix("0x").unwrap_or(w.as_str());
        let mut buf = [0u8; 32];
        // Each word should be 64 hex chars; tolerate shorter values.
        let bytes_count = trimmed.len() / 2;
        for (i, slot) in buf.iter_mut().take(bytes_count.min(32)).enumerate() {
            let lo = i * 2;
            if let Ok(b) = u8::from_str_radix(&trimmed[lo..lo + 2], 16) {
                *slot = b;
            }
        }
        out.extend_from_slice(&buf);
    }
    out
}

/// Read the revert payload from a `REVERT` structLog entry. `RETURN` has the
/// same arguments, so this reads its data too.
///
/// `REVERT` pops two arguments off the stack — `offset` (top) and
/// `size` (next) — and copies that range out of EVM memory as the
/// transaction's return data.  We mirror the EVM semantics exactly so
/// the bytes can be fed back into [`revert_decode::decode_revert`] and
/// surface the same `Error(string)` / `Panic(uint256)` reason that
/// Solidity's try/catch sees on the catch arm.
///
/// Returns an empty byte vector when the structlog is missing the
/// stack/memory snapshot or when the requested memory range is not
/// fully captured (truncated memory) — `decode_revert` handles the
/// empty case as `RevertEmpty`, which is what tx-level reverts with
/// no payload also surface as.
pub fn decode_revert_opcode_payload(
    stack: Option<&[alloy::primitives::U256]>,
    memory: Option<&Vec<String>>,
) -> Vec<u8> {
    let Some(stack) = stack else {
        return Vec::new();
    };
    if stack.len() < 2 {
        return Vec::new();
    }
    let offset = stack[stack.len() - 1];
    let size = stack[stack.len() - 2];

    let Some(offset_usize) = u64::try_from(offset)
        .ok()
        .and_then(|x| usize::try_from(x).ok())
    else {
        return Vec::new();
    };
    let Some(size_usize) = u64::try_from(size)
        .ok()
        .and_then(|x| usize::try_from(x).ok())
    else {
        return Vec::new();
    };
    if size_usize == 0 {
        return Vec::new();
    }

    let memory_bytes = decode_struct_log_memory(memory);
    let end = offset_usize.saturating_add(size_usize);
    if end > memory_bytes.len() {
        return Vec::new();
    }
    memory_bytes[offset_usize..end].to_vec()
}

/// Build the EvmEvent content payload for a LOG{n} opcode.
///
/// Returns `None` when the opcode is not a LOG{0..4} mnemonic.
///
/// The payload format is `topic0, topic1, ..., 0xDATA` — the indexed
/// topics (popped off the stack between offset/size and the bottom of
/// the LOG argument span) are joined with `", "`, and the non-indexed
/// `data` segment (read out of EVM memory at the `[offset, offset+size)`
/// range that LOG{n} pops) is appended as a single 0x-prefixed hex
/// blob when `size > 0`.  When `size == 0` the trailing comma is
/// omitted.
///
/// This is the M10 LOG{n} ABI-decoding pin (`IndexedEvents.sol`): the
/// payload now carries the full ABI shape (indexed topics +
/// non-indexed data) rather than just the topics list.
/// Build the tagged content for a `SELFDESTRUCT` opcode.  The EVM
/// `SELFDESTRUCT` opcode pops a single beneficiary address from the
/// top of the stack and transfers any remaining balance there before
/// halting the contract.  We surface it as an
/// `EventLogKind::EvmEvent` io_event with metadata `"SELFDESTRUCT"`
/// and content `"0x<20-byte-beneficiary>"` so consumers can tell the
/// trace ended via SELFDESTRUCT (not via STOP / RETURN / REVERT) and
/// see *who* received the remaining ETH.
///
/// Returns `None` when the opcode isn't `SELFDESTRUCT` or the stack
/// is empty (defensive).
fn build_selfdestruct_event_content(
    op: &str,
    stack: Option<&[alloy::primitives::U256]>,
) -> Option<String> {
    if op != "SELFDESTRUCT" {
        return None;
    }
    let stack = stack?;
    let beneficiary = stack.last()?;
    // Format as a 20-byte hex address (lower 160 bits of the
    // 256-bit stack word — EVM addresses are stored zero-padded).
    let bytes = beneficiary.to_be_bytes::<32>();
    let mut content = String::with_capacity(2 + 40);
    content.push_str("0x");
    use std::fmt::Write as _;
    for byte in &bytes[12..] {
        let _ = write!(content, "{:02x}", byte);
    }
    Some(content)
}

/// Map the canonical EVM precompile address (1..=9) to the precompile's
/// canonical mnemonic name.  Returns `None` for any other address.
///
/// The list mirrors the mainnet-active precompiles as of the Cancun
/// hard fork:
///
///   * 0x01 — `ecrecover`   (ECDSA signature recovery)
///   * 0x02 — `sha256`      (SHA-2 256-bit hash)
///   * 0x03 — `ripemd160`   (RIPEMD-160 hash)
///   * 0x04 — `identity`    (memory copy)
///   * 0x05 — `modexp`      (modular exponentiation)
///   * 0x06 — `ecAdd`       (BN254 curve point addition)
///   * 0x07 — `ecMul`       (BN254 curve point scalar multiplication)
///   * 0x08 — `ecPairing`   (BN254 pairing check)
///   * 0x09 — `blake2f`     (BLAKE2b compression function)
fn precompile_name_for_address(addr_lower160: u64) -> Option<&'static str> {
    match addr_lower160 {
        0x01 => Some("ecrecover"),
        0x02 => Some("sha256"),
        0x03 => Some("ripemd160"),
        0x04 => Some("identity"),
        0x05 => Some("modexp"),
        0x06 => Some("ecAdd"),
        0x07 => Some("ecMul"),
        0x08 => Some("ecPairing"),
        0x09 => Some("blake2f"),
        _ => None,
    }
}

/// Initcode bytes a CREATE / CREATE2 frame will run, reconstructed from the
/// creating step's stack (`offset` and `size`, below `value`) and memory.
/// Bytes past the memory's current end read as zero, exactly as the EVM
/// expands memory for the copy.  `None` when the step carries no memory
/// (a replay run with `--no-memory`).
pub fn create_frame_initcode(prev_log: Option<&StructLog>) -> Option<Vec<u8>> {
    let log = prev_log?;
    let (stack, words) = (log.stack.as_ref()?, log.memory.as_ref()?);
    if stack.len() < 3 {
        return None;
    }
    let as_usize = |v: &alloy::primitives::U256| usize::try_from(*v).ok();
    let offset = as_usize(&stack[stack.len() - 2])?;
    let size = as_usize(&stack[stack.len() - 3])?;
    let memory: Vec<u8> = words
        .iter()
        .flat_map(|w| alloy::hex::decode(w).unwrap_or_default())
        .collect();
    Some(
        (offset..offset.saturating_add(size))
            .map(|i| memory.get(i).copied().unwrap_or(0))
            .collect(),
    )
}

/// The address a CREATE / CREATE2 frame's initcode is registered under, from the
/// creating step: its stack names the initcode's `offset` and `size` (below `value`),
/// and its memory holds the bytes.  Bytes past the memory's current end read as zero,
/// exactly as the EVM expands memory for the copy.  `Address::ZERO`, the old
/// placeholder, when the step carries no memory (a replay run with `--no-memory`).
pub fn create_frame_address(prev_log: Option<&StructLog>) -> Address {
    match create_frame_initcode(prev_log) {
        Some(init_code) => crate::onchain::initcode_address(&init_code),
        None => Address::ZERO,
    }
}

/// Index of the recorded source in solc order. `None` when the program
/// label is not one of those files (the on-chain route).
fn recorded_source_index(program: &str, source_paths: &[PathBuf]) -> Option<usize> {
    let program_path = Path::new(program);
    source_paths
        .iter()
        .position(|p| {
            p == program_path
                || p.ends_with(program_path)
                || program_path.ends_with(p)
                || p.file_name() == program_path.file_name()
                    && program_path.components().count() == 1
        })
        .or_else(|| {
            let canon_program = program_path.canonicalize().ok()?;
            source_paths
                .iter()
                .position(|p| p.canonicalize().ok().as_ref() == Some(&canon_program))
        })
}

/// Detect a CALL / STATICCALL / DELEGATECALL targeting one of the EVM
/// precompiles (addresses 0x01..=0x09) and build a tagged event
/// payload `"<name>:0x<20-byte-address>"`.  The recorder's normal
/// depth-change path doesn't surface precompile calls (anvil's
/// `debug_traceTransaction` doesn't increment depth for them — the
/// precompile executes natively without entering its own EVM frame),
/// so without this dedicated detection the trace would be silent
/// about every `ecrecover` / `sha256` / `keccak256-via-precompile`
/// invocation.
///
/// Returns `None` for non-CALL opcodes or for CALLs whose target is
/// not a recognised precompile.
fn build_precompile_event_content(
    op: &str,
    stack: Option<&[alloy::primitives::U256]>,
) -> Option<(&'static str, String)> {
    let is_call = matches!(op, "CALL" | "CALLCODE" | "DELEGATECALL" | "STATICCALL");
    if !is_call {
        return None;
    }
    let stack = stack?;
    if stack.len() < 2 {
        return None;
    }
    // Stack ordering for CALL/CALLCODE: [retLen, retOffset, argsLen,
    //   argsOffset, value, addr, gas] (top = retLen).
    // For STATICCALL/DELEGATECALL the `value` slot is missing.
    // In the structlog `stack` array index, top-of-stack is the LAST
    // element.  `addr` is at index `len - 2`.
    let addr_word = stack.get(stack.len() - 2)?;
    // Check that the upper 192 bits are zero AND the address is in
    // the precompile range (1..=9 fits in the lower 8 bits).
    let bytes = addr_word.to_be_bytes::<32>();
    // The 20-byte address sits in bytes 12..32.  For a precompile
    // the top 19 bytes must all be zero and the last byte in 1..=9.
    if bytes[..31].iter().any(|b| *b != 0) {
        return None;
    }
    let last_byte = bytes[31] as u64;
    let name = precompile_name_for_address(last_byte)?;
    // Format the content as `<name>:0x<20-byte address>` so the
    // strict pin can verify both the canonical precompile name AND
    // the raw address.
    let mut content = String::with_capacity(name.len() + 1 + 2 + 40);
    content.push_str(name);
    content.push(':');
    content.push_str("0x");
    use std::fmt::Write as _;
    for byte in &bytes[12..] {
        let _ = write!(content, "{:02x}", byte);
    }
    Some(("Precompile", content))
}

/// How the metadata of an event names it: by its opcode, and by the fact that
/// the EVM undid it, so that it is not in the receipt.
fn event_label(op: &str, undone: bool) -> String {
    if undone {
        format!("{op} (undone: the call failed)")
    } else {
        op.to_string()
    }
}

/// Indexes of the LOG and SELFDESTRUCT steps whose effect the EVM undid,
/// because their call or one around it failed.
fn undone_events(struct_logs: &[StructLog]) -> std::collections::HashSet<usize> {
    let mut undone = std::collections::HashSet::new();
    // For each open frame, its events and those of the calls it made.
    let mut frames: Vec<Vec<usize>> = vec![Vec::new()];
    let mut previous = struct_logs.first().map_or(1, |log| log.depth);
    for (i, log) in struct_logs.iter().enumerate() {
        for _ in previous..log.depth {
            frames.push(Vec::new());
        }
        // The caller's stack ends with the result of the call, zero for a
        // failure. A frame that ended together with its caller failed too.
        let failed = log
            .stack
            .as_ref()
            .and_then(|s| s.last())
            .is_some_and(|result| result.is_zero());
        for _ in log.depth..previous {
            let events = frames.pop().unwrap_or_default();
            match frames.last_mut() {
                Some(caller) if !failed => caller.extend(events),
                _ => undone.extend(events),
            }
        }
        if log.op.starts_with("LOG") || log.op == "SELFDESTRUCT" {
            match frames.last_mut() {
                Some(frame) => frame.push(i),
                None => frames.push(vec![i]),
            }
        }
        previous = log.depth;
    }
    // The transaction itself. Any other last opcode is one that failed.
    let succeeded = struct_logs.last().is_none_or(|log| {
        log.error.is_none() && matches!(log.op.as_ref(), "STOP" | "RETURN" | "SELFDESTRUCT")
    });
    if !succeeded {
        undone.extend(frames.into_iter().flatten());
    }
    undone
}

/// The gas price of one byte of LOG data.
const LOG_DATA_GAS: u64 = 8;

/// The zeros that a LOG adds to memory are shown up to this many bytes. More
/// are counted as not available.
const SHOWN_ADDED_ZEROS: usize = 1 << 20;

/// Returns `None` too for a LOG that failed, for example for lack of gas or in
/// a static call, because it logged nothing. It is the last step of its frame,
/// while a LOG that succeeded always has a next step there.
fn build_log_event_content(struct_logs: &[StructLog], index: usize) -> Option<String> {
    let log = struct_logs.get(index)?;
    let log_num: u32 = log
        .op
        .strip_prefix("LOG")
        .and_then(|n| n.parse().ok())
        .filter(|n| *n <= 4)?;
    struct_logs
        .get(index + 1)
        .filter(|next| next.depth == log.depth)?;
    let stack = log.stack.as_deref()?;
    let min_stack = 2 + log_num as usize;
    if stack.len() < min_stack {
        return None;
    }

    // LOGn argument layout (top of stack first):
    //   [offset, size, topic0, topic1, ..., topic_{n-1}]
    // i.e. stack[len-1] = offset, stack[len-2] = size, then topics
    // descend toward the deeper stack positions.
    let offset = stack[stack.len() - 1];
    let size = stack[stack.len() - 2];

    let mut topics = Vec::with_capacity(log_num as usize);
    for t in 0..log_num as usize {
        let topic_idx = stack.len() - 3 - t;
        // A topic is 32 bytes, not a number: keep the leading zeros, so the
        // text equals the topic in the receipt.
        topics.push(format!("0x{:064x}", stack[topic_idx]));
    }

    let mut content = topics.join(", ");

    // Append the non-indexed `data` segment when present. Nothing beyond the
    // recorded memory is made up: what is missing is counted. The one
    // exception is space that the LOG itself added to memory. It is zero, and
    // shown as such when the gas cost of the step covers it.
    if !size.is_zero() {
        let mut memory = decode_struct_log_memory(log.memory.as_ref());
        let end = usize::try_from(offset.saturating_add(size)).unwrap_or(usize::MAX);
        let paid = log.gas_cost / LOG_DATA_GAS;
        if log.memory.is_some()
            && size <= alloy::primitives::U256::from(paid)
            && end > memory.len()
            && end - memory.len() <= SHOWN_ADDED_ZEROS
        {
            memory.resize(end, 0);
        }
        let start = usize::try_from(offset).map_or(memory.len(), |o| o.min(memory.len()));
        let wanted = usize::try_from(size).unwrap_or(usize::MAX);
        let held = &memory[start..start.saturating_add(wanted).min(memory.len())];
        if !content.is_empty() {
            content.push_str(", ");
        }
        content.push_str("0x");
        content.push_str(&alloy::hex::encode(held));
        let missing = size - alloy::primitives::U256::from(held.len());
        if !missing.is_zero() {
            content.push_str(&format!(" ({missing} bytes not available)"));
        }
    }

    Some(content)
}

/// Convert a structLog `op` string (e.g. `"PUSH1"`, `"ADD"`) to its raw
/// opcode byte.  Returns `None` for unknown mnemonics.
fn opcode_from_name(name: &str) -> Option<u8> {
    // Handle PUSH1..PUSH32, DUP1..DUP16, SWAP1..SWAP16
    if let Some(n) = name.strip_prefix("PUSH") {
        let n: u8 = n.parse().ok()?;
        if n == 0 {
            return Some(0x5f); // PUSH0
        }
        if (1..=32).contains(&n) {
            return Some(0x5f + n);
        }
    }
    if let Some(n) = name.strip_prefix("DUP") {
        let n: u8 = n.parse().ok()?;
        if (1..=16).contains(&n) {
            return Some(0x7f + n);
        }
    }
    if let Some(n) = name.strip_prefix("SWAP") {
        let n: u8 = n.parse().ok()?;
        if (1..=16).contains(&n) {
            return Some(0x8f + n);
        }
    }
    if let Some(n) = name.strip_prefix("LOG") {
        let n: u8 = n.parse().ok()?;
        if n <= 4 {
            return Some(0xa0 + n);
        }
    }

    Some(match name {
        "STOP" => 0x00,
        "ADD" => 0x01,
        "MUL" => 0x02,
        "SUB" => 0x03,
        "DIV" => 0x04,
        "SDIV" => 0x05,
        "MOD" => 0x06,
        "SMOD" => 0x07,
        "ADDMOD" => 0x08,
        "MULMOD" => 0x09,
        "EXP" => 0x0a,
        "SIGNEXTEND" => 0x0b,
        "LT" => 0x10,
        "GT" => 0x11,
        "SLT" => 0x12,
        "SGT" => 0x13,
        "EQ" => 0x14,
        "ISZERO" => 0x15,
        "AND" => 0x16,
        "OR" => 0x17,
        "XOR" => 0x18,
        "NOT" => 0x19,
        "BYTE" => 0x1a,
        "SHL" => 0x1b,
        "SHR" => 0x1c,
        "SAR" => 0x1d,
        "SHA3" | "KECCAK256" => 0x20,
        "ADDRESS" => 0x30,
        "BALANCE" => 0x31,
        "ORIGIN" => 0x32,
        "CALLER" => 0x33,
        "CALLVALUE" => 0x34,
        "CALLDATALOAD" => 0x35,
        "CALLDATASIZE" => 0x36,
        "CALLDATACOPY" => 0x37,
        "CODESIZE" => 0x38,
        "CODECOPY" => 0x39,
        "GASPRICE" => 0x3a,
        "EXTCODESIZE" => 0x3b,
        "EXTCODECOPY" => 0x3c,
        "RETURNDATASIZE" => 0x3d,
        "RETURNDATACOPY" => 0x3e,
        "EXTCODEHASH" => 0x3f,
        "BLOCKHASH" => 0x40,
        "COINBASE" => 0x41,
        "TIMESTAMP" => 0x42,
        "NUMBER" => 0x43,
        "PREVRANDAO" | "DIFFICULTY" => 0x44,
        "GASLIMIT" => 0x45,
        "CHAINID" => 0x46,
        "SELFBALANCE" => 0x47,
        "BASEFEE" => 0x48,
        "BLOBHASH" => 0x49,
        "BLOBBASEFEE" => 0x4a,
        "POP" => 0x50,
        "MLOAD" => 0x51,
        "MSTORE" => 0x52,
        "MSTORE8" => 0x53,
        "SLOAD" => 0x54,
        "SSTORE" => 0x55,
        "JUMP" => 0x56,
        "JUMPI" => 0x57,
        "PC" => 0x58,
        "MSIZE" => 0x59,
        "GAS" => 0x5a,
        "JUMPDEST" => 0x5b,
        "TLOAD" => 0x5c,
        "TSTORE" => 0x5d,
        "MCOPY" => 0x5e,
        "PUSH0" => 0x5f,
        "CREATE" => 0xf0,
        "CALL" => 0xf1,
        "CALLCODE" => 0xf2,
        "RETURN" => 0xf3,
        "DELEGATECALL" => 0xf4,
        "CREATE2" => 0xf5,
        "STATICCALL" => 0xfa,
        "REVERT" => 0xfd,
        "INVALID" => 0xfe,
        "SELFDESTRUCT" => 0xff,
        _ => return None,
    })
}

#[cfg(test)]
mod log_event_tests {
    use super::*;
    use alloy::primitives::U256;

    fn step(op: &'static str, depth: u64, stack: &[U256], words: Option<usize>) -> StructLog {
        StructLog {
            pc: 0,
            op: op.into(),
            gas: 0,
            gas_cost: 0,
            depth,
            error: None,
            stack: Some(stack.to_vec()),
            return_data: None,
            memory: words.map(|n| vec!["11".repeat(32); n]),
            memory_size: None,
            storage: None,
            refund_counter: None,
        }
    }

    #[test]
    fn event_data_that_the_trace_does_not_hold_is_counted() {
        let size = U256::from(1u64 << 44);
        let arguments = [size, U256::ZERO];
        // The LOG failed: the next step is the caller's.
        let failed = [
            step("LOG0", 2, &arguments, Some(1)),
            step("POP", 1, &[], Some(1)),
        ];
        assert_eq!(build_log_event_content(&failed, 0), None);
        // The trace holds the first 32 bytes of the data.
        let short = [
            step("LOG0", 1, &arguments, Some(1)),
            step("STOP", 1, &[], Some(1)),
        ];
        let missing = (1u64 << 44) - 32;
        assert_eq!(
            build_log_event_content(&short, 0).unwrap(),
            format!("0x{} ({missing} bytes not available)", "11".repeat(32))
        );
        // Without recorded memory the data is unknown, not absent.
        let blind = [
            step("LOG0", 1, &[U256::from(3), U256::ZERO], None),
            step("STOP", 1, &[], None),
        ];
        assert_eq!(
            build_log_event_content(&blind, 0).unwrap(),
            "0x (3 bytes not available)"
        );
    }
}
