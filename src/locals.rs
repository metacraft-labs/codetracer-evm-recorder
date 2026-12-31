//! Where Solidity locals live, and when they hold a value.
//!
//! The rule of this module: a value that cannot be read reliably is reported
//! as not available, never as a guess.
//!
//! # What the compiler tells us
//!
//! solc's legacy code generator without the optimizer emits, for every local,
//! instructions that name it exactly in the source map:
//!
//! * the slot is reserved by instructions whose source range **is** the
//!   variable's declaration (`uint256 s`), so the stack height before the
//!   first of them is the slot's position;
//! * the initial value is moved into the slot by a `SWAPn` whose source range
//!   **is** the declaration statement (`uint256 s = 5`);
//! * later writes are `SWAPn`s whose source range is the assignment, the
//!   `++`/`--`/`delete`, the `return`, or lies in an inline assembly block.
//!
//! Parameters are pushed by the caller, first parameter deepest, above the
//! return address; at the `[out]` jump the return values lie at the same
//! place, with the return address on top.
//!
//! [`LocalsModel`] holds those source ranges, read from the AST, and
//! [`LocalsTracker`] follows one EVM call frame. A slot counts as set only
//! after the write named by the compiler has executed. Any other change of a
//! slot makes the variable not available until its slot is given up.
//!
//! # Optimizer and via-IR
//!
//! With the optimizer on, a stack slot no longer belongs to a variable while a
//! block runs, and the via-IR pipeline orders arguments and slots differently.
//! Neither solc output says where a variable then lives, so its value is not
//! available. The calling convention survives the legacy optimizer, so call
//! arguments and return values are still read there, for a call whose function
//! is certain: the optimizer merges functions with the same instructions and
//! names only one of them (see [`LocalsModel::merged_functions`]). Settings
//! that are unknown count as unreliable.

use std::collections::{HashMap, HashSet};

use alloy::primitives::U256;
use codetracer_trace_types::{NONE_VALUE, TypeId, TypeKind, ValueRecord};
use codetracer_trace_writer_nim::trace_writer::TraceWriter;
use serde_json::Value;

use crate::solidity_ast::SourceRange;
use crate::source_map::{JumpType, SourceMap, SourceMapEntry};

/// The message of the error value recorded where a value could not be read.
pub const NOT_AVAILABLE: &str = "not available";

/// Values of more memory words than this are shown as not available rather than
/// cut short.
const MAX_WORDS: usize = 4096;

/// An exact source range: byte offset, byte length, source index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Range {
    offset: i32,
    length: i32,
    file: i32,
}

impl Range {
    fn of_node(node: &Value) -> Option<Self> {
        let mut parts = node.get("src")?.as_str()?.split(':');
        let mut next = || parts.next().and_then(|p| p.parse::<i32>().ok());
        Some(Self {
            offset: next()?,
            length: next()?,
            file: next()?,
        })
    }

    /// The range of a source map entry, `None` for code without a source.
    pub fn of_entry(entry: &SourceMapEntry) -> Option<Self> {
        (entry.file_index >= 0).then_some(Self {
            offset: entry.offset,
            length: entry.length,
            file: entry.file_index,
        })
    }

    /// The range of a definition.
    pub fn of_source(range: &SourceRange) -> Self {
        Self {
            offset: range.offset,
            length: range.length,
            file: range.file_index,
        }
    }

    fn end(&self) -> i32 {
        self.offset + self.length
    }

    fn contains(&self, other: &Range) -> bool {
        self.file == other.file && self.offset <= other.offset && other.end() <= self.end()
    }
}

/// Where to find the compiler settings that belong to an AST. They decide
/// whether locals can be read, so a caller has to say.
#[derive(Debug, Clone, Copy)]
pub enum CompilerSettings<'a> {
    /// In the `metadata` of the contracts in the same output.
    InMetadata,
    /// The `settings` object of the standard-JSON input. solc does not repeat
    /// it in the output.
    Input(&'a Value),
}

/// How the code was generated, from the compiler settings in solc's output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Codegen {
    /// Legacy pipeline, optimizer off: slots follow the declarations.
    Legacy,
    /// Legacy pipeline with the optimizer: only call boundaries are reliable.
    LegacyOptimized,
    /// The via-IR pipeline without the optimizer: no value can be read, but
    /// every function keeps its own code.
    ViaIr,
    /// The via-IR pipeline with the optimizer, or settings we do not have.
    #[default]
    Unreliable,
}

