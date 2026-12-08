use std::{
    collections::BTreeMap,
    str::FromStr,
    sync::{atomic::AtomicUsize, Arc},
    time::Duration,
};

use extism_convert::{FromBytesOwned, ToBytes};
use extism_manifest::{Manifest, Wasm, WasmMetadata};
use reqwest::{header::HeaderValue, Method};
use thiserror::Error;
use tracing::Level;
use vars::PluginVars;
use wasmer::{
    AsStoreMut, CompileError, ExportError, Extern, ExternType, Function, FunctionEnv, Imports,
    Instance, InstantiationError, Memory, Module, RuntimeError,
};

pub mod kernel;
pub mod vars;

use crate::{
    function::HostExportBuilderWithFunction,
    timeout::{self, TimeoutGuard},
    Context, WasmInput, EXTISM_ENV_MODULE,
};
use kernel::Kernel;

pub trait PluginIdentifier: AsRef<str> + Send + Sync + 'static {}
impl<T> PluginIdentifier for T where T: AsRef<str> + Send + Sync + 'static {}

const DEFAULT_MODULE_NAME: &str = "main";

/// Default for the manifest's `memory.max_var_bytes` (same as upstream Extism).
const DEFAULT_MAX_VAR_BYTES: u64 = 1024 * 1024;

static PLUGIN_COUNTER: AtomicUsize = AtomicUsize::new(0);

#[cfg(target_arch = "wasm32")]
thread_local! {
    static THREAD_LOCAL_MAP: std::cell::RefCell<std::collections::HashMap<usize, BTreeMap<String, Instance>>> = std::cell::RefCell::new(std::collections::HashMap::new());
}

