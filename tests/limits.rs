//! Execution and memory limits.

use std::sync::Arc;

use extism_manifest::{Manifest, MemoryOptions, Wasm};
use webxtism::{
    Context, ContextSettings, InMemoryVars, Plugin, PluginLoadError, PluginRunError, PluginVars,
};

async fn try_load(
    context: &Arc<Context>,
    input: impl Into<webxtism::WasmInput<'static>>,
    vars: impl PluginVars,
) -> Result<Arc<Plugin<&'static str>>, PluginLoadError> {
    Plugin::new(
        context,
        "test",
        input,
        [],
        vars,
        #[cfg(feature = "wasix")]
        None,
    )
    .await
}

fn manifest(wat: &str, timeout_ms: Option<u64>, memory: MemoryOptions) -> Manifest {
    let mut manifest = Manifest::new([Wasm::data(wat.as_bytes().to_vec())]);
    manifest.timeout_ms = timeout_ms;
    manifest.memory = memory;
    manifest
}

#[cfg(all(unix, feature = "timeout"))]
const LOOP_GUEST: &str = r#"(module
    (func (export "spin") (result i32) (loop (br 0)) i32.const 0)
    (func (export "ok") (result i32) i32.const 0))"#;

#[cfg(all(unix, feature = "timeout"))]
mod timeouts {
    use std::time::{Duration, Instant};

    use super::*;

    #[tokio::test]
    async fn context_timeout_interrupts_infinite_loop() {
        let context: Arc<Context> = Arc::new(
            ContextSettings::builder()
                .timeout(Duration::from_millis(100))
                .build(),
        );
        let plugin = try_load(&context, LOOP_GUEST, InMemoryVars::default())
            .await
            .unwrap();

        for _ in 0..2 {
            let start = Instant::now();
            let result = plugin.call(context.store(), "spin");
            assert!(
                matches!(result, Err(PluginRunError::Timeout)),
                "unexpected result: {result:?}"
            );
            assert!(start.elapsed() < Duration::from_secs(10));

            // The plugin and store stay usable after a timeout.
            plugin.call(context.store(), "ok").unwrap();
        }
    }

    #[tokio::test]
    async fn manifest_timeout_interrupts_infinite_loop() {
        let context = Arc::new(Context::default());
        let plugin = try_load(
            &context,
            manifest(LOOP_GUEST, Some(100), MemoryOptions::default()),
            InMemoryVars::default(),
        )
        .await
        .unwrap();

        let result = plugin.call(context.store(), "spin");
        assert!(
            matches!(result, Err(PluginRunError::Timeout)),
            "unexpected result: {result:?}"
        );
    }

    #[tokio::test]
    async fn timeout_covers_start_function() {
        let context = Arc::new(Context::default());
        let result = try_load(
            &context,
            manifest(
                r#"(module (func $start (loop (br 0))) (start $start))"#,
                Some(100),
                MemoryOptions::default(),
            ),
            InMemoryVars::default(),
        )
        .await;
        assert!(
            matches!(result, Err(PluginLoadError::Timeout)),
            "unexpected result: {:?}",
            result.err()
        );
    }

    /// Plugin A (no timeout) calls plugin B (100 ms timeout) from a host
    /// function. B's timeout necessarily aborts A as well (they share a store);
    /// both must report a timeout instead of a generic trap, and the store must
    /// be usable afterwards.
    #[tokio::test]
    async fn nested_timeout_is_reported_as_timeout() {
        use webxtism::HostExportBuilder;

        let context = Arc::new(Context::default());
        let b = try_load(
            &context,
            manifest(LOOP_GUEST, Some(100), MemoryOptions::default()),
            InMemoryVars::default(),
        )
        .await
        .unwrap();

        let nested = Arc::new(std::sync::Mutex::new(None));
        let a = Plugin::new(
            &context,
            "a",
            r#"(module
                (import "extism:host/user" "call_b" (func $call_b))
                (func (export "run") (result i32) (call $call_b) i32.const 0)
                (func (export "ok") (result i32) i32.const 0))"#,
            [HostExportBuilder::new("call_b").function(
                |store, (b, nested): &(Arc<Plugin<&'static str>>, Arc<std::sync::Mutex<Option<String>>>)| {
                    let result = b.call(&mut *store, "spin");
                    *nested.lock().unwrap() = Some(format!("{result:?}"));
                },
                (b.clone(), nested.clone()),
            )],
            InMemoryVars::default(),
            #[cfg(feature = "wasix")]
            None,
        )
        .await
        .unwrap();

