//! In-process JavaScriptCore runtime for tarnish.
//!
//! Loads an application's bundled JS at boot inside a `JSGlobalContextRef`, introspects its
//! live ProseMirror `Schema` to compile a native Rust [`DynamicHtml`] (DOM-less `HtmlWriter`
//! and `html5ever` parser) automatically, and dispatches custom JS conversions in-process with
//! zero OS pipes or JSON wire overhead.

mod sys;

use std::ffi::{CString, c_char, c_uint};
use std::ptr;
use std::sync::Mutex;

use tarnish::{Error, Result, Value, json};
use tarnish_html::DynamicHtml;

use sys::*;

const INTROSPECT_JS: &str = include_str!("introspect.js");

/// Summary of what boot-time JS introspection was able to compile to native Rust.
pub struct IntrospectionReport {
    pub dynamic_html: Option<DynamicHtml>,
    pub spec: Option<Value>,
    pub unsupported_to_dom: Vec<String>,
    pub unsupported_parse_dom: Vec<String>,
}

struct Inner {
    ctx: JSGlobalContextRef,
    dispatch_fn: Option<JSObjectRef>,
    s_length: JSStringRef,
    s_message: JSStringRef,
}

// Safety: `Inner` is only accessed while holding `JscRuntime`'s `Mutex`.
unsafe impl Send for Inner {}

impl Drop for Inner {
    fn drop(&mut self) {
        unsafe {
            if let Some(fn_obj) = self.dispatch_fn {
                JSValueUnprotect(self.ctx, fn_obj);
            }
            JSStringRelease(self.s_length);
            JSStringRelease(self.s_message);
            JSGlobalContextRelease(self.ctx);
        }
    }
}

/// A thread-safe, in-process JavaScriptCore context with optional boot-introspected native
/// Rust [`DynamicHtml`].
pub struct JscRuntime {
    inner: Mutex<Inner>,
    report: IntrospectionReport,
}

impl JscRuntime {
    /// Boot a new JSC context, install minimal native host globals (`crypto.getRandomValues`
    /// and `Buffer.from(..., "base64")`), evaluate `bundle_source`, and introspect
    /// `TarnishApp.schema` / `BridgeJsc.schema` if exposed.
    pub fn new(bundle_source: &str) -> Result<Self> {
        let mut inner = unsafe {
            let ctx = JSGlobalContextCreate(ptr::null_mut());
            install_host_globals(ctx);
            let s_length = make_js_string("length");
            let s_message = make_js_string("message");
            Inner {
                ctx,
                dispatch_fn: None,
                s_length,
                s_message,
            }
        };

        // Evaluate the boot-time introspector helper first.
        eval_script(&inner, INTROSPECT_JS)?;
        // Evaluate the application's bundle.
        eval_script(&inner, bundle_source)?;

        // Locate dispatch function (`TarnishApp.dispatch` or `BridgeJsc.dispatch`).
        let dispatch_fn = unsafe { find_dispatch_fn(inner.ctx) };
        if let Some(fn_obj) = dispatch_fn {
            unsafe { JSValueProtect(inner.ctx, fn_obj) };
            inner.dispatch_fn = Some(fn_obj);
        }

        // Introspect live ProseMirror schema if exposed (`TarnishApp.schema` or `BridgeJsc.schema`).
        let report = introspect_boot_schema(&inner)?;

        Ok(JscRuntime {
            inner: Mutex::new(inner),
            report,
        })
    }

    /// The native Rust [`DynamicHtml`] compiled from the JS bundle's live ProseMirror schema,
    /// if the bundle exposed a `schema`.
    pub fn dynamic_html(&self) -> Option<&DynamicHtml> {
        self.report.dynamic_html.as_ref()
    }

    /// Full introspection report (including which nodes/marks fell back to JS).
    pub fn report(&self) -> &IntrospectionReport {
        &self.report
    }

    /// True if every node and mark's `toDOM` was lowered to native Rust `HtmlWriter`.
    pub fn has_full_native_to_dom(&self) -> bool {
        self.report.dynamic_html.is_some() && self.report.unsupported_to_dom.is_empty()
    }