impl Codegen {
    fn from_settings(settings: &Value) -> Self {
        let flag = |name: &str| settings.get(name).and_then(Value::as_bool) == Some(true);
        let optimizer = settings.get("optimizer");
        let enabled = optimizer
            .and_then(|o| o.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let details = optimizer.is_some_and(|o| o.get("details").is_some());
        let via_ir = flag("viaIR") || flag("viaSSACFG");
        match (via_ir, enabled || details) {
            (false, false) => Self::Legacy,
            (false, true) => Self::LegacyOptimized,
            (true, false) => Self::ViaIr,
            (true, true) => Self::Unreliable,
        }
    }

    /// `None` when the settings are not where the caller said.
    fn of_output(root: &Value, settings: CompilerSettings<'_>) -> Option<Self> {
        match settings {
            CompilerSettings::InMetadata => Self::of_metadata(root),
            CompilerSettings::Input(settings) => {
                settings.is_object().then(|| Self::from_settings(settings))
            }
        }
    }

    /// What the `metadata` of all contracts of a combined-json document says.
    fn of_metadata(root: &Value) -> Option<Self> {
        let contracts = root.get("contracts").and_then(Value::as_object);
        let mut found: Option<Self> = None;
        for contract in contracts.into_iter().flat_map(|c| c.values()) {
            // solc writes an empty string for interfaces and abstract contracts.
            let text = contract.get("metadata").and_then(Value::as_str)?;
            if text.is_empty() {
                continue;
            }
            let Ok(metadata) = serde_json::from_str::<Value>(text) else {
                return None;
            };
            let settings = metadata.get("settings")?;
            let this = Self::from_settings(settings);
            if found.is_some_and(|f| f != this) {
                return Some(Self::Unreliable);
            }
            found = Some(this);
        }
        found
    }
}

/// A Solidity type, as far as its values can be decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ty {
    Uint(usize),
    Int(usize),
    Bool,
    Address,
    /// `bytes1` .. `bytes32`: left-aligned in its word.
    FixedBytes(usize),
    Enum,
    InternalFunction,
    ExternalFunction,
    Bytes,
    Text,
    Array {
        element: Box<Ty>,
        /// `None` for a dynamic array.
        length: Option<usize>,
        name: String,
    },
    Struct {
        id: i64,
        name: String,
    },
    /// A user-defined value type, resolved through its definition.
    Alias(i64),
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Location {
    /// The value itself is on the stack.
    Value,
    Memory,
    Storage,
    Calldata,
}

#[derive(Debug, Clone)]
struct Variable {
    name: String,
    type_name: String,
    ty: Ty,
    location: Location,
    /// Stack slots the variable takes.
    size: usize,
    declaration: Range,
    scope: Range,
    /// From where in the scope the name is visible.
    visible_from: i32,
    /// Declared without an initial value: it holds its type's zero value as
    /// soon as its slot exists.
    zero_initialised: bool,
    owner: usize,
}

impl Variable {
    /// Whether `at` is a range whose instructions run both before and after
    /// the variable is set: its own statement, or the whole scope it is
    /// declared in, such as a `for` statement. Only the slot can tell there.
    fn is_ambiguous_at(&self, at: &Range) -> bool {
        *at == self.scope
            || (at.file == self.declaration.file
                && at.offset <= self.declaration.offset
                && at.end() == self.visible_from)
    }
}

/// A function or modifier.
#[derive(Debug, Clone)]
struct Callable {
    range: Range,
    /// Where the body starts; instructions before it set up the frame.
    body: Option<Range>,
    parameters: Vec<usize>,
    returns: Vec<usize>,
    is_modifier: bool,
    /// Constructors, `receive` and `fallback` run in place: no jump enters them.
    in_place: bool,
    loops: Vec<Range>,
    link: Link,
}

/// What decides whether a function is part of a contract's code.
#[derive(Debug, Clone, Default)]
struct Link {
    id: i64,
    /// The contract or library it is defined in; `None` for free functions.
    contract: Option<i64>,
    /// Functions it overrides directly.
    overrides: Vec<i64>,
    /// `public` or `external`.
    is_open: bool,
    /// Functions and modifiers it calls.
    calls: HashSet<i64>,
    /// Functions it uses as a value, to be called through a pointer.
    values: HashSet<i64>,
}

#[derive(Debug, Clone)]
struct Contract {
    range: Range,
    is_library: bool,
    /// The contract and its bases.
    line: HashSet<i64>,
    /// The initial values of its state variables, and the arguments it gives
    /// to its bases.
    outside: Vec<Outside>,
}

/// An expression outside of any function. It is part of the creation code only.
#[derive(Debug, Clone)]
struct Outside {
    range: Range,
    calls: HashSet<i64>,
    values: HashSet<i64>,
}

/// What the AST and the compiler settings say about the locals of one
/// compilation.
#[derive(Debug, Clone, Default)]
pub struct LocalsModel {
    codegen: Codegen,
    variables: Vec<Variable>,
    callables: Vec<Callable>,
    callable_by_range: HashMap<Range, usize>,
    variable_by_declaration: HashMap<Range, usize>,
    /// Statement and expression ranges that write variables, with the AST ids
    /// of the variables they may write.
    writes: HashMap<Range, HashSet<i64>>,
    assembly: Vec<(Range, HashSet<i64>)>,
    variable_ids: Vec<i64>,
    structs: HashMap<i64, Vec<(Ty, String)>>,
    aliases: HashMap<i64, Ty>,
    contracts: HashMap<i64, Contract>,
    /// The contract being read.
    contract: Option<i64>,
}

impl LocalsModel {
    /// Read the model from a solc output with `sources.<path>.AST`.
    pub fn from_output(root: &Value, settings: CompilerSettings<'_>) -> Self {
        let codegen = Codegen::of_output(root, settings);
        if codegen.is_none() {
            eprintln!(
                "warning: the compiler settings are not known; local variables, \
                arguments and return values are recorded as not available"
            );
        }
        let mut model = Self {
            codegen: codegen.unwrap_or_default(),
            ..Self::default()
        };
        let sources = root.get("sources").and_then(Value::as_object);
        for source in sources.into_iter().flat_map(|s| s.values()) {
            if let Some(ast) = source.get("AST") {
                model.visit(ast, None, None);
            }
        }
        model
    }

    /// How the code was generated.
    pub fn codegen(&self) -> Codegen {
        self.codegen
    }

    fn visit(&mut self, node: &Value, owner: Option<usize>, scope: Option<Range>) {
        if let Some(items) = node.as_array() {
            for item in items {
                self.visit(item, owner, scope);
            }
            return;
        }
        let Some(object) = node.as_object() else {
            return;
        };
        let range = Range::of_node(node);
        let mut owner = owner;
        let mut scope = scope;
        let id = node.get("id").and_then(Value::as_i64).unwrap_or(-1);
        let kind = node.get("nodeType").and_then(Value::as_str).unwrap_or("");
        if let (Some(owner), Some(range), true) = (
            owner,
            range,
            kind.ends_with("WhileStatement") || kind == "ForStatement",
        ) {
            self.callables[owner].loops.push(range);
        }
        match kind {
            "ContractDefinition" => {
                self.contract = Some(id);
                if let Some(range) = range {
                    self.add_contract(node, id, range);
                }
            }
            kind @ ("FunctionDefinition" | "ModifierDefinition") => {
                if let Some(range) = range {
                    owner = Some(self.add_callable(node, range, kind == "ModifierDefinition"));
                    scope = Some(range);
                }
            }
            "Block" | "UncheckedBlock" | "ForStatement" => scope = range.or(scope),
            "TryCatchClause" => {
                scope = range.or(scope);
                if let (Some(owner), Some(scope)) = (owner, scope) {
                    let from = node.get("block").and_then(Range::of_node);
                    for p in parameter_nodes(node, "parameters") {
                        let visible_from = from.map_or(scope.end(), |b| b.offset);
                        self.add_variable(p, owner, scope, visible_from, false);
                    }
                }
            }
            "VariableDeclarationStatement" => {
                if let (Some(owner), Some(scope), Some(range)) = (owner, scope, range) {
                    let zero = node.get("initialValue").is_none_or(Value::is_null);
                    let mut ids = HashSet::new();
                    let nodes = node.get("declarations").and_then(Value::as_array);
                    for d in nodes.into_iter().flatten().filter(|d| !d.is_null()) {
                        ids.extend(d.get("id").and_then(Value::as_i64));
                        self.add_variable(d, owner, scope, range.end(), zero);
                    }
                    self.writes.insert(range, ids);
                }
            }
            "Return" => {
                if let (Some(owner), Some(range)) = (owner, range) {
                    let ids = self.callables[owner]
                        .returns
                        .iter()
                        .map(|v| self.variable_ids[*v])
                        .collect();
                    self.writes.insert(range, ids);
                }
            }
            "Assignment" => self.add_write(range, node.get("leftHandSide")),
            "UnaryOperation" => self.add_write(range, node.get("subExpression")),
            "InlineAssembly" => {
                if let Some(range) = range {
                    let references = node.get("externalReferences").and_then(Value::as_array);
                    let ids = references
                        .into_iter()
                        .flatten()
                        .filter_map(|r| r.get("declaration").and_then(Value::as_i64))
                        .collect();
                    self.assembly.push((range, ids));
                }
            }
            "StructDefinition" => {
                let members = node.get("members").and_then(Value::as_array);
                let members = members
                    .into_iter()
                    .flatten()
                    .map(|m| (type_of_node(m.get("typeName")), type_name_of(m)))
                    .collect();
                self.structs.insert(id, members);
            }
            "UserDefinedValueTypeDefinition" => {
                self.aliases
                    .insert(id, type_of_node(node.get("underlyingType")));
            }
            _ => {}
        }
        for (key, child) in object {
            if key != "typeDescriptions" && (child.is_object() || child.is_array()) {
                self.visit(child, owner, scope);
            }
        }
        if self.contract == Some(id) {
            self.contract = None;
        }
    }

