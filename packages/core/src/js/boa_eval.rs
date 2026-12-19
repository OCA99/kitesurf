// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Evaluates page `Runtime.evaluate` expressions with Boa instead of V8 code generation.

// boa's async is driven on V8's microtask queue via wasm-bindgen-futures
// (JsFuture == promise.then waker); see WasmJobQueue, boa's JobExecutor, below.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::future::{poll_fn, Future};
use std::panic;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Poll, Waker};

use boa_engine::{
    builtins::promise::PromiseState,
    context::ContextBuilder,
    job::{GenericJob, Job, JobExecutor, NativeAsyncJob, PromiseJob},
    js_string,
    module::{ModuleLoader, ModuleRequest, Referrer, SyntheticModuleInitializer},
    object::{builtins::JsPromise, FunctionObjectBuilder, JsObject},
    optimizer::OptimizerOptions,
    property::Attribute,
    realm::Realm,
    Context, JsArgs, JsNativeError, JsResult, JsString, JsValue as BoaValue, Module,
    NativeFunction,
};
use futures_util::stream::FuturesUnordered;
use futures_util::StreamExt;
use js_sys::{Date, Promise, Reflect};
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;

use crate::js::boa_bridge::{context_ptr, with_context};
use crate::js::boa_rejections::RejectionTracker;
use crate::js::dom_fastpath::arm_v8_ran;
use crate::js::internals::get;

#[cfg(not(hotpath_wasm))]
pub(crate) fn eval_sync_source(src: &str) -> String {
    let mut ctx = Context::default();
    match ctx.eval_bytes(src.as_bytes(), None) {
        Ok(v) => v.display().to_string(),
        Err(e) => format!("boa error: {}", e),
    }
}

// The hotpath build splits the benchmark eval into context, parse, compile and evaluate probes.
#[cfg(hotpath_wasm)]
#[hotpath::measure]
pub(crate) fn eval_sync_source(src: &str) -> String {
    let mut ctx = eval_sync_context();
    let result = eval_sync_parse(src, &mut ctx).and_then(|script| {
        eval_sync_compile(&script, &mut ctx)?;
        eval_sync_evaluate(&script, &mut ctx)
    });
    match result {
        Ok(v) => v.display().to_string(),
        Err(e) => format!("boa error: {}", e),
    }
}

#[cfg(hotpath_wasm)]
#[hotpath::measure]
fn eval_sync_context() -> Context {
    Context::default()
}

#[cfg(hotpath_wasm)]
#[hotpath::measure]
fn eval_sync_parse(src: &str, ctx: &mut Context) -> JsResult<boa_engine::Script> {
    boa_engine::Script::parse(boa_engine::Source::from_bytes(src.as_bytes()), None, ctx)
}

#[cfg(hotpath_wasm)]
#[hotpath::measure]
fn eval_sync_compile(script: &boa_engine::Script, ctx: &mut Context) -> JsResult<()> {
    script.codeblock(ctx).map(|_| ())
}

#[cfg(hotpath_wasm)]
#[hotpath::measure]
fn eval_sync_evaluate(script: &boa_engine::Script, ctx: &mut Context) -> JsResult<BoaValue> {
    script.evaluate(ctx)
}

// Erase a future behind dynamic dispatch so its poll stays out of the awaiting state machine.
#[inline(never)]
fn boxed_future<'a, F: Future + 'a>(future: F) -> Pin<Box<dyn Future<Output = F::Output> + 'a>> {
    Box::pin(future)
}

// `boxed_future` takes its future by value, so the caller builds that state machine on its own
// stack before the box is allocated. Building and boxing inside these two helpers keeps the
// pump and drive state machines out of the CDP eval frames' shadow stack.
#[inline(never)]
fn boxed_eval_pump(ptr: *mut Context) -> Pin<Box<dyn Future<Output = ()>>> {
    boxed_future(pump(ptr, || true))
}

#[inline(never)]
fn boxed_cdp_drive(
    value: BoaValue,
    await_promise: bool,
    return_by_value: bool,
    ptr: *mut Context,
) -> Pin<Box<dyn Future<Output = Result<JsValue, JsValue>>>> {
    boxed_future(drive_cdp(value, await_promise, return_by_value, ptr))
}

// A module's requested type is part of its identity: a JSON request must never reuse a
// JavaScript load of the same URL.
type ModuleKey = (String, Option<String>);
type ModuleCache = Rc<RefCell<HashMap<ModuleKey, Module>>>;

#[derive(Default)]
struct KsModuleLoader {
    cache: ModuleCache,
}

#[inline(never)]
fn page_base_url() -> Option<String> {
    let global = js_sys::global();
    let loc = Reflect::get(&global, &JsValue::from_str("location")).ok()?;
    Reflect::get(&loc, &JsValue::from_str("href"))
        .ok()?
        .as_string()
}

#[cfg(target_arch = "wasm32")]
#[inline(never)]
fn resolve_with_import_map(specifier: &str, base: &str) -> Result<Option<String>, String> {
    let global = js_sys::global();
    let Ok(hook) = Reflect::get(&global, &JsValue::from_str("__ks_resolve_import_map")) else {
        return Ok(None);
    };
    let Ok(hook) = hook.dyn_into::<js_sys::Function>() else {
        return Ok(None);
    };
    let resolved = hook
        .call2(
            &global,
            &JsValue::from_str(specifier),
            &JsValue::from_str(base),
        )
        .map_err(|e| format!("import map refused {specifier}: {e:?}"))?;
    resolved
        .as_string()
        .map(Some)
        .ok_or_else(|| format!("import map resolved {specifier} to a non-string value"))
}

#[cfg(not(target_arch = "wasm32"))]
#[inline(never)]
fn resolve_with_import_map(_specifier: &str, _base: &str) -> Result<Option<String>, String> {
    Ok(None)
}

#[inline(never)]
fn module_base_url(referrer: &Referrer) -> String {
    referrer
        .path()
        .and_then(|p| p.to_str())
        .map(String::from)
        .or_else(page_base_url)
        .unwrap_or_else(|| "https://kitesurf.local/".to_string())
}

#[inline(never)]
fn join_specifier_url(base: &str, specifier: &str) -> Option<String> {
    let parse: fn(&str) -> Result<url::Url, url::ParseError> =
        std::hint::black_box(url::Url::parse);
    let join: fn(&url::Url, &str) -> Result<url::Url, url::ParseError> =
        std::hint::black_box(url::Url::join);
    let parsed = Box::new(parse(base).ok()?);
    join_specifier_url_parsed(&parsed, specifier, join)
}

/// Joins `specifier` onto the parsed base URL, keeping the join result slot out
/// of `join_specifier_url`'s frame.
#[inline(never)]
fn join_specifier_url_parsed(
    base: &url::Url,
    specifier: &str,
    join: fn(&url::Url, &str) -> Result<url::Url, url::ParseError>,
) -> Option<String> {
    join(base, specifier).ok().map(|u| u.to_string())
}

#[inline(never)]
fn resolve_specifier(specifier: &str, referrer: &Referrer) -> Result<String, String> {
    let base = module_base_url(referrer);
    if let Some(mapped) = resolve_with_import_map(specifier, &base)? {
        return Ok(mapped);
    }
    if specifier.starts_with("http://") || specifier.starts_with("https://") {
        return Ok(specifier.to_string());
    }
    Ok(join_specifier_url(&base, specifier).unwrap_or_else(|| specifier.to_string()))
}

// The referrer's URL lets the gate give an import its referrer's nonce (HTML's descendant
// script fetch options); an entry import's referrer is the page. The requested module type
// makes the gate check the response MIME before any body is used.
#[inline(never)]
fn gated_module_promise(
    url: &str,
    referrer: Option<&str>,
    module_type: Option<&str>,
) -> Option<Result<Promise, String>> {
    let hook: js_sys::Function = get("fetchModuleSource")?.dyn_into().ok()?;
    let referrer = referrer.map_or(JsValue::UNDEFINED, JsValue::from_str);
    let module_type = module_type.map_or(JsValue::UNDEFINED, JsValue::from_str);
    let promise = hook
        .call3(
            &JsValue::UNDEFINED,
            &JsValue::from_str(url),
            &referrer,
            &module_type,
        )
        .map_err(|_| format!("fetchModuleSource({url}) threw"));
    Some(promise.map(Promise::from))
}

type GatedModuleFuture<'a> =
    Pin<Box<dyn Future<Output = Option<Result<LoadedModule, String>>> + 'a>>;

#[inline(never)]
fn gated_module_source<'a>(
    url: &'a str,
    referrer: Option<&'a str>,
    module_type: Option<&'a str>,
) -> GatedModuleFuture<'a> {
    Box::pin(async move {
        let promise = match gated_module_promise(url, referrer, module_type)? {
            Ok(p) => p,
            Err(e) => return Some(Err(e)),
        };
        let value = match wasm_bindgen_futures::JsFuture::from(promise).await {
            Ok(v) => v,
            Err(e) => return Some(Err(module_refused_error(url, &e))),
        };
        Some(module_body(&value).ok_or_else(|| bad_module_body_error(url)))
    })
}

#[inline(never)]
fn module_refused_error(url: &str, error: &JsValue) -> String {
    format!("module refused for {url}: {error:?}")
}

#[inline(never)]
fn bad_module_body_error(url: &str) -> String {
    format!("module body for {url} is neither source nor a namespace")
}

#[inline(never)]
fn start_global_fetch(url: &str) -> Result<Promise, String> {
    let global = js_sys::global();
    let fetch_fn: js_sys::Function = Reflect::get(&global, &JsValue::from_str("fetch"))
        .map_err(|_| "no global fetch".to_string())?
        .dyn_into()
        .map_err(|_| "fetch is not a function".to_string())?;
    fetch_fn
        .call1(&global, &JsValue::from_str(url))
        .map(Promise::from)
        .map_err(|_| format!("fetch({url}) threw"))
}

#[inline(never)]
fn fetch_rejected_error(url: &str, error: &JsValue) -> String {
    format!("fetch({url}) rejected: {error:?}")
}

