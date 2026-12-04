use std::sync::Arc;

use extism_convert::{FromBytes, FromBytesOwned, MemoryHandle, ToBytes};
use thiserror::Error;
use wasmer::{
    AsStoreMut, AsStoreRef, FunctionEnvMut, Instance, InstantiationError, Memory,
    MemoryAccessError, RuntimeError,
};

use crate::Context;

use super::{PluginIdentifier, PluginMetadata};

#[cfg(target_arch = "wasm32")]
thread_local! {
    static THREAD_LOCAL_MAP: std::cell::RefCell<std::collections::HashMap<usize, wasmer::Instance>> = std::cell::RefCell::new(std::collections::HashMap::new());
}

pub struct Kernel {
    #[allow(unused)]
    id: usize,
    #[cfg(not(target_arch = "wasm32"))]
    runtime: wasmer::Instance,
}

impl Kernel {
    #[allow(clippy::result_large_err)]
    pub(super) fn new(context: &Arc<Context>, id: usize) -> Result<Self, InstantiationError> {
        let mut store = context.store.write().unwrap();
        // The kernel defines its own memory and has no imports.
        let runtime = Instance::new(&mut store, &context.runtime, &wasmer::imports! {})?;

        #[cfg(target_arch = "wasm32")]
        {
            THREAD_LOCAL_MAP.with(|map| {
                map.borrow_mut().insert(id, runtime);
            });
            Ok(Self { id })
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            Ok(Self { id, runtime })
        }
    }

    // WARNING: On wasm32, this only works on the thread that created this kernel.
    // On other threads, `f` will not be called and None is returned.
    fn with_runtime<R>(&self, f: impl FnOnce(&wasmer::Instance) -> R) -> Option<R> {
        #[cfg(target_arch = "wasm32")]
        {
            THREAD_LOCAL_MAP.with(|map| map.borrow().get(&self.id).map(f))
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            Some(f(&self.runtime))
        }
    }

    pub(super) fn memory(&self) -> Result<Memory, KernelError> {
        self.with_runtime(|runtime| {
            runtime
                .exports
                .get_memory("memory")
                .cloned()
                .map_err(|err| err.into())
        })
        .unwrap_or(Err(KernelError::RuntimeNotFound))
    }

    pub(super) fn exports(&self) -> Vec<(String, wasmer::Extern)> {
        self.with_runtime(|runtime| {
            runtime
                .exports
                .iter()
                .map(|(name, f)| (name.clone(), f.clone()))
                .collect()
        })
        .unwrap_or_default()
    }

    pub fn memory_length(&self, mut store: impl AsStoreMut, offs: u64) -> Result<u64, KernelError> {
        self.with_runtime(|runtime| {
            Ok(runtime
                .exports
                .get_typed_function::<i64, i64>(&store, "length")
                .unwrap()
                .call(&mut store, offs as i64)? as u64)
        })
        .ok_or(KernelError::RuntimeNotFound)?
    }

    /// Allocate a handle large enough for the encoded Rust type and copy it into Extism memory
    pub fn memory_new<'a, T: ToBytes<'a>>(
        &self,
        mut store: impl AsStoreMut,
        t: T,
    ) -> Result<MemoryHandle, KernelError> {
        let data = t.to_bytes()?;
        let data = data.as_ref();
        if data.is_empty() {
            return Ok(MemoryHandle::null());
        }
        let handle = self.memory_alloc(&mut store, data.len() as u64)?;

        self.with_runtime::<Result<(), KernelError>>(|runtime| {
            let mem = runtime.exports.get_memory("memory")?.view(&store);

            mem.write(handle.offset, data.as_ref())?;

            Ok(())
        })
        .ok_or(KernelError::RuntimeNotFound)??;

        Ok(handle)
    }

    pub fn memory_alloc(
        &self,
        mut store: impl AsStoreMut,
        n: u64,
    ) -> Result<MemoryHandle, KernelError> {
        if n == 0 {
            return Ok(MemoryHandle {
                offset: 0,
                length: 0,
            });
        }

        let offs = self
            .with_runtime::<Result<_, RuntimeError>>(|runtime| {
                Ok(runtime
                    .exports
                    .get_typed_function::<i64, i64>(&store, "alloc")
                    .unwrap()
                    .call(&mut store, n as i64)? as u64)
            })
            .ok_or(KernelError::RuntimeNotFound)??;

        if offs == 0 {
            return Err(KernelError::OutOfMemory);
        }
        tracing::trace!("memory_alloc({}) = {}", offs, n);
        Ok(MemoryHandle {
            offset: offs,
            length: n,
        })
    }

