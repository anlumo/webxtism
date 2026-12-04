//! Memory limits for plugin linear memories.
//!
//! On native targets every [`crate::Context`] installs [`LimitingTunables`] on
//! its engine. They cap the maximum size of every linear memory created in
//! that context (memories defined by guest modules, the Extism kernel memory
//! and memories created by the host for `env` imports). The cap is the
//! minimum of the context-wide limit and the limit of the plugin that is
//! currently being instantiated (from its manifest), which is passed in via a
//! thread-local scope because wasmer creates the memories synchronously on the
//! instantiating thread.
//!
//! A guest that tries to grow a memory beyond the cap sees `memory.grow`
//! return `-1`; a module whose *minimum* exceeds the cap fails to instantiate.

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use native::*;

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::{cell::Cell, ptr::NonNull};

    use wasmer::{
        sys::{
            vm::{
                MemoryError, MemoryStyle, TableStyle, VMConfig, VMGlobal, VMGlobalDefinition,
                VMMemory, VMMemoryDefinition, VMTable, VMTableDefinition, VMTag,
            },
            NativeEngineExt, Tunables,
        },
        Engine, FunctionType, GlobalType, MemoryType, Pages, TableType, TagKind,
    };

    thread_local! {
        static PLUGIN_MAX_PAGES: Cell<Option<u32>> = const { Cell::new(None) };
    }

    /// Applies a per-plugin memory limit to all memories created on this thread
    /// while the scope is alive.
    pub(crate) struct MemoryLimitScope {
        previous: Option<u32>,
    }

    impl MemoryLimitScope {
        pub(crate) fn enter(max_pages: Option<u32>) -> Self {
            Self {
                previous: PLUGIN_MAX_PAGES.with(|limit| limit.replace(max_pages)),
            }
        }
    }

    impl Drop for MemoryLimitScope {
        fn drop(&mut self) {
            PLUGIN_MAX_PAGES.with(|limit| limit.set(self.previous));
        }
    }

    /// Wraps the tunables an engine already had (kept alive through a clone of
    /// the original engine) and caps memory sizes.
    pub(crate) struct LimitingTunables {
        base: Engine,
        context_max_pages: Option<u32>,
    }

    impl LimitingTunables {
        /// Installs memory limits on `engine`. Only this clone of the engine is
        /// affected; other clones keep their tunables.
        pub(crate) fn install(engine: &mut Engine, context_max_pages: Option<u32>) {
            let tunables = Self {
                base: engine.clone(),
                context_max_pages,
            };
            engine.set_tunables(tunables);
        }

        fn limit(&self) -> Option<Pages> {
            let plugin = PLUGIN_MAX_PAGES.with(Cell::get);
            match (self.context_max_pages, plugin) {
                (Some(a), Some(b)) => Some(Pages(a.min(b))),
                (a, b) => a.or(b).map(Pages),
            }
        }

        fn adjust(&self, ty: &MemoryType) -> Result<MemoryType, MemoryError> {
            let Some(limit) = self.limit() else {
                return Ok(*ty);
            };
            if ty.minimum > limit {
                return Err(MemoryError::MinimumMemoryTooLarge {
                    min_requested: ty.minimum,
                    max_allowed: limit,
                });
            }
            let mut adjusted = *ty;
            adjusted.maximum = Some(ty.maximum.map_or(limit, |max| max.min(limit)));
            Ok(adjusted)
        }
    }

    impl Tunables for LimitingTunables {
        fn max_table_elements(&self) -> u32 {
            self.base.tunables().max_table_elements()
        }

        fn memory_style(&self, memory: &MemoryType) -> MemoryStyle {
            self.base.tunables().memory_style(memory)
        }

        fn table_style(&self, table: &TableType) -> TableStyle {
            self.base.tunables().table_style(table)
        }

        fn create_host_memory(
            &self,
            ty: &MemoryType,
            style: &MemoryStyle,
        ) -> Result<VMMemory, MemoryError> {
            let adjusted = self.adjust(ty)?;
            self.base.tunables().create_host_memory(&adjusted, style)
        }

        unsafe fn create_vm_memory(
            &self,
            ty: &MemoryType,
            style: &MemoryStyle,
            vm_definition_location: NonNull<VMMemoryDefinition>,
        ) -> Result<VMMemory, MemoryError> {
            let adjusted = self.adjust(ty)?;
            unsafe {
                self.base
                    .tunables()
                    .create_vm_memory(&adjusted, style, vm_definition_location)
            }
        }

        fn create_host_table(&self, ty: &TableType, style: &TableStyle) -> Result<VMTable, String> {
            self.base.tunables().create_host_table(ty, style)
        }

        unsafe fn create_vm_table(
            &self,
            ty: &TableType,
            style: &TableStyle,
            vm_definition_location: NonNull<VMTableDefinition>,
        ) -> Result<VMTable, String> {
            unsafe {
                self.base
                    .tunables()
                    .create_vm_table(ty, style, vm_definition_location)
            }
        }

        fn create_global(&self, ty: GlobalType) -> Result<VMGlobal, String> {
            self.base.tunables().create_global(ty)
        }

        unsafe fn create_vm_global(
            &self,
            ty: GlobalType,
            vm_definition_location: NonNull<VMGlobalDefinition>,
        ) -> Result<VMGlobal, String> {
            unsafe {
                self.base
                    .tunables()
                    .create_vm_global(ty, vm_definition_location)
            }
        }

        fn create_tag(&self, kind: TagKind, ty: FunctionType) -> Result<VMTag, String> {
            self.base.tunables().create_tag(kind, ty)
        }

        fn vmconfig(&self) -> &VMConfig {
            self.base.tunables().vmconfig()
        }
    }
}
