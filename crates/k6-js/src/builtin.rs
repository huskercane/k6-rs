//! Runs the JS part of the built-in APIs.
//!
//! Every VU has its own runtime and needs its own copy of these functions, but only the
//! first one in the process parses them. The others load its bytecode, which is faster
//! and leaves out the source text. So `toString()` of a built-in function does not show
//! its code.
use std::collections::HashMap;
use std::ffi::CString;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use rquickjs::object::{Accessor, Property};
use rquickjs::{Ctx, FromJs, Function, Object, Undefined, Value, qjs};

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

/// A part of the API that is set up when a script first uses one of its globals, as
/// most scripts never do.
#[derive(Clone, Copy)]
pub(crate) struct LazyApi {
    pub(crate) globals: &'static [&'static str],
    /// Names and source texts to run in order. They must assign all `globals` as
    /// properties of `globalThis`.
    pub(crate) scripts: &'static [(&'static str, &'static str)],
}

impl LazyApi {
    pub(crate) fn register(self, ctx: &Ctx<'_>) -> rquickjs::Result<()> {
        for name in self.globals {
            self.define(ctx, name)?;
        }
        Ok(())
    }

    fn define<'js>(self, ctx: &Ctx<'js>, name: &'static str) -> rquickjs::Result<()> {
        let load = Accessor::new(
            move |ctx: Ctx<'js>| self.load(&ctx, name),
            move |ctx: Ctx<'js>, value: Value<'js>| set_plain(&ctx, name, value),
        );
        ctx.globals().prop(name, load.configurable().enumerable())
    }

    fn load<'js>(self, ctx: &Ctx<'js>, requested: &str) -> rquickjs::Result<Value<'js>> {
        let globals = ctx.globals();
        // The script may have defined one of the names itself. Those stay.
        let describe: Function = globals
            .get::<_, Object>("Object")?
            .get("getOwnPropertyDescriptor")?;
        let mut pending = Vec::new();
        let mut replaced = Vec::new();
        for name in self.globals {
            let property: Option<Object> = describe.call((globals.clone(), *name))?;
            match property {
                Some(property) if property.get::<_, Value>("get")?.is_function() => {
                    pending.push(*name);
                }
                Some(_) => replaced.push((*name, Some(globals.get::<_, Value>(*name)?))),
                None => replaced.push((*name, None)),
            }
        }
        let run_scripts = || {
            // The scripts must not trigger loading again.
            for name in &pending {
                set_plain(ctx, name, Undefined.into_value(ctx.clone()))?;
            }
            self.scripts
                .iter()
                .try_for_each(|(name, source)| eval::<()>(ctx, name, source))
        };
        let result = run_scripts();
        for (name, value) in replaced {
            match value {
                // Assign, as a declared function cannot be redefined.
                Some(value) => globals.set(name, value)?,
                None => globals.remove(name)?,
            }
        }
        if let Err(error) = result {
            // For example out of stack. A later use may succeed. Keep the exception,
            // as defining properties may replace it.
            let exception = ctx.catch();
            for name in pending {
                self.define(ctx, name)?;
            }
            return Err(match error {
                rquickjs::Error::Exception => ctx.throw(exception),
                error => error,
            });
        }
        globals.get(requested)
    }
}

fn set_plain<'js>(ctx: &Ctx<'js>, name: &str, value: Value<'js>) -> rquickjs::Result<()> {
    let property = Property::from(value).writable().configurable().enumerable();
    ctx.globals().prop(name, property)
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
    use rquickjs::CatchResultExt;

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

    const PAIR: LazyApi = LazyApi {
        globals: &["first", "second"],
        scripts: &[(
            "pair",
            "globalThis.loads = (globalThis.loads || 0) + 1;
             if (globalThis.broken) throw new Error('broken');
             globalThis.first = { id: 1 }; globalThis.second = { id: 2 };",
        )],
    };

    fn with_pair(script: &str) -> String {
        let context = create_context(&create_runtime().unwrap()).unwrap();
        context.with(|ctx| {
            PAIR.register(&ctx).unwrap();
            ctx.eval(script)
                .catch(&ctx)
                .unwrap_or_else(|error| panic!("{script}: {error}"))
        })
    }

    #[test]
    fn a_lazy_api_loads_once_on_first_use() {
        assert_eq!(with_pair("String(globalThis.loads)"), "undefined");
        assert_eq!(
            with_pair("first.tag = 'kept'; [second.id, first.id, first.tag, loads].join()"),
            "2,1,kept,1"
        );
        assert_eq!(
            with_pair("typeof second + Object.keys(globalThis).includes('first')"),
            "objecttrue"
        );
    }

    #[test]
    fn a_script_can_use_the_name_of_a_lazy_api() {
        for own in [
            "first = 'own';",
            "var first = 'own';",
            "const first = 'own';",
            "function first() {} first = 'own';",
        ] {
            assert_eq!(
                with_pair(&format!("{own} [second.id, first].join()")),
                "2,own",
                "{own}"
            );
        }
    }

    #[test]
    fn a_deleted_lazy_api_stays_deleted() {
        let script = "delete globalThis.first; [second.id, typeof first].join()";
        assert_eq!(with_pair(script), "2,undefined");
    }

    #[test]
    fn a_lazy_api_that_failed_to_load_is_tried_again() {
        let script = "globalThis.broken = true; let message;
             try { first } catch (e) { message = e.message; }
             broken = false; [message, first.id, second.id, loads].join()";
        assert_eq!(with_pair(script), "broken,1,2,2");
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