    /// Call the JS bundle's `dispatch(operation, input, options?)` in-process.
    pub fn call(&self, operation: &str, input: &Value, options: Option<&Value>) -> Result<Value> {
        // Fast path: if every node/mark `toDOM` compiled to native Rust `HtmlWriter`,
        // run `serializeHTML` directly in Rust without touching JSC or linkedom!
        if operation == "serializeHTML"
            && options.is_none()
            && self.has_full_native_to_dom()
            && let Some(html) = self.report.dynamic_html.as_ref()
        {
            let doc = tarnish::Node::from_json(html.schema(), input)?;
            return Ok(Value::String(html.to_html(&doc)?.into()));
        }

        let inner = self
            .inner
            .lock()
            .map_err(|_| Error::Other("JscRuntime lock poisoned".into()))?;
        let Some(dispatch_fn) = inner.dispatch_fn else {
            return Err(Error::Other(
                "JS bundle does not export TarnishApp.dispatch or BridgeJsc.dispatch".into(),
            ));
        };

        unsafe {
            let op_str = make_js_string(operation);
            let op_val = JSValueMakeString(inner.ctx, op_str);
            JSStringRelease(op_str);
            let input_val = value_to_js(inner.ctx, input);
            let opts_val = match options {
                Some(v) => value_to_js(inner.ctx, v),
                None => JSValueMakeUndefined(inner.ctx),
            };
            let args = [op_val, input_val, opts_val];
            let mut exc: JSValueRef = ptr::null();
            let ret = JSObjectCallAsFunction(
                inner.ctx,
                dispatch_fn,
                ptr::null_mut(),
                3,
                args.as_ptr(),
                &mut exc,
            );
            if !exc.is_null() {
                return Err(Error::Other(exception_message(&inner, exc).into()));
            }
            Ok(js_to_value(&inner, ret))
        }
    }
}

fn eval_script(inner: &Inner, source: &str) -> Result<JSValueRef> {
    unsafe {
        let script = make_js_string(source);
        let mut exc: JSValueRef = ptr::null();
        let ret = JSEvaluateScript(
            inner.ctx,
            script,
            ptr::null_mut(),
            ptr::null_mut(),
            1,
            &mut exc,
        );
        JSStringRelease(script);
        if !exc.is_null() {
            return Err(Error::Other(exception_message(inner, exc).into()));
        }
        Ok(ret)
    }
}

unsafe fn find_dispatch_fn(ctx: JSGlobalContextRef) -> Option<JSObjectRef> {
    unsafe {
        let global = JSContextGetGlobalObject(ctx);
        for ns in ["TarnishApp", "BridgeJsc"] {
            let s_ns = make_js_string(ns);
            let mut exc: JSValueRef = ptr::null();
            let ns_val = JSObjectGetProperty(ctx, global, s_ns, &mut exc);
            JSStringRelease(s_ns);
            if !exc.is_null() || JSValueGetType(ctx, ns_val) != JSType::Object {
                continue;
            }
            let ns_obj = JSValueToObject(ctx, ns_val, ptr::null_mut());
            let s_disp = make_js_string("dispatch");
            let disp_val = JSObjectGetProperty(ctx, ns_obj, s_disp, &mut exc);
            JSStringRelease(s_disp);
            if exc.is_null() && JSValueGetType(ctx, disp_val) == JSType::Object {
                return Some(JSValueToObject(ctx, disp_val, ptr::null_mut()));
            }
        }
        None
    }
}

fn introspect_boot_schema(inner: &Inner) -> Result<IntrospectionReport> {
    let probe_js = r#"
        (function() {
            var ns = globalThis.TarnishApp || globalThis.BridgeJsc;
            if (!ns || !ns.schema || typeof globalThis.__tarnishIntrospect !== "function") return null;
            return globalThis.__tarnishIntrospect(ns.schema);
        })()
    "#;
    let ret = eval_script(inner, probe_js)?;
    let val = unsafe { js_to_value(inner, ret) };
    let Some(obj) = val.as_object() else {
        return Ok(IntrospectionReport {
            dynamic_html: None,
            spec: None,
            unsupported_to_dom: Vec::new(),
            unsupported_parse_dom: Vec::new(),
        });
    };

    let spec = obj.get("spec").cloned();
    let unsupported_to_dom = obj
        .get("unsupportedToDom")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let unsupported_parse_dom = obj
        .get("unsupportedParseDom")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let dynamic_html = match &spec {
        Some(s) => Some(DynamicHtml::from_json(s)?),
        None => None,
    };

    Ok(IntrospectionReport {
        dynamic_html,
        spec,
        unsupported_to_dom,
        unsupported_parse_dom,
    })
}

