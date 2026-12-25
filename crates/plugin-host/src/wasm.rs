//! Wasmtime-backed default-deny plugin sandbox with fuel, memory, and epoch limits.
//!
//! Two ABIs share one hardened engine:
//!
//! - `ecomrust.plugin.abi/v1`: a zero-argument `() -> i32` entrypoint, with host imports gated by capability.
//! - `ecomrust.plugin.abi/v2`: JSON in, JSON out through linear memory. The module exports `memory`,
//!   `alloc(i32) -> i32`, its compute entrypoint `(i32, i32) -> i64` (packed `(ptr << 32) | len`), and
//!   `ecomrust_validate_config`. It imports nothing, so it has no capabilities.

use std::collections::BTreeSet;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use wasmtime::{
    Config, Engine, ExternType, Linker, Module, Store, StoreLimits, StoreLimitsBuilder, Trap,
    ValType,
};

use crate::{Capability, PluginError};

/// Default fuel budget per sandboxed plugin invocation.
pub const DEFAULT_FUEL_BUDGET: u64 = 1_000_000;

/// Default maximum linear memory (16 MiB) per sandboxed plugin store.
pub const DEFAULT_MAX_MEMORY_BYTES: usize = 16 * 1024 * 1024;

/// Default maximum table elements per sandboxed plugin store.
pub const DEFAULT_MAX_TABLE_ELEMENTS: usize = 1_024;

/// Maximum JSON document the host writes into a v2 plugin (256 KiB).
pub const MAX_JSON_INPUT_BYTES: usize = 256 * 1024;

/// Maximum JSON document a v2 plugin may return (64 KiB).
pub const MAX_JSON_OUTPUT_BYTES: usize = 64 * 1024;

/// Wall-clock interval at which the shared engine epoch advances.
const EPOCH_TICK: Duration = Duration::from_millis(10);

/// Epoch ticks granted to one invocation before it is interrupted (about 1 second).
const EPOCH_DEADLINE_TICKS: u64 = 100;

/// Export name for the v2 allocator.
pub const V2_ALLOC_EXPORT: &str = "alloc";

/// Export name for the v2 linear memory.
pub const V2_MEMORY_EXPORT: &str = "memory";

/// Export name for the v2 config validator.
pub const V2_VALIDATE_CONFIG_EXPORT: &str = "ecomrust_validate_config";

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

static SANDBOX_ENGINE: OnceLock<Result<Engine, String>> = OnceLock::new();

fn build_sandbox_engine() -> Result<Engine, String> {
    let mut config = Config::new();
    config.consume_fuel(true);
    config.epoch_interruption(true);
    let engine = Engine::new(&config).map_err(|err| err.to_string())?;
    let ticker = engine.clone();
    std::thread::Builder::new()
        .name("ecomrust-plugin-epoch".to_string())
        .spawn(move || {
            loop {
                std::thread::sleep(EPOCH_TICK);
                ticker.increment_epoch();
            }
        })
        .map_err(|err| err.to_string())?;
    Ok(engine)
}