fn new_plugin_id() -> usize {
    PLUGIN_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

pub struct Plugin<ID> {
    #[allow(unused)]
    id: usize,
    modules: BTreeMap<String, Module>,
    metadata: Arc<PluginMetadata<ID>>,
    kernel: Arc<Kernel>,
    #[cfg(not(target_arch = "wasm32"))]
    instances: std::sync::OnceLock<BTreeMap<String, Instance>>,
    timeout: Option<Duration>,
    interrupter: Option<timeout::Interrupter>,
    store_key: usize,
}

/// Limits requested by a manifest.
#[derive(Default)]
struct ManifestLimits {
    timeout: Option<Duration>,
    max_pages: Option<u32>,
    max_var_bytes: Option<u64>,
}

impl ManifestLimits {
    fn from_manifest(manifest: &Manifest) -> Self {
        Self {
            timeout: manifest.timeout_ms.map(Duration::from_millis),
            max_pages: manifest.memory.max_pages,
            max_var_bytes: manifest.memory.max_var_bytes,
        }
    }
}

impl<ID: PluginIdentifier> Plugin<ID> {
    /// Load and instantiate a plugin.
    ///
    /// Limits: the plugin's wall-clock timeout is the manifest's `timeout_ms`,
    /// falling back to [`crate::ContextSettings`]'s `timeout`. It applies to
    /// instantiation (including start functions) and to every call. The
    /// maximum size of each linear memory is the smaller of the manifest's
    /// `memory.max_pages` and the context's `max_memory_pages`. Variables are
    /// limited to the manifest's `memory.max_var_bytes` (1 MiB by default, 0
    /// disables them). Requesting a limit that cannot be enforced on this
    /// platform fails with [`PluginLoadError::UnsupportedLimit`].
    ///
    /// HTTP requests from the plugin are not supported and trap.
    pub async fn new<'a>(
        context: &Arc<Context>,
        id: ID,
        input: impl Into<WasmInput<'a>>,
        imports: impl IntoIterator<Item = HostExportBuilderWithFunction<ID>>,
        vars: impl PluginVars,
        #[cfg(feature = "wasix")] mut wasix: Option<&mut wasmer_wasix::WasiFunctionEnv>,
    ) -> Result<Arc<Self>, PluginLoadError> {
        let plugin_id = new_plugin_id();

        let (modules, config, limits) = match input.into() {
            WasmInput::Data(data) => {
                let store = context.store.read().unwrap();
                let mut module = Module::new(&store, data)?;
                module.set_name(DEFAULT_MODULE_NAME);

                (
                    BTreeMap::from([(DEFAULT_MODULE_NAME.to_owned(), module)]),
                    Default::default(),
                    ManifestLimits::default(),
                )
            }
            WasmInput::Manifest(manifest) => {
                let modules = Self::load_manifest(context, &manifest).await?;
                let limits = ManifestLimits::from_manifest(&manifest);
                let config = match manifest {
                    std::borrow::Cow::Borrowed(manifest) => manifest.config.clone(),
                    std::borrow::Cow::Owned(manifest) => manifest.config,
                };
                (modules, config, limits)
            }
            WasmInput::Modules(modules) => (
                modules
                    .into_iter()
                    .map(|(name, module)| {
                        (
                            name.unwrap_or_else(|| DEFAULT_MODULE_NAME.to_owned()),
                            module,
                        )
                    })
                    .collect(),
                Default::default(),
                ManifestLimits::default(),
            ),
        };

        let timeout = limits.timeout.or(context.timeout);
        if timeout.is_some() && context.interrupter.is_none() {
            return Err(PluginLoadError::UnsupportedLimit("timeout"));
        }
        let memory_limited = limits.max_pages.is_some() || context.max_memory_pages.is_some();
        if memory_limited {
            if !context.supports_memory_limits() {
                return Err(PluginLoadError::UnsupportedLimit("memory limit"));
            }
            // Limits apply per memory, so a module with several memories could
            // use a multiple of the limit. Extism plugins use a single memory.
            #[cfg(not(target_arch = "wasm32"))]
            for (name, module) in &modules {
                if module.info().memories.len() > 1 {
                    return Err(PluginInstantiationError::MultipleMemories(name.clone()).into());
                }
            }
        }
        let metadata = Arc::new(PluginMetadata {
            id,
            config,
            vars: Arc::new(vars),
            max_var_bytes: limits.max_var_bytes.unwrap_or(DEFAULT_MAX_VAR_BYTES),
        });

        // Everything below may run guest code (start functions, WASI
        // initialization) and creates the linear memories.
        #[cfg(not(target_arch = "wasm32"))]
        let _memory_limit = crate::limits::MemoryLimitScope::enter(limits.max_pages);
        let guard = TimeoutGuard::arm(context.store_key, context.interrupter.as_ref(), timeout);
        let result = Self::instantiate(
            context,
            plugin_id,
            modules,
            metadata,
            timeout,
            imports,
            #[cfg(feature = "wasix")]
            &mut wasix,
        );
        if guard.finish() && result.is_err() {
            return Err(PluginLoadError::Timeout);
        }
        result
    }

    fn instantiate(
        context: &Arc<Context>,
        plugin_id: usize,
        modules: BTreeMap<String, Module>,
        metadata: Arc<PluginMetadata<ID>>,
        timeout: Option<Duration>,
        imports: impl IntoIterator<Item = HostExportBuilderWithFunction<ID>>,
        #[cfg(feature = "wasix")] wasix: &mut Option<&mut wasmer_wasix::WasiFunctionEnv>,
    ) -> Result<Arc<Self>, PluginLoadError> {
        let kernel = Arc::new(
            Kernel::new(context, plugin_id).map_err(PluginInstantiationError::Wasmer)?,
        );

        #[cfg(target_arch = "wasm32")]
        let instance = Arc::new(Self {
            id: plugin_id,
            modules,
            metadata,
            kernel,
            timeout,
            interrupter: context.interrupter.clone(),
            store_key: context.store_key,
        });
        #[cfg(not(target_arch = "wasm32"))]
        let instance = Arc::new(Self {
            id: plugin_id,
            modules,
            metadata,
            kernel,
            instances: std::sync::OnceLock::new(),
            timeout,
            interrupter: context.interrupter.clone(),
            store_key: context.store_key,
        });

        let external_imports = imports
            .into_iter()
            .map(|e| {
                (
                    (e.get_namespace().to_owned(), e.name.clone()),
                    e.build(context, &instance),
                )
            })
            .chain(
                Self::host_env(context, &instance.kernel, instance.metadata.clone())
                    .into_iter()
                    .map(|(name, external)| ((EXTISM_ENV_MODULE.to_owned(), name), external)),
            )
            .collect();
        let mut instances = BTreeMap::new();
        for (name, module) in instance.modules.iter() {
            #[cfg(feature = "wasix")]
            Self::instantiate_module(
                context,
                name,
                module,
                &mut instances,
                &instance.modules,
                &external_imports,
                &[],
                wasix,
            )?;
            #[cfg(not(feature = "wasix"))]
            Self::instantiate_module(
                context,
                name,
                module,
                &mut instances,
                &instance.modules,
                &external_imports,
                &[],
            )?;
        }
        #[cfg(target_arch = "wasm32")]
        {
            THREAD_LOCAL_MAP.with(|map| {
                map.borrow_mut().insert(plugin_id, instances);
            });
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            instance.instances.set(instances).unwrap();
        }
        Ok(instance)
    }

    #[cfg(feature = "serialize")]
    /// Deserialize a plugin from a deserializer.
    ///
    /// This function is intended to be used with a deserializer that
    /// deserializes a `BTreeMap` of module names to `Vec<u8>`, as generated
    /// when serializing a Plugin via serde. For example, you can use
    /// the `serde_cbor` crate to deserialize a CBOR-encoded plugin.
    /// serde_json will not work due to JSON not supporting binary data.
    ///
    /// The deserialized plugin will be instantiated just like with a
    /// call to [`Plugin::new`].
    ///
    /// # Errors
    ///
    /// This function will return an error if the deserialization fails,
    /// or if the plugin cannot be instantiated.
    ///
    /// # Safety
    ///
    /// This function loads executable code into memory. You must trust
    /// the loaded bytes to be valid for the chosen engine and for the
    /// host CPU architecture.
    pub async unsafe fn deserialize<'de, D: serde::Deserializer<'de>>(
        context: &'de Arc<Context>,
        id: ID,
        input: D,
        imports: impl IntoIterator<Item = HostExportBuilderWithFunction<ID>>,
        vars: impl PluginVars,
        #[cfg(feature = "wasix")] wasix: Option<&mut wasmer_wasix::WasiFunctionEnv>,
    ) -> Result<Arc<Self>, PluginDeserializeError> {
        let modules = input
            .deserialize_map(PluginModuleVisitor {
                engine: context.store.read().unwrap(),
            })
            .map_err(|_| PluginDeserializeError::Deserialize)?;

        Ok(Self::new(
            context,
            id,
            WasmInput::Modules(modules),
            imports,
            vars,
            #[cfg(feature = "wasix")]
            wasix,
        )
        .await?)
    }

    pub fn kernel(&self) -> &Arc<Kernel> {
        &self.kernel
    }

    pub fn id(&self) -> &ID {
        &self.metadata.id
    }

    // WARNING: On wasm32, this only works on the thread that created this plugin.
    fn with_instances<R>(
        &self,
        f: impl FnOnce(&BTreeMap<String, Instance>) -> R,
    ) -> Result<R, PluginRunError> {
        #[cfg(target_arch = "wasm32")]
        {
            THREAD_LOCAL_MAP.with(|map| {
                let plugins = map.borrow();
                let Some(instances) = plugins.get(&self.id) else {
                    return Err(PluginRunError::PluginNotFound);
                };
                Ok(f(instances))
            })
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            Ok(f(self.instances.get().unwrap()))
        }
    }

    #[allow(clippy::result_large_err, clippy::too_many_arguments)]
    fn instantiate_module(
        context: &Context,
        name: &str,
        module: &Module,
        loaded: &mut BTreeMap<String, Instance>,
        all_modules: &BTreeMap<String, Module>,
        external_imports: &BTreeMap<(String, String), Extern>,
        dependency_tree: &[&str],
        #[cfg(feature = "wasix")] wasix: &mut Option<&mut wasmer_wasix::WasiFunctionEnv>,
    ) -> Result<(), PluginInstantiationError> {
        if loaded.contains_key(name) {
            return Ok(());
        }
        if dependency_tree.contains(&name) {
            return Err(PluginInstantiationError::CyclicDependency);
        }

        #[cfg(feature = "wasix")]
        let mut imports = if let Some(wasix) = wasix
            .as_ref()
            .filter(|_| wasmer_wasix::is_wasi_module(module))
        {
            let mut store = context.store.write().unwrap();
            wasix.import_object(&mut store, module)?
        } else {
            Imports::new()
        };
        #[cfg(not(feature = "wasix"))]
        let mut imports = Imports::new();

        for import in module.imports() {
            let dependency_name = import.module();
            if dependency_name == crate::EXTISM_ENV_MODULE
                && !matches!(import.ty(), ExternType::Function(_))
            {
                return Err(PluginInstantiationError::NonFunctionKernelAccess);
            }
            #[cfg(feature = "wasix")]
            if wasix.is_some() && dependency_name.starts_with("wasi_") {
                continue;
            }
            if let Some(memory_type) = import.ty().memory() {
                if dependency_name == "env" {
                    // TODO: check for some limits there
                    let plugin_memory =
                        Memory::new(&mut context.store.write().unwrap(), *memory_type)?;
                    imports.define(dependency_name, import.name(), plugin_memory);
                } else {
                    return Err(PluginInstantiationError::MissingExport(
                        dependency_name.to_owned(),
                        import.name().to_owned(),
                    ));
                }
            } else if let Some(external) =
                external_imports.get(&(dependency_name.to_owned(), import.name().to_owned()))
            {
                let store = context.store.read().unwrap();
                if !external.ty(&store).is_compatible_with(import.ty(), None) {
                    return Err(PluginInstantiationError::IncompatibleType(
                        dependency_name.to_owned(),
                        import.name().to_owned(),
                    ));
                }
                imports.define(dependency_name, import.name(), external.clone());
            } else {
                if !loaded.contains_key(dependency_name) {
                    if let Some(dependency) = all_modules.get(dependency_name) {
                        let mut tree = dependency_tree.to_vec();
                        tree.push(name);

                        Self::instantiate_module(
                            context,
                            dependency_name,
                            dependency,
                            loaded,
                            all_modules,
                            external_imports,
                            &tree,
                            #[cfg(feature = "wasix")]
                            wasix,
                        )?;
                    } else {
                        return Err(PluginInstantiationError::Export(ExportError::Missing(
                            dependency_name.to_owned(),
                        )));
                    }
                }
                if let Some(dependency) = loaded.get(dependency_name) {
                    let store = context.store.read().unwrap();
                    let Some(export) = dependency.exports.get_extern(import.name()) else {
                        return Err(PluginInstantiationError::MissingExport(
                            dependency_name.to_owned(),
                            import.name().to_owned(),
                        ));
                    };
                    if !export.ty(&store).is_compatible_with(import.ty(), None) {
                        return Err(PluginInstantiationError::IncompatibleType(
                            dependency_name.to_owned(),
                            import.name().to_owned(),
                        ));
                    }
                    imports.define(dependency_name, import.name(), export.clone());
                }
            }
        }

        let mut store = context.store.write().unwrap();
        let instance = Instance::new(&mut store, module, &imports)?;

        #[cfg(feature = "wasix")]
        if let Some(wasix) = wasix
            .as_mut()
            .filter(|_| wasmer_wasix::is_wasi_module(module))
        {
            wasix.initialize(&mut store, instance.clone())?;
        }

        loaded.insert(name.to_owned(), instance);

        Ok(())
    }

    async fn load_manifest(
        context: &Arc<Context>,
        manifest: &Manifest,
    ) -> Result<BTreeMap<String, Module>, PluginLoadError> {
        let tuples =
            futures_util::future::try_join_all(manifest.wasm.iter().map(|wasm| async move {
                match wasm {
                    Wasm::File { path, meta } => {
                        #[cfg(not(target_arch = "wasm32"))]
                        {
                            let data = tokio::fs::read(path).await?;
                            check_hash(meta, &data)?;
                            let store = context.store.read().unwrap();
                            let mut module = Module::new(&store, data)?;
                            let name = if let Some(name) = &meta.name {
                                module.set_name(name);
                                name.as_str()
                            } else if let Some(name) = module.name() {
                                name
                            } else {
                                module.set_name(DEFAULT_MODULE_NAME);
                                DEFAULT_MODULE_NAME
                            };

                            Ok::<_, PluginLoadError>((name.to_owned(), module))
                        }
                        #[cfg(target_arch = "wasm32")]
                        {
                            let _ = (path, meta);
                            Err(PluginLoadError::NotSupportedOnWeb)
                        }
                    }
                    Wasm::Data { data, meta } => {
                        check_hash(meta, data)?;
                        let store = context.store.read().unwrap();
                        let mut module = Module::new(&store, data)?;
                        let name = if let Some(name) = &meta.name {
                            module.set_name(name);
                            name.as_str()
                        } else if let Some(name) = module.name() {
                            name
                        } else {
                            module.set_name(DEFAULT_MODULE_NAME);
                            DEFAULT_MODULE_NAME
                        };
                        Ok((name.to_owned(), module))
                    }
                    Wasm::Url { req, meta } => {
                        let client = reqwest::Client::new();
                        let request = client
                            .request(
                                Method::from_str(req.method.as_deref().unwrap_or("GET"))
                                    .map_err(|_| PluginLoadError::InvalidHttpMethod)?,
                                &req.url,
                            )
                            .headers(
                                req.headers
                                    .iter()
                                    .map(|(name, value)| {
                                        Ok((name.try_into()?, HeaderValue::from_str(value)?))
                                    })
                                    .collect::<Result<_, PluginLoadError>>()?,
                            )
                            .timeout(context.fetch_timeout);
                        let response =
                            client.execute(request.build()?).await?.error_for_status()?;
                        let data = response.bytes().await?;
                        check_hash(meta, &data)?;

                        let store = context.store.read().unwrap();
                        let mut module = Module::new(&store, data)?;
                        let name = if let Some(name) = &meta.name {
                            module.set_name(name);
                            name.as_str()
                        } else if let Some(name) = module.name() {
                            name
                        } else {
                            module.set_name(DEFAULT_MODULE_NAME);
                            DEFAULT_MODULE_NAME
                        };
                        Ok((name.to_owned(), module))
                    }
                }
            }))
            .await?;

        Ok(tuples.into_iter().collect())
    }

    // MARK: Call functions

    /// Run the export `name` with `input`, following the Extism calling
    /// convention: the kernel is reset, the input is stored, and the export
    /// (`() -> i32`) is called. A nonzero return code, or an error message set
    /// by the guest, results in [`PluginRunError::Guest`]. The call is subject
    /// to the plugin's timeout.
    fn invoke<'i>(
        &self,
        store: &mut impl AsStoreMut,
        name: &str,
        input: impl ToBytes<'i>,
    ) -> Result<(), PluginRunError> {
        let guard = TimeoutGuard::arm(self.store_key, self.interrupter.as_ref(), self.timeout);
        let result = self.invoke_unguarded(store, name, input);
        if guard.finish() && result.is_err() {
            return Err(PluginRunError::Timeout);
        }
        result
    }

    fn invoke_unguarded<'i>(
        &self,
        store: &mut impl AsStoreMut,
        name: &str,
        input: impl ToBytes<'i>,
    ) -> Result<(), PluginRunError> {
        let kernel = &self.kernel;
        kernel.reset(&mut *store)?;
        kernel.clear_error(&mut *store)?;
        let handle = kernel.memory_new(&mut *store, input)?;
        kernel.set_input(&mut *store, handle)?;

        let code = self.with_instances(|instances| {
            let Some(instance) = instances.get(DEFAULT_MODULE_NAME) else {
                tracing::event!(
                    Level::ERROR,
                    "No main module: {:?}",
                    instances.keys().collect::<Vec<_>>()
                );
                return Err(PluginRunError::NoMainModule);
            };

            Ok(instance
                .exports
                .get_typed_function::<(), i32>(&*store, name)?
                .call(&mut *store)?)
        })??;

        let message = kernel.get_error(&mut *store).unwrap_or_else(|err| {
            tracing::error!("Failed to read the plugin's error message: {err}");
            None
        });
        if code != 0 || message.is_some() {
            return Err(PluginRunError::Guest { code, message });
        }
        Ok(())
    }

    fn output<OUT: FromBytesOwned>(&self, store: &mut impl AsStoreMut) -> Result<OUT, PluginRunError> {
        let output_handle = self.kernel.get_output(&mut *store)?;
        Ok(self.kernel.memory_get(&mut *store, output_handle)?)
    }

    /// Call the plugin function `name` with `arg` as input and return its output.
    ///
    /// `store` must be the store of the plugin's [`Context`] (see
    /// [`Context::store`]). Fails with [`PluginRunError::Guest`] if the plugin
    /// function reports an error and with [`PluginRunError::Timeout`] if it
    /// exceeds the plugin's timeout.
    pub fn call_in_out<'i, IN: ToBytes<'i>, OUT: FromBytesOwned>(
        &self,
        mut store: impl AsStoreMut,
        name: &str,
        arg: IN,
    ) -> Result<OUT, PluginRunError> {
        self.invoke(&mut store, name, arg)?;
        self.output(&mut store)
    }

    /// Call the plugin function `name` with `arg` as input, ignoring any output.
    ///
    /// See [`Plugin::call_in_out`] for the store and the errors.
    pub fn call_in<'i, IN: ToBytes<'i>>(
        &self,
        mut store: impl AsStoreMut,
        name: &str,
        arg: IN,
    ) -> Result<(), PluginRunError> {
        self.invoke(&mut store, name, arg)
    }

    /// Call the plugin function `name` without input and return its output.
    ///
    /// See [`Plugin::call_in_out`] for the store and the errors.
    pub fn call_out<OUT: FromBytesOwned>(
        &self,
        mut store: impl AsStoreMut,
        name: &str,
    ) -> Result<OUT, PluginRunError> {
        self.invoke(&mut store, name, &[][..])?;
        self.output(&mut store)
    }

    /// Call the plugin function `name` without input, ignoring any output.
    ///
    /// See [`Plugin::call_in_out`] for the store and the errors.
    pub fn call(&self, mut store: impl AsStoreMut, name: &str) -> Result<(), PluginRunError> {
        self.invoke(&mut store, name, &[][..])
    }

    // MARK: Runtime

    pub(crate) fn host_env(
        context: &Arc<Context>,
        kernel: &Arc<Kernel>,
        metadata: Arc<PluginMetadata<ID>>,
    ) -> BTreeMap<String, Extern> {
        let mut store = context.store.write().unwrap();

        let function_env = FunctionEnv::new(&mut store, (kernel.clone(), metadata));

        [
            ("memory", Extern::Memory(kernel.memory().unwrap())),
            (
                "log_warn",
                Extern::Function(Function::new_typed_with_env(
                    &mut store,
                    &function_env,
                    Kernel::log_warn,
                )),
            ),
            (
                "log_info",
                Extern::Function(Function::new_typed_with_env(
                    &mut store,
                    &function_env,
                    Kernel::log_info,
                )),
            ),
            (
                "log_debug",
                Extern::Function(Function::new_typed_with_env(
                    &mut store,
                    &function_env,
                    Kernel::log_debug,
                )),
            ),
            (
                "log_error",
                Extern::Function(Function::new_typed_with_env(
                    &mut store,
                    &function_env,
                    Kernel::log_error,
                )),
            ),
            (
                "log_trace",
                Extern::Function(Function::new_typed_with_env(
                    &mut store,
                    &function_env,
                    Kernel::log_trace,
                )),
            ),
            (
                "get_log_level",
                Extern::Function(Function::new_typed(&mut store, Kernel::get_log_level)),
            ),
            (
                "config_get",
                Extern::Function(Function::new_typed_with_env(
                    &mut store,
                    &function_env,
                    Kernel::config_get,
                )),
            ),
            (
                "var_get",
                Extern::Function(Function::new_typed_with_env(
                    &mut store,
                    &function_env,
                    Kernel::var_get,
                )),
            ),
            (
                "var_set",
                Extern::Function(Function::new_typed_with_env(
                    &mut store,
                    &function_env,
                    Kernel::var_set,
                )),
            ),
            (
                "http_request",
                Extern::Function(Function::new_typed_with_env(
                    &mut store,
                    &function_env,
                    Kernel::http_request,
                )),
            ),
            (
                "http_status_code",
                Extern::Function(Function::new_typed(&mut store, Kernel::http_status_code)),
            ),
            (
                "http_headers",
                Extern::Function(Function::new_typed(&mut store, Kernel::http_headers)),
            ),
        ]
        .into_iter()
        .map(|(name, ext)| (name.to_string(), ext))
        .chain(kernel.exports())
        .collect()
    }
}