unsafe fn make_js_string(s: &str) -> JSStringRef {
    let c = CString::new(s).unwrap_or_else(|_| {
        // Strip embedded NUL bytes if any appear in raw input.
        let cleaned: Vec<u8> = s.bytes().filter(|&b| b != 0).collect();
        CString::new(cleaned).expect("no interior NUL")
    });
    unsafe { JSStringCreateWithUTF8CString(c.as_ptr()) }
}

unsafe fn read_js_string(s: JSStringRef) -> String {
    unsafe {
        let max_sz = JSStringGetMaximumUTF8CStringSize(s);
        let mut buf = vec![0u8; max_sz];
        let written = JSStringGetUTF8CString(s, buf.as_mut_ptr() as *mut c_char, max_sz);
        let len = written.saturating_sub(1);
        buf.truncate(len);
        String::from_utf8_lossy(&buf).into_owned()
    }
}

unsafe fn exception_message(inner: &Inner, exc: JSValueRef) -> String {
    unsafe {
        if JSValueGetType(inner.ctx, exc) == JSType::Object {
            let obj = JSValueToObject(inner.ctx, exc, ptr::null_mut());
            let msg = JSObjectGetProperty(inner.ctx, obj, inner.s_message, ptr::null_mut());
            if JSValueGetType(inner.ctx, msg) == JSType::String {
                let s = JSValueToStringCopy(inner.ctx, msg, ptr::null_mut());
                let out = read_js_string(s);
                JSStringRelease(s);
                return out;
            }
        }
        let s = JSValueToStringCopy(inner.ctx, exc, ptr::null_mut());
        let out = read_js_string(s);
        JSStringRelease(s);
        out
    }
}

unsafe fn value_to_js(ctx: JSContextRef, val: &Value) -> JSValueRef {
    unsafe {
        match val {
            Value::Null => JSValueMakeNull(ctx),
            Value::Bool(b) => JSValueMakeBoolean(ctx, *b),
            Value::Number(n) => JSValueMakeNumber(ctx, n.as_f64()),
            Value::String(s) => {
                let js = make_js_string(s.as_str());
                let v = JSValueMakeString(ctx, js);
                JSStringRelease(js);
                v
            }
            Value::Array(arr) => {
                if arr.is_empty() {
                    return JSObjectMakeArray(ctx, 0, ptr::null(), ptr::null_mut());
                }
                let elems: Vec<JSValueRef> = arr.iter().map(|v| value_to_js(ctx, v)).collect();
                JSObjectMakeArray(ctx, elems.len(), elems.as_ptr(), ptr::null_mut())
            }
            Value::Object(map) => {
                let obj = JSObjectMake(ctx, ptr::null_mut(), ptr::null_mut());
                for (k, v) in map {
                    let ks = make_js_string(k.as_str());
                    let jv = value_to_js(ctx, v);
                    JSObjectSetProperty(ctx, obj, ks, jv, 0, ptr::null_mut());
                    JSStringRelease(ks);
                }
                obj
            }
        }
    }
}

