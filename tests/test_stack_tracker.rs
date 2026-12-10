//! Behaviour tests for `stack_tracker`: the symbolic stack that mirrors the
//! EVM stack so the recorder can read local variables out of a structLog's
//! concrete `stack`.
//!
//! The tracker must apply each opcode's documented stack effect (items
//! popped, items pushed), carry variable labels through DUP and SWAP, and
//! leave results of computations unlabelled.  These tests observe that
//! only through the public API: `depth`, `get_variable_value` and
//! `all_variable_values` against a concrete stack.

use alloy::primitives::U256;
use codetracer_evm_recorder::solidity_ast::{SourceRange, VarDecl};
use codetracer_evm_recorder::stack_tracker::{StackTracker, VarAssignment};

const DEPTH: usize = 20;

fn range(offset: i32, length: i32) -> SourceRange {
    SourceRange {
        offset,
        length,
        file_index: 0,
    }
}

fn var(name: &str, src: SourceRange, statement_range: Option<SourceRange>) -> VarDecl {
    VarDecl {
        name: name.to_string(),
        type_name: "uint256".to_string(),
        declaration_offset: src.offset,
        src,
        statement_range,
    }
}

fn labels(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("v{i}")).collect()
}

/// A concrete stack whose value at each position is the position itself.
fn concrete(depth: usize) -> Vec<U256> {
    (0..depth).map(U256::from).collect()
}

/// A tracker holding `depth` slots labelled `v0` (bottom) .. `v{depth-1}` (top).
fn labelled(depth: usize) -> StackTracker {
    let mut t = StackTracker::new();
    t.seed_top_labels(depth, &labels(depth));
    t
}

/// The labels visible on the tracker, as `(name, position)` sorted by position.
fn visible(t: &StackTracker) -> Vec<(String, usize)> {
    let mut v: Vec<(String, usize)> = t
        .all_variable_values(&concrete(t.depth()))
        .into_iter()
        .map(|(name, value)| (name, value.to::<usize>()))
        .collect();
    v.sort_by_key(|(_, pos)| *pos);
    v
}

fn expected_labels(range: std::ops::Range<usize>) -> Vec<(String, usize)> {
    range.map(|i| (format!("v{i}"), i)).collect()
}

// ---------------------------------------------------------------------------
// Opcode stack effects
// ---------------------------------------------------------------------------

/// `(opcode, popped, pushed)` for every opcode the tracker models,
/// taken from the EVM's opcode table (DUP, SWAP and PUSH are tested apart).
const STACK_EFFECTS: &[(u8, usize, usize)] = &[
    (0x00, 0, 0), // STOP
    (0x01, 2, 1), // ADD
    (0x02, 2, 1), // MUL
    (0x03, 2, 1), // SUB
    (0x04, 2, 1), // DIV
    (0x05, 2, 1), // SDIV
    (0x06, 2, 1), // MOD
    (0x07, 2, 1), // SMOD
    (0x08, 3, 1), // ADDMOD
    (0x09, 3, 1), // MULMOD
    (0x0a, 2, 1), // EXP
    (0x0b, 2, 1), // SIGNEXTEND
    (0x10, 2, 1), // LT
    (0x11, 2, 1), // GT
    (0x12, 2, 1), // SLT
    (0x13, 2, 1), // SGT
    (0x14, 2, 1), // EQ
    (0x15, 1, 1), // ISZERO
    (0x16, 2, 1), // AND
    (0x17, 2, 1), // OR
    (0x18, 2, 1), // XOR
    (0x19, 1, 1), // NOT
    (0x1a, 2, 1), // BYTE
    (0x1b, 2, 1), // SHL
    (0x1c, 2, 1), // SHR
    (0x1d, 2, 1), // SAR
    (0x20, 2, 1), // KECCAK256
    (0x30, 0, 1), // ADDRESS
    (0x31, 1, 1), // BALANCE
    (0x32, 0, 1), // ORIGIN
    (0x33, 0, 1), // CALLER
    (0x34, 0, 1), // CALLVALUE
    (0x35, 1, 1), // CALLDATALOAD
    (0x36, 0, 1), // CALLDATASIZE
    (0x37, 3, 0), // CALLDATACOPY
    (0x38, 0, 1), // CODESIZE
    (0x39, 3, 0), // CODECOPY
    (0x3a, 0, 1), // GASPRICE
    (0x3b, 1, 1), // EXTCODESIZE
    (0x3c, 4, 0), // EXTCODECOPY
    (0x3d, 0, 1), // RETURNDATASIZE
    (0x3e, 3, 0), // RETURNDATACOPY
    (0x3f, 1, 1), // EXTCODEHASH
    (0x40, 1, 1), // BLOCKHASH
    (0x41, 0, 1), // COINBASE
    (0x42, 0, 1), // TIMESTAMP
    (0x43, 0, 1), // NUMBER
    (0x44, 0, 1), // PREVRANDAO
    (0x45, 0, 1), // GASLIMIT
    (0x46, 0, 1), // CHAINID
    (0x47, 0, 1), // SELFBALANCE
    (0x48, 0, 1), // BASEFEE
    (0x49, 1, 1), // BLOBHASH
    (0x4a, 0, 1), // BLOBBASEFEE
    (0x50, 1, 0), // POP
    (0x51, 1, 1), // MLOAD
    (0x52, 2, 0), // MSTORE
    (0x53, 2, 0), // MSTORE8
    (0x54, 1, 1), // SLOAD
    (0x55, 2, 0), // SSTORE
    (0x56, 1, 0), // JUMP
    (0x57, 2, 0), // JUMPI
    (0x58, 0, 1), // PC
    (0x59, 0, 1), // MSIZE
    (0x5a, 0, 1), // GAS
    (0x5b, 0, 0), // JUMPDEST
    (0x5c, 1, 1), // TLOAD
    (0x5d, 2, 0), // TSTORE
    (0x5e, 3, 0), // MCOPY
    (0xa0, 2, 0), // LOG0
    (0xa1, 3, 0), // LOG1
    (0xa2, 4, 0), // LOG2
    (0xa3, 5, 0), // LOG3
    (0xa4, 6, 0), // LOG4
    (0xf0, 3, 1), // CREATE
    (0xf1, 7, 1), // CALL
    (0xf2, 7, 1), // CALLCODE
    (0xf3, 2, 0), // RETURN
    (0xf4, 6, 1), // DELEGATECALL
    (0xf5, 4, 1), // CREATE2
    (0xfa, 6, 1), // STATICCALL
    (0xfd, 2, 0), // REVERT
    (0xff, 1, 0), // SELFDESTRUCT
];

