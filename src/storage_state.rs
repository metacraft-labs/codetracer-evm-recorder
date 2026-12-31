//! Storage contents of every contract a recording touches.
//!
//! A step shows the storage variables of the contract whose storage the
//! running code uses. This module keeps those values: it names the variable
//! behind a written slot from solc's storage layout, reads each value that
//! shares the slot, and undoes the writes of a call that failed.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use alloy::primitives::{Address, U256, keccak256};
use codetracer_trace_types::{TypeKind, ValueRecord};
use codetracer_trace_writer_nim::trace_writer::TraceWriter;

use crate::contract_registry::ContractRegistry;
use crate::recorder::{format_mapping_key, value_record_for_local};
use crate::storage_layout::{StorageLayout, StorageTypeInfo};
use crate::structlog::StructLog;

/// Largest array or struct, in single values, recorded as one value. A write
/// into a larger one is recorded under the name of the element alone.
const MAX_COMPOUND_VALUES: u64 = 1024;

/// Elements and mapping values of one contract that every later step shows.
/// Further ones are shown where they are written, and [`LEFT_OUT`] counts them.
const MAX_KEPT_ELEMENTS: usize = 256;

/// The variable that says how many elements later steps leave out. With its
/// spaces it can't be a name in a program.
const LEFT_OUT: &str = "elements not shown";

/// Slots after the start of a dynamic array's elements that count as the
/// array's. Other data sits at unrelated hashes, and a
/// slot farther away is not named as an element.
const MAX_DYNAMIC_ARRAY_SLOTS: u64 = 1 << 40;

/// What is shown for a slot that was neither read nor written so far and
/// whose value before the transaction was not loaded.
const UNKNOWN_SLOT: &str = "not known: this storage slot was not read or written yet";

/// Names one contract's storage in a [`StorageState`]. It is not an address:
/// a constructor runs before its address is known.
pub(crate) type OwnerId = usize;

/// Storage values of all contracts in one recording.
#[derive(Default)]
pub(crate) struct StorageState {
    owners: Vec<Owner>,
    by_address: HashMap<Address, OwnerId>,
    /// Slot values from before the transaction.
    initial: HashMap<(Address, U256), U256>,
    /// Previous values of everything written, newest last.
    journal: Vec<Undo>,
}

#[derive(Default)]
struct Owner {
    /// `None` for a contract that this transaction creates.
    address: Option<Address>,
    slots: HashMap<U256, U256>,
    variables: BTreeMap<String, ValueRecord>,
    /// How many of `variables` are elements or mapping values.
    elements: usize,
    /// Names of the elements and mapping values beyond [`MAX_KEPT_ELEMENTS`].
    left_out: BTreeSet<String>,
    /// Where hashed data starts: mapping values and dynamic array elements.
    hashed: BTreeMap<U256, Hashed>,
}

#[derive(Clone)]
struct Hashed {
    name: String,
    type_id: String,
    /// For the elements of a dynamic array, the slot that holds its length.
    /// `None` for one value.
    length_slot: Option<U256>,
}

enum Undo {
    Slot(OwnerId, U256, Option<U256>),
    Variable(OwnerId, String, Option<ValueRecord>),
    /// A name was added to the ones left out (`true`), or removed.
    LeftOut(OwnerId, String, bool),
}

/// A value inside a slot, or the slot a mapping or dynamic array is
/// declared at.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Place {
    name: String,
    type_id: String,
    /// Bytes from the low end of the slot.
    offset: u64,
    /// Array indexes and struct members in `name`.
    nesting: usize,
}

/// Bytes a type occupies. An array can be larger than 64 bits can say, and
/// then this is the largest number.
fn number_of_bytes(info: &StorageTypeInfo) -> u64 {
    info.number_of_bytes
        .parse::<U256>()
        .map_or(32, |n| n.saturating_to())
}

/// Single values in a type: 1, or those of all elements or members.
fn values_of(layout: &StorageLayout, type_id: &str) -> u64 {
    let Some(info) = layout
        .types
        .get(type_id)
        .filter(|t| t.encoding == "inplace")
    else {
        return 1;
    };
    if let Some(members) = info.members.as_ref() {
        members
            .iter()
            .map(|m| values_of(layout, &m.type_name))
            .fold(0, u64::saturating_add)
    } else if let (Some(element), Some(length)) = (info.base.as_deref(), fixed_length(info)) {
        values_of(layout, element).saturating_mul(length)
    } else {
        1
    }
}

