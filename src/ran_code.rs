//! The code that a replayed transaction ran at each address.
//!
//! The chain can't tell this afterwards for a contract that is gone or replaced
//! by the end of the block.

use std::collections::BTreeMap;

use revm::Inspector;
use revm::interpreter::{
    CallInputs, CallOutcome, CreateInputs, CreateOutcome, Interpreter, InterpreterTypes,
    interpreter_types::LegacyBytecode,
};
use revm::primitives::{Address, Bytes};

/// Per address, each code that ran there with the index of its first step.
/// Another entry follows only where the code is another one.
pub type RanCode = BTreeMap<Address, Vec<(usize, Bytes)>>;

/// Notes the code of each called contract. Runs beside the inspector that
/// captures the steps, and counts them the same way.
#[derive(Debug, Default)]
pub struct RanCodeInspector {
    pub codes: RanCode,
    steps: usize,
    /// The code address of a call whose frame has not started yet.
    entering: Option<Address>,
}

impl<CTX, INTR> Inspector<CTX, INTR> for RanCodeInspector
where
    INTR: InterpreterTypes,
    INTR::Bytecode: LegacyBytecode,
{
    fn initialize_interp(&mut self, interp: &mut Interpreter<INTR>, _context: &mut CTX) {
        let Some(address) = self.entering.take() else {
            return;
        };
        let code = interp.bytecode.bytecode_slice();
        let known = self.codes.entry(address).or_default();
        if known.last().is_none_or(|(_, last)| last.as_ref() != code) {
            known.push((self.steps, Bytes::copy_from_slice(code)));
        }
    }

    fn step(&mut self, _interp: &mut Interpreter<INTR>, _context: &mut CTX) {
        self.steps += 1;
    }

    fn call(&mut self, _context: &mut CTX, inputs: &mut CallInputs) -> Option<CallOutcome> {
        self.entering = Some(inputs.bytecode_address);
        None
    }

    fn create(&mut self, _context: &mut CTX, _inputs: &mut CreateInputs) -> Option<CreateOutcome> {
        // The initcode is at no address.
        self.entering = None;
        None
    }
}
