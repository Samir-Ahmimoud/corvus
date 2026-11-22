//! Motor de ejecución aislado para skills WebAssembly (`wasmtime` Zero-Trust sin WASI ni imports).

use std::time::Instant;

use corvus_core::{CorvusError, Result, SkillExecOutput, SkillExecutionMode, SkillManifest};
use wasmtime::{Config, Engine, Instance, Module, Store, StoreLimits, StoreLimitsBuilder};

/// Límite máximo de bytes de salida UTF-8 leídos desde memoria lineal WASM (1 MiB).
const MAX_WASM_OUTPUT_BYTES: usize = 1024 * 1024;

/// Límite máximo duro de memoria en MiB por instancia WASM.
const MAX_WASM_MEMORY_MB: u64 = 512;

/// Combustible mínimo asignado a un módulo WASM por invocación.
const MIN_WASM_FUEL: u64 = 10_000;

struct WasmHostState {
    limits: StoreLimits,
}

/// Ejecutor Zero-Trust para módulos WASM puros sin acceso al sistema operativo ni al host.
pub struct WasmSkillRunner;

impl WasmSkillRunner {
    /// Ejecuta de forma síncrona `wasm_bytes` aplicando límites duros de fuel, memoria e imports.
    pub fn execute(
        wasm_bytes: &[u8],
        manifest: &SkillManifest,
        input: &str,
    ) -> Result<SkillExecOutput> {
        let started = Instant::now();

        let mut config = Config::new();
        config.consume_fuel(true);

        let engine = Engine::new(&config).map_err(wasm_err)?;
        let max_memory_bytes = (manifest
            .permissions
            .max_memory_mb
            .clamp(1, MAX_WASM_MEMORY_MB) as usize)
            * 1024
            * 1024;
        let limits = StoreLimitsBuilder::new()
            .memory_size(max_memory_bytes)
            .instances(2)
            .tables(4)
            .build();

        let mut store = Store::new(&engine, WasmHostState { limits });
        store.limiter(|state| &mut state.limits);

        let max_fuel = manifest.permissions.max_fuel.max(MIN_WASM_FUEL);
        store.set_fuel(max_fuel).map_err(wasm_err)?;

        let module = Module::new(&engine, wasm_bytes).map_err(wasm_err)?;
        if module.imports().next().is_some() {
            return Err(CorvusError::PolicyDenied(
                "Zero-Trust: los módulos WASM no pueden importar capacidades del host".to_string(),
            ));
        }

        let instance = Instance::new(&mut store, &module, &[]).map_err(wasm_err)?;

        let output = if let (Some(memory), Ok(alloc), Ok(run_utf8)) = (
            instance.get_memory(&mut store, "memory"),
            instance.get_typed_func::<i32, i32>(&mut store, "alloc"),
            instance.get_typed_func::<(i32, i32), i64>(&mut store, "run"),
        ) {
            let in_bytes = input.as_bytes();
            let in_len = i32::try_from(in_bytes.len()).map_err(|_| {
                CorvusError::Sandbox("Entrada demasiado grande para ABI WASM".to_string())
            })?;

            let ptr = alloc.call(&mut store, in_len).map_err(wasm_err)?;
            let ptr_usize = usize::try_from(ptr).map_err(|_| {
                CorvusError::Sandbox("alloc() devolvió un puntero negativo en WASM".to_string())
            })?;
            memory
                .write(&mut store, ptr_usize, in_bytes)
                .map_err(wasm_err)?;

            let packed_i64 = run_utf8.call(&mut store, (ptr, in_len)).map_err(wasm_err)?;
            decode_utf8_abi_output(&memory, &store, packed_i64)?
        } else if let Ok(run_i32) = instance.get_typed_func::<i32, i32>(&mut store, "run") {
            let fallback_len = i32::try_from(input.len()).unwrap_or(i32::MAX);
            let arg = input.trim().parse::<i32>().unwrap_or(fallback_len);
            let result = run_i32.call(&mut store, arg).map_err(wasm_err)?;
            result.to_string()
        } else {
            return Err(CorvusError::Sandbox(
                "El módulo WASM no exporta una ABI soportada (`memory`+`alloc`+`run(i32,i32)->i64` ni `run(i32)->i32`)"
                    .to_string(),
            ));
        };

        let remaining_fuel = store.get_fuel().unwrap_or(0);
        let fuel_consumed = max_fuel.saturating_sub(remaining_fuel);
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        Ok(SkillExecOutput {
            skill_name: manifest.name.clone(),
            mode: SkillExecutionMode::Wasm,
            output,
            exit_code: 0,
            fuel_consumed: Some(fuel_consumed),
            duration_ms,
        })
    }

    /// Ejecuta el módulo WASM dentro de `tokio::task::spawn_blocking` para no bloquear el executor.
    pub async fn execute_async(
        wasm_bytes: Vec<u8>,
        manifest: SkillManifest,
        input: String,
    ) -> Result<SkillExecOutput> {
        tokio::task::spawn_blocking(move || Self::execute(&wasm_bytes, &manifest, &input))
            .await
            .map_err(|e| CorvusError::Sandbox(format!("Error en hilo bloqueante WASM: {e}")))?
    }
}

fn decode_utf8_abi_output(
    memory: &wasmtime::Memory,
    store: &Store<WasmHostState>,
    packed_i64: i64,
) -> Result<String> {
    let packed = packed_i64 as u64;
    let out_ptr = (packed >> 32) as usize;
    let out_len = (packed & 0xffff_ffff) as usize;

    if out_len > MAX_WASM_OUTPUT_BYTES {
        return Err(CorvusError::Sandbox(format!(
            "Salida WASM excede límite máximo permitido ({out_len} > {MAX_WASM_OUTPUT_BYTES} bytes)"
        )));
    }

    let data = memory.data(store);
    let end = out_ptr.checked_add(out_len).ok_or_else(|| {
        CorvusError::Sandbox("Desbordamiento aritmético en puntero de salida WASM".to_string())
    })?;
    if end > data.len() {
        return Err(CorvusError::Sandbox(format!(
            "Salida WASM fuera de límites de memoria lineal ({out_ptr}..{end} > {})",
            data.len()
        )));
    }

    Ok(String::from_utf8_lossy(&data[out_ptr..end]).into_owned())
}

fn wasm_err(err: impl std::fmt::Display) -> CorvusError {
    CorvusError::Sandbox(format!("wasm error: {err}"))
}
