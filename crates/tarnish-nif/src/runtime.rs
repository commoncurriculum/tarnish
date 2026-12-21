//! In-process JS runtime NIFs backed by `tarnish-jsc`: boot an application's JS bundle,
//! introspect its ProseMirror schema into native Rust `DynamicHtml`, and dispatch custom JS
//! conversions in-process with zero OS pipes or JSON wire overhead.

#[cfg(not(feature = "jsc"))]
use rustler::Encoder;
use rustler::{Env, NifResult, Term};

rustler::atoms! {
    ok,
    error,
    undefined,
}

#[cfg(feature = "jsc")]
mod imp {
    use rustler::{Encoder, Env, NifResult, Resource, ResourceArc, Term};
    use tarnish_jsc::JscRuntime;

    use crate::term::{Reader, Writer};

    use super::{error, ok, undefined};

    pub struct RuntimeResource(pub JscRuntime);

    #[rustler::resource_impl]
    impl Resource for RuntimeResource {}

    pub fn available() -> bool {
        true
    }

    pub fn start<'a>(env: Env<'a>, bundle: &str) -> Term<'a> {
        match JscRuntime::new(bundle) {
            Ok(rt) => (ok(), ResourceArc::new(RuntimeResource(rt))).encode(env),
            Err(err) => (error(), err.to_string()).encode(env),
        }
    }

    pub fn report<'a>(env: Env<'a>, rt: ResourceArc<RuntimeResource>) -> Term<'a> {
        let rep = rt.0.report();
        let mut map = tarnish::json::Map::new();
        map.insert(
            "has_native_html".into(),
            tarnish::Value::Bool(rep.dynamic_html.is_some()),
        );
        map.insert(
            "full_native_to_dom".into(),
            tarnish::Value::Bool(rt.0.has_full_native_to_dom()),
        );
        map.insert(
            "unsupported_to_dom".into(),
            tarnish::Value::Array(
                rep.unsupported_to_dom
                    .iter()
                    .map(|s| tarnish::Value::String(s.as_str().into()))
                    .collect(),
            ),
        );
        map.insert(
            "unsupported_parse_dom".into(),
            tarnish::Value::Array(
                rep.unsupported_parse_dom
                    .iter()
                    .map(|s| tarnish::Value::String(s.as_str().into()))
                    .collect(),
            ),
        );
        let val = tarnish::Value::Object(map);
        let mut writer = Writer::new(env);
        writer.write(&val)
    }

    pub fn call<'a>(
        env: Env<'a>,
        rt: ResourceArc<RuntimeResource>,
        operation: &str,
        input: Term<'a>,
        options: Term<'a>,
        budget: usize,
    ) -> NifResult<Term<'a>> {
        let mut reader = Reader::new(budget);
        let input_val = match reader.read(input) {
            Ok(v) => v,
            Err(crate::term::Unread::Heavy) => return Ok(crate::dirty(env)),
            Err(crate::term::Unread::NotJson) => return Err(rustler::Error::BadArg),
        };
        let opts_val = if options == undefined().to_term(env) {
            None
        } else {
            match reader.read(options) {
                Ok(v) => Some(v),
                Err(crate::term::Unread::Heavy) => return Ok(crate::dirty(env)),
                Err(crate::term::Unread::NotJson) => return Err(rustler::Error::BadArg),
            }
        };

        match rt.0.call(operation, &input_val, opts_val.as_ref()) {
            Ok(val) => {
                let mut writer = Writer::new(env);
                let term = writer.write(&val);
                Ok((ok(), term).encode(env))
            }
            Err(err) => Ok((error(), err.to_string()).encode(env)),
        }
    }
}

#[rustler::nif]
fn runtime_available() -> bool {
    #[cfg(feature = "jsc")]
    {
        imp::available()
    }
    #[cfg(not(feature = "jsc"))]
    {
        false
    }
}

#[rustler::nif(schedule = "DirtyCpu")]
fn runtime_start<'a>(env: Env<'a>, bundle: &str) -> Term<'a> {
    #[cfg(feature = "jsc")]
    {
        imp::start(env, bundle)
    }
    #[cfg(not(feature = "jsc"))]
    {
        let _ = bundle;
        (error(), "tarnish-nif compiled without jsc feature").encode(env)
    }
}

#[cfg(feature = "jsc")]
#[rustler::nif]
fn runtime_report<'a>(env: Env<'a>, rt: rustler::ResourceArc<imp::RuntimeResource>) -> Term<'a> {
    imp::report(env, rt)
}

#[cfg(not(feature = "jsc"))]
#[rustler::nif]
fn runtime_report<'a>(env: Env<'a>, _rt: Term<'a>) -> Term<'a> {
    (error(), "tarnish-nif compiled without jsc feature").encode(env)
}

#[cfg(feature = "jsc")]
#[rustler::nif]
fn runtime_call_light<'a>(
    env: Env<'a>,
    rt: rustler::ResourceArc<imp::RuntimeResource>,
    operation: &str,
    input: Term<'a>,
    options: Term<'a>,
) -> NifResult<Term<'a>> {
    crate::light(env, || {
        imp::call(env, rt, operation, input, options, crate::LIGHT.weight)
    })
}

#[cfg(not(feature = "jsc"))]
#[rustler::nif]
fn runtime_call_light<'a>(
    env: Env<'a>,
    _rt: Term<'a>,
    _operation: &str,
    _input: Term<'a>,
    _options: Term<'a>,
) -> NifResult<Term<'a>> {
    Ok((error(), "tarnish-nif compiled without jsc feature").encode(env))
}

#[cfg(feature = "jsc")]
#[rustler::nif(schedule = "DirtyCpu")]
fn runtime_call_dirty<'a>(
    env: Env<'a>,
    rt: rustler::ResourceArc<imp::RuntimeResource>,
    operation: &str,
    input: Term<'a>,
    options: Term<'a>,
) -> NifResult<Term<'a>> {
    imp::call(env, rt, operation, input, options, usize::MAX)
}

#[cfg(not(feature = "jsc"))]
#[rustler::nif(schedule = "DirtyCpu")]
fn runtime_call_dirty<'a>(
    env: Env<'a>,
    _rt: Term<'a>,
    _operation: &str,
    _input: Term<'a>,
    _options: Term<'a>,
) -> NifResult<Term<'a>> {
    Ok((error(), "tarnish-nif compiled without jsc feature").encode(env))
}