    pub fn memory_handle(&self, store: impl AsStoreMut, offs: u64) -> Option<MemoryHandle> {
        if offs == 0 {
            return Some(MemoryHandle::null());
        }
        let len = self.memory_length(store, offs).unwrap_or_default();
        if len == 0 {
            tracing::trace!("memory handle not found: offs = {offs}",);
            return None;
        }

        tracing::trace!("memory handle found: offs = {offs}, length = {len}",);
        Some(MemoryHandle {
            offset: offs,
            length: len,
        })
    }

    /// Free a block of Extism plugin memory
    pub fn memory_free(
        &self,
        mut store: impl AsStoreMut,
        handle: MemoryHandle,
    ) -> Result<(), KernelError> {
        self.with_runtime(|runtime| {
            runtime
                .exports
                .get_typed_function::<i64, ()>(&store, "free")
                .unwrap()
                .call(&mut store, handle.offset as i64)
                .map_err(|e| e.into())
        })
        .ok_or(KernelError::RuntimeNotFound)?
    }

    pub fn memory_bytes(
        &self,
        store: impl AsStoreRef,
        handle: MemoryHandle,
    ) -> Result<Vec<u8>, KernelError> {
        // Handles can come from the guest (e.g. via `output_set`), so validate
        // the range instead of trusting it.
        let end = handle
            .offset
            .checked_add(handle.length)
            .ok_or(MemoryAccessError::Overflow)?;
        self.with_runtime(|runtime| {
            let mem = runtime.exports.get_memory("memory")?.view(&store);
            if end > mem.data_size() {
                return Err(MemoryAccessError::HeapOutOfBounds.into());
            }
            mem.copy_range_to_vec(handle.offset..end)
                .map_err(|e| e.into())
        })
        .ok_or(KernelError::RuntimeNotFound)?
    }

    pub fn memory_get<T: FromBytesOwned>(
        &self,
        store: impl AsStoreRef,
        handle: MemoryHandle,
    ) -> Result<T, extism_convert::Error> {
        let bytes = self.memory_bytes(store, handle)?;
        T::from_bytes(&bytes)
    }

    pub fn memory_string(
        &self,
        store: impl AsStoreRef,
        handle: MemoryHandle,
    ) -> Result<String, KernelError> {
        let bytes = self.memory_bytes(store, handle)?;
        Ok(String::from_utf8(bytes)?)
    }

    pub fn set_input(
        &self,
        mut store: impl AsStoreMut,
        handle: MemoryHandle,
    ) -> Result<(), KernelError> {
        self.with_runtime(|runtime| {
            runtime
                .exports
                .get_typed_function::<(i64, i64), ()>(&store, "input_set")
                .unwrap()
                .call(&mut store, handle.offset as i64, handle.length as i64)
                .map_err(|e| e.into())
        })
        .ok_or(KernelError::RuntimeNotFound)?
    }

    pub fn set_output(
        &self,
        mut store: impl AsStoreMut,
        handle: MemoryHandle,
    ) -> Result<(), KernelError> {
        self.with_runtime(|runtime| {
            runtime
                .exports
                .get_typed_function::<(i64, i64), ()>(&store, "output_set")
                .unwrap()
                .call(&mut store, handle.offset as i64, handle.length as i64)
                .map_err(|e| e.into())
        })
        .ok_or(KernelError::RuntimeNotFound)?
    }

    pub fn get_output(&self, mut store: impl AsStoreMut) -> Result<MemoryHandle, KernelError> {
        let (offset, length) = self
            .with_runtime::<Result<_, RuntimeError>>(|runtime| {
                let offset = runtime
                    .exports
                    .get_typed_function::<(), i64>(&store, "output_offset")
                    .unwrap()
                    .call(&mut store)? as u64;
                let length = runtime
                    .exports
                    .get_typed_function::<(), i64>(&store, "output_length")
                    .unwrap()
                    .call(&mut store)? as u64;
                Ok((offset, length))
            })
            .ok_or(KernelError::RuntimeNotFound)??;
        Ok(MemoryHandle { offset, length })
    }

    /// Reset the kernel: invalidates all Extism memory and clears input,
    /// output and error.
    pub fn reset(&self, mut store: impl AsStoreMut) -> Result<(), KernelError> {
        self.with_runtime(|runtime| {
            runtime
                .exports
                .get_typed_function::<(), ()>(&store, "reset")?
                .call(&mut store)
                .map_err(|e| e.into())
        })
        .ok_or(KernelError::RuntimeNotFound)?
    }

