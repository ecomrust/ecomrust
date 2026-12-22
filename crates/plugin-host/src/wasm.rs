//! Wasmtime-backed default-deny plugin sandbox with fuel, memory, and epoch limits.

use std::collections::BTreeSet;
use std::time::{SystemTime, UNIX_EPOCH};

use wasmtime::{
    Config, Engine, ExternType, Linker, Module, Store, StoreLimits, StoreLimitsBuilder, Trap,
};

use crate::{Capability, PluginError};

/// Default fuel budget per sandboxed plugin invocation.
pub const DEFAULT_FUEL_BUDGET: u64 = 1_000_000;

/// Default maximum linear memory (16 MiB) per sandboxed plugin store.
pub const DEFAULT_MAX_MEMORY_BYTES: usize = 16 * 1024 * 1024;

/// Default maximum table elements per sandboxed plugin store.
pub const DEFAULT_MAX_TABLE_ELEMENTS: usize = 1_024;

/// Wasm binary magic header (`\0asm`).
const WASM_MAGIC: &[u8; 4] = b"\0asm";

/// Resource limits enforced on every sandboxed Wasm plugin invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutionLimits {
    /// Maximum fuel instructions allowed before trapping.
    pub fuel: u64,
    /// Maximum linear memory bytes allowed in the Wasm store.
    pub max_memory_bytes: usize,
    /// Maximum table elements allowed in the Wasm store.
    pub max_table_elements: usize,
}

impl Default for ExecutionLimits {
    fn default() -> Self {
        Self {
            fuel: DEFAULT_FUEL_BUDGET,
            max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
            max_table_elements: DEFAULT_MAX_TABLE_ELEMENTS,
        }
    }
}

struct StoreState {
    limits: StoreLimits,
}

/// Builds a hardened Wasmtime engine with fuel metering and epoch interruption enabled.
pub(crate) fn sandbox_engine() -> Result<Engine, PluginError> {
    let mut config = Config::new();
    config.consume_fuel(true);
    config.epoch_interruption(true);
    Engine::new(&config).map_err(|err| PluginError::ExecutionFailed(err.to_string()))
}

/// Verifies Wasm binary magic bytes and validates module structure with Wasmtime.
pub(crate) fn validate_wasm_binary(bytes: &[u8]) -> Result<(), PluginError> {
    if bytes.len() < 8 || &bytes[..4] != WASM_MAGIC {
        return Err(PluginError::InvalidArtifact(
            "artifact is not a valid WebAssembly binary".to_string(),
        ));
    }
    let engine = sandbox_engine()?;
    Module::validate(&engine, bytes)
        .map_err(|err| PluginError::InvalidArtifact(format!("invalid wasm module: {err}")))
}

/// Checks that every module import is explicitly allowed by `granted`, and that
/// the declared `entrypoint` export exists.
pub(crate) fn validate_module_for_sandbox(
    wasm_bytes: &[u8],
    entrypoint: &str,
    granted: &BTreeSet<Capability>,
) -> Result<(), PluginError> {
    let engine = sandbox_engine()?;
    let module = Module::new(&engine, wasm_bytes)
        .map_err(|err| PluginError::InvalidArtifact(format!("wasm compilation failed: {err}")))?;

    for import in module.imports() {
        let required = required_capability_for_import(import.module(), import.name());
        match required {
            Some(cap) if !granted.contains(&cap) => {
                return Err(PluginError::CapabilityDenied(cap));
            }
            Some(_) => {}
            None => {
                return Err(PluginError::InvalidArtifact(format!(
                    "disallowed host import '{}::{}'",
                    import.module(),
                    import.name()
                )));
            }
        }
    }

    let has_entrypoint = module
        .exports()
        .any(|exp| exp.name() == entrypoint && matches!(exp.ty(), ExternType::Func(_)));
    if !has_entrypoint {
        return Err(PluginError::InvalidArtifact(format!(
            "missing exported entrypoint function '{entrypoint}'"
        )));
    }

    Ok(())
}