#[inline(never)]
fn check_fetch_status(resp: &JsValue, url: &str) -> Result<(), String> {
    let status = Reflect::get(resp, &JsValue::from_str("status"))
        .ok()
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0) as u32;
    if status != 0 && !(200..300).contains(&status) {
        return Err(format!("fetch({url}) HTTP {status}"));
    }
    Ok(())
}

#[inline(never)]
fn start_response_text(resp: &JsValue) -> Result<Promise, String> {
    let text_fn: js_sys::Function = Reflect::get(resp, &JsValue::from_str("text"))
        .map_err(|_| "response has no text()".to_string())?
        .dyn_into()
        .map_err(|_| "text is not a function".to_string())?;
    text_fn
        .call0(resp)
        .map(Promise::from)
        .map_err(|_| "text() threw".to_string())
}

#[inline(never)]
fn fetch_response_text(
    resp: JsValue,
) -> Pin<Box<dyn Future<Output = Result<LoadedModule, String>>>> {
    Box::pin(async move {
        let promise = start_response_text(&resp)?;
        let text = match wasm_bindgen_futures::JsFuture::from(promise).await {
            Ok(v) => v,
            Err(_) => return Err("text() rejected".to_string()),
        };
        text_to_module(&text)
    })
}

#[inline(never)]
fn fetch_module_source(
    url: String,
    referrer: Option<String>,
    module_type: Option<String>,
) -> Pin<Box<dyn Future<Output = Result<LoadedModule, String>>>> {
    Box::pin(async move {
        if let Some(gated) =
            gated_module_source(&url, referrer.as_deref(), module_type.as_deref()).await
        {
            return gated;
        }
        let promise = start_global_fetch(&url)?;
        let resp = match wasm_bindgen_futures::JsFuture::from(promise).await {
            Ok(v) => v,
            Err(e) => return Err(fetch_rejected_error(&url, &e)),
        };
        check_fetch_status(&resp, &url)?;
        fetch_response_text(resp).await
    })
}

#[inline(never)]
fn text_to_module(text: &JsValue) -> Result<LoadedModule, String> {
    text.as_string()
        .map(LoadedModule::Source)
        .ok_or_else(|| "module body not a string".to_string())
}

#[inline(never)]
fn native_import_promise(url: &str, module_type: Option<&str>) -> Option<Promise> {
    let f: js_sys::Function = get("nativeImport")?.dyn_into().ok()?;
    let module_type = module_type.map_or(JsValue::UNDEFINED, JsValue::from_str);
    let promise = f
        .call2(&JsValue::UNDEFINED, &JsValue::from_str(url), &module_type)
        .ok()?;
    Some(Promise::from(promise))
}

#[inline(never)]
fn native_import_namespace(
    url: String,
    module_type: Option<String>,
) -> Pin<Box<dyn Future<Output = Option<wasm_bindgen::JsValue>>>> {
    Box::pin(async move {
        let promise = native_import_promise(&url, module_type.as_deref())?;
        let ns = wasm_bindgen_futures::JsFuture::from(promise).await.ok()?;
        if ns.is_undefined() || ns.is_null() {
            return None;
        }
        Some(ns)
    })
}

#[inline(never)]
fn collect_namespace_pairs(
    ns: &wasm_bindgen::JsValue,
) -> (Vec<JsString>, Vec<(JsString, BoaValue)>) {
    let mut names: Vec<JsString> = Vec::new();
    let mut pairs: Vec<(JsString, BoaValue)> = Vec::new();
    let obj: &js_sys::Object = ns.unchecked_ref();
    let ns_handle = crate::js::boa_bridge::pin_v8_value(ns.clone());
    let keys = js_sys::Object::get_own_property_names(obj);
    for k in keys.iter() {
        if let Some(name) = k.as_string() {
            let js_name = JsString::from(name.as_str());
            let raw_value_handle =
                crate::js::boa_bridge::pin_v8_value(wasm_bindgen::JsValue::UNDEFINED);
            let boa_val = boa_engine::module::make_live_binding(
                ns_handle as f64,
                js_name.clone(),
                raw_value_handle,
            );
            names.push(js_name.clone());
            pairs.push((js_name, boa_val));
        }
    }
    (names, pairs)
}

type SyntheticModuleFn = fn(
    &[JsString],
    SyntheticModuleInitializer,
    Option<std::path::PathBuf>,
    Option<Realm>,
    &mut Context,
) -> Module;

#[inline(never)]
fn finish_synthetic_module(
    url: &str,
    names: &[JsString],
    init: SyntheticModuleInitializer,
    ctx: &mut Context,
) -> Module {
    let synthetic: SyntheticModuleFn = std::hint::black_box(Module::synthetic);
    synthetic(names, init, Some(std::path::PathBuf::from(url)), None, ctx)
}

#[inline(never)]
fn v8_namespace_to_synthetic(url: &str, ns: &wasm_bindgen::JsValue, ctx: &mut Context) -> Module {
    let (names, pairs) = collect_namespace_pairs(ns);
    // SAFETY: captures are (JsString, boa JsValue) pairs, both Trace; the
    // closure captures nothing else, so GC tracing of the captures is sound.
    let init = unsafe {
        SyntheticModuleInitializer::from_closure_with_captures(
            move |m, pairs, _ctx| {
                for (name, val) in pairs.iter() {
                    m.set_export(name, val.clone())?;
                }
                Ok(())
            },
            pairs,
        )
    };
    finish_synthetic_module(url, &names, init, ctx)
}

// What a module load produced: text for boa to parse, or a namespace the page realm already
// built. A JSON module takes the namespace path, so its data is never parsed here.
enum LoadedModule {
    Native(wasm_bindgen::JsValue),
    Source(String),
}

// A module body the page's hook answered: source text for a JavaScript module, or the namespace
// of a JSON module the page realm parsed.
fn module_body(value: &JsValue) -> Option<LoadedModule> {
    if let Some(source) = value.as_string() {
        return Some(LoadedModule::Source(source));
    }
    if value.is_object() {
        return Some(LoadedModule::Native(value.clone()));
    }
    None
}

struct ModuleRequestInfo {
    url: String,
    module_type: Option<String>,
    referrer_url: Option<String>,
}

#[inline(never)]
fn type_error(message: String) -> boa_engine::JsError {
    JsNativeError::typ().with_message(message).into()
}

#[inline(never)]
fn module_request_info(
    referrer: &Referrer,
    request: &ModuleRequest,
) -> JsResult<ModuleRequestInfo> {
    let url = resolve_specifier(&request.specifier().to_std_string_escaped(), referrer)
        .map_err(type_error)?;
    let module_type = request
        .get_attribute("type")
        .map(|t| t.to_std_string_escaped());
    let referrer_url = referrer.path().and_then(|p| p.to_str()).map(String::from);
    Ok(ModuleRequestInfo {
        url,
        module_type,
        referrer_url,
    })
}

#[inline(never)]
fn module_cache_key(info: &ModuleRequestInfo) -> ModuleKey {
    (info.url.clone(), info.module_type.clone())
}

#[inline(never)]
fn cached_module(cache: &ModuleCache, key: &ModuleKey) -> Option<Module> {
    cache.borrow().get(key).cloned()
}

#[inline(never)]
fn store_module(cache: &ModuleCache, key: ModuleKey, module: &Module) {
    cache.borrow_mut().insert(key, module.clone());
}

// Use the loaded Worker's module instance when one is available. The page only answers
// a JSON request from a record it baked as JSON, so a typed request cannot reach
// JavaScript here.
#[inline(never)]
fn load_module_body(
    url: String,
    referrer_url: Option<String>,
    module_type: Option<String>,
) -> Pin<Box<dyn Future<Output = Result<LoadedModule, String>>>> {
    Box::pin(async move {
        match native_import_namespace(url.clone(), module_type.clone()).await {
            Some(ns) => Ok(LoadedModule::Native(ns)),
            None => fetch_module_source(url, referrer_url, module_type).await,
        }
    })
}

#[inline(never)]
fn parse_source_module(url: &str, src: &str, ctx: &mut Context) -> JsResult<Module> {
    // An untyped import of a JSON-MIME body arrives wrapped as
    // `export default <literal>`; a JSON-typed one arrives as a namespace above.
    Module::parse_bytes(src.as_bytes(), Some(std::path::Path::new(url)), None, ctx)
}

#[inline(never)]
fn build_native_module(url: &str, ns: &wasm_bindgen::JsValue, ctx: &mut Context) -> Module {
    v8_namespace_to_synthetic(url, ns, ctx)
}

#[inline(never)]
fn build_loaded_module(
    url: &str,
    loaded: Result<LoadedModule, String>,
    context: &RefCell<&mut Context>,
) -> JsResult<Module> {
    let ctx = &mut *context.borrow_mut();
    match loaded {
        Ok(LoadedModule::Native(ns)) => Ok(build_native_module(url, &ns, ctx)),
        Ok(LoadedModule::Source(src)) => parse_source_module(url, &src, ctx),
        Err(msg) => Err(type_error(msg)),
    }
}

impl ModuleLoader for KsModuleLoader {
    async fn load_imported_module(
        self: Rc<Self>,
        referrer: Referrer,
        request: ModuleRequest,
        context: &RefCell<&mut Context>,
    ) -> JsResult<Module> {
        let info = module_request_info(&referrer, &request)?;
        let key = module_cache_key(&info);
        if let Some(module) = cached_module(&self.cache, &key) {
            return Ok(module);
        }
        let loaded = load_module_body(info.url.clone(), info.referrer_url, info.module_type).await;
        // Dedupe concurrent in-flight loads of the same URL: a sibling load may
        // have parsed and registered this module while we fetched.
        if let Some(existing) = cached_module(&self.cache, &key) {
            return Ok(existing);
        }
        let module = build_loaded_module(&info.url, loaded, context)?;
        store_module(&self.cache, key, &module);
        Ok(module)
    }