/// Whether a variable is an element or a mapping value, or has no name.
fn is_element(name: &str) -> bool {
    name.contains('[')
}

/// Whole slots a type occupies.
fn slots_of(layout: &StorageLayout, type_id: &str) -> u64 {
    layout
        .types
        .get(type_id)
        .and_then(|t| t.number_of_bytes.parse::<U256>().ok())
        .map_or(1, |bytes| {
            let slots: u64 = bytes.div_ceil(U256::from(32)).saturating_to();
            slots.max(1)
        })
}

/// Length of a fixed-size array, from its type label (`uint64[4]`), or the
/// largest number when it doesn't fit.
fn fixed_length(info: &StorageTypeInfo) -> Option<u64> {
    let (_, tail) = info.label.rsplit_once('[')?;
    let length = tail.strip_suffix(']')?.parse::<U256>().ok()?;
    Some(length.saturating_to())
}

/// How array elements are laid out: slots per element, and elements per slot.
/// One of the two is 1.
fn element_stride(layout: &StorageLayout, element: &str) -> (u64, u64) {
    let bytes = layout.types.get(element).map_or(32, number_of_bytes).max(1);
    if bytes <= 16 {
        (1, 32 / bytes)
    } else {
        (slots_of(layout, element), 1)
    }
}

/// Collect the places at `slot` inside a value of `type_id` that starts at
/// `base`.
fn collect_places(
    layout: &StorageLayout,
    place: Place,
    base: U256,
    slot: U256,
    out: &mut Vec<Place>,
) {
    let Some(info) = layout.types.get(&place.type_id) else {
        return;
    };
    let Some(index) = slot.checked_sub(base).and_then(|d| u64::try_from(d).ok()) else {
        return;
    };
    if info.encoding == "inplace"
        && let Some(members) = info.members.as_ref()
    {
        for member in members {
            let Ok(first) = member.slot.parse::<u64>() else {
                continue;
            };
            if index >= first && index < first.saturating_add(slots_of(layout, &member.type_name)) {
                collect_places(
                    layout,
                    Place {
                        name: format!("{}.{}", place.name, member.label),
                        type_id: member.type_name.clone(),
                        offset: member.offset,
                        nesting: place.nesting + 1,
                    },
                    base + U256::from(first),
                    slot,
                    out,
                );
            }
        }
    } else if info.encoding == "inplace"
        && let Some(element) = info.base.as_deref()
    {
        if let Some(length) = fixed_length(info) {
            collect_elements(layout, &place, element, length, base, slot, out);
        }
    } else if index == 0 {
        out.push(place);
    }
}

/// Collect the places at `slot` inside the elements of an array whose first
/// element starts at `base`.
fn collect_elements(
    layout: &StorageLayout,
    array: &Place,
    element: &str,
    length: u64,
    base: U256,
    slot: U256,
    out: &mut Vec<Place>,
) {
    let Some(distance) = slot.checked_sub(base).and_then(|d| u64::try_from(d).ok()) else {
        return;
    };
    let (slots_each, per_slot) = element_stride(layout, element);
    let element_bytes = layout.types.get(element).map_or(32, number_of_bytes);
    let first = (distance / slots_each).saturating_mul(per_slot);
    for position in 0..per_slot {
        let index = first.saturating_add(position);
        if index >= length {
            break;
        }
        collect_places(
            layout,
            Place {
                name: format!("{}[{index}]", array.name),
                type_id: element.to_string(),
                offset: position * element_bytes,
                nesting: array.nesting + 1,
            },
            base + U256::from(distance / slots_each * slots_each),
            slot,
            out,
        );
    }
}

/// The value of `info`'s type stored `offset` bytes above the low end of
/// `word`. A signed value is sign-extended, as it is on the stack.
fn value_in_word(word: U256, offset: u64, info: &StorageTypeInfo) -> U256 {
    let bits = (number_of_bytes(info) * 8) as usize;
    if bits >= 256 {
        return word;
    }
    let mask = (U256::from(1) << bits) - U256::from(1);
    let value = (word >> (offset * 8) as usize) & mask;
    if info.label.starts_with("int") && value.bit(bits - 1) {
        value | !mask
    } else {
        value
    }
}