    /// Clear the error message set by the guest.
    pub fn clear_error(&self, mut store: impl AsStoreMut) -> Result<(), KernelError> {
        self.with_runtime(|runtime| {
            runtime
                .exports
                .get_typed_function::<i64, ()>(&store, "error_set")?
                .call(&mut store, 0)
                .map_err(|e| e.into())
        })
        .ok_or(KernelError::RuntimeNotFound)?
    }

    /// Get the error message the guest set via `error_set`, if any.
    pub fn get_error(&self, mut store: impl AsStoreMut) -> Result<Option<String>, KernelError> {
        let offset = self
            .with_runtime::<Result<_, KernelError>>(|runtime| {
                Ok(runtime
                    .exports
                    .get_typed_function::<(), i64>(&store, "error_get")?
                    .call(&mut store)? as u64)
            })
            .ok_or(KernelError::RuntimeNotFound)??;
        if offset == 0 {
            return Ok(None);
        }
        let Some(handle) = self.memory_handle(&mut store, offset) else {
            return Ok(None);
        };
        let bytes = self.memory_bytes(&store, handle)?;
        Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
    }

    pub fn get_input(&self, mut store: impl AsStoreMut) -> Result<MemoryHandle, KernelError> {
        let (offset, length) = self
            .with_runtime::<Result<_, RuntimeError>>(|runtime| {
                let offset = runtime
                    .exports
                    .get_typed_function::<(), i64>(&store, "input_offset")
                    .unwrap()
                    .call(&mut store)? as u64;
                let length = runtime
                    .exports
                    .get_typed_function::<(), i64>(&store, "input_length")
                    .unwrap()
                    .call(&mut store)? as u64;
                Ok((offset, length))
            })
            .ok_or(KernelError::RuntimeNotFound)??;
        Ok(MemoryHandle { offset, length })
    }

    fn log(
        &self,
        mut store: impl AsStoreMut,
        level: tracing::Level,
        id: impl AsRef<str>,
        text: i64,
    ) {
        let span = tracing::span!(tracing::Level::TRACE, "log", plugin = id.as_ref());
        let _enter = span.enter();

        let Some(handle) = self.memory_handle(&mut store, text as _) else {
            return;
        };
        let text = match self.memory_string(&store, handle) {
            Ok(text) => text,
            Err(err) => {
                tracing::error!("Memory access error: {err}");
                return;
            }
        };

        match level {
            tracing::Level::TRACE => tracing::trace!("{text}"),
            tracing::Level::DEBUG => tracing::debug!("{text}"),
            tracing::Level::INFO => tracing::info!("{text}"),
            tracing::Level::WARN => tracing::warn!("{text}"),
            tracing::Level::ERROR => tracing::error!("{text}"),
        }

        if let Err(err) = self.memory_free(store, handle) {
            tracing::error!("Failed freeing extism memory: {err:?}");
        }
    }

    pub(super) fn log_warn<ID: PluginIdentifier>(
        mut env: FunctionEnvMut<(Arc<Self>, Arc<PluginMetadata<ID>>)>,
        text: i64,
    ) {
        let ((plugin, metadata), store) = env.data_and_store_mut();
        plugin.log(store, tracing::Level::WARN, &metadata.id, text);
    }
    pub(super) fn log_info<ID: PluginIdentifier>(
        mut env: FunctionEnvMut<(Arc<Self>, Arc<PluginMetadata<ID>>)>,
        text: i64,
    ) {
        let ((plugin, metadata), store) = env.data_and_store_mut();
        plugin.log(store, tracing::Level::INFO, &metadata.id, text);
    }
    pub(super) fn log_debug<ID: PluginIdentifier>(
        mut env: FunctionEnvMut<(Arc<Self>, Arc<PluginMetadata<ID>>)>,
        text: i64,
    ) {
        let ((plugin, metadata), store) = env.data_and_store_mut();
        plugin.log(store, tracing::Level::DEBUG, &metadata.id, text);
    }
    pub(super) fn log_error<ID: PluginIdentifier>(
        mut env: FunctionEnvMut<(Arc<Self>, Arc<PluginMetadata<ID>>)>,
        text: i64,
    ) {
        let ((plugin, metadata), store) = env.data_and_store_mut();
        plugin.log(store, tracing::Level::ERROR, &metadata.id, text);
    }
    pub(super) fn log_trace<ID: PluginIdentifier>(
        mut env: FunctionEnvMut<(Arc<Self>, Arc<PluginMetadata<ID>>)>,
        text: i64,
    ) {
        let ((plugin, metadata), store) = env.data_and_store_mut();
        plugin.log(store, tracing::Level::TRACE, &metadata.id, text);
    }
    pub(super) fn get_log_level() -> i32 {
        let level = tracing::level_filters::LevelFilter::current();
        if level == tracing::level_filters::LevelFilter::OFF {
            i32::MAX
        } else {
            log_level_to_int(level.into_level().unwrap_or(tracing::Level::ERROR))
        }
    }