    // boa leaves import.meta empty, so `new URL("./x", import.meta.url)` threw in
    // workerd. The path is the module's absolute URL (load_imported_module sets it).
    fn init_import_meta(
        self: Rc<Self>,
        import_meta: &JsObject,
        module: &Module,
        context: &mut Context,
    ) {
        let Some(url) = module.path().and_then(|p| p.to_str()) else {
            return;
        };
        let _ = import_meta.set(js_string!("url"), JsString::from(url), false, context);
        let resolve = NativeFunction::from_copy_closure_with_captures(
            |_this, args, url: &JsString, ctx| {
                let spec = args.get_or_undefined(0).to_string(ctx)?;
                resolve_import_meta(&spec.to_std_string_escaped(), &url.to_std_string_escaped())
                    .map(|resolved| JsString::from(resolved).into())
                    .map_err(|message| JsNativeError::typ().with_message(message).into())
            },
            JsString::from(url),
        );
        let resolve = FunctionObjectBuilder::new(context.realm(), resolve)
            .name(js_string!("resolve"))
            .length(1)
            .build();
        let _ = import_meta.set(js_string!("resolve"), resolve, false, context);
    }
}

fn resolve_import_meta(specifier: &str, referrer: &str) -> Result<String, String> {
    let global = js_sys::global();
    let resolver = Reflect::get(&global, &JsValue::from_str("__ks_resolve_import_map"))
        .ok()
        .and_then(|f| f.dyn_into::<js_sys::Function>().ok())
        .ok_or_else(|| "import.meta.resolve is unavailable".to_string())?;
    match resolver.call2(
        &global,
        &JsValue::from_str(specifier),
        &JsValue::from_str(referrer),
    ) {
        Ok(resolved) => resolved
            .as_string()
            .ok_or_else(|| "import.meta.resolve returned a non-string".to_string()),
        Err(err) => Err(Reflect::get(&err, &JsValue::from_str("message"))
            .ok()
            .and_then(|m| m.as_string())
            .unwrap_or_else(|| format!("Failed to resolve module specifier \"{specifier}\""))),
    }
}

// Promise and generic jobs run synchronously under the drivers' context lock;
// async jobs (V8 promise awaits, module loads) are futures polled on V8's loop.
enum ReadyJob {
    Promise(PromiseJob),
    Generic(GenericJob),
}

impl ReadyJob {
    fn call(self, context: &mut Context) -> JsResult<BoaValue> {
        match self {
            Self::Promise(job) => job.call(context),
            Self::Generic(job) => job.call(context),
        }
    }
}

type AsyncJobFuture = Pin<Box<dyn Future<Output = JsResult<BoaValue>>>>;

#[derive(Default)]
struct WasmJobQueue {
    promise_jobs: RefCell<VecDeque<ReadyJob>>,
    // Not started yet: a NativeAsyncJob borrows a RefCell<&mut Context> for its
    // whole life, which only the driver that owns the context can hand it.
    async_jobs: RefCell<VecDeque<NativeAsyncJob>>,
    futures: RefCell<FuturesUnordered<AsyncJobFuture>>,
    // Set while `poll_futures` polls: an async job's continuation runs page JS,
    // which can re-enter here (ks_eval_page) and must not see an idle queue.
    polling: Cell<bool>,
    // The persistent context's cell (leaked with the context, which the isolate
    // reclaims per navigate). Fresh contexts drive their own jobs instead.
    ctx_cell: Cell<Option<&'static RefCell<&'static mut Context>>>,
}

impl WasmJobQueue {
    // Start queued async jobs against the persistent context, so pollers of
    // `futures` see them. Fresh-context drivers use drive_local instead.
    #[inline(never)]
    fn start_async_jobs(&self) {
        let Some(cell) = self.ctx_cell.get() else {
            return;
        };
        loop {
            let job = self.async_jobs.borrow_mut().pop_front();
            let Some(job) = job else {
                break;
            };
            let fut: AsyncJobFuture = Box::pin(job.call(cell));
            self.futures.borrow_mut().push(fut);
        }
    }

    fn is_idle(&self) -> bool {
        !self.polling.get()
            && self.promise_jobs.borrow().is_empty()
            && self.async_jobs.borrow().is_empty()
            && self.futures.borrow().is_empty()
    }

    // Poll with the set moved out of its RefCell: a job polled here can run JS
    // that re-enters the queue, which a borrow held across the poll would panic on.
    #[inline(never)]
    fn poll_futures(&self, cx: &mut std::task::Context<'_>) -> Poll<Option<JsResult<BoaValue>>> {
        let mut restore = RestoreFutures {
            queue: self,
            set: std::mem::take(&mut *self.futures.borrow_mut()),
        };
        self.polling.set(true);
        restore.set.poll_next_unpin(cx)
    }
}

// Puts the polled set back and clears `polling` even if a job panics and unwinds:
// the futures still pending survive, and is_idle can turn true again.
struct RestoreFutures<'a> {
    queue: &'a WasmJobQueue,
    set: FuturesUnordered<AsyncJobFuture>,
}

impl Drop for RestoreFutures<'_> {
    fn drop(&mut self) {
        self.queue.polling.set(false);
        let set = std::mem::take(&mut self.set);
        let mut current = self.queue.futures.borrow_mut();
        let pushed_meanwhile = std::mem::replace(&mut *current, set);
        for fut in pushed_meanwhile {
            current.push(fut);
        }
    }
}

impl JobExecutor for WasmJobQueue {
    fn enqueue_job(self: Rc<Self>, job: Job, _context: &mut Context) {
        match job {
            Job::PromiseJob(job) => self
                .promise_jobs
                .borrow_mut()
                .push_back(ReadyJob::Promise(job)),
            Job::GenericJob(job) => self
                .promise_jobs
                .borrow_mut()
                .push_back(ReadyJob::Generic(job)),
            Job::AsyncJob(job) | Job::FinalizationRegistryCleanupJob(job) => {
                self.async_jobs.borrow_mut().push_back(job);
            }
            // Timers belong to boa_runtime, which kitesurf does not install: page
            // timers are V8's. Anything else new to boa has no driver here either.
            _ => {}
        }
    }

    fn run_jobs(self: Rc<Self>, context: &mut Context) -> JsResult<()> {
        loop {
            let job = self.promise_jobs.borrow_mut().pop_front();
            match job {
                Some(job) => {
                    let _ = job.call(context);
                }
                None => break,
            }
        }
        Ok(())
    }
}

// Settle every job of a context that is not the persistent one (its own queue,
// its own cell), until nothing is queued or pending.
async fn drive_local(queue: &WasmJobQueue, context: &mut Context) {
    let cell = RefCell::new(context);
    let mut local: FuturesUnordered<Pin<Box<dyn Future<Output = JsResult<BoaValue>> + '_>>> =
        FuturesUnordered::new();
    loop {
        loop {
            let job = queue.promise_jobs.borrow_mut().pop_front();
            match job {
                Some(job) => {
                    let _ = job.call(&mut cell.borrow_mut());
                }
                None => break,
            }
        }
        loop {
            let job = queue.async_jobs.borrow_mut().pop_front();
            let Some(job) = job else {
                break;
            };
            local.push(Box::pin(job.call(&cell)));
        }
        if local.is_empty() {
            if queue.promise_jobs.borrow().is_empty() {
                break;
            }
            continue;
        }
        let _ = local.next().await;
    }
}

const ENVELOPE_BUILDER: &str = r#"(function(){
  var v = globalThis.__ks_r, t = typeof v;
  if (t === "function") return JSON.stringify({k:"fn",d:(""+v).slice(0,300)});
  if (t === "symbol") return JSON.stringify({k:"sym",d:(""+v)});
  if (t === "bigint") return JSON.stringify({k:"big",v:(""+v)});
  if (t === "undefined") return '{"k":"undef"}';
  var vj, vt; try {
    vj = JSON.stringify(v);
    if (typeof v === "object" && v !== null && Object.prototype.toString.call(v) === "[object String]") vt = "stringobject";
    else if (t === "string") vt = "string";
  } catch(e){ return JSON.stringify({k:"obj",d:(""+v).slice(0,300)}); }
  if (vj === undefined) return '{"k":"undef"}';
  return JSON.stringify({k:"val",j:vj,t:vt});
})()"#;

#[inline(never)]
fn throw_env(message: &str, name: &str) -> JsValue {
    JsValue::from_str(
        &serde_json::json!({ "k": "throw", "message": message, "name": name }).to_string(),
    )
}

#[inline(never)]
fn eval_context_error(error: boa_engine::JsError) -> String {
    format!("context build: {error}")
}

#[inline(never)]
fn eval_initial_source(context: &mut Context, src: &str) -> Result<BoaValue, String> {
    context
        .eval_bytes(src.as_bytes(), None)
        .map_err(|e| format!("{e}"))
}

#[inline(never)]
fn resolve_awaited_value(
    result: BoaValue,
    await_promise: bool,
    context: &mut Context,
) -> Result<BoaValue, String> {
    if !await_promise {
        return Ok(result);
    }
    let Some(promise) = result.as_promise() else {
        return Ok(result);
    };
    match promise.state() {
        PromiseState::Fulfilled(v) => Ok(v),
        PromiseState::Rejected(v) => {
            let msg = v
                .to_string(context)
                .map(|s| s.to_std_string_escaped())
                .unwrap_or_else(|_| "rejected".to_string());
            Err(msg)
        }
        PromiseState::Pending => Err(
            "kitesurf boa: awaiting external promises needs the V8 bridge (Phase 4)".to_string(),
        ),
    }
}

// Context is large, so keep its by-value build slot out of the callers' frames.
#[inline(never)]
fn build_raw_context(
    queue: Rc<WasmJobQueue>,
    loader: Option<Rc<KsModuleLoader>>,
    rejections: Option<Rc<RejectionTracker>>,
) -> Result<Box<Context>, boa_engine::JsError> {
    let mut builder = ContextBuilder::new().job_executor(queue);
    if let Some(loader) = loader {
        builder = builder.module_loader(loader);
    }
    if let Some(rejections) = rejections {
        builder = builder.host_hooks(rejections);
    }
    builder.build_boxed()
}

#[inline(never)]
fn install_eval_global_bridge(context: &mut Context) {
    crate::js::boa_bridge::install_global_bridge(context);
}