/// Record the value of `info`'s type that `word`, its slot, holds `offset`
/// bytes above the low end.
///
/// The slot of a mapping, a dynamic array or a string of 32 bytes and more
/// doesn't hold the value, only a length or nothing. The record says so
/// instead of showing the slot's content as the value.
fn record_in_word(
    writer: &mut dyn TraceWriter,
    info: &StorageTypeInfo,
    word: U256,
    offset: u64,
) -> ValueRecord {
    let elsewhere = match info.encoding.as_str() {
        "mapping" => "a mapping: its values are shown by key".to_string(),
        "dynamic_array" => format!("{word} element(s), shown by index"),
        // The lowest bit tells a long string from one inside the slot.
        "bytes" if word.bit(0) => {
            format!("not shown: {} bytes, stored in other slots", word >> 1)
        }
        _ => return record_word(writer, &info.label, value_in_word(word, offset, info)),
    };
    record_message(writer, &info.label, elsewhere)
}

fn record_word(writer: &mut dyn TraceWriter, type_name: &str, value: U256) -> ValueRecord {
    let type_id = TraceWriter::ensure_type_id(writer, TypeKind::Int, type_name);
    value_record_for_local(value, type_name, type_id)
}

impl Owner {
    /// Set or remove a variable. Returns its previous value.
    fn set(&mut self, name: String, value: Option<ValueRecord>) -> Option<ValueRecord> {
        let element = is_element(&name);
        let added = value.is_some();
        let previous = match value {
            Some(value) => self.variables.insert(name, value),
            None => self.variables.remove(&name),
        };
        if element {
            match (previous.is_some(), added) {
                (false, true) => self.elements += 1,
                (true, false) => self.elements -= 1,
                _ => {}
            }
        }
        previous
    }
}

impl StorageState {
    /// `initial` holds slot values from before the transaction. A slot that
    /// is missing there is unknown, not zero.
    pub(crate) fn new(initial: HashMap<(Address, U256), U256>) -> Self {
        Self {
            initial,
            ..Self::default()
        }
    }

    /// The storage of the contract at `address`.
    pub(crate) fn owner_at(&mut self, address: Address) -> OwnerId {
        if let Some(id) = self.by_address.get(&address) {
            return *id;
        }
        self.owners.push(Owner {
            address: Some(address),
            ..Owner::default()
        });
        let id = self.owners.len() - 1;
        self.by_address.insert(address, id);
        id
    }

    /// The empty storage of a contract whose constructor starts to run.
    pub(crate) fn new_contract(&mut self) -> OwnerId {
        self.owners.push(Owner::default());
        self.owners.len() - 1
    }

    /// A constructor returned: its storage belongs to `address` from now on.
    pub(crate) fn deployed(&mut self, owner: OwnerId, address: Address) {
        self.by_address.insert(address, owner);
    }

    /// Marks the point a call starts at, for [`Self::undo_to`].
    pub(crate) fn mark(&self) -> usize {
        self.journal.len()
    }

    /// Undo every write since `mark`, as the EVM does when a call fails.
    pub(crate) fn undo_to(&mut self, mark: usize) {
        while self.journal.len() > mark {
            match self.journal.pop() {
                Some(Undo::Slot(owner, slot, Some(value))) => {
                    self.owners[owner].slots.insert(slot, value);
                }
                Some(Undo::Slot(owner, slot, None)) => {
                    self.owners[owner].slots.remove(&slot);
                }
                Some(Undo::Variable(owner, name, value)) => {
                    self.owners[owner].set(name, value);
                }
                Some(Undo::LeftOut(owner, name, true)) => {
                    self.owners[owner].left_out.remove(&name);
                }
                Some(Undo::LeftOut(owner, name, false)) => {
                    self.owners[owner].left_out.insert(name);
                }
                None => break,
            }
        }
    }

    /// The storage variables to show at a step, by name.
    pub(crate) fn variables(&self, owner: OwnerId) -> &BTreeMap<String, ValueRecord> {
        &self.owners[owner].variables
    }

    /// An SLOAD returned `value`.
    pub(crate) fn loaded(&mut self, owner: OwnerId, slot: U256, value: U256) {
        self.owners[owner].slots.entry(slot).or_insert(value);
    }