    /// Get a configuration value
    /// Params: i64 (offset)
    /// Returns: i64 (offset)
    /// **Note**: this function takes ownership of the handle passed in
    /// the caller should not `free` this value
    pub(super) fn config_get<ID: PluginIdentifier>(
        mut env: FunctionEnvMut<(Arc<Self>, Arc<PluginMetadata<ID>>)>,
        key: i64,
    ) -> i64 {
        let ((context, metadata), mut store) = env.data_and_store_mut();
        let span = tracing::span!(
            tracing::Level::TRACE,
            "config_get",
            plugin = metadata.id.as_ref()
        );
        let _enter = span.enter();

        let Some(handle) = context.memory_handle(&mut store, key as _) else {
            tracing::warn!("Memory handle not found: {key}");
            return 0;
        };
        let key = match context.memory_string(&mut store, handle) {
            Ok(text) => text,
            Err(err) => {
                tracing::error!("Memory access error: {err}");
                return 0;
            }
        };
        if let Err(err) = context.memory_free(&mut store, handle) {
            tracing::error!("Failed freeing extism memory: {err:?}");
        }

        let Some(value) = metadata.config.get(&key) else {
            tracing::warn!("Config key not found: {key}");
            return 0;
        };

        let handle = match context.memory_new(store, value.as_bytes()) {
            Ok(handle) => handle,
            Err(err) => {
                tracing::error!("Memory access error: {err}");
                return 0;
            }
        };

        handle.offset as i64
    }

    /// Get a variable
    /// Params: i64 (offset)
    /// Returns: i64 (offset)
    /// **Note**: this function takes ownership of the handle passed in
    /// the caller should not `free` this value, but the return value
    /// will need to be freed
    pub(super) fn var_get<ID: PluginIdentifier>(
        mut env: FunctionEnvMut<(Arc<Self>, Arc<PluginMetadata<ID>>)>,
        key: i64,
    ) -> i64 {
        let ((context, metadata), mut store) = env.data_and_store_mut();
        let span = tracing::span!(
            tracing::Level::TRACE,
            "var_get",
            plugin = metadata.id.as_ref()
        );
        let _enter = span.enter();

        let Some(handle) = context.memory_handle(&mut store, key as _) else {
            tracing::warn!("Memory handle not found: {key}");
            return 0;
        };
        let key = match context.memory_string(&mut store, handle) {
            Ok(text) => text,
            Err(err) => {
                tracing::error!("Memory access error: {err}");
                return 0;
            }
        };
        if let Err(err) = context.memory_free(&mut store, handle) {
            tracing::error!("Failed freeing extism memory: {err:?}");
        }

        let Some(entry) = metadata.vars.get_var(&key) else {
            tracing::warn!("Var key not found: {key}");
            return 0;
        };

        let handle = match context.memory_new(store, entry) {
            Ok(handle) => handle,
            Err(err) => {
                tracing::error!("Memory access error: {err}");
                return 0;
            }
        };

        handle.offset as i64
    }