#[inline(never)]
fn configure_fresh_eval_context(context: &mut Context) {
    // Skip AST constant folding: page scripts execute once and folding adds parse-time walks.
    context.set_optimizer_options(OptimizerOptions::empty());
    install_eval_global_bridge(context);
}

#[inline(never)]
fn build_fresh_eval_context(queue: &Rc<WasmJobQueue>) -> Result<Box<Context>, String> {
    let mut context = match build_raw_context(
        queue.clone(),
        Some(Rc::new(KsModuleLoader::default())),
        None,
    ) {
        Ok(context) => context,
        Err(e) => return Err(eval_context_error(e)),
    };
    configure_fresh_eval_context(&mut context);
    Ok(context)
}

async fn eval_to_envelope(src: &str, await_promise: bool) -> JsValue {
    let queue = Rc::new(WasmJobQueue::default());
    let mut context = match build_fresh_eval_context(&queue) {
        Ok(context) => context,
        Err(e) => return throw_env(&e, "Error"),
    };
    // Publish the Context so V8-to-Boa trampolines can re-enter
    // during this eval. The guard clears the pointer on every return path
    // (drops before `context` since it is declared later).
    let _ctx_guard = crate::js::boa_bridge::set_context_ptr(&mut *context as *mut _);

    let result = match eval_initial_source(&mut context, src) {
        Ok(v) => v,
        Err(e) => return throw_env(&e, "Error"),
    };

    // Settle boa's own microtasks (self-contained promises resolve here).
    boxed_future(drive_local(&queue, &mut context)).await;

    let final_val = match resolve_awaited_value(result, await_promise, &mut context) {
        Ok(v) => v,
        Err(e) => return throw_env(&e, "Error"),
    };
    build_envelope(final_val, &mut context)
}

thread_local! {
    // LIFETIME: Keep the Context allocation at a stable raw-pointer address for the
    // isolate; re-boxing would invalidate the nested reborrows that V8 re-entry relies on.
    static PERSIST: Cell<*mut Context> = const { Cell::new(std::ptr::null_mut()) };
    static PERSIST_QUEUE: RefCell<Option<Rc<WasmJobQueue>>> = const { RefCell::new(None) };
    static PERSIST_CP: RefCell<Option<boa_engine::interner::InternerCheckpoint>> =
        const { RefCell::new(None) };
    static PERSIST_MODULES: RefCell<Option<ModuleCache>> = const { RefCell::new(None) };
    static INTERNER_RECLAIMS: Cell<u64> = const { Cell::new(0) };
    static PERSIST_CP_LEN: Cell<usize> = const { Cell::new(0) };
}

#[inline(never)]
fn maybe_truncate_interner(ctx: &mut Context) {
    if ctx.interner().dynamic_len() <= PERSIST_CP_LEN.with(Cell::get) {
        return;
    }
    let Some(cp) = PERSIST_CP.with(|c| c.borrow().clone()) else {
        return;
    };
    let queue_idle = PERSIST_QUEUE.with(|q| q.borrow().as_ref().is_some_and(|q| q.is_idle()));
    if !queue_idle {
        return;
    }
    PERSIST_MODULES.with(|m| {
        if let Some(cache) = m.borrow().as_ref() {
            cache
                .borrow_mut()
                .retain(|_, module| !module.has_pending_source());
        }
    });
    let before = ctx.interner().dynamic_len();
    ctx.interner_mut().truncate(&cp);
    if ctx.interner().dynamic_len() < before {
        INTERNER_RECLAIMS.with(|r| r.set(r.get() + 1));
    }
}

pub(crate) struct PumpStats {
    pub promise_jobs: usize,
    pub futures: usize,
    pub drain_busy: bool,
    pub ticket_waiters: u64,
    pub bg_ticks: u64,
    pub bg_progress: u64,
    pub bg_last_tick_ms: f64,
}

thread_local! {
    static BG_TICKS: Cell<u64> = const { Cell::new(0) };
    static BG_PROGRESS: Cell<u64> = const { Cell::new(0) };
    static BG_LAST_TICK_MS: Cell<f64> = const { Cell::new(0.0) };
}

pub(crate) fn pump_stats() -> PumpStats {
    let (promise_jobs, futures) = PERSIST_QUEUE.with(|q| {
        q.borrow().as_ref().map_or((0, 0), |q| {
            (
                q.promise_jobs.borrow().len(),
                q.async_jobs.borrow().len() + q.futures.borrow().len(),
            )
        })
    });
    PumpStats {
        promise_jobs,
        futures,
        drain_busy: DRAIN_BUSY.with(|b| b.get()),
        ticket_waiters: BOA_TICKET_NEXT.with(|t| t.get()) - BOA_TICKET_SERVING.with(|s| s.get()),
        bg_ticks: BG_TICKS.with(|t| t.get()),
        bg_progress: BG_PROGRESS.with(|t| t.get()),
        bg_last_tick_ms: BG_LAST_TICK_MS.with(|t| t.get()),
    }
}

pub(crate) fn interner_stats() -> (usize, u64, usize, u8) {
    let len = with_context(|ctx| ctx.interner().dynamic_len()).unwrap_or(0);
    let pending = PERSIST_MODULES.with(|m| {
        m.borrow().as_ref().map_or(0, |cache| {
            cache
                .borrow()
                .values()
                .filter(|m| m.has_pending_source())
                .count()
        })
    });
    let idle = PERSIST_QUEUE.with(|q| q.borrow().as_ref().is_some_and(|q| q.is_idle()));
    (
        len,
        INTERNER_RECLAIMS.with(Cell::get),
        pending,
        u8::from(idle),
    )
}

#[inline(never)]
fn build_persistent_context(
    queue: Rc<WasmJobQueue>,
    loader: Rc<KsModuleLoader>,
    rejections: Rc<RejectionTracker>,
) -> Option<Box<Context>> {
    build_raw_context(queue, Some(loader), Some(rejections)).ok()
}

#[inline(never)]
fn configure_persistent_context(boxed: &mut Context) {
    // A JS-to-JS call only grows boa's heap stacks, so the frame limit is near V8's and
    // React's deep commit traversal fits. Runs nested on the machine stack (an accessor, a
    // callback, a V8 re-entry, a generator resume) keep the old limit of 256 and its count.
    let limits = boxed.runtime_limits_mut();
    limits.set_recursion_limit(10_000);
    limits.set_native_recursion_limit(256);
    limits.set_stack_size_limit(1 << 18);
    limits.set_loop_iteration_limit(50_000_000);
    // Skip AST constant folding: page scripts execute once and folding adds parse-time walks.
    boxed.set_optimizer_options(OptimizerOptions::empty());
    install_eval_global_bridge(&mut *boxed);
    PERSIST_CP.with(|c| *c.borrow_mut() = Some(boxed.interner().checkpoint()));
    PERSIST_CP_LEN.with(|l| l.set(boxed.interner().dynamic_len()));
}

#[inline(never)]
fn leak_persistent_context(boxed: Box<Context>, queue: &WasmJobQueue) -> *mut Context {
    // LIFETIME: The raw pointer owns this stable allocation for bridge callbacks;
    // do not re-box it, or nested reborrows taken through `CTX` would dangle.
    let ptr: *mut Context = Box::into_raw(boxed);
    crate::js::boa_bridge::set_baseline_context_ptr(ptr);
    // SAFETY: `ptr` lives for the isolate's life (PERSIST). Async jobs borrow this leaked cell only
    // while polled, after pump/bg_drain drop their `&mut *ptr`; re-entries reborrow what with_v8 publishes.
    let cell: &'static RefCell<&'static mut Context> =
        Box::leak(Box::new(RefCell::new(unsafe { &mut *ptr })));
    queue.ctx_cell.set(Some(cell));
    ptr
}

#[inline(never)]
fn init_persistent_context() -> *mut Context {
    let queue = Rc::new(WasmJobQueue::default());
    PERSIST_QUEUE.with(|q| *q.borrow_mut() = Some(queue.clone()));
    let loader = Rc::new(KsModuleLoader::default());
    PERSIST_MODULES.with(|m| *m.borrow_mut() = Some(Rc::clone(&loader.cache)));
    let rejections = Rc::new(RejectionTracker::default());
    crate::js::boa_rejections::install(Rc::clone(&rejections));
    let Some(mut boxed) = build_persistent_context(queue.clone(), loader, rejections) else {
        return std::ptr::null_mut();
    };
    configure_persistent_context(&mut boxed);
    leak_persistent_context(boxed, &queue)
}

#[inline(never)]
fn start_background_pump() {
    wasm_bindgen_futures::spawn_local(background_pump());
}

#[cfg_attr(hotpath_wasm, hotpath::measure)]
#[inline(never)]
fn ensure_persistent() -> bool {
    PERSIST.with(|p| {
        if !p.get().is_null() {
            return true;
        }
        let ptr = init_persistent_context();
        if ptr.is_null() {
            return false;
        }
        p.set(ptr);
        start_background_pump();
        true
    })
}

#[wasm_bindgen]
pub fn ks_eval_page(src: &str) -> Result<JsValue, JsValue> {
    eval_page(src, None)
}

// The path names the script's frames in boa stack traces, and it is the base URL its dynamic
// import() resolves against, as for an external classic script.
#[wasm_bindgen]
pub fn ks_eval_page_at(src: &str, url: &str) -> Result<JsValue, JsValue> {
    eval_page(src, Some(url))
}

#[cfg_attr(hotpath_wasm, hotpath::measure)]
fn eval_page(src: &str, url: Option<&str>) -> Result<JsValue, JsValue> {
    let path = url.map(std::path::Path::new);
    arm_v8_ran();
    if !ensure_persistent() {
        return Err(JsValue::from_str("kitesurf boa: context init failed"));
    }
    with_context(|ctx| {
        let result = match ctx.eval_bytes(src.as_bytes(), path) {
            Ok(v) => {
                let _ = ctx.run_jobs();
                let out = crate::js::boa_bridge::boa_to_v8(&v, ctx);
                maybe_truncate_interner(ctx);
                Ok(out)
            }
            // Hand back a real JS error, not its formatted string: a bridged V8 throw keeps its
            // class and stack, and a native Boa error becomes an Error object the page can inspect.
            Err(e) => Err(cdp_throw(&e, ctx)),
        };
        crate::js::boa_bridge::sync_plan_math_ok(ctx);
        result
    })
    .unwrap_or_else(|| Err(JsValue::from_str("kitesurf boa: context unavailable")))
}