        let result = a.call(context.store(), "run");
        assert_eq!(nested.lock().unwrap().as_deref(), Some("Err(Timeout)"));
        assert!(
            matches!(result, Err(PluginRunError::Timeout)),
            "unexpected result: {result:?}"
        );

        a.call(context.store(), "ok").unwrap();
        b.call(context.store(), "ok").unwrap();
    }

    #[tokio::test]
    async fn fast_calls_are_not_affected_by_timeout() {
        let context: Arc<Context> =
            Arc::new(ContextSettings::builder().timeout(Duration::from_secs(5)).build());
        let plugin = try_load(&context, LOOP_GUEST, InMemoryVars::default())
            .await
            .unwrap();
        for _ in 0..100 {
            plugin.call(context.store(), "ok").unwrap();
        }
    }
}

#[cfg(not(all(unix, feature = "timeout")))]
#[tokio::test]
async fn timeout_without_support_is_rejected() {
    let context = Arc::new(Context::default());
    assert!(!context.supports_timeout());
    let result = try_load(
        &context,
        manifest(
            r#"(module (func (export "ok") (result i32) i32.const 0))"#,
            Some(100),
            MemoryOptions::default(),
        ),
        InMemoryVars::default(),
    )
    .await;
    assert!(
        matches!(result, Err(PluginLoadError::UnsupportedLimit("timeout"))),
        "unexpected result: {:?}",
        result.err()
    );
}

/// Tries to grow its memory by 1000 pages; returns 1 if that worked.
const GROW_GUEST: &str = r#"(module
    (memory 1)
    (func (export "grow") (result i32)
        (i32.ne (memory.grow (i32.const 1000)) (i32.const -1))))"#;

#[tokio::test]
async fn memory_grows_without_limit() {
    let context = Arc::new(Context::default());
    let plugin = try_load(&context, GROW_GUEST, InMemoryVars::default())
        .await
        .unwrap();
    assert!(matches!(
        plugin.call(context.store(), "grow"),
        Err(PluginRunError::Guest { code: 1, .. })
    ));
}

#[tokio::test]
async fn context_memory_limit_stops_growth() {
    let context: Arc<Context> = Arc::new(ContextSettings::builder().max_memory_pages(100).build());
    let plugin = try_load(&context, GROW_GUEST, InMemoryVars::default())
        .await
        .unwrap();
    plugin.call(context.store(), "grow").unwrap();
}

#[tokio::test]
async fn manifest_memory_limit_stops_growth() {
    let context = Arc::new(Context::default());
    let plugin = try_load(
        &context,
        manifest(GROW_GUEST, None, MemoryOptions::new().with_max_pages(100)),
        InMemoryVars::default(),
    )
    .await
    .unwrap();
    plugin.call(context.store(), "grow").unwrap();

    // The manifest limit only applies to that plugin.
    let unlimited = try_load(&context, GROW_GUEST, InMemoryVars::default())
        .await
        .unwrap();
    assert!(unlimited.call(context.store(), "grow").is_err());
}

#[tokio::test]
async fn memory_limit_applies_to_imported_env_memory() {
    let context = Arc::new(Context::default());
    let plugin = try_load(
        &context,
        manifest(
            r#"(module
                (import "env" "memory" (memory 1))
                (func (export "grow") (result i32)
                    (i32.ne (memory.grow (i32.const 1000)) (i32.const -1))))"#,
            None,
            MemoryOptions::new().with_max_pages(100),
        ),
        InMemoryVars::default(),
    )
    .await
    .unwrap();
    plugin.call(context.store(), "grow").unwrap();
}

#[tokio::test]
async fn memory_minimum_above_limit_fails_to_load() {
    let context = Arc::new(Context::default());
    let result = try_load(
        &context,
        manifest(
            r#"(module (memory 200))"#,
            None,
            MemoryOptions::new().with_max_pages(100),
        ),
        InMemoryVars::default(),
    )
    .await;
    assert!(
        matches!(result, Err(PluginLoadError::Instantiation(_))),
        "unexpected result: {:?}",
        result.err()
    );
}

