//! Runtime `in-process` on this host (plan §5a): the plugin is a wasm
//! component exporting the `octipus:plugin/hooks` world (`wit/in-process.wit`)
//! instead of an ES module the Node server imports. Its hooks run inside the
//! agent loop, like Node's `octi.*` hooks, but under `wasmtime` with nothing
//! granted: no files, no network, no environment, a fuel budget, a memory
//! cap and a deadline per call. Trust stays as in Node: it runs only while
//! enabled and approved to run in the server process for its content hash,
//! from the bytes checked against that hash.
//!
//! A JavaScript `entry` never runs here (D14,
//! [`crate::declarations::IN_PROCESS_RUST_PROBLEM`]); [`is_wasm_in_process`]
//! tells the two apart.
// ponytail: one instance per hook call, like runtime `wasm`; a warm instance with per-call fuel when hooks need in-memory state.

use serde_json::Value;
use wasmtime::component::{Component, Linker, ResourceTable};
use wasmtime::{Config, Engine, Store, StoreLimits, StoreLimitsBuilder};
use wasmtime_wasi::p2::pipe::MemoryOutputPipe;
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

use crate::PluginError;
use crate::wasm::Limits;

mod bindings {
    wasmtime::component::bindgen!({
        path: "wit/in-process.wit",
        world: "in-process",
        exports: { default: async },
    });
}

use bindings::exports::octipus::plugin::hooks::Before as WitBefore;
use bindings::{InProcess, InProcessPre};

/// Whether a manifest is an `in-process` plugin this host runs: its `entry` is a `.wasm` component.
#[must_use]
#[allow(clippy::case_sensitive_file_extension_comparisons)] // the manifest rules match `.wasm` exactly
pub fn is_wasm_in_process(manifest: &Value) -> bool {
    manifest.get("runtime").and_then(Value::as_str) == Some("in-process")
        && manifest
            .get("entry")
            .and_then(Value::as_str)
            .is_some_and(|e| e.ends_with(".wasm"))
}

/// What `tool:before` decided.
#[derive(Debug, Clone, PartialEq)]
pub enum Before {
    Proceed,
    /// New arguments (a JSON object).
    Rewrite(Value),
    /// Refused, with the plugin's reason.
    Deny(String),
    /// The tool does not run; this is its result.
    Answer(Value),
}

/// The engine hook plugins run on.
pub struct HookRuntime {
    engine: Engine,
    linker: Linker<HookState>,
}

impl HookRuntime {
    /// An engine with fuel metering and the `wasi:cli` imports (all empty).
    ///
    /// # Errors
    /// When `wasmtime` cannot set up its engine.
    pub fn new() -> Result<Self, PluginError> {
        let mut config = Config::new();
        config.consume_fuel(true);
        let engine = Engine::new(&config).map_err(PluginError::engine)?;
        let mut linker = Linker::new(&engine);
        wasmtime_wasi::p2::add_to_linker_async(&mut linker).map_err(PluginError::engine)?;
        Ok(Self { engine, linker })
    }

    /// Compile a component from the verified bytes of its entry.
    ///
    /// # Errors
    /// Bytes that are not a component exporting `octipus:plugin/hooks`.
    pub fn load(&self, bytes: &[u8]) -> Result<HookPlugin, PluginError> {
        let component = Component::new(&self.engine, bytes)
            .map_err(|e| PluginError::Load(format!("not a wasm component: {e:#}")))?;
        let pre = self
            .linker
            .instantiate_pre(&component)
            .and_then(InProcessPre::new)
            .map_err(|e| {
                PluginError::Load(format!(
                    "not an in-process component (world octipus:plugin/in-process): {e:#}"
                ))
            })?;
        Ok(HookPlugin {
            engine: self.engine.clone(),
            pre,
        })
    }
}

/// A compiled hook plugin.
pub struct HookPlugin {
    engine: Engine,
    pre: InProcessPre<HookState>,
}

struct HookState {
    wasi: WasiCtx,
    table: ResourceTable,
    limits: StoreLimits,
}

impl WasiView for HookState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

type HookCall<'a, T> = Box<
    dyn for<'s> FnOnce(
            &'s InProcess,
            &'s mut Store<HookState>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = wasmtime::Result<T>> + Send + 's>,
        > + Send
        + 'a,
>;

fn json_of(text: &str, what: &str) -> Result<Value, PluginError> {
    serde_json::from_str(text)
        .map_err(|e| PluginError::Protocol(format!("{what} is not JSON: {e}")))
}

impl HookPlugin {
    /// One call in a fresh instance under `limits`; nothing of the host is reachable.
    async fn run<T>(&self, limits: &Limits, call: HookCall<'_, T>) -> Result<T, PluginError> {
        let stderr = MemoryOutputPipe::new(64 * 1024);
        let wasi = WasiCtxBuilder::new()
            .stderr(stderr.clone())
            .allow_tcp(false)
            .allow_udp(false)
            .allow_ip_name_lookup(false)
            .build();
        let mut store = Store::new(
            &self.engine,
            HookState {
                wasi,
                table: ResourceTable::new(),
                limits: StoreLimitsBuilder::new()
                    .memory_size(limits.memory_bytes)
                    .trap_on_grow_failure(true)
                    .build(),
            },
        );
        store.limiter(|s| &mut s.limits);
        store.set_fuel(limits.fuel).map_err(PluginError::engine)?;
        // Yield to tokio now and then, so the deadline can stop a busy loop.
        store
            .fuel_async_yield_interval(Some(10_000_000))
            .map_err(PluginError::engine)?;
        let run = async {
            let instance = self.pre.instantiate_async(&mut store).await?;
            call(&instance, &mut store).await
        };
        match tokio::time::timeout(limits.timeout, run).await {
            Err(_) => Err(PluginError::Timeout(limits.timeout)),
            Ok(Err(trap)) => Err(PluginError::trap(
                &trap,
                &String::from_utf8_lossy(&stderr.contents()),
            )),
            Ok(Ok(v)) => Ok(v),
        }
    }

