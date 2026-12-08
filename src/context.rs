use std::{sync::RwLock, time::Duration};

use typed_builder::TypedBuilder;
use wasmer::{AsStoreMut, Module, Store};

use crate::timeout;

const RUNTIME: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/extism-runtime.wasm"));

const DEFAULT_FETCH_TIMEOUT: Duration = Duration::from_secs(60);

pub struct Context {
    pub(crate) store: RwLock<Store>,
    pub(crate) runtime: Module,
    pub(crate) timeout: Option<Duration>,
    pub(crate) max_memory_pages: Option<u32>,
    pub(crate) fetch_timeout: Duration,
    pub(crate) interrupter: Option<timeout::Interrupter>,
    pub(crate) memory_limits_supported: bool,
    /// Identifies the store for nested-call bookkeeping of timeouts.
    pub(crate) store_key: usize,
}

impl Default for Context {
    fn default() -> Self {
        ContextSettings::builder().build()
    }
}

impl Context {
    pub fn store(&self) -> std::sync::RwLockWriteGuard<'_, wasmer::Store> {
        self.store.write().unwrap()
    }

    /// Whether wall-clock timeouts can be enforced in this context.
    ///
    /// Timeouts are only available with wasmer's native (`sys`) engine on Unix
    /// platforms with the `timeout` cargo feature enabled. Requesting a timeout
    /// otherwise makes [`crate::Plugin::new`] fail with
    /// [`crate::PluginLoadError::UnsupportedLimit`].
    pub fn supports_timeout(&self) -> bool {
        self.interrupter.is_some()
    }

    /// Whether memory limits can be enforced in this context (wasmer's native
    /// `sys` engine only; on the web, the browser owns the linear memories).
    pub fn supports_memory_limits(&self) -> bool {
        self.memory_limits_supported
    }
}

#[derive(TypedBuilder)]
#[builder(build_method(into = Context))]
pub struct ContextSettings {
    #[builder(default, setter(strip_option))]
    engine: Option<wasmer::Engine>,
    /// Default wall-clock limit for every guest invocation (plugin
    /// instantiation including start functions, and each `Plugin::call*`).
    /// A manifest's `timeout_ms` overrides it for that plugin.
    ///
    /// Defaults to no limit. Requires the `timeout` cargo feature; see
    /// [`Context::supports_timeout`].
    #[builder(default, setter(strip_option))]
    timeout: Option<Duration>,
    /// Maximum size, in 64 KiB wasm pages, of every linear memory created in
    /// this context (guest memories as well as the Extism kernel memory, which
    /// needs at least 16 pages). A manifest's `memory.max_pages` can only lower
    /// it for that plugin. While a limit is in effect, each plugin module may
    /// have at most one memory.
    ///
    /// Defaults to no limit beyond what wasm itself allows. See
    /// [`Context::supports_memory_limits`].
    #[builder(default, setter(strip_option))]
    max_memory_pages: Option<u32>,
    /// Time limit for downloading a plugin module referenced by URL in a
    /// manifest, from connecting until the whole body has been received.
    ///
    /// Defaults to 60 seconds.
    #[builder(default = DEFAULT_FETCH_TIMEOUT)]
    fetch_timeout: Duration,
}

impl From<ContextSettings> for Context {
    fn from(builder: ContextSettings) -> Self {
        #[allow(unused_mut)]
        let mut engine = builder.engine.unwrap_or_default();
        // Limits rely on wasmer's native (`sys`) engine; other engines (e.g.
        // V8 enabled by a downstream crate) are used as-is, without limits.
        #[cfg(not(target_arch = "wasm32"))]
        let is_sys = engine.is_sys();
        #[cfg(target_arch = "wasm32")]
        let is_sys = false;
        #[cfg(not(target_arch = "wasm32"))]
        if is_sys {
            crate::limits::LimitingTunables::install(&mut engine, builder.max_memory_pages);
        }

        let mut store = Store::new(engine);
        let interrupter = if is_sys {
            timeout::interrupter(&store)
        } else {
            None
        };
        let store_key = store.objects_mut().id().as_raw().get();

        let runtime = Module::new(&store, RUNTIME).unwrap();

        Self {
            store: RwLock::new(store),
            runtime,
            timeout: builder.timeout,
            max_memory_pages: builder.max_memory_pages,
            fetch_timeout: builder.fetch_timeout,
            interrupter,
            memory_limits_supported: is_sys,
            store_key,
        }
    }
}