    fn add_contract(&mut self, node: &Value, id: i64, range: Range) {
        let mut contract = Contract {
            range,
            is_library: node.get("contractKind").and_then(Value::as_str) == Some("library"),
            line: ids_of(node.get("linearizedBaseContracts")).collect(),
            outside: Vec::new(),
        };
        let list = |key: &str| node.get(key).and_then(Value::as_array);
        let values = list("nodes")
            .into_iter()
            .flatten()
            .filter(|n| n.get("nodeType").and_then(Value::as_str) == Some("VariableDeclaration"))
            .filter_map(|n| n.get("value"));
        let arguments = list("baseContracts")
            .into_iter()
            .flatten()
            .filter_map(|n| n.get("arguments").and_then(Value::as_array))
            .flatten();
        for expression in values.chain(arguments) {
            if let Some(range) = Range::of_node(expression) {
                let mut calls = HashSet::new();
                let mut values = HashSet::new();
                collect_calls(expression, &mut calls, &mut values);
                contract.outside.push(Outside {
                    range,
                    calls,
                    values,
                });
            }
        }
        self.contracts.insert(id, contract);
    }

    /// Functions whose name in `source_map` may stand for another function.
    ///
    /// The optimizer merges code that is the same and keeps the source map of
    /// one copy, so a call of `f` can be a call of `g`. solc does not report
    /// that. But a merged function leaves a trace: it belongs to the contract,
    /// and yet has no entry, no return and no code. Each function that shares
    /// its number of stack slots with such a one is in doubt. An inlined
    /// function has no entry and return either, but its body's instructions
    /// are in its callers. Instructions of a loop don't count: solc inlines no
    /// function with a loop, and can keep a loop of a merged function as code
    /// that nothing reaches.
    pub fn merged_functions(&self, source_map: &SourceMap) -> HashSet<Range> {
        // Only the optimizer merges functions.
        if matches!(self.codegen, Codegen::Legacy | Codegen::ViaIr) {
            return HashSet::new();
        }
        let entries = (0..source_map.len()).filter_map(|i| source_map.get(i));
        let mut ranges = HashSet::new();
        let mut returns = HashSet::new();
        for entry in entries {
            if let Some(range) = Range::of_entry(entry) {
                ranges.insert(range);
                if entry.jump_type == JumpType::OutOf {
                    returns.insert(range);
                }
            }
        }
        let (used, values) = self.functions_in(&ranges);
        let shape = |c: &Callable| (self.slots(&c.parameters), self.slots(&c.returns));
        let mut in_doubt: HashMap<(usize, usize), Vec<Range>> = HashMap::new();
        for index in used {
            let callable = &self.callables[index];
            let Some(body) = callable.body.filter(|_| !callable.is_modifier) else {
                continue;
            };
            // Only the return jump and, for a function that no external call
            // can enter, the entry have exactly the function's range.
            let has_exit = returns.contains(&callable.range);
            let has_entry = !callable.link.is_open && ranges.contains(&callable.range);
            let from_body =
                |r: &Range| body.contains(r) && !callable.loops.iter().any(|l| l.contains(r));
            // A function used as a value can be inlined in one place and
            // called in another, so finding it inlined does not settle it.
            let has_code = has_exit
                || has_entry
                || (!values.contains(&callable.link.id) && ranges.iter().any(from_body));
            if !has_code {
                in_doubt
                    .entry(shape(callable))
                    .or_default()
                    .push(callable.range);
            }
        }
        self.callables
            .iter()
            .filter(|c| {
                in_doubt
                    .get(&shape(c))
                    .is_some_and(|merged| merged.iter().any(|m| *m != c.range))
            })
            .map(|c| c.range)
            .collect()
    }

    /// The functions compiled into the code whose instructions have the source
    /// ranges `ranges`, and the ids of those used as a value. Functions that
    /// may or may not be part of it are included.
    fn functions_in(&self, ranges: &HashSet<Range>) -> (HashSet<usize>, HashSet<i64>) {
        // The code outside of functions has the range of its contract.
        let compiled: Vec<&Contract> = self
            .contracts
            .values()
            .filter(|c| ranges.contains(&c.range))
            .collect();
        let line: HashSet<i64> = compiled.iter().flat_map(|c| &c.line).copied().collect();
        let can_be_part = |c: &Callable| match c.link.contract {
            None => true,
            _ if compiled.is_empty() => true,
            Some(id) => {
                let library = self.contracts.get(&id).is_some_and(|c| c.is_library);
                line.contains(&id) || (library && !c.link.is_open)
            }
        };
        let bases = self.bases();
        // From everything the contract has, whichever code it is in.
        let is_member = |c: &Callable| {
            compiled.is_empty() || c.link.contract.is_some_and(|id| line.contains(&id))
        };
        let (wanted, mentioned) = self.outside(&line, |_| true);
        let (_, mut values) = self.reachable(is_member, wanted, can_be_part, &bases);
        values.extend(mentioned);

        let has_code_in = |range: &Range| ranges.iter().any(|r| range.contains(r));
        // A constructor without statements has no instruction with its own
        // range, but the arguments of its modifiers have theirs.
        let creates = |c: &Callable| c.in_place && !c.link.is_open && has_code_in(&c.range);
        let creation = self.callables.iter().any(creates);
        let is_root = |c: &Callable| {
            compiled.is_empty()
                || c.link.contract.is_some_and(|id| {
                    line.contains(&id) && (creates(c) || (!creation && c.link.is_open))
                })
        };
        // The creation code can store a function for the deployed code to call,
        // so a function used as a value anywhere counts for both.
        let (mut wanted, _) = self.outside(&line, has_code_in);
        wanted.extend(&values);
        let (found, _) = self.reachable(is_root, wanted, can_be_part, &bases);
        (found, values)
    }

    /// The functions that the expressions outside of functions call or use as a
    /// value, and the latter alone, in the contracts `line` where `is_part`
    /// holds.
    fn outside(
        &self,
        line: &HashSet<i64>,
        is_part: impl Fn(&Range) -> bool,
    ) -> (HashSet<i64>, HashSet<i64>) {
        let mut wanted = HashSet::new();
        let mut values = HashSet::new();
        for contract in line.iter().filter_map(|id| self.contracts.get(id)) {
            for part in contract.outside.iter().filter(|o| is_part(&o.range)) {
                wanted.extend(part.calls.iter().chain(&part.values));
                values.extend(&part.values);
            }
        }
        (wanted, values)
    }