    /// A KECCAK256 ran over `input`. Solidity places a mapping value at the
    /// hash of its key and the mapping's slot, and the elements of a dynamic
    /// array at the hash of the array's slot.
    pub(crate) fn hashed(&mut self, owner: OwnerId, layout: &StorageLayout, input: &[u8]) {
        let (key, slot_bytes) = match input.len() {
            32 => (None, input),
            64 => (Some(&input[..32]), &input[32..]),
            _ => return,
        };
        let slot = U256::from_be_slice(slot_bytes);
        let Some((place, info)) = self
            .places(owner, layout, slot)
            .into_iter()
            .find_map(|p| layout.types.get(&p.type_id).map(|t| (p, t)))
        else {
            return;
        };
        let hashed = match (key, info.encoding.as_str()) {
            (Some(key), "mapping") => {
                let Some(value_type) = info.value.clone() else {
                    return;
                };
                let key_label = info
                    .key
                    .as_ref()
                    .and_then(|k| layout.types.get(k))
                    .map_or("uint256", |t| t.label.as_str());
                let key: [u8; 32] = key.try_into().expect("32 bytes");
                Hashed {
                    name: format!("{}[{}]", place.name, format_mapping_key(key_label, &key)),
                    type_id: value_type,
                    length_slot: None,
                }
            }
            (None, "dynamic_array") => {
                let Some(element) = info.base.clone() else {
                    return;
                };
                Hashed {
                    name: place.name,
                    type_id: element,
                    length_slot: Some(slot),
                }
            }
            _ => return,
        };
        let start = U256::from_be_bytes(*keccak256(input));
        self.owners[owner].hashed.insert(start, hashed);
    }

    /// The length of the dynamic array whose elements `hashed` names. A
    /// contract reads or writes the length before it uses an element, so it is
    /// known then; without it no element can be told from unused space.
    fn length_of(&self, owner: OwnerId, hashed: &Hashed) -> Option<U256> {
        self.known(owner, hashed.length_slot?)
    }

    /// Whether `slot` belongs to a dynamic array but holds no element of it,
    /// as after the array became shorter.
    fn is_unused_array_space(&self, owner: OwnerId, layout: &StorageLayout, slot: U256) -> bool {
        let before = self.owners[owner].hashed.range(..=slot).next_back();
        before.is_some_and(|(start, hashed)| {
            self.length_of(owner, hashed).is_some_and(|length| {
                let (slots_each, per_slot) = element_stride(layout, &hashed.type_id);
                let used = length
                    .div_ceil(U256::from(per_slot))
                    .saturating_mul(U256::from(slots_each));
                slot - start >= used
            }) && slot - start < U256::from(MAX_DYNAMIC_ARRAY_SLOTS)
        })
    }

    /// Show the variable `name` no longer, nor count it as left out.
    fn forget(&mut self, owner: OwnerId, name: String) {
        if self.owners[owner].left_out.remove(&name) {
            self.journal.push(Undo::LeftOut(owner, name.clone(), false));
        }
        if let Some(previous) = self.owners[owner].set(name.clone(), None) {
            self.journal
                .push(Undo::Variable(owner, name, Some(previous)));
        }
    }

    /// Forget the elements of the dynamic array `name` from `length` on.
    fn drop_elements(&mut self, owner: OwnerId, name: &str, length: U256) {
        let elements = format!("{name}[");
        let beyond = |variable: &&String| {
            variable[elements.len()..]
                .split_once(']')
                .and_then(|(index, _)| index.parse::<U256>().ok())
                .is_some_and(|index| index >= length)
        };
        let state = &self.owners[owner];
        let dropped: Vec<String> = state
            .variables
            .range(elements.clone()..)
            .map(|(variable, _)| variable)
            .take_while(|variable| variable.starts_with(&elements))
            .filter(beyond)
            .cloned()
            .collect();
        let left_out: Vec<String> = state
            .left_out
            .range(elements.clone()..)
            .take_while(|variable| variable.starts_with(&elements))
            .filter(beyond)
            .cloned()
            .collect();
        for variable in left_out {
            self.owners[owner].left_out.remove(&variable);
            self.journal.push(Undo::LeftOut(owner, variable, false));
        }
        for variable in dropped {
            let previous = self.owners[owner].set(variable.clone(), None);
            self.journal.push(Undo::Variable(owner, variable, previous));
        }
    }