#[wasm_bindgen]
pub fn ks_run_page_jobs() {
    // Skip booting Boa on V8-only pages that have never initialized a Boa context.
    if PERSIST.with(|p| p.get().is_null()) {
        return;
    }
    arm_v8_ran();
    with_context(|ctx| {
        let _ = ctx.run_jobs();
        maybe_truncate_interner(ctx);
    });
}

// Single-threaded async lock serializing boa-context drivers so they
// don't alias &mut Context across an await in their job drain.

// webpack fires ~18 import() at once; without serialization the aliased
// persistent-context borrow corrupted its job queue (only ~2/18 resolved).
thread_local! {
    static BOA_TICKET_NEXT: Cell<u64> = const { Cell::new(1) };
    static BOA_TICKET_SERVING: Cell<u64> = const { Cell::new(1) };
    // Tickets are internal u64 counters, so FxHash keeps SipHash-1-3 off the
    // per-acquire path; maps keyed by page input keep the default hasher.
    static BOA_TICKET_WAKERS: RefCell<rustc_hash::FxHashMap<u64, Waker>> =
        const { RefCell::new(std::collections::HashMap::with_hasher(rustc_hash::FxBuildHasher)) };
    static BOA_TICKET_ABANDONED: RefCell<rustc_hash::FxHashSet<u64>> =
        const { RefCell::new(std::collections::HashSet::with_hasher(rustc_hash::FxBuildHasher)) };
    static DRAIN_BUSY: Cell<bool> = const { Cell::new(false) };
    static DRAIN_WAITERS: RefCell<VecDeque<Waker>> = const { RefCell::new(VecDeque::new()) };
}

struct BoaGuard;

impl Drop for BoaGuard {
    fn drop(&mut self) {
        advance_boa_serving();
    }
}

fn advance_boa_serving() {
    loop {
        let next = BOA_TICKET_SERVING.with(|s| {
            let v = s.get() + 1;
            s.set(v);
            v
        });
        let abandoned = BOA_TICKET_ABANDONED.with(|a| a.borrow_mut().remove(&next));
        if !abandoned {
            if let Some(w) = BOA_TICKET_WAKERS.with(|m| m.borrow_mut().remove(&next)) {
                w.wake();
            }
            break;
        }
    }
}

struct BoaTicket {
    ticket: u64,
    acquired: bool,
}

impl Future for BoaTicket {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<()> {
        let me = self.get_mut();
        if BOA_TICKET_SERVING.with(|s| s.get()) == me.ticket {
            me.acquired = true;
            Poll::Ready(())
        } else {
            BOA_TICKET_WAKERS.with(|m| m.borrow_mut().insert(me.ticket, cx.waker().clone()));
            Poll::Pending
        }
    }
}

impl Drop for BoaTicket {
    fn drop(&mut self) {
        if self.acquired {
            return;
        }
        BOA_TICKET_WAKERS.with(|m| m.borrow_mut().remove(&self.ticket));
        if BOA_TICKET_SERVING.with(|s| s.get()) == self.ticket {
            advance_boa_serving();
        } else {
            BOA_TICKET_ABANDONED.with(|a| a.borrow_mut().insert(self.ticket));
        }
    }
}

async fn acquire_boa_lock() -> BoaGuard {
    let ticket = BOA_TICKET_NEXT.with(|t| {
        let v = t.get();
        t.set(v + 1);
        v
    });
    BoaTicket {
        ticket,
        acquired: false,
    }
    .await;
    BoaGuard
}

struct DrainGuard;

impl Drop for DrainGuard {
    fn drop(&mut self) {
        DRAIN_BUSY.with(|b| b.set(false));
        let next = DRAIN_WAITERS.with(|w| w.borrow_mut().pop_front());
        if let Some(w) = next {
            w.wake();
        }
    }
}

async fn acquire_drain_lock() -> DrainGuard {
    poll_fn(|cx| {
        let free = DRAIN_BUSY.with(|b| {
            if b.get() {
                false
            } else {
                b.set(true);
                true
            }
        });
        if free {
            Poll::Ready(())
        } else {
            DRAIN_WAITERS.with(|w| w.borrow_mut().push_back(cx.waker().clone()));
            Poll::Pending
        }
    })
    .await;
    DrainGuard
}

// No driver holds the context and none waits for it: nothing boa runs is live
// beneath a fresh V8->boa entry, native calls included.
pub(crate) fn boa_lock_idle() -> bool {
    BOA_TICKET_NEXT.with(|t| BOA_TICKET_SERVING.with(|s| t.get() == s.get()))
}

// Option A: cooperative drain of the PERSISTENT context's job queue.
// Non-blocking lock tries for the background pump. It must NEVER block on a
// lock (a suspended driver can hold the drain lock), else it stops ticking.
#[inline(never)]
fn try_acquire_boa_lock() -> Option<BoaGuard> {
    let free = BOA_TICKET_NEXT.with(|t| {
        BOA_TICKET_SERVING.with(|s| {
            if t.get() == s.get() {
                t.set(t.get() + 1);
                true
            } else {
                false
            }
        })
    });
    if free {
        Some(BoaGuard)
    } else {
        None
    }
}

#[inline(never)]
fn try_acquire_drain_lock() -> Option<DrainGuard> {
    let free = DRAIN_BUSY.with(|b| {
        if b.get() {
            false
        } else {
            b.set(true);
            true
        }
    });
    if free {
        Some(DrainGuard)
    } else {
        None
    }
}

const JOB_DRAIN_BATCH: usize = 1024;

const JOB_DRAIN_BUDGET_MS: f64 = 100.0;

#[inline(never)]
fn heal_residual_stack(ctx: &mut Context) {
    let before = ctx.ks_vm_stats().0;
    let cleared = ctx.ks_clear_residual_stack();
    let (frames, stack) = ctx.ks_vm_stats();
    if before > frames || cleared > 256 {
        crate::console_warn_str(&format!(
            "[kitesurf-boa] reclaimed {} stranded frame(s) + {cleared} \
             value-stack entries at idle",
            before - frames
        ));
    }
    if stack > 8192 || frames > 64 {
        crate::console_warn_str(&format!(
            "[kitesurf-boa] vm occupancy frames={frames} stack={stack} names={:?}",
            ctx.ks_vm_frame_names()
        ));
    }
}

#[inline(never)]
fn drain_ready_bounded(queue: &WasmJobQueue, ctx: &mut Context) -> usize {
    let t0 = Date::now();
    heal_residual_stack(ctx);
    let mut n = 0usize;
    while n < JOB_DRAIN_BATCH && Date::now() - t0 < JOB_DRAIN_BUDGET_MS {
        let job = queue.promise_jobs.borrow_mut().pop_front();
        match job {
            Some(j) => {
                let _ = j.call(ctx);
                n += 1;
            }
            None => break,
        }
    }
    maybe_truncate_interner(ctx);
    // An empty queue is a microtask checkpoint, where HTML reports the rejections no reaction
    // handled; boa's own promises get no other report.
    if queue.promise_jobs.borrow().is_empty() {
        crate::js::boa_rejections::notify_persistent(ctx);
    }
    n
}

// The pump releases Context between synchronous job batches and V8 I/O waits so
// quick evals can interleave; the drain token serializes shared-future polling.
// boa's job queue rides V8's microtask queue, so awaiting a proxied V8 thenable works directly.
async fn pump(ptr: *mut Context, is_done: impl Fn() -> bool) {
    let Some(queue) = PERSIST_QUEUE.with(|q| q.borrow().clone()) else {
        return;
    };
    loop {
        {
            let _ctx_guard = acquire_boa_lock().await;
            let ctx = unsafe { &mut *ptr };
            drain_ready_bounded(&queue, ctx);
        }
        if is_done() {
            return;
        }
        if !queue.promise_jobs.borrow().is_empty() {
            yield_to_v8(0).await;
            continue;
        }
        let _drain_guard = acquire_drain_lock().await;
        if is_done() {
            return;
        }
        queue.start_async_jobs();
        if queue.futures.borrow().is_empty() {
            if queue.promise_jobs.borrow().is_empty() {
                return;
            }
            drop(_drain_guard);
            yield_to_v8(0).await;
            continue;
        }
        // Await the next completed future WITHOUT the context lock, so a
        // concurrent quick eval can run its sync batch in this gap. The
        // RefCell borrow is per-poll, never held across the .await.
        let _ = poll_fn(|cx| queue.poll_futures(cx)).await;
    }
}

const BG_FAST_MS: i32 = 4;
const BG_IDLE_MS: i32 = 100;

async fn background_pump() {
    loop {
        let did = bg_drain_once().await;
        BG_TICKS.with(|t| t.set(t.get() + 1));
        if did {
            BG_PROGRESS.with(|t| t.set(t.get() + 1));
        }
        BG_LAST_TICK_MS.with(|t| t.set(Date::now()));
        yield_to_v8(if did { BG_FAST_MS } else { BG_IDLE_MS }).await;
    }
}

async fn bg_drain_once() -> bool {
    let Some(queue) = PERSIST_QUEUE.with(|q| q.borrow().clone()) else {
        return false;
    };
    let ptr = context_ptr();
    if ptr.is_null() {
        return false;
    }
    let mut did = false;
    if let Some(_g) = try_acquire_boa_lock() {
        let ctx = unsafe { &mut *ptr };
        if drain_ready_bounded(&queue, ctx) > 0 {
            did = true;
        }
    }
    if let Some(_dg) = try_acquire_drain_lock() {
        queue.start_async_jobs();
        let completed: usize = poll_fn(|cx| {
            let mut n = 0usize;
            while let Poll::Ready(Some(_)) = queue.poll_futures(cx) {
                n += 1;
            }
            Poll::Ready(n)
        })
        .await;
        if completed > 0 {
            did = true;
        }
    }
    if did {
        if let Some(_g) = try_acquire_boa_lock() {
            let ctx = unsafe { &mut *ptr };
            drain_ready_bounded(&queue, ctx);
        }
    }
    did
}