unsafe fn js_to_value(inner: &Inner, val: JSValueRef) -> Value {
    unsafe {
        let ctx = inner.ctx;
        match JSValueGetType(ctx, val) {
            JSType::Undefined | JSType::Null | JSType::Symbol => Value::Null,
            JSType::Boolean => Value::Bool(JSValueToBoolean(ctx, val)),
            JSType::Number => {
                let d = JSValueToNumber(ctx, val, ptr::null_mut());
                let i = d as i64;
                if (i as f64) == d
                    && (-9_007_199_254_740_991.0..=9_007_199_254_740_991.0).contains(&d)
                {
                    Value::Number(i.into())
                } else {
                    Value::Number(d.into())
                }
            }
            JSType::String => {
                let s = JSValueToStringCopy(ctx, val, ptr::null_mut());
                let out = read_js_string(s);
                JSStringRelease(s);
                Value::String(out.into())
            }
            JSType::Object => {
                let obj = JSValueToObject(ctx, val, ptr::null_mut());
                if JSValueIsArray(ctx, val) {
                    let lv = JSObjectGetProperty(ctx, obj, inner.s_length, ptr::null_mut());
                    let len = JSValueToNumber(ctx, lv, ptr::null_mut()) as usize;
                    let mut out = Vec::with_capacity(len);
                    for i in 0..len {
                        let el = JSObjectGetPropertyAtIndex(ctx, obj, i as c_uint, ptr::null_mut());
                        out.push(js_to_value(inner, el));
                    }
                    return Value::Array(out);
                }
                let names = JSObjectCopyPropertyNames(ctx, obj);
                let count = JSPropertyNameArrayGetCount(names);
                let mut map = json::Map::new();
                for i in 0..count {
                    let name = JSPropertyNameArrayGetNameAtIndex(names, i);
                    let pv = JSObjectGetProperty(ctx, obj, name, ptr::null_mut());
                    if JSValueGetType(ctx, pv) == JSType::Undefined {
                        continue;
                    }
                    let key = read_js_string(name);
                    map.insert(key.into(), js_to_value(inner, pv));
                }
                JSPropertyNameArrayRelease(names);
                Value::Object(map)
            }
        }
    }
}

unsafe fn install_host_globals(ctx: JSContextRef) {
    unsafe {
        let global = JSContextGetGlobalObject(ctx);

        let crypto_obj = JSObjectMake(ctx, ptr::null_mut(), ptr::null_mut());
        let s_grv = make_js_string("getRandomValues");
        let grv_fn = JSObjectMakeFunctionWithCallback(ctx, s_grv, js_crypto_get_random_values);
        JSObjectSetProperty(ctx, crypto_obj, s_grv, grv_fn, 0, ptr::null_mut());
        let s_crypto = make_js_string("crypto");
        JSObjectSetProperty(ctx, global, s_crypto, crypto_obj, 0, ptr::null_mut());
        JSStringRelease(s_grv);
        JSStringRelease(s_crypto);

        let buffer_obj = JSObjectMake(ctx, ptr::null_mut(), ptr::null_mut());
        let s_from = make_js_string("from");
        let from_fn = JSObjectMakeFunctionWithCallback(ctx, s_from, js_buffer_from);
        JSObjectSetProperty(ctx, buffer_obj, s_from, from_fn, 0, ptr::null_mut());
        let s_buffer = make_js_string("Buffer");
        JSObjectSetProperty(ctx, global, s_buffer, buffer_obj, 0, ptr::null_mut());
        JSStringRelease(s_from);
        JSStringRelease(s_buffer);
    }
}

unsafe extern "C" fn js_crypto_get_random_values(
    ctx: JSContextRef,
    _function: JSObjectRef,
    _this_object: JSObjectRef,
    argument_count: usize,
    arguments: *const JSValueRef,
    exception: *mut JSValueRef,
) -> JSValueRef {
    unsafe {
        if argument_count < 1 {
            return JSValueMakeUndefined(ctx);
        }
        let arg0 = *arguments;
        let arr = JSValueToObject(ctx, arg0, exception);
        if arr.is_null() {
            return JSValueMakeUndefined(ctx);
        }
        let ptr = JSObjectGetTypedArrayBytesPtr(ctx, arr, exception) as *mut u8;
        let len = JSObjectGetTypedArrayByteLength(ctx, arr, exception);
        if !ptr.is_null() && len > 0 {
            let slice = std::slice::from_raw_parts_mut(ptr, len);
            if let Ok(mut file) = std::fs::File::open("/dev/urandom") {
                use std::io::Read;
                let _ = file.read_exact(slice);
            }
        }
        arg0
    }
}

