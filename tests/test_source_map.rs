//! Behaviour tests for `source_map`: parsing solc's compressed `s:l:f:j:m`
//! source maps, mapping bytecode PCs to instruction indices, and resolving
//! a PC to a 1-based line and 0-based byte column.
//!
//! These need neither solc nor Anvil: they drive the public API with
//! hand-written source maps and bytecode.

use codetracer_evm_recorder::source_map::{
    JumpType, SourceLocation, SourceMap, SourceMapEntry, build_pc_to_instruction_index,
};

fn entry(offset: i32, length: i32, file_index: i32) -> SourceMapEntry {
    SourceMapEntry {
        offset,
        length,
        file_index,
        jump_type: JumpType::Regular,
        modifier_depth: 0,
    }
}

/// One instruction per PC: PC `n` is instruction `n`.
fn identity_pcs(n: usize) -> Vec<usize> {
    (0..n).collect()
}

// ---------------------------------------------------------------------------
// SourceMap::parse / from_entries / len / is_empty / get
// ---------------------------------------------------------------------------

#[test]
fn parse_keeps_every_field_of_a_full_entry() {
    let map = SourceMap::parse("7:3:2:i:1");
    assert_eq!(map.len(), 1);
    let e = map.get(0).expect("one entry");
    assert_eq!(
        (
            e.offset,
            e.length,
            e.file_index,
            e.jump_type,
            e.modifier_depth
        ),
        (7, 3, 2, JumpType::Into, 1)
    );
}

#[test]
fn parse_empty_fields_inherit_from_the_previous_entry() {
    let map = SourceMap::parse("7:3:2:o:1;;:5;9");
    assert_eq!(map.len(), 4);

    // `;;` — a wholly empty entry repeats the previous one.
    let e1 = map.get(1).unwrap();
    assert_eq!(
        (
            e1.offset,
            e1.length,
            e1.file_index,
            e1.jump_type,
            e1.modifier_depth
        ),
        (7, 3, 2, JumpType::OutOf, 1)
    );

    // `:5` — only the length changes.
    let e2 = map.get(2).unwrap();
    assert_eq!((e2.offset, e2.length, e2.file_index), (7, 5, 2));

    // `9` — only the offset changes.
    let e3 = map.get(3).unwrap();
    assert_eq!((e3.offset, e3.length, e3.file_index), (9, 5, 2));
    assert_eq!(e3.jump_type, JumpType::OutOf);
    assert_eq!(e3.modifier_depth, 1);
}

#[test]
fn parse_reads_a_negative_file_index_for_compiler_generated_code() {
    let map = SourceMap::parse("0:10:0;12:4:-1:-");
    assert_eq!(map.get(1).unwrap().file_index, -1);
    assert_eq!(map.get(1).unwrap().jump_type, JumpType::Regular);
}

#[test]
fn parse_of_a_non_empty_map_is_not_empty() {
    let map = SourceMap::parse("1:2:0");
    assert!(!map.is_empty());
    assert_eq!(map.len(), 1);
}

#[test]
fn from_entries_keeps_the_entries_in_instruction_order() {
    let map = SourceMap::from_entries(vec![entry(1, 1, 0), entry(5, 2, 0), entry(9, 3, 1)]);
    assert_eq!(map.len(), 3);
    assert!(!map.is_empty());
    let offsets: Vec<i32> = (0..3).map(|i| map.get(i).unwrap().offset).collect();
    assert_eq!(offsets, vec![1, 5, 9]);
    assert_eq!(map.get(2).unwrap().file_index, 1);
}

#[test]
fn from_entries_with_no_entries_is_empty() {
    let map = SourceMap::from_entries(Vec::new());
    assert!(map.is_empty());
    assert_eq!(map.len(), 0);
    assert!(map.get(0).is_none());
}

#[test]
fn get_past_the_last_instruction_is_none() {
    let map = SourceMap::parse("0:1:0;1:1:0");
    assert!(map.get(1).is_some());
    assert!(map.get(2).is_none());
}

// ---------------------------------------------------------------------------
// build_pc_to_instruction_index
// ---------------------------------------------------------------------------

#[test]
fn pc_index_counts_single_byte_opcodes_one_per_byte() {
    // ADD, MUL, PUSH0, JUMPDEST, STOP
    let code = [0x01, 0x02, 0x5f, 0x5b, 0x00];
    assert_eq!(build_pc_to_instruction_index(&code), vec![0, 1, 2, 3, 4]);
}

#[test]
fn pc_index_skips_push_data_and_maps_it_to_the_push() {
    // PUSH1 0xaa | ADD | PUSH2 0xbb 0xcc | STOP
    let code = [0x60, 0xaa, 0x01, 0x61, 0xbb, 0xcc, 0x00];
    assert_eq!(
        build_pc_to_instruction_index(&code),
        vec![0, 0, 1, 2, 2, 2, 3]
    );
}

#[test]
fn pc_index_handles_push32() {
    // PUSH32 <32 bytes> | STOP
    let mut code = vec![0x7f];
    code.extend([0x11; 32]);
    code.push(0x00);
    let idx = build_pc_to_instruction_index(&code);
    assert_eq!(idx.len(), 34);
    assert!(idx[..33].iter().all(|&i| i == 0));
    assert_eq!(idx[33], 1);
}