    /// Set a variable, if the value offset is 0 then the provided key will be removed
    /// Params: i64 (key offset), i64 (value offset)
    /// Returns: none
    /// **Note**: this function takes ownership of the handles passed in
    /// the caller should not `free` these values
    pub(super) fn var_set<ID: PluginIdentifier>(
        mut env: FunctionEnvMut<(Arc<Self>, Arc<PluginMetadata<ID>>)>,
        key: i64,
        value: i64,
    ) -> Result<(), RuntimeError> {
        let ((context, metadata), mut store) = env.data_and_store_mut();
        let span = tracing::span!(
            tracing::Level::TRACE,
            "var_set",
            plugin = metadata.id.as_ref()
        );
        let _enter = span.enter();

        // Offset 0 is the null handle, i.e. the empty string.
        let key_handle = context.memory_handle(&mut store, key as u64);
        let value_handle = if value == 0 {
            None
        } else {
            context.memory_handle(&mut store, value as u64)
        };

        let result = (|| {
            if metadata.max_var_bytes == 0 {
                return Err("Vars are disabled by this host".to_owned());
            }
            let key_handle = key_handle.ok_or_else(|| format!("Invalid var key handle: {key}"))?;
            let key = context
                .memory_string(&store, key_handle)
                .map_err(|err| format!("Failed to read var key: {err}"))?;
            if value == 0 {
                metadata.vars.remove_var(&key);
                return Ok(());
            }
            let value_handle =
                value_handle.ok_or_else(|| format!("Invalid var value handle: {value}"))?;

            let replaced = metadata
                .vars
                .get_var(&key)
                .map_or(0, |old| key.len() + old.len());
            let size = metadata
                .vars
                .total_size()
                .saturating_sub(replaced)
                .saturating_add(key.len())
                .saturating_add(value_handle.length as usize);
            if size as u64 > metadata.max_var_bytes {
                return Err("Variable store is full".to_owned());
            }

            let value = context
                .memory_bytes(&store, value_handle)
                .map_err(|err| format!("Failed to read var value: {err}"))?;
            metadata.vars.set_var(key, value);
            Ok(())
        })();

        for handle in [key_handle, value_handle].into_iter().flatten() {
            if handle.offset != 0 {
                if let Err(err) = context.memory_free(&mut store, handle) {
                    tracing::error!("Failed freeing extism memory: {err:?}");
                }
            }
        }

        result.map_err(|err| {
            tracing::warn!("{err}");
            RuntimeError::new(err)
        })
    }

    /// Make an HTTP request
    /// Params: i64 (offset to JSON encoded HttpRequest), i64 (offset to body or 0)
    /// Returns: i64 (offset)
    /// **Note**: this function takes ownership of the handles passed in
    /// the caller should not `free` these values, the result will need to
    /// be freed.
    ///
    /// HTTP is not supported by this runtime, so this always traps (like
    /// upstream Extism does when HTTP is disabled).
    pub(super) fn http_request<ID: PluginIdentifier>(
        mut env: FunctionEnvMut<(Arc<Self>, Arc<PluginMetadata<ID>>)>,
        request: i64,
        body: i64,
    ) -> Result<i64, RuntimeError> {
        let ((context, metadata), mut store) = env.data_and_store_mut();
        for offset in [request, body] {
            if offset == 0 {
                continue;
            }
            if let Some(handle) = context.memory_handle(&mut store, offset as u64) {
                if let Err(err) = context.memory_free(&mut store, handle) {
                    tracing::error!("Failed freeing extism memory: {err:?}");
                }
            }
        }
        tracing::warn!(
            plugin = metadata.id.as_ref(),
            "Plugin attempted an HTTP request, which is not supported"
        );
        Err(RuntimeError::new(
            "http_request is not supported by this host",
        ))
    }

    /// Get the status code of the last HTTP request
    /// Params: none
    /// Returns: i32 (status code)
    ///
    /// Always 0, since no HTTP request can ever have been made.
    pub(super) fn http_status_code() -> i32 {
        0
    }

    /// Get the HTTP response headers from the last HTTP request
    /// Params: none
    /// Returns: i64 (offset)
    ///
    /// Always 0 (no headers), since no HTTP request can ever have been made.
    pub(super) fn http_headers() -> i64 {
        0
    }
}

#[cfg(target_arch = "wasm32")]
impl Drop for Kernel {
    fn drop(&mut self) {
        THREAD_LOCAL_MAP.with(|map| {
            map.borrow_mut().remove(&self.id);
        });
    }
}

#[derive(Debug, Error)]
pub enum KernelError {
    #[error("Out of memory")]
    OutOfMemory,
    #[error("Memory access")]
    MemoryAccess(#[from] MemoryAccessError),
    #[error("Runtime: {0}")]
    Runtime(#[from] RuntimeError),
    #[error("Extism: {0}")]
    Extism(#[from] extism_convert::Error),
    #[error("Runtime not found")]
    RuntimeNotFound,
    #[error("UTF8 conversion failed: {0}")]
    FromUtf8Error(#[from] std::string::FromUtf8Error),
    #[error("Export: {0}")]
    Export(#[from] wasmer::ExportError),
}

/// Convert log level to integer
const fn log_level_to_int(level: tracing::Level) -> i32 {
    match level {
        tracing::Level::TRACE => 0,
        tracing::Level::DEBUG => 1,
        tracing::Level::INFO => 2,
        tracing::Level::WARN => 3,
        tracing::Level::ERROR => 4,
    }
}