unsafe extern "C" fn js_buffer_from(
    ctx: JSContextRef,
    _function: JSObjectRef,
    _this_object: JSObjectRef,
    argument_count: usize,
    arguments: *const JSValueRef,
    exception: *mut JSValueRef,
) -> JSValueRef {
    unsafe {
        if argument_count < 1 {
            return JSObjectMakeTypedArray(ctx, JSTypedArrayType::Uint8Array, 0, exception);
        }
        let s = JSValueToStringCopy(ctx, *arguments, exception);
        if s.is_null() {
            return JSObjectMakeTypedArray(ctx, JSTypedArrayType::Uint8Array, 0, exception);
        }
        let input = read_js_string(s);
        JSStringRelease(s);

        let is_b64 = if argument_count >= 2 {
            let enc = *arguments.add(1);
            if JSValueGetType(ctx, enc) == JSType::String {
                let es = JSValueToStringCopy(ctx, enc, ptr::null_mut());
                let name = read_js_string(es);
                JSStringRelease(es);
                name == "base64"
            } else {
                false
            }
        } else {
            false
        };

        let bytes = if is_b64 {
            decode_base64(&input)
        } else {
            input.into_bytes()
        };

        let out = JSObjectMakeTypedArray(ctx, JSTypedArrayType::Uint8Array, bytes.len(), exception);
        let dst = JSObjectGetTypedArrayBytesPtr(ctx, out, exception) as *mut u8;
        if !dst.is_null() && !bytes.is_empty() {
            ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
        }
        out
    }
}

fn decode_base64(input: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity((input.len() * 3) / 4);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for b in input.bytes() {
        if b == b'=' {
            break;
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => continue,
        };
        acc = (acc << 6) | (v as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xFF) as u8);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boots_js_bundle_introspects_schema_and_serializes_in_native_rust() {
        let bundle = r#"
            const schema = {
                topNodeType: { name: "doc" },
                nodes: {
                    doc: { spec: { content: "block+" } },
                    paragraph: {
                        spec: {
                            group: "block",
                            content: "inline*",
                            toDOM() { return ["p", 0]; },
                            parseDOM: [{ tag: "p" }]
                        }
                    },
                    heading: {
                        spec: {
                            group: "block",
                            content: "inline*",
                            attrs: { level: { default: 1 } },
                            toDOM(node) { return ["h" + node.attrs.level, 0]; },
                            parseDOM: [{ tag: "h1", attrs: { level: 1 } }, { tag: "h2", attrs: { level: 2 } }]
                        }
                    },
                    text: { spec: { group: "inline" } }
                },
                marks: {
                    strong: {
                        spec: {
                            toDOM() { return ["strong", 0]; },
                            parseDOM: [{ tag: "strong" }]
                        }
                    }
                }
            };
            globalThis.TarnishApp = {
                schema,
                dispatch(op, input) {
                    if (op === "echo") return { echoed: input };
                    throw new Error("should not hit JS for serializeHTML: " + op);
                }
            };
        "#;

        let rt = JscRuntime::new(bundle).expect("boot JSC runtime");
        assert!(
            rt.has_full_native_to_dom(),
            "expected full native toDOM: {:?}",
            rt.report().unsupported_to_dom
        );

        // serializeHTML runs 100% in native Rust HtmlWriter (notice JS dispatch throws if called!)
        let doc = json::json!({
            "type": "doc",
            "content": [
                { "type": "heading", "attrs": { "level": 2 }, "content": [{ "type": "text", "text": "Hello" }] },
                { "type": "paragraph", "content": [{ "type": "text", "text": "World", "marks": [{ "type": "strong" }] }] }
            ]
        });
        let html = rt
            .call("serializeHTML", &doc, None)
            .expect("native serializeHTML");
        assert_eq!(
            html.as_str(),
            Some("<h2>Hello</h2><p><strong>World</strong></p>")
        );

        // Custom op still runs in-process in JSC!
        let echoed = rt
            .call("echo", &json::json!({"k": 42}), None)
            .expect("custom op");
        assert_eq!(echoed, json::json!({"echoed": {"k": 42}}));
    }
}
