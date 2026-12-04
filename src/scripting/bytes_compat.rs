//! List-like functions for rune `Bytes`.
//!
//! `blob`, `compressible_blob` and blob columns read back used to give rune scripts a list
//! of integers, one per byte. They give `Bytes` now, which is one rune value instead of one
//! value per byte. These functions keep working the list operations that scripts did on
//! those values: looping over them, comparing a list with them, `iter`, `get` and `contains`.
//!
//! `Bytes` already defines `==`, so `bytes == list`, with the bytes on the left, stays an
//! error. Scripts call `.into_vec()` for it, and for any other list operation.

use rune::runtime::{Bytes, Ref, Vec as RuneVec, VmResult};
use rune::{vm_try, ContextError, Module, Value};

pub fn module() -> Result<Module, ContextError> {
    let mut module = Module::new();
    module.function_meta(into_iter)?;
    module.function_meta(iter)?;
    module.function_meta(get)?;
    module.function_meta(contains)?;
    Ok(module)
}

/// The bytes as a list of integers, the value `blob` returned before.
pub(crate) fn to_rune_vec(bytes: &[u8]) -> VmResult<Value> {
    let mut vec = vm_try!(RuneVec::with_capacity(bytes.len()));
    for byte in bytes {
        vm_try!(vec.push(Value::from(*byte)));
    }
    VmResult::Ok(vm_try!(Value::vec(vec.into_inner())))
}

/// An iterator over the bytes as integers, the one a list of them gives.
fn byte_iter(this: &Bytes) -> VmResult<Value> {
    let vec: Ref<RuneVec> = vm_try!(vm_try!(to_rune_vec(this.as_slice())).into_ref());
    VmResult::Ok(vm_try!(rune::to_value(RuneVec::rune_iter(vec))))
}

/// Makes `for byte in bytes { ... }` work, and `list == bytes`, which iterates over
/// the right-hand side.
#[rune::function(instance, protocol = INTO_ITER)]
fn into_iter(this: &Bytes) -> VmResult<Value> {
    byte_iter(this)
}

/// An iterator over the bytes as integers.
#[rune::function(instance)]
fn iter(this: &Bytes) -> VmResult<Value> {
    byte_iter(this)
}

/// The byte at `index`, or `None` if `index` is out of bounds.
#[rune::function(instance)]
fn get(this: &Bytes, index: usize) -> Option<u8> {
    this.as_slice().get(index).copied()
}

/// Whether the bytes contain `value`. A value out of the byte range is never contained.
#[rune::function(instance)]
fn contains(this: &Bytes, value: i64) -> bool {
    u8::try_from(value).is_ok_and(|byte| this.as_slice().contains(&byte))
}

#[cfg(test)]
mod test {
    use super::*;
    use std::collections::HashMap;

    /// Runs the `main` function of a rune script with the latte modules installed
    fn run(script: &str) -> Result<Value, rune::runtime::VmError> {
        let mut context = rune::Context::with_default_modules().unwrap();
        crate::scripting::install(&mut context, HashMap::new());
        let mut sources = rune::Sources::new();
        sources
            .insert(rune::Source::memory(script).unwrap())
            .unwrap();
        let unit = rune::prepare(&mut sources)
            .with_context(&context)
            .build()
            .unwrap();
        let mut vm = rune::Vm::new(
            std::sync::Arc::new(context.runtime().unwrap()),
            std::sync::Arc::new(unit),
        );
        vm.call(["main"], ())
    }

    fn run_bool(body: &str) -> bool {
        let value = run(&format!("pub fn main() {{ {body} }}"))
            .unwrap_or_else(|e| panic!("script failed: {body}\n{e:?}"));
        rune::from_value(value).unwrap()
    }

    #[test]
    fn loops_over_bytes() {
        assert!(run_bool(
            "let out = []; for b in b\"\\x01\\x02\\xff\" { out.push(b); } out == [1, 2, 255]"
        ));
    }

    #[test]
    fn list_compares_with_bytes() {
        assert!(run_bool("[1, 2, 255] == b\"\\x01\\x02\\xff\""));
        assert!(run_bool("[1, 2, 254] != b\"\\x01\\x02\\xff\""));
        assert!(run_bool("[1, 2] != b\"\\x01\\x02\\xff\""));
        let blob = "latte::blob(7, 32)";
        assert!(run_bool(&format!("{blob}.into_vec() == {blob}")));
    }

    #[test]
    fn bytes_compared_with_list_is_an_error() {
        assert!(run("pub fn main() { b\"\\x01\" == [1] }").is_err());
    }

    #[test]
    fn iter_gives_the_bytes_as_integers() {
        assert!(run_bool(
            "b\"\\x01\\x02\\xff\".iter().collect::<Vec>() == [1, 2, 255]"
        ));
        assert!(run_bool("latte::blob(7, 32).iter().count() == 32"));
    }

    #[test]
    fn get_gives_the_byte_or_none() {
        assert!(run_bool("b\"\\x01\\xff\".get(1) == Some(255)"));
        assert!(run_bool("b\"\\x01\\xff\".get(2) == None"));
    }

    #[test]
    fn contains_checks_the_byte_range() {
        assert!(run_bool("b\"\\x01\\xff\".contains(255)"));
        assert!(!run_bool("b\"\\x01\\xff\".contains(2)"));
        assert!(!run_bool("b\"\\x01\\xff\".contains(-1)"));
        assert!(!run_bool("b\"\\x01\\xff\".contains(256)"));
    }

    #[test]
    fn debug_format_is_the_list_one() {
        assert!(run_bool(
            "format!(\"{:?}\", b\"\\x01\\xff\") == format!(\"{:?}\", [1, 255])"
        ));
    }
}