#[cfg(feature = "serialize")]
impl<ID: PluginIdentifier> serde::Serialize for Plugin<ID> {
    /// This function only serializes the modules themselves, not the runtime state.
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;

        let mut plugin = serializer.serialize_map(Some(self.modules.len()))?;

        for (name, module) in &self.modules {
            plugin.serialize_entry(
                name,
                module
                    .serialize()
                    .map_err(serde::ser::Error::custom)?
                    .as_ref(),
            )?;
        }

        plugin.end()
    }
}

#[cfg(target_arch = "wasm32")]
impl<ID> Drop for Plugin<ID> {
    fn drop(&mut self) {
        THREAD_LOCAL_MAP.with(|map| {
            map.borrow_mut().remove(&self.id);
        });
    }
}

#[derive(Debug, Error)]
pub enum PluginLoadError {
    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),
    #[error("Reqwest error: {0}")]
    ReqwestError(#[from] reqwest::Error),
    #[error("Invalid header name")]
    InvalidHeaderName,
    #[error("Invalid header value")]
    InvalidHeaderValue,
    #[error("Invalid HTTP method")]
    InvalidHttpMethod,
    #[error("Compiler: {0}")]
    CompileError(#[from] CompileError),
    #[error("Instantiation: {0}")]
    Instantiation(#[from] PluginInstantiationError),
    #[error("Not supported on the web platform")]
    NotSupportedOnWeb,
    #[error("Plugin instantiation timed out")]
    Timeout,
    #[error("Requested {0} cannot be enforced on this platform")]
    UnsupportedLimit(&'static str),
    #[error("Module hash mismatch: expected {expected}, found {actual}")]
    HashMismatch { expected: String, actual: String },
}

/// Verifies the SHA-256 hash (hex) a manifest specifies for a module, if any.
fn check_hash(meta: &WasmMetadata, data: &[u8]) -> Result<(), PluginLoadError> {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;

    let Some(expected) = &meta.hash else {
        return Ok(());
    };
    let actual = Sha256::digest(data)
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        });
    if actual.eq_ignore_ascii_case(expected.trim()) {
        Ok(())
    } else {
        Err(PluginLoadError::HashMismatch {
            expected: expected.clone(),
            actual,
        })
    }
}

impl From<reqwest::header::InvalidHeaderName> for PluginLoadError {
    fn from(_err: reqwest::header::InvalidHeaderName) -> Self {
        PluginLoadError::InvalidHeaderName
    }
}

impl From<reqwest::header::InvalidHeaderValue> for PluginLoadError {
    fn from(_err: reqwest::header::InvalidHeaderValue) -> Self {
        PluginLoadError::InvalidHeaderValue
    }
}

#[derive(Debug, Error)]
pub enum PluginInstantiationError {
    #[error("Wasmer: {0}")]
    Wasmer(#[from] InstantiationError),
    #[error("Linked modules cannot access non-function exports of extism kernel")]
    NonFunctionKernelAccess,
    #[error("Export: {0}")]
    Export(#[from] ExportError),
    #[error("Dependency {0} is missing export {1}")]
    MissingExport(String, String),
    #[error("Cyclic dependency detected")]
    CyclicDependency,
    #[error("Incompatible type on namespace {0} extern {1}")]
    IncompatibleType(String, String),
    #[error("Module {0} has more than one memory, which is not allowed with memory limits")]
    MultipleMemories(String),
    #[error("Memory: {0}")]
    Memory(#[from] wasmer::MemoryError),
    #[cfg(feature = "wasix")]
    #[error("WASI: {0}")]
    Wasix(#[from] wasmer_wasix::WasiError),
}

#[cfg(feature = "serialize")]
#[derive(Debug, Error)]
pub enum PluginDeserializeError {
    #[error("Deserialize failed")]
    Deserialize,
    #[error("Load: {0}")]
    Instantiation(#[from] PluginLoadError),
}

#[derive(Clone)]
pub struct PluginMetadata<ID> {
    pub id: ID,
    pub config: BTreeMap<String, String>,
    pub vars: Arc<dyn PluginVars>,
    /// Maximum total size of the plugin's variables in bytes (0 disables them).
    pub max_var_bytes: u64,
}

#[derive(Debug, Error)]
pub enum PluginRunError {
    #[error("Context: {0}")]
    Context(#[from] kernel::KernelError),
    #[error("No main module")]
    NoMainModule,
    #[error("Export: {0}")]
    Export(#[from] ExportError),
    #[error("Runtime: {0}")]
    Runtime(#[from] RuntimeError),
    #[error("Plugin not found")]
    PluginNotFound,
    #[error("Extism convert: {0}")]
    Extism(#[from] extism_convert::Error),
    /// The plugin function returned a nonzero code and/or set an error message.
    #[error("Plugin returned error code {code}{}", fmt_guest_message(.message))]
    Guest { code: i32, message: Option<String> },
    #[error("Plugin call timed out")]
    Timeout,
}

fn fmt_guest_message(message: &Option<String>) -> String {
    message
        .as_deref()
        .map(|message| format!(": {message}"))
        .unwrap_or_default()
}

#[cfg(feature = "serialize")]
struct PluginModuleVisitor<E> {
    engine: E,
}

#[cfg(feature = "serialize")]
impl<'de, E> serde::de::Visitor<'de> for PluginModuleVisitor<E>
where
    E: wasmer::AsEngineRef,
{
    type Value = BTreeMap<Option<String>, Module>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a map of modules")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut modules = BTreeMap::new();
        while let Some((key, value)) = map.next_entry::<Option<String>, Vec<u8>>()? {
            let module = unsafe { Module::deserialize(&self.engine, &value) }
                .map_err(serde::de::Error::custom)?;
            modules.insert(key, module);
        }
        Ok(modules)
    }
}