// The V8 error class for a Boa error name, so a bridged throw keeps its `instanceof`
// identity (`import("<invalid>")` must reject with a TypeError). Unknown names return
// None and stay on the caller's fallback.
fn new_v8_error(name: &str, message: &str) -> Option<JsValue> {
    Some(match name {
        "TypeError" => js_sys::TypeError::new(message).into(),
        "SyntaxError" => js_sys::SyntaxError::new(message).into(),
        "RangeError" => js_sys::RangeError::new(message).into(),
        "ReferenceError" => js_sys::ReferenceError::new(message).into(),
        "URIError" => js_sys::UriError::new(message).into(),
        "EvalError" => js_sys::EvalError::new(message).into(),
        "Error" => js_sys::Error::new(message).into(),
        _ => return None,
    })
}

// Give the constructed V8 error the Boa frames, which lead with the error's own
// "Name: message" line. Without them V8 would show the bridge call site instead.
fn set_v8_error_stack(error: &JsValue, stack: Option<&str>) {
    if let Some(stack) = stack.filter(|stack| !stack.is_empty()) {
        let _ = Reflect::set(
            error,
            &JsValue::from_str("stack"),
            &JsValue::from_str(stack),
        );
    }
}

// Read an error object's class, message and stack and build the matching V8 error.
// Returns None when the object's `name` is not a built-in error class.
fn object_error_to_v8(obj: JsObject, ctx: &mut Context) -> Option<JsValue> {
    let get = |key: &str, ctx: &mut Context| -> Option<String> {
        obj.get(JsString::from(key), ctx)
            .ok()
            .and_then(|v| v.as_string().map(|s| s.to_std_string_escaped()))
    };
    let name = get("name", ctx)?;
    let message = get("message", ctx).unwrap_or_default();
    let error = new_v8_error(&name, &message)?;
    let stack = get("stack", ctx);
    set_v8_error_stack(&error, stack.as_deref());
    Some(error)
}

// Hand V8 an error of the same class as the Boa rejection, so page code can
// match it with `instanceof`. Values that are not Error-like Boa objects pass
// through the bridge unchanged.
fn rejection_to_v8(thrown: &BoaValue, ctx: &mut Context) -> JsValue {
    thrown
        .as_object()
        .and_then(|obj| object_error_to_v8(obj, ctx))
        .unwrap_or_else(|| crate::js::boa_bridge::boa_to_v8(thrown, ctx))
}

struct ImportRequest {
    specifier: String,
    referrer_url: String,
    module_type: Option<String>,
}

#[inline(never)]
fn import_module_promise(request: &ImportRequest) -> Result<JsPromise, JsValue> {
    if !ensure_persistent() {
        return Err(JsValue::from_str("kitesurf boa: context init failed"));
    }
    let ptr = context_ptr();
    if ptr.is_null() {
        return Err(JsValue::from_str("kitesurf boa: no context"));
    }
    // SAFETY: single-threaded; the persistent context outlives this.
    let ctx: &mut Context = unsafe { &mut *ptr };
    let spec_json = serde_json::to_string(&request.specifier).unwrap_or_else(|_| "''".to_string());
    // The requested type rides the module request, so the loader can key and check it.
    let src = match &request.module_type {
        Some(module_type) => format!(
            "import({spec_json}, {{ with: {{ type: {} }} }})",
            serde_json::to_string(module_type).unwrap_or_else(|_| "\"\"".to_string())
        ),
        None => format!("import({spec_json})"),
    };
    let promise_val = match ctx.eval_bytes(
        src.as_bytes(),
        Some(std::path::Path::new(&request.referrer_url)),
    ) {
        Ok(v) => v,
        Err(e) => return Err(JsValue::from_str(&format!("import eval: {e}"))),
    };
    match promise_val.as_promise() {
        Some(p) => {
            crate::js::boa_rejections::consume(&p);
            Ok(p)
        }
        None => Err(JsValue::from_str("import() did not return a promise")),
    }
}

#[inline(never)]
fn settle_import_promise(
    promise: &JsPromise,
    specifier: &str,
    ctx: &mut Context,
) -> Result<JsValue, JsValue> {
    match promise.state() {
        PromiseState::Fulfilled(ns) => Ok(crate::js::boa_bridge::boa_to_v8(&ns, ctx)),
        PromiseState::Rejected(e) => Err(rejection_to_v8(&e, ctx)),
        PromiseState::Pending => Err(JsValue::from_str(&format!(
            "import({specifier}) still pending"
        ))),
    }
}

#[wasm_bindgen]
pub fn ks_import(specifier: String, referrer_url: String, module_type: Option<String>) -> Promise {
    arm_v8_ran();
    let request = Box::new(ImportRequest {
        specifier,
        referrer_url,
        module_type,
    });
    wasm_bindgen_futures::future_to_promise(panic::AssertUnwindSafe(async move {
        let promise = {
            let _boa_guard = acquire_boa_lock().await;
            import_module_promise(&request)?
        };
        let ptr = context_ptr();
        boxed_future(pump(ptr, || {
            !matches!(promise.state(), PromiseState::Pending)
        }))
        .await;
        let _boa_guard = acquire_boa_lock().await;
        let ctx: &mut Context = unsafe { &mut *ptr };
        settle_import_promise(&promise, &request.specifier, ctx)
    }))
}

#[wasm_bindgen]
pub fn ks_set_boa_strict(v: bool) {
    crate::js::boa_bridge::set_boa_strict(v);
}

#[wasm_bindgen]
pub fn ks_eval(src: String, await_promise: bool) -> Promise {
    wasm_bindgen_futures::future_to_promise(panic::AssertUnwindSafe(Box::pin(async move {
        let envelope: Pin<Box<dyn Future<Output = JsValue> + '_>> =
            Box::pin(eval_to_envelope(&src, await_promise));
        Ok(envelope.await)
    })))
}

#[inline(never)]
fn v8_timeout_promise(ms: i32) -> Promise {
    Promise::new(&mut |resolve, _reject| {
        let global = js_sys::global();
        if let Ok(st) = Reflect::get(&global, &JsValue::from_str("setTimeout")) {
            if let Ok(f) = st.dyn_into::<js_sys::Function>() {
                let _ = f.call2(&global, &resolve, &JsValue::from_f64(f64::from(ms)));
            }
        }
    })
}

async fn yield_to_v8(ms: i32) {
    let promise = v8_timeout_promise(ms);
    let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
}

async fn yield_to_v8_microtasks() {
    let promise = Promise::resolve(&JsValue::UNDEFINED);
    let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
}

#[inline(never)]
fn pump_due_page_timers(deadline: f64) -> bool {
    let Some(Ok(hook)) = get("pumpDueTimers").map(|v| v.dyn_into::<js_sys::Function>()) else {
        return false;
    };
    hook.call1(&JsValue::UNDEFINED, &JsValue::from_f64(deadline))
        .ok()
        .and_then(|value| value.as_f64())
        .is_some_and(|count| count > 0.0)
}

const AWAITED_YIELD_MAX_MS: f64 = 16.0;

#[inline(never)]
fn awaited_yield_ms() -> i32 {
    let delay = get("nextTimerDelay")
        .and_then(|hook| hook.dyn_into::<js_sys::Function>().ok())
        .and_then(|hook| hook.call0(&JsValue::UNDEFINED).ok())
        .and_then(|value| value.as_f64())
        .unwrap_or(1.0);
    delay.clamp(1.0, AWAITED_YIELD_MAX_MS).ceil() as i32
}

const AWAITED_TIMER_PUMP_BUDGET_MS: f64 = 50.0;
const AWAITED_TIMER_PUMP_MAX_TURNS: u32 = 64;

// Settle and marshal without holding Context across V8 yields; host callbacks
// can re-enter Boa.
// The pump below reaches a microtask checkpoint, where a promise that is already rejected would
// be reported: one the client awaits is its to handle, so it leaves the report first.
#[inline(never)]
fn consume_awaited(value: &BoaValue, await_promise: bool) {
    if let Some(promise) = value.as_promise().filter(|_| await_promise) {
        crate::js::boa_rejections::consume(&promise);
    }
}

async fn drive_cdp(
    value: BoaValue,
    await_promise: bool,
    return_by_value: bool,
    ptr: *mut Context,
) -> Result<JsValue, JsValue> {
    // Do not hold &mut Context across yields; callbacks can re-enter with_context.
    let Some(promise) = awaitable_promise(&value, await_promise) else {
        let _g = acquire_boa_lock().await;
        return Ok(marshal_cdp(value, return_by_value, unsafe { &mut *ptr }));
    };
    consume_cdp_promise(&promise);
    {
        let _g = acquire_boa_lock().await;
        register_await_root(unsafe { &mut *ptr }, value);
    }
    boxed_future(drive_awaited_promise(promise, return_by_value, ptr)).await
}

#[inline(never)]
fn awaitable_promise(value: &BoaValue, await_promise: bool) -> Option<JsPromise> {
    if await_promise {
        value.as_promise()
    } else {
        None
    }
}

#[inline(never)]
fn consume_cdp_promise(promise: &JsPromise) {
    crate::js::boa_rejections::consume(promise);
}

#[inline(never)]
fn register_await_root(ctx: &mut Context, value: BoaValue) {
    let _ = ctx.register_global_property(js_string!("__ks_await_root"), value, Attribute::all());
}

#[inline(never)]
fn settle_awaited_promise(
    promise: &JsPromise,
    return_by_value: bool,
    ctx: &mut Context,
) -> Option<Result<JsValue, JsValue>> {
    match promise.state() {
        PromiseState::Fulfilled(v) => Some(Ok(marshal_cdp(v, return_by_value, ctx))),
        PromiseState::Rejected(v) => Some(Err(rejected_promise_error(&v, ctx))),
        PromiseState::Pending => None,
    }
}