    /// The functions that can run from the ones where `is_root` holds and from
    /// `wanted`, and the ids of those used as a value on the way.
    fn reachable(
        &self,
        is_root: impl Fn(&Callable) -> bool,
        mut wanted: HashSet<i64>,
        can_be_part: impl Fn(&Callable) -> bool,
        bases: &HashMap<i64, HashSet<i64>>,
    ) -> (HashSet<usize>, HashSet<i64>) {
        let mut found = HashSet::new();
        let mut values = HashSet::new();
        let mut open = Vec::new();
        for (index, c) in self.callables.iter().enumerate() {
            if is_root(c) && can_be_part(c) {
                found.insert(index);
                open.push(index);
            }
        }
        loop {
            for index in open.drain(..) {
                let link = &self.callables[index].link;
                wanted.extend(link.calls.iter().chain(&link.values));
                values.extend(&link.values);
            }
            // A call names the function it was written for; the one that runs
            // may override it, or come from another base for `super`.
            let families: HashSet<i64> = wanted
                .drain()
                .flat_map(|id| bases.get(&id).cloned().unwrap_or_default())
                .collect();
            for (index, c) in self.callables.iter().enumerate() {
                if !found.contains(&index)
                    && can_be_part(c)
                    && bases[&c.link.id].iter().any(|b| families.contains(b))
                {
                    found.insert(index);
                    open.push(index);
                }
            }
            if open.is_empty() {
                return (found, values);
            }
        }
    }

    /// Per function, itself and everything it overrides, directly or not.
    fn bases(&self) -> HashMap<i64, HashSet<i64>> {
        let direct: HashMap<i64, &[i64]> = self
            .callables
            .iter()
            .map(|c| (c.link.id, &c.link.overrides[..]))
            .collect();
        let of = |id: i64| {
            let mut found = HashSet::from([id]);
            let mut open = vec![id];
            while let Some(id) = open.pop() {
                for base in direct.get(&id).into_iter().copied().flatten() {
                    if found.insert(*base) {
                        open.push(*base);
                    }
                }
            }
            found
        };
        direct.keys().map(|id| (*id, of(*id))).collect()
    }

    fn add_write(&mut self, range: Option<Range>, target: Option<&Value>) {
        if let (Some(range), Some(target)) = (range, target) {
            let mut ids = HashSet::new();
            collect_identifiers(target, &mut ids);
            // `x = (x = 1)` cannot share a range, but `++x` inside a larger
            // expression could be visited twice: keep every target.
            self.writes.entry(range).or_default().extend(ids);
        }
    }

    fn add_callable(&mut self, node: &Value, range: Range, is_modifier: bool) -> usize {
        let index = self.callables.len();
        let kind = node.get("kind").and_then(Value::as_str).unwrap_or("");
        let visibility = node.get("visibility").and_then(Value::as_str);
        let overridden = node
            .get("baseFunctions")
            .or_else(|| node.get("baseModifiers"));
        let mut link = Link {
            id: node.get("id").and_then(Value::as_i64).unwrap_or(-1),
            contract: self.contract,
            overrides: ids_of(overridden).collect(),
            is_open: kind != "constructor"
                && !is_modifier
                && matches!(visibility, Some("public" | "external")),
            ..Link::default()
        };
        collect_calls(node, &mut link.calls, &mut link.values);
        self.callables.push(Callable {
            range,
            body: node.get("body").and_then(Range::of_node),
            parameters: Vec::new(),
            returns: Vec::new(),
            is_modifier,
            in_place: matches!(kind, "constructor" | "receive" | "fallback"),
            loops: Vec::new(),
            link,
        });
        self.callable_by_range.insert(range, index);
        for p in parameter_nodes(node, "parameters") {
            let v = self.add_variable(p, index, range, range.offset, false);
            self.callables[index].parameters.push(v);
        }
        for r in parameter_nodes(node, "returnParameters") {
            let v = self.add_variable(r, index, range, range.offset, true);
            self.callables[index].returns.push(v);
        }
        index
    }

    fn add_variable(
        &mut self,
        node: &Value,
        owner: usize,
        scope: Range,
        visible_from: i32,
        zero_initialised: bool,
    ) -> usize {
        let index = self.variables.len();
        let ty = type_of_node(node.get("typeName"));
        let location = match node.get("storageLocation").and_then(Value::as_str) {
            Some("memory") => Location::Memory,
            Some("storage") => Location::Storage,
            Some("calldata") => Location::Calldata,
            _ => Location::Value,
        };
        let size = match (&ty, location) {
            (Ty::ExternalFunction, _) => 2,
            (Ty::Bytes | Ty::Text | Ty::Array { length: None, .. }, Location::Calldata) => 2,
            _ => 1,
        };
        let declaration = Range::of_node(node).unwrap_or(Range {
            offset: -1,
            length: 0,
            file: -1,
        });
        self.variables.push(Variable {
            name: node
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            type_name: type_name_of(node),
            ty,
            location,
            size,
            declaration,
            scope,
            visible_from,
            zero_initialised,
            owner,
        });
        self.variable_ids
            .push(node.get("id").and_then(Value::as_i64).unwrap_or(-1));
        self.variable_by_declaration.insert(declaration, index);
        index
    }

    /// Whether the instruction range `at` is one that writes `variable`.
    fn may_write(&self, at: &Range, variable: usize) -> bool {
        let id = self.variable_ids[variable];
        self.writes.get(at).is_some_and(|ids| ids.contains(&id))
            || self
                .assembly
                .iter()
                .any(|(range, ids)| range.contains(at) && ids.contains(&id))
    }

    /// The named variables whose scope covers `at`, innermost scope first.
    fn visible(&self, at: &Range) -> Vec<usize> {
        let in_scope = |v: &Variable| {
            !v.name.is_empty()
                && v.scope.contains(at)
                && (at.offset >= v.visible_from || v.is_ambiguous_at(at))
        };
        let mut found: Vec<usize> = (0..self.variables.len())
            .filter(|index| in_scope(&self.variables[*index]))
            .collect();
        found.sort_by_key(|index| self.variables[*index].scope.length);
        found
    }

    fn callable_containing(&self, at: &Range) -> Option<usize> {
        self.callables
            .iter()
            .enumerate()
            .filter(|(_, c)| c.range.contains(at))
            .min_by_key(|(_, c)| c.range.length)
            .map(|(index, _)| index)
    }

    fn slots(&self, variables: &[usize]) -> usize {
        variables.iter().map(|v| self.variables[*v].size).sum()
    }
}

fn ids_of(list: Option<&Value>) -> impl Iterator<Item = i64> + '_ {
    list.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_i64)
}

/// The declarations `node` refers to: the ones it calls, and the ones it only
/// mentions.
fn collect_calls(node: &Value, calls: &mut HashSet<i64>, values: &mut HashSet<i64>) {
    match node {
        Value::Array(items) => items.iter().for_each(|i| collect_calls(i, calls, values)),
        Value::Object(object) => {
            let callee = match node.get("nodeType").and_then(Value::as_str) {
                Some("FunctionCall") => object.get("expression"),
                Some("ModifierInvocation") => object.get("modifierName"),
                _ => None,
            };
            // A user-defined operator.
            calls.extend(object.get("function").and_then(Value::as_i64));
            values.extend(declaration_of(node));
            for (key, child) in object {
                if callee.is_some_and(|c| std::ptr::eq(c, child)) {
                    collect_callee(child, calls, values);
                } else if key != "typeDescriptions" {
                    collect_calls(child, calls, values);
                }
            }
        }
        _ => {}
    }
}