/// `set` stores a var with key "k" and a value of `$len` bytes.
/// `remove` removes it again.
const VAR_GUEST: &str = r#"(module
    (import "extism:host/env" "alloc" (func $alloc (param i64) (result i64)))
    (import "extism:host/env" "store_u8" (func $store_u8 (param i64 i32)))
    (import "extism:host/env" "var_set" (func $var_set (param i64 i64)))
    (func $key (result i64)
        (local $key i64)
        (local.set $key (call $alloc (i64.const 1)))
        (call $store_u8 (local.get $key) (i32.const 107))
        (local.get $key))
    (func $set (param $len i64) (result i32)
        (call $var_set (call $key) (call $alloc (local.get $len)))
        i32.const 0)
    (func (export "set_small") (result i32) (call $set (i64.const 1000)))
    (func (export "set_large") (result i32) (call $set (i64.const 2000000)))
    (func (export "remove") (result i32)
        (call $var_set (call $key) (i64.const 0))
        i32.const 0))"#;

#[tokio::test]
async fn var_set_respects_default_limit() {
    let context = Arc::new(Context::default());
    let vars = Arc::new(InMemoryVars::default());
    let plugin = try_load(&context, VAR_GUEST, SharedVars(vars.clone()))
        .await
        .unwrap();

    plugin.call(context.store(), "set_small").unwrap();
    assert_eq!(vars.get_var("k").map(|v| v.len()), Some(1000));

    let result = plugin.call(context.store(), "set_large");
    assert!(
        matches!(result, Err(PluginRunError::Runtime(_))),
        "unexpected result: {result:?}"
    );
    assert_eq!(vars.get_var("k").map(|v| v.len()), Some(1000));

    plugin.call(context.store(), "remove").unwrap();
    assert_eq!(vars.get_var("k"), None);
}

#[tokio::test]
async fn vars_can_be_disabled() {
    let context = Arc::new(Context::default());
    let plugin = try_load(
        &context,
        manifest(VAR_GUEST, None, MemoryOptions::new().with_max_var_bytes(0)),
        InMemoryVars::default(),
    )
    .await
    .unwrap();
    assert!(plugin.call(context.store(), "set_small").is_err());
}

#[tokio::test]
async fn multiple_memories_are_rejected_with_memory_limit() {
    let wat = r#"(module (memory 1) (memory 1))"#;
    let context: Arc<Context> = Arc::new(ContextSettings::builder().max_memory_pages(100).build());
    let result = try_load(&context, wat, InMemoryVars::default()).await;
    assert!(
        matches!(
            result,
            Err(PluginLoadError::Instantiation(
                webxtism::PluginInstantiationError::MultipleMemories(_)
            ))
        ),
        "unexpected result: {:?}",
        result.err()
    );

    // Without a memory limit, multi-memory modules are fine.
    let context = Arc::new(Context::default());
    try_load(&context, wat, InMemoryVars::default())
        .await
        .unwrap();
}

/// `set` stores the value "v" under the empty key, `get` returns it.
const EMPTY_KEY_GUEST: &str = r#"(module
    (import "extism:host/env" "alloc" (func $alloc (param i64) (result i64)))
    (import "extism:host/env" "store_u8" (func $store_u8 (param i64 i32)))
    (import "extism:host/env" "var_set" (func $var_set (param i64 i64)))
    (func (export "set") (result i32)
        (local $value i64)
        (local.set $value (call $alloc (i64.const 1)))
        (call $store_u8 (local.get $value) (i32.const 118))
        (call $var_set (call $alloc (i64.const 0)) (local.get $value))
        i32.const 0))"#;

#[tokio::test]
async fn var_set_accepts_empty_key() {
    let context = Arc::new(Context::default());
    let vars = Arc::new(InMemoryVars::default());
    let plugin = try_load(&context, EMPTY_KEY_GUEST, SharedVars(vars.clone()))
        .await
        .unwrap();
    plugin.call(context.store(), "set").unwrap();
    assert_eq!(vars.get_var(""), Some(b"v".to_vec()));
}

struct SharedVars(Arc<InMemoryVars>);

impl PluginVars for SharedVars {
    fn get_var(&self, key: &str) -> Option<Vec<u8>> {
        self.0.get_var(key)
    }
    fn set_var(&self, key: String, value: Vec<u8>) {
        self.0.set_var(key, value)
    }
    fn remove_var(&self, key: &str) {
        self.0.remove_var(key)
    }
    fn total_size(&self) -> usize {
        self.0.total_size()
    }
}