#[inline(never)]
fn rejected_promise_error(v: &BoaValue, ctx: &mut Context) -> JsValue {
    if let Some(original) = bridged_v8_throw(v, ctx) {
        return original;
    }
    let msg = v
        .to_string(ctx)
        .map(|s| s.to_std_string_escaped())
        .unwrap_or_else(|_| "boa promise rejected".to_string());
    js_sys::Error::new(&msg).into()
}

#[inline(never)]
fn promise_is_pending(promise: &JsPromise) -> bool {
    matches!(promise.state(), PromiseState::Pending)
}

#[inline(never)]
fn now_ms() -> f64 {
    Date::now()
}

#[inline(never)]
fn settle_awaited_if_ready(
    promise: &JsPromise,
    return_by_value: bool,
    ptr: *mut Context,
) -> Option<Result<JsValue, JsValue>> {
    // SAFETY: single-threaded; &mut is never held across a yield.
    settle_awaited_promise(promise, return_by_value, unsafe { &mut *ptr })
}

// Applies a timer-pump outcome: Some continues the timer pump with the new turn
// count, None resets the budget before the V8 yield.
#[inline(never)]
fn apply_timer_pump_outcome(
    outcome: Option<u32>,
    pump_budget_started_at: &mut f64,
    pump_turns: &mut u32,
) -> bool {
    match outcome {
        Some(turns) => {
            *pump_turns = turns;
            true
        }
        None => {
            *pump_budget_started_at = now_ms();
            *pump_turns = 0;
            false
        }
    }
}

#[inline(never)]
async fn drive_awaited_promise(
    promise: JsPromise,
    return_by_value: bool,
    ptr: *mut Context,
) -> Result<JsValue, JsValue> {
    let mut pump_budget_started_at = now_ms();
    let mut pump_turns = 0;
    loop {
        {
            let _g = boxed_future(acquire_boa_lock()).await;
            if let Some(result) = settle_awaited_if_ready(&promise, return_by_value, ptr) {
                return result;
            }
        }
        let outcome = boxed_future(pump_awaited_timers_if_due(
            &promise,
            ptr,
            pump_budget_started_at,
            pump_turns,
        ))
        .await;
        if apply_timer_pump_outcome(outcome, &mut pump_budget_started_at, &mut pump_turns) {
            continue;
        }
        boxed_future(yield_and_pump_awaited(&promise, ptr)).await;
    }
}

#[inline(never)]
async fn yield_and_pump_awaited(promise: &JsPromise, ptr: *mut Context) {
    yield_to_v8(awaited_yield_ms()).await;
    // Drain boa jobs the callback enqueued; the lock is released during
    // any async-job wait so a concurrent driver can interleave.
    boxed_future(pump(ptr, || !promise_is_pending(promise))).await;
}

#[inline(never)]
async fn pump_awaited_timers_if_due(
    promise: &JsPromise,
    ptr: *mut Context,
    pump_budget_started_at: f64,
    pump_turns: u32,
) -> Option<u32> {
    yield_to_v8_microtasks().await;
    if !promise_is_pending(promise) {
        return Some(pump_turns);
    }
    if !pump_due_page_timers(pump_budget_started_at + AWAITED_TIMER_PUMP_BUDGET_MS) {
        return None;
    }
    let pump_turns = pump_turns + 1;
    yield_to_v8_microtasks().await;
    boxed_future(pump(ptr, || !promise_is_pending(promise))).await;
    if !promise_is_pending(promise)
        || (pump_turns < AWAITED_TIMER_PUMP_MAX_TURNS
            && now_ms() - pump_budget_started_at < AWAITED_TIMER_PUMP_BUDGET_MS)
    {
        return Some(pump_turns);
    }
    None
}

// A throw from page code V8 ran (a natively baked script) reaches boa as a
// bridged proxy, which formats as "{ }". Hand V8 its own error back, so the
// CDP exception keeps the class, message and stack the page threw.
fn bridged_v8_throw(thrown: &BoaValue, ctx: &mut Context) -> Option<JsValue> {
    let obj = thrown.as_object()?;
    crate::js::boa_bridge::bridged_v8_handle(&obj, ctx).map(crate::js::boa_bridge::get_v8)
}

fn cdp_throw(e: &boa_engine::JsError, ctx: &mut Context) -> JsValue {
    if let Some(thrown) = e.as_opaque() {
        if let Some(original) = bridged_v8_throw(thrown, ctx) {
            return original;
        }
        // A page-thrown object carries its class, message and stack as properties; an
        // unrecognised class still becomes a generic Error for the CDP exception.
        let mapped = thrown
            .as_object()
            .and_then(|obj| object_error_to_v8(obj, ctx));
        return mapped.unwrap_or_else(|| js_sys::Error::new(&format!("{e}")).into());
    }
    let Some(native) = e.as_native() else {
        return js_sys::Error::new(&format!("{e}")).into();
    };
    let name = native.kind().to_string();
    let message = native.message();
    // A native error has no `stack` property of its own; its opaque form holds the
    // backtrace Boa recorded for it, when there is one.
    let stack = e.clone().into_opaque(ctx).ok().and_then(|value| {
        let obj = value.as_object()?;
        let stack = obj.get(js_string!("stack"), ctx).ok()?;
        stack.as_string().map(|s| s.to_std_string_escaped())
    });
    let error = new_v8_error(&name, message).unwrap_or_else(|| js_sys::Error::new(message).into());
    set_v8_error_stack(&error, stack.as_deref());
    error
}

#[inline(never)]
fn build_envelope(value: BoaValue, ctx: &mut Context) -> JsValue {
    if ctx
        .register_global_property(js_string!("__ks_r"), value, Attribute::all())
        .is_err()
    {
        return throw_env("register __ks_r failed", "Error");
    }
    match ctx.eval_bytes(ENVELOPE_BUILDER.as_bytes(), None) {
        Ok(v) => v
            .as_string()
            .map(|s| crate::js::boa_bridge::boa_units_to_v8(&s))
            .unwrap_or_else(|| throw_env("envelope not a string", "Error")),
        Err(e) => throw_env(&format!("envelope build: {e}"), "Error"),
    }
}

#[inline(never)]
fn marshal_cdp(value: BoaValue, return_by_value: bool, ctx: &mut Context) -> JsValue {
    if return_by_value {
        build_envelope(value, ctx)
    } else {
        crate::js::boa_bridge::boa_to_v8(&value, ctx)
    }
}

struct FrameRealm {
    realm: Realm,
    window: JsValue,
    bridge_handle: u64,
}

thread_local! {
    static FRAME_REALMS: RefCell<HashMap<String, FrameRealm>> = RefCell::new(HashMap::new());
}

struct RealmGuard {
    ptr: *mut Context,
    previous: Option<Realm>,
}

impl Drop for RealmGuard {
    fn drop(&mut self) {
        if let Some(prev) = self.previous.take() {
            // SAFETY: single-threaded; the guard drops before any await yields `*ptr`.
            unsafe {
                let _ = (&mut *self.ptr).enter_realm(prev);
            }
        }
    }
}

#[inline(never)]
fn cached_frame_realm(frame_id: &str, frame_window: &JsValue) -> Option<Realm> {
    FRAME_REALMS.with(|cell| {
        let realms = cell.borrow();
        let entry = realms.get(frame_id);
        let hit = entry
            .filter(|r| &r.window == frame_window)
            .map(|r| r.realm.clone());
        drop(realms);
        hit
    })
}

#[inline(never)]
fn create_frame_realm(ctx: &mut Context) -> Result<Realm, JsValue> {
    let realm = ctx
        .create_realm()
        .map_err(|e| js_sys::Error::new(&format!("{e}")))?;
    Ok(realm)
}

#[inline(never)]
fn enter_realm_guard(ptr: *mut Context, realm: Realm) -> RealmGuard {
    // SAFETY: single-threaded; no await occurs while `ctx` is live.
    let ctx = unsafe { &mut *ptr };
    RealmGuard {
        ptr,
        previous: Some(ctx.enter_realm(realm)),
    }
}

#[inline(never)]
fn register_frame_realm(frame_id: String, frame_window: JsValue, realm: Realm, ctx: &mut Context) {
    let bridge_handle = crate::js::boa_bridge::install_realm_bridge(frame_window.clone(), ctx);
    let old = FRAME_REALMS.with(|cell| {
        let mut realms = cell.borrow_mut();
        let prev = realms.insert(
            frame_id,
            FrameRealm {
                realm,
                window: frame_window,
                bridge_handle,
            },
        );
        drop(realms);
        prev
    });
    if let Some(stale) = old {
        crate::js::boa_bridge::release_v8_value(stale.bridge_handle);
    }
}

#[inline(never)]
fn enter_frame_realm(
    ptr: *mut Context,
    frame: Option<(String, JsValue)>,
) -> Result<RealmGuard, JsValue> {
    let Some((frame_id, frame_window)) = frame else {
        return Ok(RealmGuard {
            ptr,
            previous: None,
        });
    };
    if let Some(realm) = cached_frame_realm(&frame_id, &frame_window) {
        return Ok(enter_realm_guard(ptr, realm));
    }
    // SAFETY: single-threaded; no await occurs while `ctx` is live.
    let realm = create_frame_realm(unsafe { &mut *ptr })?;
    let guard = enter_realm_guard(ptr, realm.clone());
    // SAFETY: single-threaded; the guard holds the entered realm, not a ctx borrow.
    let ctx = unsafe { &mut *ptr };
    register_frame_realm(frame_id, frame_window, realm, ctx);
    Ok(guard)
}

#[wasm_bindgen]
pub fn ks_release_frame_realm(frame_id: String) {
    let removed = FRAME_REALMS.with(|cell| {
        let mut realms = cell.borrow_mut();
        let old = realms.remove(&frame_id);
        drop(realms);
        old
    });
    if let Some(entry) = removed {
        crate::js::boa_bridge::release_v8_value(entry.bridge_handle);
    }
}

struct EvalCdpRequest {
    src: String,
    frame: Option<(String, JsValue)>,
}