    /// `tool:before` for `tool` (`<group>__<name>`) with `args`.
    ///
    /// # Errors
    /// The plugin failed (trap, limits) or answered something that is not JSON.
    pub async fn tool_before(
        &self,
        tool: &str,
        args: &Value,
        limits: &Limits,
    ) -> Result<Before, PluginError> {
        let (tool, args) = (tool.to_owned(), args.to_string());
        let out = self
            .run(
                limits,
                Box::new(move |i, s| {
                    Box::pin(async move {
                        i.octipus_plugin_hooks()
                            .call_tool_before(s, &tool, &args)
                            .await
                    })
                }),
            )
            .await?;
        Ok(match out {
            WitBefore::Proceed => Before::Proceed,
            WitBefore::Rewrite(a) => {
                let v = json_of(&a, "tool-before rewrite")?;
                if !v.is_object() {
                    return Err(PluginError::Protocol(
                        "tool-before rewrite is not a JSON object".into(),
                    ));
                }
                Before::Rewrite(v)
            }
            WitBefore::Deny(reason) => Before::Deny(reason),
            WitBefore::Answer(r) => Before::Answer(json_of(&r, "tool-before answer")?),
        })
    }

    /// `tool:after`: the replaced result, if the plugin replaces it.
    ///
    /// # Errors
    /// As [`HookPlugin::tool_before`].
    pub async fn tool_after(
        &self,
        tool: &str,
        args: &Value,
        status: &str,
        result: Option<&Value>,
        limits: &Limits,
    ) -> Result<Option<Value>, PluginError> {
        let (tool, args, status) = (tool.to_owned(), args.to_string(), status.to_owned());
        let result = result.map(Value::to_string);
        let out = self
            .run(
                limits,
                Box::new(move |i, s| {
                    Box::pin(async move {
                        i.octipus_plugin_hooks()
                            .call_tool_after(s, &tool, &args, &status, result.as_deref())
                            .await
                    })
                }),
            )
            .await?;
        out.map(|r| json_of(&r, "tool-after result")).transpose()
    }

    /// Its prompt section for an agent of `role`.
    ///
    /// # Errors
    /// As [`HookPlugin::tool_before`].
    pub async fn prompt_section(
        &self,
        role: &str,
        limits: &Limits,
    ) -> Result<Option<String>, PluginError> {
        let role = role.to_owned();
        self.run(
            limits,
            Box::new(move |i, s| {
                Box::pin(
                    async move { i.octipus_plugin_hooks().call_prompt_section(s, &role).await },
                )
            }),
        )
        .await
    }

    /// Its tools, as it lists them (unchecked).
    ///
    /// # Errors
    /// As [`HookPlugin::tool_before`], or a list that is not a JSON array.
    pub async fn tools(&self, limits: &Limits) -> Result<Vec<Value>, PluginError> {
        let text = self
            .run(
                limits,
                Box::new(|i, s| {
                    Box::pin(async move { i.octipus_plugin_hooks().call_tools(s).await })
                }),
            )
            .await?;
        match json_of(&text, "tools")? {
            Value::Array(a) => Ok(a),
            _ => Err(PluginError::Protocol("tools is not a JSON array".into())),
        }
    }

    /// Run one of its tools: `Ok(Ok(result))`, or `Ok(Err(error))` the plugin returned.
    ///
    /// # Errors
    /// As [`HookPlugin::tool_before`].
    pub async fn call_tool(
        &self,
        name: &str,
        args: &Value,
        limits: &Limits,
    ) -> Result<Result<Value, String>, PluginError> {
        let (name, args) = (name.to_owned(), args.to_string());
        let out = self
            .run(
                limits,
                Box::new(move |i, s| {
                    Box::pin(async move {
                        i.octipus_plugin_hooks()
                            .call_call_tool(s, &name, &args)
                            .await
                    })
                }),
            )
            .await?;
        // A result that is not JSON is text, as a tool's text content.
        Ok(out.map(|r| serde_json::from_str(&r).unwrap_or(Value::String(r))))
    }
}

#[cfg(test)]
mod tests {
    use super::is_wasm_in_process;
    use serde_json::json;

    #[test]
    fn only_in_process_manifests_with_a_case_sensitive_wasm_entry_use_hooks() {
        for (manifest, expected) in [
            (
                json!({"runtime": "in-process", "entry": "lib/hooks.wasm"}),
                true,
            ),
            (json!({"runtime": "wasm", "entry": "hooks.wasm"}), false),
            (
                json!({"runtime": "in-process", "entry": "hooks.mjs"}),
                false,
            ),
            (
                json!({"runtime": "in-process", "entry": "hooks.WASM"}),
                false,
            ),
            (json!({"runtime": "in-process", "entry": 0}), false),
            (json!({"runtime": "in-process"}), false),
            (json!({"entry": "hooks.wasm"}), false),
        ] {
            assert_eq!(is_wasm_in_process(&manifest), expected, "{manifest}");
        }
    }
}
