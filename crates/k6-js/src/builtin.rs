//! Runs the JS part of the built-in APIs.
//!
//! Every VU has its own runtime and needs its own copy of these functions, but only the
//! first one in the process parses them. The others load its bytecode, which is faster
//! and leaves out the source text. So `toString()` of a built-in function does not show
//! its code.
use std::collections::HashMap;
use std::ffi::CString;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use rquickjs::{Ctx, FromJs, Value, qjs};

/// Bytecode by source text. Bounded, as only source text in this crate gets here.
type Cache = Mutex<HashMap<&'static str, Arc<[u8]>>>;

/// Like [`Ctx::eval`], for source text that every VU runs. `name` appears in stack
/// traces.
pub(crate) fn eval<'js, V: FromJs<'js>>(
    ctx: &Ctx<'js>,
    name: &str,
    source: &'static str,
) -> rquickjs::Result<V> {
    static CACHE: OnceLock<Cache> = OnceLock::new();
    let cache = CACHE.get_or_init(Cache::default);
    let cached = {
        let cache = cache.lock().unwrap_or_else(PoisonError::into_inner);
        cache.get(source).cloned()
    };
    let bytecode = match cached {
        Some(bytecode) => bytecode,
        // VUs that start together may compile the same source, which is harmless.
        None => {
            let bytecode = compile(ctx, name, source)?;
            let mut cache = cache.lock().unwrap_or_else(PoisonError::into_inner);
            cache.entry(source).or_insert(bytecode).clone()
        }
    };
    V::from_js(ctx, run(ctx, &bytecode)?)
}

fn compile(ctx: &Ctx<'_>, name: &str, source: &str) -> rquickjs::Result<Arc<[u8]>> {
    let raw = ctx.as_raw().as_ptr();
    let name = CString::new(name)?;
    // `JS_Eval` needs a terminator after the source.
    let terminated = CString::new(source)?;
    let eval_flags =
        qjs::JS_EVAL_TYPE_GLOBAL | qjs::JS_EVAL_FLAG_STRICT | qjs::JS_EVAL_FLAG_COMPILE_ONLY;
    // SAFETY: the context is alive and locked while `ctx` exists, and the strings
    // outlive the call. It returns an owned value, which `owned` takes over.
    let function = unsafe {
        let value = qjs::JS_Eval(
            raw,
            terminated.as_ptr(),
            source.len() as _,
            name.as_ptr(),
            eval_flags as _,
        );
        owned(ctx, value)?
    };
    let write_flags = qjs::JS_WRITE_OBJ_BYTECODE | qjs::JS_WRITE_OBJ_STRIP_SOURCE;
    let mut len = 0;
    // SAFETY: `function` is alive. The buffer holds `len` bytes and belongs to us until
    // `js_free`.
    unsafe {
        let buffer = qjs::JS_WriteObject(raw, &mut len, function.as_raw(), write_flags as _);
        if buffer.is_null() {
            return Err(rquickjs::Error::Exception);
        }
        let bytecode = std::slice::from_raw_parts(buffer, len as usize).into();
        qjs::js_free(raw, buffer.cast());
        Ok(bytecode)
    }
}

fn run<'js>(ctx: &Ctx<'js>, bytecode: &[u8]) -> rquickjs::Result<Value<'js>> {
    let raw = ctx.as_raw().as_ptr();
    // SAFETY: QuickJS does not validate bytecode, but this comes from `compile` in the
    // same process, so from the same engine. `JS_EvalFunction` consumes the function.
    unsafe {
        let function = qjs::JS_ReadObject(
            raw,
            bytecode.as_ptr(),
            bytecode.len() as _,
            qjs::JS_READ_OBJ_BYTECODE as _,
        );
        if qjs::JS_IsException(function) {
            return Err(rquickjs::Error::Exception);
        }
        owned(ctx, qjs::JS_EvalFunction(raw, function))
    }
}

/// # Safety
/// `value` must be an owned value of this context.
unsafe fn owned<'js>(ctx: &Ctx<'js>, value: qjs::JSValue) -> rquickjs::Result<Value<'js>> {
    unsafe {
        if qjs::JS_IsException(value) {
            return Err(rquickjs::Error::Exception);
        }
        Ok(Value::from_raw(ctx.clone(), value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{create_context, create_runtime};

    #[test]
    fn every_runtime_gets_its_own_state() {
        const SOURCE: &str =
            "const counter = { n: 0 }; function bump() { return ++counter.n; } bump";
        for _ in 0..3 {
            let context = create_context(&create_runtime().unwrap()).unwrap();
            context.with(|ctx| {
                let bump: rquickjs::Function = eval(&ctx, "counter", SOURCE).unwrap();
                assert_eq!(bump.call::<_, i32>(()).unwrap(), 1);
                // Top-level names are visible to later scripts, as with `Ctx::eval`.
                assert_eq!(ctx.eval::<i32, _>("bump() + counter.n").unwrap(), 4);
                assert!(
                    !ctx.eval::<String, _>("String(bump)")
                        .unwrap()
                        .contains("counter")
                );
            });
        }
    }

    #[test]
    fn errors_are_reported_from_the_first_and_later_runs() {
        for _ in 0..2 {
            let context = create_context(&create_runtime().unwrap()).unwrap();
            context.with(|ctx| {
                for (source, message) in [
                    ("let = ;", ""),
                    ("(function broken() { throw new Error('no'); })()", "no"),
                ] {
                    assert!(eval::<()>(&ctx, "broken.js", source).is_err());
                    let error = ctx.catch().into_exception().unwrap();
                    assert!(error.message().unwrap().contains(message));
                    assert!(
                        error.stack().unwrap().contains("broken.js"),
                        "{:?}",
                        error.stack()
                    );
                }
            });
        }
    }
}