/// Returns the process-wide sandbox engine. Fuel metering and epoch interruption are enabled,
/// and one background thread advances the epoch so deadlines fire.
pub(crate) fn sandbox_engine() -> Result<Engine, PluginError> {
    SANDBOX_ENGINE
        .get_or_init(build_sandbox_engine)
        .clone()
        .map_err(PluginError::ExecutionFailed)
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

/// Compiles and validates a v2 module once: no host imports, exported `memory`,
/// `alloc(i32) -> i32`, and `(i32, i32) -> i64` functions for `entrypoint` and
/// `ecomrust_validate_config`.
fn compile_and_validate_v2(
    engine: &Engine,
    wasm_bytes: &[u8],
    entrypoint: &str,
) -> Result<Module, PluginError> {
    let module = Module::new(engine, wasm_bytes)
        .map_err(|err| PluginError::InvalidArtifact(format!("wasm compilation failed: {err}")))?;

    if let Some(import) = module.imports().next() {
        return Err(PluginError::InvalidArtifact(format!(
            "abi v2 plugins may not import host functions ('{}::{}')",
            import.module(),
            import.name()
        )));
    }

    let has_memory = module
        .exports()
        .any(|exp| exp.name() == V2_MEMORY_EXPORT && matches!(exp.ty(), ExternType::Memory(_)));
    if !has_memory {
        return Err(PluginError::InvalidArtifact(format!(
            "abi v2 plugin must export memory '{V2_MEMORY_EXPORT}'"
        )));
    }

    let val_type_eq = |a: &ValType, b: &ValType| {
        matches!(
            (a, b),
            (ValType::I32, ValType::I32) | (ValType::I64, ValType::I64)
        )
    };
    let slice_eq = |got: &[ValType], expected: &[ValType]| {
        got.len() == expected.len() && got.iter().zip(expected).all(|(a, b)| val_type_eq(a, b))
    };

    let check_sig = |name: &str, expected_params: &[ValType], expected_results: &[ValType]| {
        let Some(exp) = module.exports().find(|e| e.name() == name) else {
            return Err(PluginError::InvalidArtifact(format!(
                "abi v2 plugin must export function '{name}'"
            )));
        };
        let ExternType::Func(func_ty) = exp.ty() else {
            return Err(PluginError::InvalidArtifact(format!(
                "abi v2 export '{name}' must be a function"
            )));
        };
        let params: Vec<ValType> = func_ty.params().collect();
        let results: Vec<ValType> = func_ty.results().collect();
        if !slice_eq(&params, expected_params) || !slice_eq(&results, expected_results) {
            return Err(PluginError::InvalidArtifact(format!(
                "abi v2 export '{name}' has invalid signature"
            )));
        }
        Ok(())
    };

    check_sig(V2_ALLOC_EXPORT, &[ValType::I32], &[ValType::I32])?;
    for name in [entrypoint, V2_VALIDATE_CONFIG_EXPORT] {
        check_sig(name, &[ValType::I32, ValType::I32], &[ValType::I64])?;
    }
    Ok(module)
}

/// Validates a v2 module: no host imports at all, and the required exports with exact signatures.
pub(crate) fn validate_module_v2(wasm_bytes: &[u8], entrypoint: &str) -> Result<(), PluginError> {
    let engine = sandbox_engine()?;
    compile_and_validate_v2(&engine, wasm_bytes, entrypoint).map(|_| ())
}

/// Instantiates a v2 module and calls `export` with the JSON `input`, returning the JSON output bytes.
pub(crate) fn call_json_export_v2(
    wasm_bytes: &[u8],
    export: &str,
    input: &[u8],
) -> Result<Vec<u8>, PluginError> {
    if input.len() > MAX_JSON_INPUT_BYTES {
        return Err(PluginError::InputTooLarge);
    }

    let engine = sandbox_engine()?;
    let module = compile_and_validate_v2(&engine, wasm_bytes, export)?;
    let limits = ExecutionLimits::default();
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
    store.set_epoch_deadline(EPOCH_DEADLINE_TICKS);

    let linker: Linker<StoreState> = Linker::new(&engine);
    let instance = linker.instantiate(&mut store, &module).map_err(|err| {
        let msg = err.to_string();
        if msg.contains("memory") || msg.contains("minimum") || msg.contains("limit") {
            PluginError::MemoryLimitExceeded(msg)
        } else {
            map_call_error(err)
        }
    })?;
    let memory = instance
        .get_memory(&mut store, V2_MEMORY_EXPORT)
        .ok_or_else(|| PluginError::InvalidArtifact("missing memory export".to_string()))?;
    let alloc = instance
        .get_typed_func::<i32, i32>(&mut store, V2_ALLOC_EXPORT)
        .map_err(|err| PluginError::InvalidArtifact(format!("alloc signature: {err}")))?;
    let func = instance
        .get_typed_func::<(i32, i32), i64>(&mut store, export)
        .map_err(|err| {
            PluginError::InvalidArtifact(format!("export '{export}' signature: {err}"))
        })?;

    let input_len = i32::try_from(input.len()).map_err(|_| PluginError::InputTooLarge)?;
    let input_ptr = alloc.call(&mut store, input_len).map_err(map_call_error)?;
    if !input.is_empty() && input_ptr <= 0 {
        return Err(PluginError::ExecutionFailed(
            "plugin allocator returned null or negative pointer".to_string(),
        ));
    }
    let input_offset = usize::try_from(input_ptr)
        .map_err(|_| PluginError::ExecutionFailed("negative allocation".to_string()))?;
    if !input.is_empty() {
        memory
            .write(&mut store, input_offset, input)
            .map_err(|err| PluginError::ExecutionFailed(format!("input write failed: {err}")))?;
    }

    let packed = func
        .call(&mut store, (input_ptr, input_len))
        .map_err(map_call_error)?;
    let packed = packed.cast_unsigned();
    let out_offset = usize::try_from(packed >> 32)
        .map_err(|_| PluginError::InvalidPluginOutput("output pointer".to_string()))?;
    let out_len = usize::try_from(packed & 0xffff_ffff)
        .map_err(|_| PluginError::InvalidPluginOutput("output length".to_string()))?;
    if out_len > MAX_JSON_OUTPUT_BYTES {
        return Err(PluginError::OutputTooLarge);
    }
    let data = memory.data(&store);
    let end = out_offset
        .checked_add(out_len)
        .filter(|end| *end <= data.len())
        .ok_or_else(|| PluginError::InvalidPluginOutput("output out of bounds".to_string()))?;
    Ok(data[out_offset..end].to_vec())
}

/// Instantiates and executes a v1 plugin's exported `entrypoint: () -> i32` inside a
/// fuel-, memory-, table-, epoch-, and capability-bounded Wasmtime store.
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
    store.set_epoch_deadline(EPOCH_DEADLINE_TICKS);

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

    func.call(&mut store, ()).map_err(map_call_error)
}

/// Maps a Wasmtime error to the plugin error kinds the kernel reports.
fn map_call_error(err: wasmtime::Error) -> PluginError {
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