#[test]
fn each_opcode_pops_its_operands_and_pushes_an_unlabelled_result() {
    let mut failures = Vec::new();
    for &(opcode, popped, pushed) in STACK_EFFECTS {
        let mut t = labelled(DEPTH);
        let assignments = t.process_step(opcode, 0, None, &[]);
        let depth = DEPTH - popped + pushed;
        // The operands' labels are gone, the slots below keep theirs, and
        // the result (if any) carries no label.
        let want = expected_labels(0..DEPTH - popped);
        if t.depth() != depth || visible(&t) != want || !assignments.is_empty() {
            failures.push(format!(
                "opcode {opcode:#04x}: depth {} (want {depth}), labels {:?}",
                t.depth(),
                visible(&t)
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn push_opcodes_push_one_unlabelled_slot_without_a_source_offset() {
    for opcode in [0x5f_u8, 0x60, 0x70, 0x7f] {
        let mut t = labelled(DEPTH);
        let assignments = t.process_step(opcode, 0, None, &[]);
        assert_eq!(t.depth(), DEPTH + 1, "opcode {opcode:#04x}");
        assert_eq!(
            visible(&t),
            expected_labels(0..DEPTH),
            "opcode {opcode:#04x}"
        );
        assert!(assignments.is_empty());
    }
}

#[test]
fn push0_and_push32_label_a_declared_variable() {
    let x = var("x", range(10, 5), None);
    for opcode in [0x5f_u8, 0x7f] {
        let mut t = StackTracker::new();
        t.process_step(0x60, 0, None, &[]);
        let assignments = t.process_step(opcode, 0, Some(10), &[&x]);
        assert_eq!(
            assignments,
            vec![VarAssignment {
                name: "x".into(),
                stack_position: 1
            }],
            "opcode {opcode:#04x}"
        );
        assert_eq!(t.get_variable_value("x", &concrete(2)), Some(U256::from(1)));
    }
}

#[test]
fn unknown_opcodes_leave_the_stack_unchanged() {
    for opcode in [0x0c_u8, 0x21, 0x4b, 0xa5, 0xef, 0xfe] {
        let mut t = labelled(DEPTH);
        t.process_step(opcode, 0, None, &[]);
        assert_eq!(t.depth(), DEPTH, "opcode {opcode:#04x}");
        assert_eq!(visible(&t), expected_labels(0..DEPTH));
    }
}

#[test]
fn popping_more_than_the_tracked_depth_empties_the_stack() {
    let mut t = labelled(2);
    t.process_step(0xf1, 0, None, &[]); // CALL pops 7, pushes 1
    assert_eq!(t.depth(), 1);
    assert!(visible(&t).is_empty());
}

// ---------------------------------------------------------------------------
// DUP / SWAP
// ---------------------------------------------------------------------------

#[test]
fn dup_n_copies_the_label_of_the_nth_slot_from_the_top() {
    for n in 1..=16usize {
        let mut t = labelled(DEPTH);
        t.process_step(0x80 + (n as u8 - 1), 0, None, &[]);
        assert_eq!(t.depth(), DEPTH + 1, "DUP{n}");
        let source = DEPTH - n;
        // The copy on top carries the duplicated slot's label, so that
        // label now resolves to the top of the concrete stack.
        let stack = concrete(DEPTH + 1);
        assert_eq!(
            t.get_variable_value(&format!("v{source}"), &stack),
            Some(U256::from(DEPTH)),
            "DUP{n}"
        );
    }
}

#[test]
fn dup_of_the_bottom_slot_copies_its_label() {
    let mut t = labelled(3);
    t.process_step(0x82, 0, None, &[]); // DUP3 on a 3-deep stack
    assert_eq!(
        t.get_variable_value("v0", &concrete(4)),
        Some(U256::from(3))
    );
}

#[test]
fn dup_deeper_than_the_stack_pushes_an_unlabelled_slot() {
    let mut t = labelled(2);
    t.process_step(0x82, 0, None, &[]); // DUP3 on a 2-deep stack
    assert_eq!(t.depth(), 3);
    assert_eq!(visible(&t), expected_labels(0..2));
}

#[test]
fn swap_n_exchanges_the_top_with_the_slot_n_below_it() {
    for n in 1..=16usize {
        let mut t = labelled(DEPTH);
        t.process_step(0x90 + (n as u8 - 1), 0, None, &[]);
        assert_eq!(t.depth(), DEPTH, "SWAP{n}");
        let top = DEPTH - 1;
        let other = top - n;
        let mut want = expected_labels(0..DEPTH);
        want[top].0 = format!("v{other}");
        want[other].0 = format!("v{top}");
        want.sort_by_key(|(_, pos)| *pos);
        assert_eq!(visible(&t), want, "SWAP{n}");
    }
}

#[test]
fn swap_deeper_than_the_stack_is_ignored() {
    let mut t = labelled(1);
    t.process_step(0x90, 0, None, &[]); // SWAP1 on a 1-deep stack
    assert_eq!(visible(&t), expected_labels(0..1));

    let mut t = labelled(3);
    t.process_step(0x92, 0, None, &[]); // SWAP3 on a 3-deep stack
    assert_eq!(visible(&t), expected_labels(0..3));
}

// ---------------------------------------------------------------------------
// seed_top_labels
// ---------------------------------------------------------------------------

#[test]
fn seed_top_labels_labels_the_topmost_slots_in_order() {
    let mut t = StackTracker::new();
    t.seed_top_labels(6, &["x".to_string(), "y".to_string()]);
    assert_eq!(t.depth(), 6);
    assert_eq!(
        visible(&t),
        vec![("x".to_string(), 4), ("y".to_string(), 5)]
    );
}

#[test]
fn seed_top_labels_can_label_every_slot() {
    let mut t = StackTracker::new();
    t.seed_top_labels(3, &labels(3));
    assert_eq!(visible(&t), expected_labels(0..3));
}

#[test]
fn seed_top_labels_with_more_labels_than_slots_labels_nothing() {
    let mut t = StackTracker::new();
    t.seed_top_labels(2, &labels(3));
    assert_eq!(t.depth(), 2);
    assert!(visible(&t).is_empty());
}

#[test]
fn seed_top_labels_replaces_the_previous_state() {
    let mut t = labelled(5);
    t.seed_top_labels(2, &[]);
    assert_eq!(t.depth(), 2);
    assert!(visible(&t).is_empty());
}

// ---------------------------------------------------------------------------
// Variable lookup
// ---------------------------------------------------------------------------

#[test]
fn the_most_recent_copy_of_a_variable_wins() {
    let mut t = labelled(3);
    t.process_step(0x81, 0, None, &[]); // DUP2: copies v1 to the top
    let stack = vec![
        U256::from(10),
        U256::from(11),
        U256::from(12),
        U256::from(13),
    ];
    assert_eq!(t.get_variable_value("v1", &stack), Some(U256::from(13)));
    let all = t.all_variable_values(&stack);
    let v1: Vec<_> = all.iter().filter(|(n, _)| n == "v1").collect();
    assert_eq!(v1, vec![&("v1".to_string(), U256::from(13))]);
    assert_eq!(all.len(), 3);
}

#[test]
fn variables_beyond_the_concrete_stack_have_no_value() {
    let t = labelled(3);
    let short = concrete(2);
    assert_eq!(t.get_variable_value("v2", &short), None);
    assert_eq!(t.get_variable_value("v1", &short), Some(U256::from(1)));
    let mut all = t.all_variable_values(&short);
    all.sort();
    assert_eq!(
        all,
        vec![
            ("v0".to_string(), U256::from(0)),
            ("v1".to_string(), U256::from(1))
        ]
    );
}

#[test]
fn reset_forgets_every_slot() {
    let mut t = labelled(4);
    t.reset();
    assert_eq!(t.depth(), 0);
    assert_eq!(t.get_variable_value("v3", &concrete(4)), None);
}

// ---------------------------------------------------------------------------
// Labelling pushes from source ranges
// ---------------------------------------------------------------------------

#[test]
fn an_exact_declaration_offset_wins_over_a_containing_range() {
    // `outer`'s statement covers offset 30, where `inner` is declared.
    let outer = var("outer", range(20, 5), Some(range(20, 40)));
    let inner = var("inner", range(30, 5), None);
    let mut t = StackTracker::new();
    let assignments = t.process_step(0x60, 0, Some(30), &[&outer, &inner]);
    assert_eq!(assignments[0].name, "inner");
}

#[test]
fn a_declaration_range_wins_over_a_statement_range() {
    let outer = var("outer", range(20, 5), Some(range(20, 40)));
    let inner = var("inner", range(30, 5), None);
    let mut t = StackTracker::new();
    let assignments = t.process_step(0x60, 0, Some(32), &[&outer, &inner]);
    assert_eq!(assignments[0].name, "inner");
}

#[test]
fn a_push_just_past_a_statement_range_is_unlabelled() {
    let a = var("a", range(100, 9), Some(range(100, 15)));
    let mut t = StackTracker::new();
    assert!(t.process_step(0x60, 0, Some(115), &[&a]).is_empty());
    assert!(t.process_step(0x60, 0, Some(114), &[&a]).len() == 1);
}

/// `uint256 sum = a + b;` compiles (unoptimised) to: a placeholder PUSH0,
/// the evaluation of `a + b`, then SWAP1 and POP to drop the placeholder.
/// The result is left on the stack, unlabelled; the tracker must give it
/// the variable's name once the placeholder is popped.
#[test]
fn an_expression_initialiser_is_labelled_once_its_placeholder_is_popped() {
    let sum = var("sum", range(100, 11), Some(range(100, 18)));
    let vars = [&sum];
    let inside = Some(114);
    let mut t = StackTracker::new();

    // Placeholder for `sum`.
    let a = t.process_step(0x5f, 0, Some(100), &vars);
    assert_eq!(a.len(), 1);
    // `a` and `b` (pushed by other statements), then ADD.
    t.process_step(0x60, 1, None, &vars);
    t.process_step(0x60, 3, None, &vars);
    // While the placeholder is still labelled, nothing is relabelled.
    assert!(t.process_step(0x01, 5, inside, &vars).is_empty());
    assert!(t.process_step(0x90, 6, inside, &vars).is_empty());
    // POP drops the placeholder: the sum on top becomes `sum`.
    let assignments = t.process_step(0x50, 7, inside, &vars);
    assert_eq!(
        assignments,
        vec![VarAssignment {
            name: "sum".into(),
            stack_position: 0
        }]
    );
    assert_eq!(t.depth(), 1);
    assert_eq!(
        t.get_variable_value("sum", &[U256::from(42)]),
        Some(U256::from(42))
    );
}

#[test]
fn no_label_is_recovered_outside_the_statement() {
    let sum = var("sum", range(100, 11), Some(range(100, 18)));
    let mut t = StackTracker::new();
    t.process_step(0x60, 0, None, &[]);
    assert!(t.process_step(0x60, 0, Some(300), &[&sum]).is_empty());
    assert!(t.process_step(0x50, 0, Some(300), &[&sum]).is_empty());
    assert!(t.process_step(0x50, 0, None, &[&sum]).is_empty());
    assert!(visible(&t).is_empty());
}