    /// Everything stored at `slot`, by name. Empty when the layout does not
    /// explain the slot.
    fn places(&self, owner: OwnerId, layout: &StorageLayout, slot: U256) -> Vec<Place> {
        let mut out = Vec::new();
        for entry in &layout.storage {
            let Ok(base) = entry.slot.parse::<U256>() else {
                continue;
            };
            collect_places(
                layout,
                Place {
                    name: entry.label.clone(),
                    type_id: entry.type_name.clone(),
                    offset: entry.offset,
                    nesting: 0,
                },
                base,
                slot,
                &mut out,
            );
        }
        if !out.is_empty() {
            return out;
        }
        if let Some((start, hashed)) = self.owners[owner].hashed.range(..=slot).next_back() {
            let place = Place {
                name: hashed.name.clone(),
                type_id: hashed.type_id.clone(),
                offset: 0,
                nesting: 0,
            };
            if hashed.length_slot.is_none() {
                collect_places(layout, place, *start, slot, &mut out);
            } else if slot - start < U256::from(MAX_DYNAMIC_ARRAY_SLOTS)
                && let Some(length) = self.length_of(owner, hashed)
            {
                collect_elements(
                    layout,
                    &place,
                    &hashed.type_id,
                    length.saturating_to(),
                    *start,
                    slot,
                    &mut out,
                );
            }
        }
        out
    }

    /// An SSTORE wrote `value` to `slot`. Returns the variables that changed,
    /// in the order to record them.
    pub(crate) fn stored(
        &mut self,
        writer: &mut dyn TraceWriter,
        owner: OwnerId,
        layout: Option<&StorageLayout>,
        slot: U256,
        value: U256,
    ) -> Vec<(String, ValueRecord)> {
        let previous = self.owners[owner].slots.insert(slot, value);
        self.journal.push(Undo::Slot(owner, slot, previous));

        let before = self.owners[owner].left_out.len();
        let mut changed = Vec::new();
        let mut shown_whole = false;
        if let Some(layout) = layout {
            let compound = self.compound_at(writer, owner, layout, slot);
            shown_whole = compound.is_some();
            for place in self.places(owner, layout, slot) {
                // The first element or member of a variable has the
                // variable's own slot: the whole variable shows it.
                if place.nesting == 1
                    && place.offset == 0
                    && compound.as_ref().is_some_and(|c| c.base == slot)
                {
                    continue;
                }
                let Some(info) = layout.types.get(&place.type_id) else {
                    continue;
                };
                changed.push(if info.encoding == "dynamic_array" {
                    self.drop_elements(owner, &place.name, value);
                    let length = record_word(writer, "uint256", value);
                    (format!("{}.length", place.name), length)
                } else {
                    let record = record_in_word(writer, info, value, place.offset);
                    (place.name, record)
                });
            }
            changed.extend(compound.map(|c| (c.name, c.value)));
        }
        let by_slot = format!("storage[{slot}]");
        if changed.is_empty() && !layout.is_some_and(|l| self.is_unused_array_space(owner, l, slot))
        {
            changed.push((by_slot, record_word(writer, "uint256", value)));
        } else {
            // Code without a layout, such as a constructor, may have written
            // the slot before. That value is old now.
            self.forget(owner, by_slot);
        }
        for (name, record) in &changed {
            let state = &self.owners[owner];
            if is_element(name)
                && state.elements >= MAX_KEPT_ELEMENTS
                && !state.variables.contains_key(name)
            {
                // The variable that it is part of shows it at every step.
                if !shown_whole && self.owners[owner].left_out.insert(name.clone()) {
                    self.journal.push(Undo::LeftOut(owner, name.clone(), true));
                }
                continue;
            }
            if self.owners[owner].left_out.remove(name) {
                self.journal.push(Undo::LeftOut(owner, name.clone(), false));
            }
            let previous = self.owners[owner].set(name.clone(), Some(record.clone()));
            self.journal
                .push(Undo::Variable(owner, name.clone(), previous));
        }
        let left_out = self.owners[owner].left_out.len();
        if left_out != before {
            let message = (left_out > 0).then(|| {
                let text = format!("{left_out} more, each shown only where it is written");
                record_message(writer, "string", text)
            });
            let previous = self.owners[owner].set(LEFT_OUT.to_string(), message);
            self.journal
                .push(Undo::Variable(owner, LEFT_OUT.to_string(), previous));
        }
        changed
    }

    /// The array or struct variable that `slot` belongs to, as one value.
    fn compound_at(
        &self,
        writer: &mut dyn TraceWriter,
        owner: OwnerId,
        layout: &StorageLayout,
        slot: U256,
    ) -> Option<Compound> {
        let (name, type_id, base) = declared_compound(layout, slot)?;
        let value = self.whole_value(writer, owner, layout, type_id, base, 0);
        Some(Compound {
            name: name.to_string(),
            base,
            value,
        })
    }

