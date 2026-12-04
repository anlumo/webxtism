//! A misbehaving guest must produce an `Err`, never a host panic.

use std::sync::Arc;

use webxtism::{Context, InMemoryVars, Plugin, PluginRunError};

async fn load(context: &Arc<Context>, wat: &str) -> Arc<Plugin<&'static str>> {
    Plugin::new(
        context,
        "test",
        wat.as_bytes(),
        [],
        InMemoryVars::default(),
        #[cfg(feature = "wasix")]
        None,
    )
    .await
    .expect("plugin should load")
}

#[tokio::test]
async fn nonzero_return_code_is_an_error() {
    let context = Arc::new(Context::default());
    let plugin = load(
        &context,
        r#"(module (func (export "run") (result i32) i32.const 1))"#,
    )
    .await;

    for _ in 0..2 {
        let result = plugin.call(context.store(), "run");
        assert!(
            matches!(
                result,
                Err(PluginRunError::Guest {
                    code: 1,
                    message: None
                })
            ),
            "unexpected result: {result:?}"
        );
    }
}

#[tokio::test]
async fn nonzero_return_code_variants_are_errors() {
    let context = Arc::new(Context::default());
    let plugin = load(
        &context,
        r#"(module (func (export "run") (result i32) i32.const -7))"#,
    )
    .await;

    assert!(matches!(
        plugin.call_in(context.store(), "run", "input"),
        Err(PluginRunError::Guest { code: -7, .. })
    ));
    assert!(matches!(
        plugin.call_out::<Vec<u8>>(context.store(), "run"),
        Err(PluginRunError::Guest { code: -7, .. })
    ));
    assert!(matches!(
        plugin.call_in_out::<_, Vec<u8>>(context.store(), "run", "input"),
        Err(PluginRunError::Guest { code: -7, .. })
    ));
}

/// The guest stores "boom" in kernel memory, sets it as the error and fails.
const ERROR_MESSAGE_GUEST: &str = r#"(module
    (import "extism:host/env" "alloc" (func $alloc (param i64) (result i64)))
    (import "extism:host/env" "store_u8" (func $store_u8 (param i64 i32)))
    (import "extism:host/env" "error_set" (func $error_set (param i64)))
    (func (export "fail") (result i32)
        (local $msg i64)
        (local.set $msg (call $alloc (i64.const 4)))
        (call $store_u8 (local.get $msg) (i32.const 98))
        (call $store_u8 (i64.add (local.get $msg) (i64.const 1)) (i32.const 111))
        (call $store_u8 (i64.add (local.get $msg) (i64.const 2)) (i32.const 111))
        (call $store_u8 (i64.add (local.get $msg) (i64.const 3)) (i32.const 109))
        (call $error_set (local.get $msg))
        i32.const 1)
    (func (export "ok") (result i32) i32.const 0))"#;

#[tokio::test]
async fn guest_error_message_is_reported_and_cleared() {
    let context = Arc::new(Context::default());
    let plugin = load(&context, ERROR_MESSAGE_GUEST).await;

    let result = plugin.call(context.store(), "fail");
    match result {
        Err(PluginRunError::Guest { code: 1, message }) => {
            assert_eq!(message.as_deref(), Some("boom"));
        }
        other => panic!("unexpected result: {other:?}"),
    }
    assert_eq!(
        format!("{}", plugin.call(context.store(), "fail").unwrap_err()),
        "Plugin returned error code 1: boom"
    );

    // The error must not leak into the next call.
    plugin
        .call(context.store(), "ok")
        .expect("a successful call after a failed one must succeed");
}

#[tokio::test]
async fn http_request_traps_instead_of_panicking() {
    let context = Arc::new(Context::default());
    let plugin = load(
        &context,
        r#"(module
            (import "extism:host/env" "http_request" (func $http_request (param i64 i64) (result i64)))
            (func (export "run") (result i32)
                (drop (call $http_request (i64.const 0) (i64.const 0)))
                i32.const 0))"#,
    )
    .await;

    let result = plugin.call(context.store(), "run");
    match result {
        Err(PluginRunError::Runtime(err)) => {
            assert!(err.message().contains("not supported"), "{err}");
        }
        other => panic!("unexpected result: {other:?}"),
    }
}

#[tokio::test]
async fn http_status_and_headers_match_upstream_signatures() {
    let context = Arc::new(Context::default());
    let plugin = load(
        &context,
        r#"(module
            (import "extism:host/env" "http_status_code" (func $status (result i32)))
            (import "extism:host/env" "http_headers" (func $headers (result i64)))
            (func (export "run") (result i32)
                (i32.or
                    (call $status)
                    (i32.wrap_i64 (call $headers)))))"#,
    )
    .await;

    plugin
        .call(context.store(), "run")
        .expect("no request was made, so status and headers are 0");
}

#[tokio::test]
async fn bogus_output_handle_is_an_error() {
    let context = Arc::new(Context::default());
    let plugin = load(
        &context,
        r#"(module
            (import "extism:host/env" "output_set" (func $output_set (param i64 i64)))
            (func (export "overflow") (result i32)
                (call $output_set (i64.const -1) (i64.const 16))
                i32.const 0)
            (func (export "out_of_bounds") (result i32)
                (call $output_set (i64.const 1024) (i64.const 0x7fffffffffff))
                i32.const 0))"#,
    )
    .await;

    // The kernel may sanitize the handle itself (yielding no output); what
    // must never happen is a host panic or reading outside guest memory.
    for export in ["overflow", "out_of_bounds"] {
        let result = plugin.call_out::<Vec<u8>>(context.store(), export);
        assert!(
            result.as_ref().map_or(true, |output| output.is_empty()),
            "{export}: unexpected result {result:?}"
        );
    }
}