#[test]
fn pc_index_of_a_push_truncated_by_the_end_of_code_does_not_overrun() {
    // STOP | PUSH3 with only one of its three data bytes present
    let code = [0x00, 0x62, 0x01];
    assert_eq!(build_pc_to_instruction_index(&code), vec![0, 1, 1]);
}

#[test]
fn pc_index_of_empty_code_is_empty() {
    assert!(build_pc_to_instruction_index(&[]).is_empty());
}

// ---------------------------------------------------------------------------
// get_entry_for_pc
// ---------------------------------------------------------------------------

#[test]
fn get_entry_for_pc_goes_through_the_instruction_index() {
    // PUSH1 0x2a | ADD — the ADD sits at PC 2 but is instruction 1.
    let code = [0x60, 0x2a, 0x01];
    let pcs = build_pc_to_instruction_index(&code);
    let map = SourceMap::parse("10:1:0;20:2:0");
    assert_eq!(map.get_entry_for_pc(0, &pcs).unwrap().offset, 10);
    assert_eq!(map.get_entry_for_pc(1, &pcs).unwrap().offset, 10);
    assert_eq!(map.get_entry_for_pc(2, &pcs).unwrap().offset, 20);
}

#[test]
fn get_entry_for_pc_is_none_out_of_range() {
    let map = SourceMap::parse("10:1:0");
    // PC beyond the bytecode.
    assert!(map.get_entry_for_pc(5, &identity_pcs(2)).is_none());
    // PC in range, but its instruction has no source map entry.
    assert!(map.get_entry_for_pc(1, &identity_pcs(2)).is_none());
}

// ---------------------------------------------------------------------------
// resolve_pc
// ---------------------------------------------------------------------------

#[test]
fn resolve_pc_gives_a_one_based_line_and_zero_based_column() {
    let source = "ab\ncde\nf";
    // instr 0 -> offset 0 ("a"), 1 -> offset 4 ("d"), 2 -> offset 7 ("f")
    let map = SourceMap::parse("0:1:0;4:1:0;7:1:0");
    let pcs = identity_pcs(3);
    let at = |pc| map.resolve_pc(pc, &pcs, &[source]);
    assert_eq!(
        at(0),
        Some(SourceLocation {
            file_index: 0,
            line: 1,
            column: 0
        })
    );
    assert_eq!(
        at(1),
        Some(SourceLocation {
            file_index: 0,
            line: 2,
            column: 1
        })
    );
    assert_eq!(
        at(2),
        Some(SourceLocation {
            file_index: 0,
            line: 3,
            column: 0
        })
    );
}

#[test]
fn resolve_pc_column_counts_bytes_not_characters() {
    // "é" and "€" are 2 and 3 bytes in UTF-8, so "x" starts at byte 5.
    let source = "é€x";
    let map = SourceMap::parse("5:1:0");
    let loc = map.resolve_pc(0, &identity_pcs(1), &[source]).unwrap();
    assert_eq!((loc.line, loc.column), (1, 5));
}

#[test]
fn resolve_pc_column_restarts_after_each_newline() {
    let source = "abcd\nxy\nz";
    let map = SourceMap::parse("9:0:0");
    let loc = map.resolve_pc(0, &identity_pcs(1), &[source]).unwrap();
    assert_eq!((loc.line, loc.column), (3, 1));
}

#[test]
fn resolve_pc_uses_the_entry_file_index_to_pick_the_source() {
    let sources = ["only one line", "first\nsecond"];
    let map = SourceMap::parse("0:1:0;6:6:1");
    let pcs = identity_pcs(2);
    let in_file_0 = map.resolve_pc(0, &pcs, &sources).unwrap();
    assert_eq!(
        (in_file_0.file_index, in_file_0.line, in_file_0.column),
        (0, 1, 0)
    );
    let in_file_1 = map.resolve_pc(1, &pcs, &sources).unwrap();
    assert_eq!(
        (in_file_1.file_index, in_file_1.line, in_file_1.column),
        (1, 2, 0)
    );
}

#[test]
fn resolve_pc_of_compiler_generated_code_is_none() {
    let map = SourceMap::parse("0:1:0;0:1:-1");
    let pcs = identity_pcs(2);
    assert!(map.resolve_pc(0, &pcs, &["a"]).is_some());
    assert_eq!(map.resolve_pc(1, &pcs, &["a"]), None);
}

#[test]
fn resolve_pc_is_none_for_a_file_index_without_source() {
    let map = SourceMap::parse("0:1:3");
    assert_eq!(map.resolve_pc(0, &identity_pcs(1), &["a", "b"]), None);
}

#[test]
fn resolve_pc_accepts_an_offset_at_the_end_of_the_source() {
    let source = "ab\nc";
    let map = SourceMap::parse("4:0:0");
    let loc = map.resolve_pc(0, &identity_pcs(1), &[source]).unwrap();
    assert_eq!((loc.line, loc.column), (2, 1));
}

#[test]
fn resolve_pc_is_none_for_an_offset_past_the_end_of_the_source() {
    let source = "ab\nc";
    let map = SourceMap::parse("5:0:0");
    assert_eq!(map.resolve_pc(0, &identity_pcs(1), &[source]), None);
}

#[test]
fn resolve_pc_is_none_out_of_range() {
    let map = SourceMap::parse("0:1:0");
    // PC beyond the bytecode.
    assert_eq!(map.resolve_pc(3, &identity_pcs(1), &["a"]), None);
    // Instruction beyond the source map.
    assert_eq!(map.resolve_pc(1, &identity_pcs(2), &["a"]), None);
}