#[inline(never)]
fn eval_cdp_setup(request: EvalCdpRequest) -> Result<(*mut Context, BoaValue), JsValue> {
    let EvalCdpRequest { src, frame } = request;
    if !ensure_persistent() {
        return Err(JsValue::from_str("kitesurf boa: context init failed"));
    }
    let ptr = context_ptr();
    if ptr.is_null() {
        return Err(JsValue::from_str("kitesurf boa: no context"));
    }
    // SAFETY: single-threaded; &mut is never held across a yield.
    // The depth guard makes this borrow visible to the re-entry
    // counter, so a nested `with_context` under it reads as 2;
    // it does not gate anything.
    let _depth = crate::js::boa_bridge::DepthGuard::enter();
    let _realm_guard = enter_frame_realm(ptr, frame)?;
    let ctx = unsafe { &mut *ptr };
    heal_residual_stack(ctx);
    let value = match ctx.eval_bytes(src.as_bytes(), None) {
        Ok(v) => v,
        Err(e) => return Err(cdp_throw(&e, ctx)),
    };
    Ok((ptr, value))
}

fn eval_cdp_impl(
    src: String,
    frame: Option<(String, JsValue)>,
    await_promise: bool,
    return_by_value: bool,
) -> Promise {
    arm_v8_ran();
    let ks_span = tracing::info_span!("wasm.boa_eval", src_bytes = src.len(), engine = "boa");
    let request = Box::new(EvalCdpRequest { src, frame });
    wasm_bindgen_futures::future_to_promise(panic::AssertUnwindSafe(
        tracing::Instrument::instrument(
            async move {
                let (ptr, value) = {
                    let _boa_guard = acquire_boa_lock().await;
                    eval_cdp_setup(*request)?
                };
                consume_awaited(&value, await_promise);
                boxed_eval_pump(ptr).await;
                boxed_cdp_drive(value, await_promise, return_by_value, ptr).await
            },
            ks_span,
        ),
    ))
}

#[wasm_bindgen]
pub fn ks_eval_cdp(src: String, await_promise: bool, return_by_value: bool) -> Promise {
    eval_cdp_impl(src, None, await_promise, return_by_value)
}

#[wasm_bindgen]
pub fn ks_eval_cdp_in_frame(
    src: String,
    frame_id: String,
    frame_window: JsValue,
    await_promise: bool,
    return_by_value: bool,
) -> Promise {
    eval_cdp_impl(
        src,
        Some((frame_id, frame_window)),
        await_promise,
        return_by_value,
    )
}

struct CallCdpRequest {
    fn_src: String,
    this_v8: JsValue,
    args_v8: js_sys::Array,
    frame: Option<(String, JsValue)>,
    use_realm_global: bool,
}

#[inline(never)]
fn call_cdp_setup(request: CallCdpRequest) -> Result<(*mut Context, BoaValue), JsValue> {
    let CallCdpRequest {
        fn_src,
        this_v8,
        args_v8,
        frame,
        use_realm_global,
    } = request;
    if !ensure_persistent() {
        return Err(JsValue::from_str("kitesurf boa: context init failed"));
    }
    let ptr = context_ptr();
    if ptr.is_null() {
        return Err(JsValue::from_str("kitesurf boa: no context"));
    }
    // SAFETY: see eval_cdp_impl. &mut is never held across a yield.
    let _depth = crate::js::boa_bridge::DepthGuard::enter();
    let _realm_guard = enter_frame_realm(ptr, frame)?;
    let ctx = unsafe { &mut *ptr };
    heal_residual_stack(ctx);
    let fn_expr = format!("({fn_src})");
    let fn_val = match ctx.eval_bytes(fn_expr.as_bytes(), None) {
        Ok(v) => v,
        Err(e) => return Err(js_sys::Error::new(&format!("{e}")).into()),
    };
    let Some(callable) = fn_val.as_object().filter(|o| o.is_callable()) else {
        return Err(JsValue::from_str(
            "kitesurf boa: callFunctionOn target is not a function",
        ));
    };
    let this_boa = if use_realm_global {
        ctx.global_object().clone().into()
    } else {
        crate::js::boa_bridge::v8_to_boa(this_v8, ctx)
    };
    let mut boa_args: Vec<BoaValue> = Vec::with_capacity(args_v8.length() as usize);
    for i in 0..args_v8.length() {
        boa_args.push(crate::js::boa_bridge::v8_to_boa(args_v8.get(i), ctx));
    }
    let value = match callable.call(&this_boa, &boa_args, ctx) {
        Ok(v) => v,
        Err(e) => return Err(cdp_throw(&e, ctx)),
    };
    Ok((ptr, value))
}

fn call_cdp_impl(
    fn_src: String,
    this_v8: JsValue,
    args_v8: js_sys::Array,
    frame: Option<(String, JsValue)>,
    await_promise: bool,
    return_by_value: bool,
) -> Promise {
    arm_v8_ran();
    let ks_span = tracing::info_span!("wasm.boa_call", src_bytes = fn_src.len(), engine = "boa");
    let use_realm_global = frame.is_some() && this_v8.is_undefined();
    let request = Box::new(CallCdpRequest {
        fn_src,
        this_v8,
        args_v8,
        frame,
        use_realm_global,
    });
    wasm_bindgen_futures::future_to_promise(panic::AssertUnwindSafe(
        tracing::Instrument::instrument(
            async move {
                let (ptr, value) = {
                    let _boa_guard = acquire_boa_lock().await;
                    call_cdp_setup(*request)?
                };
                consume_awaited(&value, await_promise);
                boxed_eval_pump(ptr).await;
                boxed_cdp_drive(value, await_promise, return_by_value, ptr).await
            },
            ks_span,
        ),
    ))
}

#[wasm_bindgen]
pub fn ks_call_cdp(
    fn_src: String,
    this_v8: JsValue,
    args_v8: js_sys::Array,
    await_promise: bool,
    return_by_value: bool,
) -> Promise {
    call_cdp_impl(
        fn_src,
        this_v8,
        args_v8,
        None,
        await_promise,
        return_by_value,
    )
}

#[wasm_bindgen]
pub fn ks_call_cdp_in_frame(
    fn_src: String,
    this_v8: JsValue,
    args_v8: js_sys::Array,
    frame_id: String,
    frame_window: JsValue,
    await_promise: bool,
    return_by_value: bool,
) -> Promise {
    call_cdp_impl(
        fn_src,
        this_v8,
        args_v8,
        Some((frame_id, frame_window)),
        await_promise,
        return_by_value,
    )
}

#[wasm_bindgen]
pub fn ks_spike_boa_await(js_promise: Promise) -> Promise {
    let future: Pin<Box<dyn Future<Output = Result<JsValue, JsValue>>>> =
        Box::pin(boa_spike_await_impl(js_promise));
    wasm_bindgen_futures::future_to_promise(panic::AssertUnwindSafe(future))
}

#[inline(never)]
fn spike_context_error(error: boa_engine::JsError) -> JsValue {
    JsValue::from_str(&format!("ctx build: {error}"))
}

#[inline(never)]
fn build_spike_context(queue: &Rc<WasmJobQueue>) -> Result<Box<Context>, JsValue> {
    let mut context = match build_raw_context(queue.clone(), None, None) {
        Ok(context) => context,
        Err(e) => return Err(spike_context_error(e)),
    };
    // Skip AST constant folding: page scripts execute once and folding adds parse-time walks.
    context.set_optimizer_options(OptimizerOptions::empty());
    Ok(context)
}

#[inline(never)]
fn spike_register_bridge(context: &mut Context, bridge: JsPromise) -> Result<(), JsValue> {
    context
        .register_global_property(js_string!("p"), bridge, Attribute::all())
        .map_err(|e| JsValue::from_str(&format!("register: {e}")))
}

#[inline(never)]
fn spike_eval_await_expr(context: &mut Context) -> Result<JsPromise, JsValue> {
    let result_val = context
        .eval_bytes(
            b"(async () => { const r = await p; return r + 1; })()",
            None,
        )
        .map_err(|e| JsValue::from_str(&format!("eval: {e}")))?;
    let result_obj = result_val
        .as_object()
        .ok_or_else(|| JsValue::from_str("eval result not a promise"))?
        .clone();
    JsPromise::from_object(result_obj).map_err(|e| JsValue::from_str(&format!("from_object: {e}")))
}

#[inline(never)]
fn spike_setup_await(context: &mut Context, js_promise: Promise) -> Result<JsPromise, JsValue> {
    let (bridge, resolvers) = JsPromise::new_pending(context);
    let bridge_job = NativeAsyncJob::new(async move |ctx: &RefCell<&mut Context>| {
        let v = wasm_bindgen_futures::JsFuture::from(js_promise)
            .await
            .unwrap_or(JsValue::UNDEFINED);
        let n = v.as_f64().unwrap_or(f64::NAN);
        resolvers.resolve.call(
            &BoaValue::undefined(),
            &[BoaValue::from(n)],
            &mut ctx.borrow_mut(),
        )
    });
    context.enqueue_job(Job::AsyncJob(bridge_job));
    spike_register_bridge(context, bridge)?;
    spike_eval_await_expr(context)
}

#[inline(never)]
fn spike_result(result: &JsPromise) -> Result<JsValue, JsValue> {
    match result.state() {
        PromiseState::Fulfilled(v) => Ok(JsValue::from_f64(v.as_number().unwrap_or(f64::NAN))),
        PromiseState::Rejected(v) => Err(JsValue::from_str(&format!("rejected: {}", v.display()))),
        PromiseState::Pending => Err(JsValue::from_str("still pending after run_jobs")),
    }
}

async fn boa_spike_await_impl(js_promise: Promise) -> Result<JsValue, JsValue> {
    let queue = Rc::new(WasmJobQueue::default());
    let mut context = build_spike_context(&queue)?;
    let result = spike_setup_await(&mut context, js_promise)?;

    // Drive boa's queue on V8's loop until the async fn settles.
    boxed_future(drive_local(&queue, &mut context)).await;

    spike_result(&result)
}
