//! Manifest loading: integrity checks and download limits.

use std::{sync::Arc, time::Duration};

use extism_manifest::{HttpRequest, Manifest, Wasm, WasmMetadata};
use sha2::{Digest, Sha256};
use webxtism::{Context, ContextSettings, InMemoryVars, Plugin, PluginLoadError};

const GUEST: &str = r#"(module (func (export "run") (result i32) i32.const 0))"#;

async fn load(
    context: &Arc<Context>,
    manifest: Manifest,
) -> Result<Arc<Plugin<&'static str>>, PluginLoadError> {
    Plugin::new(
        context,
        "test",
        manifest,
        [],
        InMemoryVars::default(),
        #[cfg(feature = "wasix")]
        None,
    )
    .await
}

fn with_hash(hash: &str) -> Manifest {
    Manifest::new([Wasm::Data {
        data: GUEST.as_bytes().to_vec(),
        meta: WasmMetadata {
            name: None,
            hash: Some(hash.to_owned()),
        },
    }])
}

#[tokio::test]
async fn matching_hash_loads() {
    let hash: String = Sha256::digest(GUEST.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let context = Arc::new(Context::default());
    let plugin = load(&context, with_hash(&hash)).await.unwrap();
    plugin.call(context.store(), "run").unwrap();
    load(&context, with_hash(&hash.to_uppercase())).await.unwrap();
}

#[tokio::test]
async fn hash_mismatch_is_rejected() {
    let context = Arc::new(Context::default());
    let result = load(&context, with_hash(&"0".repeat(64))).await;
    assert!(
        matches!(result, Err(PluginLoadError::HashMismatch { .. })),
        "unexpected result: {:?}",
        result.err()
    );
}

#[tokio::test]
async fn stalled_download_times_out() {
    // A server that accepts connections but never answers.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let _connections: Vec<_> = listener.incoming().collect();
    });

    let context: Arc<Context> = Arc::new(
        ContextSettings::builder()
            .fetch_timeout(Duration::from_millis(300))
            .build(),
    );
    let manifest = Manifest::new([Wasm::Url {
        req: HttpRequest::new(format!("http://{address}/plugin.wasm")),
        meta: WasmMetadata::default(),
    }]);
    let result = tokio::time::timeout(Duration::from_secs(10), load(&context, manifest))
        .await
        .expect("the fetch timeout must end the download");
    assert!(
        matches!(&result, Err(PluginLoadError::ReqwestError(err)) if err.is_timeout()),
        "unexpected result: {:?}",
        result.err()
    );
}