    fn known(&self, owner: OwnerId, slot: U256) -> Option<U256> {
        let state = &self.owners[owner];
        state
            .slots
            .get(&slot)
            .copied()
            .or_else(|| match state.address {
                Some(address) => self.initial.get(&(address, slot)).copied(),
                // Storage of a contract created here starts as zeros.
                None => Some(U256::ZERO),
            })
    }

    fn whole_value(
        &self,
        writer: &mut dyn TraceWriter,
        owner: OwnerId,
        layout: &StorageLayout,
        type_id: &str,
        base: U256,
        offset: u64,
    ) -> ValueRecord {
        let Some(info) = layout.types.get(type_id) else {
            return record_unknown(writer, type_id);
        };
        if info.encoding == "inplace"
            && let Some(members) = info.members.as_ref()
        {
            let struct_type = TraceWriter::ensure_type_id(writer, TypeKind::Struct, &info.label);
            let field_values = members
                .iter()
                .map(|member| {
                    let first = member.slot.parse::<u64>().unwrap_or(0);
                    self.whole_value(
                        writer,
                        owner,
                        layout,
                        &member.type_name,
                        base + U256::from(first),
                        member.offset,
                    )
                })
                .collect();
            return ValueRecord::Struct {
                field_values,
                type_id: struct_type,
            };
        }
        if info.encoding == "inplace"
            && let (Some(element), Some(length)) = (info.base.as_deref(), fixed_length(info))
        {
            let array_type = TraceWriter::ensure_type_id(writer, TypeKind::Array, &info.label);
            let (slots_each, per_slot) = element_stride(layout, element);
            let element_bytes = layout.types.get(element).map_or(32, number_of_bytes);
            let elements = (0..length)
                .map(|i| {
                    self.whole_value(
                        writer,
                        owner,
                        layout,
                        element,
                        base + U256::from(i / per_slot * slots_each),
                        i % per_slot * element_bytes,
                    )
                })
                .collect();
            return ValueRecord::Sequence {
                elements,
                is_slice: false,
                type_id: array_type,
            };
        }
        match self.known(owner, base) {
            Some(word) => record_in_word(writer, info, word, offset),
            None => record_unknown(writer, &info.label),
        }
    }
}

struct Compound {
    name: String,
    base: U256,
    value: ValueRecord,
}

fn record_unknown(writer: &mut dyn TraceWriter, type_name: &str) -> ValueRecord {
    record_message(writer, type_name, UNKNOWN_SLOT.to_string())
}

/// A text in place of a value.
fn record_message(writer: &mut dyn TraceWriter, type_name: &str, msg: String) -> ValueRecord {
    let type_id = TraceWriter::ensure_type_id(writer, TypeKind::Int, type_name);
    ValueRecord::Error { msg, type_id }
}

/// The declared array or struct variable that covers `slot`: its name, type
/// and first slot. `None` when it is recorded by element instead.
fn declared_compound(layout: &StorageLayout, slot: U256) -> Option<(&str, &str, U256)> {
    layout.storage.iter().find_map(|entry| {
        let info = layout.type_info(entry)?;
        if info.encoding != "inplace" || (info.members.is_none() && info.base.is_none()) {
            return None;
        }
        let base = entry.slot.parse::<U256>().ok()?;
        let count = slots_of(layout, &entry.type_name);
        let covers = slot >= base && slot - base < U256::from(count);
        (covers && values_of(layout, &entry.type_name) <= MAX_COMPOUND_VALUES).then_some((
            entry.label.as_str(),
            entry.type_name.as_str(),
            base,
        ))
    })
}

/// Slots whose value before the transaction is needed to show every written
/// array and struct as a whole. Pass their values to
/// [`crate::recorder::EvmRecorder::set_initial_storage`].
pub fn slots_to_load(
    struct_logs: &[StructLog],
    registry: &ContractRegistry,
) -> Vec<(Address, U256)> {
    let written: BTreeSet<U256> = struct_logs
        .iter()
        .filter(|log| log.op.as_ref() == "SSTORE")
        .filter_map(|log| log.stack.as_ref()?.last().copied())
        .collect();
    let mut out = BTreeSet::new();
    for (address, artifacts) in registry.iter() {
        let Some(layout) = artifacts.storage_layout.as_ref() else {
            continue;
        };
        for slot in &written {
            if let Some((_, type_id, base)) = declared_compound(layout, *slot) {
                for i in 0..slots_of(layout, type_id) {
                    out.insert((*address, base + U256::from(i)));
                }
            }
        }
    }
    out.into_iter().collect()
}
