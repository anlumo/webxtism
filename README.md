# WebXtism

WebXtism is a Rust library designed to provide a flexible and efficient runtime environment for WebAssembly (Wasm) plugins, particularly in a web context. It leverages the Wasmer runtime for executing Wasm modules and offers an extensible plugin system. The plugins are compatible with [extism](https://extism.org/) and this project is designed to use their PDK in any language they support.

This crate is highly experimental and not ready for any kind of production use!

## Why

Extism already provides a Rust implementation, so why another one?

The official implementation uses Wasmtime, while this one uses Wasmer. Switching the runtime results in a different feature set:

- **Cross-Platform Support**: Wasmer is designed to be a universal runtime that can run WebAssembly on various platforms, including desktop, server, embedded environments, and the Web.

- **Singlepass Compiler**: Wasmer includes a Singlepass compiler that is optimized for use cases where fast compilation times are more critical than runtime performance, such as embedded systems. This is in addition to its Cranelift and LLVM compilers, offering flexibility in performance and compilation speed.

- **Middleware System**: Wasmer supports a middleware system that allows developers to extend and customize the runtime. This feature is particularly useful for applications that require specific functionality or optimizations.

- **WASI/WASIX Support**: While both Wasmer and Wasmtime support the WebAssembly System Interface (WASI), Wasmer extends the interface, which they call [WASIX](https://wasix.org/). It adds features like multithreading, sockets, and support for asynchronous runtimes (like tokio).

- **Compilation**: Wasmer supports compiling WebAssembly modules to native code, which can then be serialized to disk and loaded directly. This is especially interesting for embedded, because it allows shipping without a compiler.

## Features

- **Wasm Execution**: Run Wasm modules efficiently using Wasmer.
- **Plugin System**: Easily load and manage extism plugins from various sources such as files, data, or URLs.
- **Logging**: Integrated logging support for debugging and information tracking using the [tracing crate](https://github.com/tokio-rs/tracing).
- **Resource Limits**: Timeouts, memory caps and variable size limits for untrusted plugins (see [Limits](#limits)).

## Threading

A `Context` owns a single wasmer `Store`, which every plugin of that context uses. Since wasmer 7.2, `Store` implements neither `Send` nor `Sync`, so a `Context` cannot leave the thread that created it. Load and call its plugins on that thread. For example, `Plugin::new`'s future is not `Send` and cannot be passed to `tokio::spawn`; use a current-thread runtime or a `LocalSet` instead, or create the `Context` on a dedicated thread. To run plugins on several threads, create one `Context` per thread.

## Web Support

Native (Windows/macOS/Linux/iOS/Android) and Web support using the same codebase is a major goal of this implementation. However, there is a caveat:

Web has some restrictions when it comes to threading. Rust nightly for wasm32-unknown-unknown has had support for native threads for a long time (when certain compile flags are enabled and cross origin isolation is activated), but JsValues cannot be shared (they don't implement Send or Sync). Transfer is possible using the Web API, but that has to be done manually and explicitly.

So, wasmer's `Instance` does not implement Send or Sync on the wasm32 target. This results in this project only supporting plugin function calls on the thread the plugin was created on. It was implemented in the way that calls on the wrong thread simply fail with an error, rather than being caught by the compiler (`Plugin` still implements Send and Sync). This limitation is caused by wasmer requiring all wasm function imports to implement Send and Sync even on Web, thus making it impossible to check this at compile time.

## Installation

Add the following to your `Cargo.toml`:

```toml
[dependencies]
webxtism = "0.1.0"
```

Note that the extism kernel is loaded from github in build.rs, meaning that it needs Internet access during the build!

Cargo features:

- `compiler`, `cranelift` (default): compile Wasm modules at runtime with Cranelift. `llvm` selects the LLVM compiler instead.
- `serialize` (default): serialize compiled plugins and load them again via `Plugin::deserialize`.
- `wasix`: run plugins built for WASI/WASIX via `wasmer-wasix`.
- `timeout`: enables plugin timeouts (native Unix only). This takes over `SIGUSR1` for the whole process; see [Limits](#limits).

## Usage

```rust
use std::{sync::Arc, time::Duration};
use webxtism::{ContextSettings, InMemoryVars, Plugin, WasmInput};

// Create a new context (one wasmer store), optionally with limits
let context = Arc::new(
    ContextSettings::builder()
        .timeout(Duration::from_secs(5)) // needs the `timeout` feature
        .max_memory_pages(1024) // 64 MiB per linear memory
        .build(),
);

// Load and instantiate a plugin
let plugin = Plugin::new(
    &context,
    "my_plugin",
    WasmInput::file("path/to/wasm_file.wasm"),
    [],
    InMemoryVars::default(),
)
.await
.unwrap();

// Interact with the plugin
let output: String = plugin
    .call_in_out(context.store(), "greet", "World")
    .unwrap();
```

A plugin function that returns a nonzero code or sets an error message results in
`PluginRunError::Guest`, carrying the code and the plugin's error message.

## Limits

Plugins are untrusted code, so webxtism can bound what they consume:

| Limit | Configured via | Availability |
| --- | --- | --- |
| Wall-clock timeout per instantiation and per call | `ContextSettings::timeout`, manifest `timeout_ms` (overrides the context) | Native Unix, `timeout` cargo feature (opt-in) |
| Maximum size of each linear memory (guest memories and the kernel memory) | `ContextSettings::max_memory_pages`, manifest `memory.max_pages` (can only lower it) | Native |
| Total size of plugin variables | manifest `memory.max_var_bytes` (default 1 MiB, 0 disables vars) | All |

No timeout or memory limit is set by default (the same as upstream Extism). A limit that
cannot be enforced is never silently ignored: `Plugin::new` fails with
`PluginLoadError::UnsupportedLimit` instead. Use `context.supports_timeout()` and
`context.supports_memory_limits()` to check. Limits require wasmer's native (`sys`)
engine. Contexts using another engine (e.g. V8) cannot enforce them.

**Timeouts** use wasmer's signal-based interrupter, which takes over `SIGUSR1` for the
whole process as soon as a `Context` is created with the `timeout` feature enabled. Any
`SIGUSR1` handler installed earlier is replaced, and a `SIGUSR1` not sent by webxtism
aborts the process. That is why the feature is opt-in. Other limitations:

- Host functions are not interrupted. The timeout takes effect as soon as control
  returns to the plugin.
- All plugins of a context share one wasmer store. If a plugin called from a host
  function (a nested call) times out, the calling plugin's call is aborted as well and
  also returns `PluginRunError::Timeout`.
- On the web, the browser runs the plugin's code and nothing can interrupt it.

**Memory limits** cap *each* linear memory separately. Upstream Extism instead uses one
budget for all memories of a plugin. The Extism kernel's memory (at least 16 pages)
counts separately from the plugin's own memory. While a memory limit is in effect,
modules with more than one memory are rejected, so a plugin can't multiply its
allowance.

HTTP requests from plugins (`http_request`) are not supported and fail the call.

## Contributing

Contributions are welcome! Please submit a pull request or open an issue for any bugs or feature requests.

## License

This project is licensed under the BSD 3-Clause "Revised" license. See the [LICENSE](LICENSE) file for details.