/// Instantiates and executes a plugin's exported `entrypoint: () -> i32` inside a
/// fuel-, memory-, table-, and capability-bounded Wasmtime store.
pub(crate) fn execute_module_entrypoint(
    wasm_bytes: &[u8],
    entrypoint: &str,
    granted: &BTreeSet<Capability>,
    limits: ExecutionLimits,
) -> Result<i32, PluginError> {
    validate_module_for_sandbox(wasm_bytes, entrypoint, granted)?;

    let engine = sandbox_engine()?;
    let module = Module::new(&engine, wasm_bytes)
        .map_err(|err| PluginError::InvalidArtifact(format!("wasm compilation failed: {err}")))?;

    let store_limits = StoreLimitsBuilder::new()
        .memory_size(limits.max_memory_bytes)
        .table_elements(limits.max_table_elements)
        .instances(1)
        .tables(2)
        .memories(1)
        .build();

    let mut store = Store::new(
        &engine,
        StoreState {
            limits: store_limits,
        },
    );
    store.limiter(|state| &mut state.limits);
    store
        .set_fuel(limits.fuel)
        .map_err(|err| PluginError::ExecutionFailed(err.to_string()))?;
    store.set_epoch_deadline(1);

    let mut linker: Linker<StoreState> = Linker::new(&engine);
    if granted.contains(&Capability::Clock) {
        linker
            .func_wrap("ecomrust", "clock_now", || -> u64 {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs())
            })
            .map_err(|err| PluginError::ExecutionFailed(err.to_string()))?;
    }
    if granted.contains(&Capability::RawSql) {
        linker
            .func_wrap("ecomrust", "raw_sql_ping", || -> i32 { 1 })
            .map_err(|err| PluginError::ExecutionFailed(err.to_string()))?;
    }
    if granted.contains(&Capability::AmbientNetwork) {
        linker
            .func_wrap("ecomrust", "ambient_network_ping", || -> i32 { 1 })
            .map_err(|err| PluginError::ExecutionFailed(err.to_string()))?;
    }

    let instance = linker.instantiate(&mut store, &module).map_err(|err| {
        let msg = err.to_string();
        if msg.contains("memory") || msg.contains("minimum") || msg.contains("limit") {
            PluginError::MemoryLimitExceeded(msg)
        } else {
            PluginError::ExecutionFailed(msg)
        }
    })?;

    let func = instance
        .get_typed_func::<(), i32>(&mut store, entrypoint)
        .map_err(|err| {
            PluginError::InvalidArtifact(format!(
                "entrypoint '{entrypoint}' must have signature () -> i32: {err}"
            ))
        })?;

    func.call(&mut store, ()).map_err(|err| {
        if let Some(trap) = err.downcast_ref::<Trap>() {
            match trap {
                Trap::OutOfFuel => return PluginError::FuelExhausted,
                Trap::Interrupt => return PluginError::TimeoutExceeded,
                _ => {}
            }
        }
        let msg = err.to_string();
        if msg.contains("fuel") {
            PluginError::FuelExhausted
        } else if msg.contains("memory") {
            PluginError::MemoryLimitExceeded(msg)
        } else {
            PluginError::ExecutionFailed(msg)
        }
    })
}

fn required_capability_for_import(module: &str, name: &str) -> Option<Capability> {
    if module != "ecomrust" {
        return None;
    }
    match name {
        "clock_now" => Some(Capability::Clock),
        "raw_sql_ping" | "raw_sql" => Some(Capability::RawSql),
        "ambient_network_ping" | "ambient_network" => Some(Capability::AmbientNetwork),
        "http_outbound" => Some(Capability::HttpOutbound),
        "read_catalog" => Some(Capability::ReadCatalog),
        "read_order" => Some(Capability::ReadOrder),
        "emit_audit" => Some(Capability::EmitAudit),
        _ => None,
    }
}