/// As [`collect_calls`], for the expression that says what a call calls.
fn collect_callee(callee: &Value, calls: &mut HashSet<i64>, values: &mut HashSet<i64>) {
    // `a.b{gas: f(1)}(2)`: the options stand between the function and the call.
    if let (Some(function), Some(options)) = (callee.get("expression"), callee.get("options")) {
        collect_callee(function, calls, values);
        collect_calls(options, calls, values);
        return;
    }
    match declaration_of(callee) {
        Some(function) => {
            calls.insert(function);
            // `a.b(...)`: the object in front of the function.
            if let Some(inner) = callee.get("expression") {
                collect_calls(inner, calls, values);
            }
        }
        // The function is worked out, as in `list[f(1)](2)`.
        None => collect_calls(callee, calls, values),
    }
}

fn declaration_of(node: &Value) -> Option<i64> {
    node.get("referencedDeclaration").and_then(Value::as_i64)
}

fn parameter_nodes<'a>(node: &'a Value, list: &str) -> impl Iterator<Item = &'a Value> {
    node.get(list)
        .and_then(|p| p.get("parameters"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

fn collect_identifiers(node: &Value, ids: &mut HashSet<i64>) {
    match node {
        Value::Array(items) => items.iter().for_each(|i| collect_identifiers(i, ids)),
        Value::Object(object) => {
            if node.get("nodeType").and_then(Value::as_str) == Some("Identifier") {
                ids.extend(node.get("referencedDeclaration").and_then(Value::as_i64));
            }
            object.values().for_each(|c| collect_identifiers(c, ids));
        }
        _ => {}
    }
}

/// The type as the declaration writes it, without the data location.
fn type_name_of(declaration: &Value) -> String {
    let node = declaration.get("typeName");
    let written = node.and_then(|n| {
        n.get("name")
            .or_else(|| n.get("pathNode").and_then(|p| p.get("name")))
            .and_then(Value::as_str)
    });
    let described = || {
        node.and_then(|n| n.pointer("/typeDescriptions/typeString"))
            .and_then(Value::as_str)
    };
    written
        .or_else(described)
        .unwrap_or("<unknown>")
        .to_string()
}

fn type_of_node(node: Option<&Value>) -> Ty {
    let Some(node) = node else {
        return Ty::Unknown;
    };
    let described = node
        .pointer("/typeDescriptions/typeString")
        .and_then(Value::as_str)
        .unwrap_or("");
    let reference = || {
        node.get("referencedDeclaration")
            .and_then(Value::as_i64)
            .unwrap_or(-1)
    };
    match node.get("nodeType").and_then(Value::as_str).unwrap_or("") {
        "ElementaryTypeName" => elementary_type(described),
        "UserDefinedTypeName" => {
            if described.starts_with("contract ") {
                Ty::Address
            } else if described.starts_with("enum ") {
                Ty::Enum
            } else if described.starts_with("struct ") {
                Ty::Struct {
                    id: reference(),
                    name: described.to_string(),
                }
            } else {
                Ty::Alias(reference())
            }
        }
        "ArrayTypeName" => {
            // solc writes the evaluated length into the type string, also
            // where the source has a constant expression.
            let length = described
                .rsplit_once('[')
                .and_then(|(_, l)| l.strip_suffix(']'));
            let length = match length {
                Some("") => None,
                Some(text) => match text.parse::<usize>() {
                    Ok(n) => Some(n),
                    Err(_) => return Ty::Unknown,
                },
                // `uint256[] storage ref` in a declaration's own description.
                None => return Ty::Unknown,
            };
            Ty::Array {
                element: Box::new(type_of_node(node.get("baseType"))),
                length,
                name: described.to_string(),
            }
        }
        "FunctionTypeName" => match node.get("visibility").and_then(Value::as_str) {
            Some("external") => Ty::ExternalFunction,
            _ => Ty::InternalFunction,
        },
        _ => Ty::Unknown,
    }
}

fn elementary_type(name: &str) -> Ty {
    let bits = |digits: &str| digits.parse::<usize>().ok();
    match name {
        "bool" => Ty::Bool,
        "address" | "address payable" => Ty::Address,
        "bytes" => Ty::Bytes,
        "string" => Ty::Text,
        _ => {
            if let Some(n) = name.strip_prefix("uint").and_then(bits) {
                Ty::Uint(n)
            } else if let Some(n) = name.strip_prefix("int").and_then(bits) {
                Ty::Int(n)
            } else if let Some(n) = name.strip_prefix("bytes").and_then(bits) {
                Ty::FixedBytes(n)
            } else {
                Ty::Unknown
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tracking one EVM call frame
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// The instructions of the declaration are still running.
    Declaring,
    /// The slot exists, its variable has no value yet.
    Declared,
    Set,
    /// Something other than a write named by the compiler changed the slot.
    Lost,
}

#[derive(Debug, Clone)]
struct Slot {
    variable: usize,
    base: usize,
    size: usize,
    state: State,
    /// Stack words of the current write done, for variables of several slots.
    written: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameKind {
    /// Compiler-generated code called from user code; the caller's locals
    /// stay in place below it.
    Helper,
    /// A called user function; `None` when the entry is not one we can name.
    Function(Option<usize>),
    /// A constructor, `receive` or `fallback`, entered without a jump.
    InPlace(usize),
}

#[derive(Debug)]
struct Frame {
    kind: FrameKind,
    /// Stack height below the return address.
    floor: usize,
    return_address: Option<U256>,
    slots: Vec<Slot>,
    /// Variables whose slot was given up: gone, not unavailable.
    ended: HashSet<usize>,
}

/// The state of a variable at a step.
#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    /// The variable's name.
    pub name: String,
    /// Its value, or an error value that says it is not available.
    pub value: ValueRecord,
}

/// Follows the internal functions and locals of one EVM call frame.
#[derive(Debug, Default)]
pub struct LocalsTracker {
    frames: Vec<Frame>,
    visible: HashMap<Range, Vec<usize>>,
}

impl LocalsTracker {
    /// A tracker for a fresh EVM call frame.
    pub fn new() -> Self {
        Self::default()
    }

    /// Compiler-generated code was entered by an `[in]` jump.
    pub fn enter_helper(&mut self) {
        self.push(FrameKind::Helper, 0, None);
    }

    /// A user function was entered by an `[in]` jump whose target has the
    /// source range `target`. `stack` is the stack before the jump.
    pub fn enter_function(
        &mut self,
        model: Option<&LocalsModel>,
        target: Option<Range>,
        stack: Option<&[U256]>,
    ) {
        let entered = model.and_then(|m| {
            if matches!(m.codegen, Codegen::ViaIr | Codegen::Unreliable) {
                return None;
            }
            // Exactly the function's own range: solc gives it to the entry
            // label. Anything else is not a call of that function.
            let function = *m.callable_by_range.get(&target?)?;
            let height = stack?.len().checked_sub(1)?;
            let parameters = m.slots(&m.callables[function].parameters);
            let floor = height.checked_sub(parameters + 1)?;
            Some((m, function, floor, stack?[floor]))
        });
        let Some((model, function, floor, return_address)) = entered else {
            self.push(FrameKind::Function(None), 0, None);
            return;
        };
        self.push(
            FrameKind::Function(Some(function)),
            floor,
            Some(return_address),
        );
        let mut base = floor + 1;
        for &variable in &model.callables[function].parameters {
            let size = model.variables[variable].size;
            self.frames.last_mut().unwrap().slots.push(Slot {
                variable,
                base,
                size,
                state: State::Set,
                written: 0,
            });
            base += size;
        }
    }

    fn push(&mut self, kind: FrameKind, floor: usize, return_address: Option<U256>) {
        self.frames.push(Frame {
            kind,
            floor,
            return_address,
            slots: Vec::new(),
            ended: HashSet::new(),
        });
    }

    /// The arguments of the function just entered, in declaration order.
    /// `None` when the function could not be identified.
    pub fn arguments(
        &self,
        writer: &mut dyn TraceWriter,
        model: Option<&LocalsModel>,
        stack: &[U256],
        memory: Option<&[String]>,
    ) -> Option<Vec<Reading>> {
        let (model, frame) = (model?, self.frames.last()?);
        let FrameKind::Function(Some(_)) = frame.kind else {
            return None;
        };
        let mut values = Decoder::new(writer, model, memory);
        Some(
            frame
                .slots
                .iter()
                .map(|s| values.reading(s.variable, stack.get(s.base..s.base + s.size)))
                .collect(),
        )
    }

    /// Leave the innermost jump frame; `stack` is the stack before the `[out]`
    /// jump. Returns the value the function returns.
    pub fn leave(
        &mut self,
        writer: &mut dyn TraceWriter,
        model: Option<&LocalsModel>,
        stack: Option<&[U256]>,
        memory: Option<&[String]>,
    ) -> ValueRecord {
        // Code that runs in place has no jump of its own to leave by.
        while matches!(self.frames.last(), Some(f) if matches!(f.kind, FrameKind::InPlace(_))) {
            self.frames.pop();
        }
        let called = self.frames.pop().and_then(|frame| match frame.kind {
            FrameKind::Function(Some(function)) => Some((model?, function, frame)),
            _ => None,
        });
        let Some((model, function, frame)) = called else {
            return not_available(writer, "<return value>");
        };
        let returns = &model.callables[function].returns;
        let names: Vec<&str> = returns
            .iter()
            .map(|r| model.variables[*r].type_name.as_str())
            .collect();
        let type_name = match names[..] {
            [one] => one.to_string(),
            _ => format!("({})", names.join(",")),
        };
        let read = stack.and_then(|stack| {
            // [floor] return values, return address: anything else means the
            // jump is not this function's return.
            let expected = frame.floor + model.slots(returns) + 1;
            if stack.len() != expected || stack.last().copied() != frame.return_address {
                return None;
            }
            let mut values = Decoder::new(writer, model, memory);
            let mut base = frame.floor;
            let mut elements = Vec::with_capacity(returns.len());
            for &r in returns {
                let size = model.variables[r].size;
                elements.push(values.reading(r, stack.get(base..base + size)).value);
                base += size;
            }
            Some(match elements.len() {
                0 => NONE_VALUE,
                1 => elements.remove(0),
                _ => ValueRecord::Tuple {
                    elements,
                    type_id: values.writer.ensure_type_id(TypeKind::Tuple, &type_name),
                },
            })
        });
        read.unwrap_or_else(|| not_available(writer, &type_name))
    }

    /// Leave a frame of generated code.
    pub fn leave_helper(&mut self) {
        self.frames.pop();
    }

    /// Bring the slots up to date before the instruction at `at` executes.
    /// `stack` is the stack before it.
    pub fn before(&mut self, model: Option<&LocalsModel>, at: Option<Range>, stack: &[U256]) {
        let Some(model) = model.filter(|m| m.codegen == Codegen::Legacy) else {
            return;
        };
        let height = stack.len();
        if let Some(at) = at {
            self.enter_in_place(model, &at);
        }
        let helper = matches!(self.frames.last(), Some(f) if f.kind == FrameKind::Helper);
        let Some(frame) = innermost_function(&mut self.frames) else {
            return;
        };
        if !helper {
            for slot in &mut frame.slots {
                let v = &model.variables[slot.variable];
                if slot.state == State::Declaring && at != Some(v.declaration) {
                    slot.state = match (height >= slot.base + slot.size, v.zero_initialised) {
                        (true, true) => State::Set,
                        (true, false) => State::Declared,
                        (false, _) => State::Lost,
                    };
                }
                // Storing a zero over the zero that reserves the slot is no
                // code at all in some solc versions: past its declaration
                // statement the variable is set all the same.
                if slot.state == State::Declared
                    && at.is_some_and(|a| v.scope.contains(&a) && a.offset >= v.visible_from)
                {
                    slot.state = State::Set;
                }
            }
        }
        let ended = &mut frame.ended;
        frame.slots.retain(|s| {
            let alive = s.state == State::Declaring || height >= s.base + s.size;
            if !alive {
                ended.insert(s.variable);
            }
            alive
        });
        if helper {
            return;
        }
        let owner = match frame.kind {
            FrameKind::Function(Some(f)) | FrameKind::InPlace(f) => f,
            _ => return,
        };
        let Some(&variable) = at.and_then(|a| model.variable_by_declaration.get(&a)) else {
            return;
        };
        let v = &model.variables[variable];
        let foreign = v.owner != owner && !model.callables[v.owner].is_modifier;
        if foreign || model.callables[v.owner].parameters.contains(&variable) {
            return;
        }
        let declaring = |s: &Slot| s.variable == variable && s.state == State::Declaring;
        // A modifier applied twice declares its locals twice in one frame.
        if !frame.slots.iter().any(declaring) {
            frame.ended.remove(&variable);
            frame.slots.push(Slot {
                variable,
                base: height,
                size: v.size,
                state: State::Declaring,
                written: 0,
            });
        }
    }

    /// Constructors, `receive` and `fallback` are entered without a jump:
    /// open a frame when code inside one runs.
    fn enter_in_place(&mut self, model: &LocalsModel, at: &Range) {
        if !matches!(
            self.frames.last().map(|f| f.kind),
            None | Some(FrameKind::InPlace(_))
        ) {
            return;
        }
        let Some(callable) = model.callable_containing(at) else {
            return;
        };
        if !model.callables[callable].in_place {
            return;
        }
        // A base constructor runs inside the derived one and ends without a
        // jump: code of the derived constructor resumes its frame.
        let kind = FrameKind::InPlace(callable);
        match self.frames.iter().rposition(|f| f.kind == kind) {
            Some(open) => self.frames.truncate(open + 1),
            None => self.push(kind, 0, None),
        }
    }

    /// Account for the instruction at `at` having executed. Returns whether a
    /// variable's slot was written.
    pub fn after(
        &mut self,
        model: Option<&LocalsModel>,
        at: Option<Range>,
        opcode: Option<u8>,
        before: &[U256],
        after: Option<&[U256]>,
    ) -> bool {
        let Some(model) = model.filter(|m| m.codegen == Codegen::Legacy) else {
            return false;
        };
        let helper = matches!(self.frames.last(), Some(f) if f.kind == FrameKind::Helper);
        let Some(frame) = innermost_function(&mut self.frames) else {
            return false;
        };
        let function = match frame.kind {
            FrameKind::Function(Some(f)) | FrameKind::InPlace(f) => f,
            _ => return false,
        };
        let swapped = match opcode {
            Some(op @ 0x90..=0x9f) => {
                let depth = (op - 0x90) as usize + 2;
                before.len().checked_sub(depth)
            }
            _ => None,
        };
        let top = before.len().saturating_sub(1);
        // The function's end moves its return values into place.
        let closing = !helper && at == Some(model.callables[function].range);
        let mut written = false;
        let mut ended = Vec::new();
        for slot in &mut frame.slots {
            if matches!(slot.state, State::Declaring | State::Lost) {
                continue;
            }
            let words = slot.base..slot.base + slot.size;
            if let Some(target) = swapped {
                if !words.contains(&target) && !words.contains(&top) {
                    continue;
                }
                written = true;
                let named = at.is_some_and(|a| model.may_write(&a, slot.variable));
                if named && !helper && !words.contains(&top) {
                    slot.written += 1;
                    slot.state = if slot.written == slot.size {
                        slot.written = 0;
                        State::Set
                    } else {
                        State::Declared
                    };
                } else {
                    slot.state = State::Lost;
                    if closing {
                        ended.push(slot.variable);
                    }
                }
            } else if let Some(after) = after
                && slot.state == State::Set
                && after.len() >= words.end
                && before.get(words.clone()) != after.get(words)
            {
                written = true;
                slot.state = State::Lost;
                if closing {
                    ended.push(slot.variable);
                }
            }
        }
        if !ended.is_empty() {
            frame.slots.retain(|s| !ended.contains(&s.variable));
            frame.ended.extend(ended);
        }
        written
    }

    /// The variables in scope at `at` that have a value on `stack`, and those
    /// whose value is not available. Variables that have not been set yet are
    /// left out.
    pub fn readings(
        &mut self,
        writer: &mut dyn TraceWriter,
        model: Option<&LocalsModel>,
        at: Option<Range>,
        stack: &[U256],
        memory: Option<&[String]>,
    ) -> Vec<Reading> {
        let (Some(model), Some(at)) = (model, at) else {
            return Vec::new();
        };
        let visible = self.visible.entry(at).or_insert_with(|| model.visible(&at));
        let frame = innermost_function(&mut self.frames).map(|f| &*f);
        // Without the optimizer a slot belongs to its variable, parameters too.
        let tracked = model.codegen == Codegen::Legacy;
        let mut values = Decoder::new(writer, model, memory);
        let mut found: Vec<Reading> = Vec::new();
        for &variable in visible.iter() {
            let v = &model.variables[variable];
            if found.iter().any(|r| r.name == v.name) {
                // Shadowed by a variable of an inner scope.
                continue;
            }
            let slot = frame.and_then(|f| f.slots.iter().rev().find(|s| s.variable == variable));
            let words = match slot.map(|s| (s.state, s)) {
                _ if !tracked => None,
                Some((State::Set, s)) => stack.get(s.base..s.base + s.size),
                Some((State::Lost, _)) => None,
                Some((State::Declaring | State::Declared, _)) => continue,
                None => {
                    let ended = frame.is_some_and(|f| f.ended.contains(&variable));
                    // Before and after the body the frame is being set up or
                    // taken down.
                    let body = model.callables[v.owner].body;
                    if ended
                        || !body.is_some_and(|b| b.contains(&at) && b != at)
                        || v.is_ambiguous_at(&at)
                    {
                        continue;
                    }
                    None
                }
            };
            found.push(values.reading(variable, words));
        }
        found
    }

    /// Whether a local in scope at `at` hides the state variable `name`. An
    /// element or member of a hidden variable, as in `x[2]`, is hidden too.
    pub fn hides(&mut self, model: Option<&LocalsModel>, at: Option<Range>, name: &str) -> bool {
        let (Some(model), Some(at)) = (model, at) else {
            return false;
        };
        let variable = name.split(['.', '[']).next().unwrap_or(name);
        let visible = self.visible.entry(at).or_insert_with(|| model.visible(&at));
        visible.iter().any(|v| model.variables[*v].name == variable)
    }

    /// Whether a variable in memory is in scope at `at`, so that a write to
    /// memory can change what it shows.
    pub fn memory_in_scope(&self, model: Option<&LocalsModel>, at: Option<Range>) -> bool {
        let (Some(model), Some(at)) = (model, at) else {
            return false;
        };
        self.visible.get(&at).is_some_and(|found| {
            found
                .iter()
                .any(|v| model.variables[*v].location == Location::Memory)
        })
    }
}

/// The function whose locals are in scope: the innermost frame that is not
/// generated code.
fn innermost_function(frames: &mut [Frame]) -> Option<&mut Frame> {
    frames
        .iter_mut()
        .rev()
        .find(|f| f.kind != FrameKind::Helper)
}

// ---------------------------------------------------------------------------
// Values
// ---------------------------------------------------------------------------

/// An error value that says the value could not be read.
pub fn not_available(writer: &mut dyn TraceWriter, type_name: &str) -> ValueRecord {
    ValueRecord::Error {
        msg: NOT_AVAILABLE.to_string(),
        type_id: writer.ensure_type_id(TypeKind::Error, type_name),
    }
}

/// A `0x` literal of `bytes`.
pub fn hex_literal(bytes: &[u8]) -> String {
    format!("0x{}", alloy::hex::encode(bytes))
}

struct Decoder<'a> {
    writer: &'a mut dyn TraceWriter,
    model: &'a LocalsModel,
    memory: Option<&'a [String]>,
}

impl<'a> Decoder<'a> {
    fn new(
        writer: &'a mut dyn TraceWriter,
        model: &'a LocalsModel,
        memory: Option<&'a [String]>,
    ) -> Self {
        Self {
            writer,
            model,
            memory,
        }
    }

    fn reading(&mut self, variable: usize, words: Option<&[U256]>) -> Reading {
        let v = &self.model.variables[variable];
        let value = words.and_then(|words| match v.location {
            Location::Value => self.value(&v.ty, &v.type_name, *words.first()?),
            Location::Memory => {
                let mut budget = MAX_WORDS;
                self.in_memory(&v.ty, &v.type_name, *words.first()?, &mut budget)
            }
            // The stack holds a storage slot or a calldata offset. The run
            // does not give us the contents behind it.
            Location::Storage | Location::Calldata => None,
        });
        Reading {
            name: v.name.clone(),
            value: value.unwrap_or_else(|| {
                let kind = self.kind(&v.ty);
                ValueRecord::Error {
                    msg: NOT_AVAILABLE.to_string(),
                    type_id: self.writer.ensure_type_id(kind, &v.type_name),
                }
            }),
        }
    }

    fn resolve<'t>(&'t self, ty: &'t Ty) -> &'t Ty {
        match ty {
            Ty::Alias(id) => self.model.aliases.get(id).unwrap_or(&Ty::Unknown),
            other => other,
        }
    }

    fn kind(&self, ty: &Ty) -> TypeKind {
        match self.resolve(ty) {
            Ty::Uint(_) | Ty::Int(_) | Ty::Enum => TypeKind::Int,
            Ty::Bool => TypeKind::Bool,
            Ty::Text => TypeKind::String,
            Ty::Bytes => TypeKind::Seq,
            Ty::Array { length: None, .. } => TypeKind::Seq,
            Ty::Array { .. } => TypeKind::Array,
            Ty::Struct { .. } => TypeKind::Struct,
            _ => TypeKind::Raw,
        }
    }

    /// Decode a value type from its word. Bits outside the type are not part
    /// of the value: solc leaves them dirty until it needs them clean.
    fn value(&mut self, ty: &Ty, name: &str, word: U256) -> Option<ValueRecord> {
        let ty = self.resolve(ty).clone();
        let type_id = self.writer.ensure_type_id(self.kind(&ty), name);
        let low = |bits: usize| {
            if bits >= 256 {
                word
            } else {
                word & ((U256::from(1) << bits) - U256::from(1))
            }
        };
        Some(match ty {
            Ty::Uint(bits) => integer(low(bits), false, type_id),
            Ty::Int(bits) => {
                let value = low(bits);
                if value.bit(bits - 1) {
                    // Two's complement in `bits` bits.
                    let modulus = if bits >= 256 {
                        U256::ZERO
                    } else {
                        U256::from(1) << bits
                    };
                    integer(modulus.wrapping_sub(value), true, type_id)
                } else {
                    integer(value, false, type_id)
                }
            }
            Ty::Enum => integer(low(8), false, type_id),
            Ty::Bool => ValueRecord::Bool {
                b: !word.is_zero(),
                type_id,
            },
            Ty::Address => ValueRecord::Raw {
                r: hex_literal(&word.to_be_bytes::<32>()[12..]),
                type_id,
            },
            Ty::FixedBytes(n) => ValueRecord::Raw {
                r: hex_literal(&word.to_be_bytes::<32>()[..n]),
                type_id,
            },
            // A code position: there is no source-level value.
            Ty::InternalFunction => ValueRecord::Raw {
                r: format!("0x{word:x}"),
                type_id,
            },
            _ => return None,
        })
    }

    /// Decode a reference type from its place in memory.
    fn in_memory(
        &mut self,
        ty: &Ty,
        name: &str,
        pointer: U256,
        budget: &mut usize,
    ) -> Option<ValueRecord> {
        let start = usize::try_from(pointer).ok()?;
        let kind = self.kind(ty);
        match self.resolve(ty).clone() {
            Ty::Bytes => {
                let bytes = self.byte_string(start, budget)?;
                Some(ValueRecord::Raw {
                    r: hex_literal(&bytes),
                    type_id: self.writer.ensure_type_id(kind, name),
                })
            }
            Ty::Text => {
                // Not every `string` holds text; show the bytes of one that
                // does not rather than altered text.
                let type_id = self.writer.ensure_type_id(kind, name);
                Some(match String::from_utf8(self.byte_string(start, budget)?) {
                    Ok(text) => ValueRecord::String { text, type_id },
                    Err(e) => ValueRecord::Raw {
                        r: hex_literal(e.as_bytes()),
                        type_id,
                    },
                })
            }
            Ty::Array {
                element, length, ..
            } => {
                let (count, first) = match length {
                    Some(n) => (n, start),
                    None => (
                        usize::try_from(self.word(start, budget)?).ok()?,
                        start.checked_add(32)?,
                    ),
                };
                if count > *budget {
                    return None;
                }
                let element_name = self.name(&element);
                let mut elements = Vec::with_capacity(count);
                for i in 0..count {
                    let at = first.checked_add(i.checked_mul(32)?)?;
                    elements.push(self.member(&element, &element_name, at, budget)?);
                }
                Some(ValueRecord::Sequence {
                    elements,
                    is_slice: false,
                    type_id: self.writer.ensure_type_id(kind, name),
                })
            }
            Ty::Struct { id, .. } => {
                let members = self.model.structs.get(&id)?;
                let mut field_values = Vec::with_capacity(members.len());
                for (i, (ty, member_name)) in members.iter().enumerate() {
                    let at = start.checked_add(i * 32)?;
                    field_values.push(self.member(ty, member_name, at, budget)?);
                }
                Some(ValueRecord::Struct {
                    field_values,
                    type_id: self.writer.ensure_type_id(kind, name),
                })
            }
            _ => None,
        }
    }

    /// Decode an array element or struct member: a value, or a pointer.
    fn member(
        &mut self,
        ty: &Ty,
        name: &str,
        at: usize,
        budget: &mut usize,
    ) -> Option<ValueRecord> {
        let word = self.word(at, budget)?;
        match self.resolve(ty) {
            Ty::Bytes | Ty::Text | Ty::Array { .. } | Ty::Struct { .. } => {
                self.in_memory(ty, name, word, budget)
            }
            _ => self.value(ty, name, word),
        }
    }

    fn name(&self, ty: &Ty) -> String {
        match ty {
            Ty::Uint(bits) => format!("uint{bits}"),
            Ty::Int(bits) => format!("int{bits}"),
            Ty::Bool => "bool".to_string(),
            Ty::Address => "address".to_string(),
            Ty::FixedBytes(n) => format!("bytes{n}"),
            Ty::Enum => "enum".to_string(),
            Ty::Bytes => "bytes".to_string(),
            Ty::Text => "string".to_string(),
            Ty::Array { name, .. } | Ty::Struct { name, .. } => name.clone(),
            Ty::InternalFunction | Ty::ExternalFunction => "function".to_string(),
            Ty::Alias(_) => self.name(self.resolve(ty)),
            Ty::Unknown => "<unknown>".to_string(),
        }
    }

    fn byte_string(&self, start: usize, budget: &mut usize) -> Option<Vec<u8>> {
        let length = usize::try_from(self.word(start, budget)?).ok()?;
        if length.div_ceil(32) > *budget {
            return None;
        }
        let mut bytes = Vec::with_capacity(length);
        for i in 0..length.div_ceil(32) {
            let word = self.word(start.checked_add(32 + i * 32)?, budget)?;
            bytes.extend_from_slice(&word.to_be_bytes::<32>());
        }
        bytes.truncate(length);
        Some(bytes)
    }

    /// The 32 bytes at `offset`. Memory the run has not touched yet reads as
    /// zero, as it does for the EVM.
    fn word(&self, offset: usize, budget: &mut usize) -> Option<U256> {
        *budget = budget.checked_sub(1)?;
        let memory = self.memory?;
        let mut bytes = [0u8; 64];
        for (i, half) in bytes.chunks_mut(32).enumerate() {
            if let Some(text) = memory.get(offset / 32 + i) {
                let text = text.strip_prefix("0x").unwrap_or(text);
                alloy::hex::decode_to_slice(text, half).ok()?;
            }
        }
        let skip = offset % 32;
        Some(U256::from_be_slice(&bytes[skip..skip + 32]))
    }
}

fn integer(magnitude: U256, negative: bool, type_id: TypeId) -> ValueRecord {
    if magnitude.bit_len() <= 63 {
        let i = magnitude.as_limbs()[0] as i64;
        return ValueRecord::Int {
            i: if negative { -i } else { i },
            type_id,
        };
    }
    ValueRecord::BigInt {
        b: magnitude.to_be_bytes_trimmed_vec(),
        negative,
        type_id,
    }
}
