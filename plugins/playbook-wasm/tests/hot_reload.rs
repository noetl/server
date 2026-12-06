//! Compile → load → run → hot-reload, in a wasmtime host shaped like the
//! worker's (`worker/src/plugin.rs`): a module cache keyed by
//! `(path, version)` that reloads when the bytes' digest changes, plus a fuel
//! limit of its own (RFC §7.2). The worker's plug-in host also bounds every
//! call, by default with 10_000_000_000 fuel, a 30 s epoch timeout and a 1 GiB
//! memory cap (`NOETL_WASM_FUEL` / `NOETL_WASM_TIMEOUT_MS` /
//! `NOETL_WASM_MAX_MEMORY_MB`); the tests here pick their own fuel, and a
//! host built with [`Host::with_memory_cap`] caps linear memory the way the
//! worker does (a `StoreLimits` resource limiter).
//!
//! Needs two built modules; `ci/hot_reload.sh` builds them and sets
//! `PBC_V1` / `PBC_V2`. Skipped otherwise.

use std::collections::HashMap;

use serde_json::{json, Value};
use wasmtime::{Config, Engine, Instance, Linker, Module, Store, StoreLimits, StoreLimitsBuilder};

struct Host {
    engine: Engine,
    cache: HashMap<(String, u32), (String, Module)>,
    reloads: usize,
    /// Linear-memory cap per store, in bytes (`None`: unlimited).
    memory_cap: Option<usize>,
}

/// The worker keys a module by the SHA-256 of its bytes (`PluginKey.digest`).
fn sha(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    hex::encode(sha2::Sha256::digest(bytes))
}

impl Host {
    fn new() -> Self {
        let mut cfg = Config::new();
        cfg.consume_fuel(true);
        Host {
            engine: Engine::new(&cfg).unwrap(),
            cache: HashMap::new(),
            reloads: 0,
            memory_cap: None,
        }
    }

    /// A host whose stores cap linear memory at `bytes`, like the worker's
    /// `NOETL_WASM_MAX_MEMORY_MB` (a refused `memory.grow` returns -1).
    fn with_memory_cap(bytes: usize) -> Self {
        Host { memory_cap: Some(bytes), ..Host::new() }
    }

    /// A store with `fuel` and this host's memory cap.
    fn store(&self, fuel: u64) -> Store<StoreLimits> {
        let mut limits = StoreLimitsBuilder::new();
        if let Some(cap) = self.memory_cap {
            limits = limits.memory_size(cap);
        }
        let mut store = Store::new(&self.engine, limits.build());
        store.limiter(|l| l);
        store.set_fuel(fuel).unwrap();
        store
    }

    /// The worker's `ensure_loaded_by_ref`: same (path, version), new digest → reload.
    fn ensure(&mut self, path: &str, version: u32, bytes: &[u8]) -> &Module {
        let digest = sha(bytes);
        let key = (path.to_string(), version);
        let stale = self
            .cache
            .get(&key)
            .map(|(d, _)| d != &digest)
            .unwrap_or(true);
        if stale {
            if self.cache.contains_key(&key) {
                self.reloads += 1;
            }
            let m = Module::new(&self.engine, bytes).expect("module compiles");
            assert_eq!(
                m.imports().count(),
                0,
                "a compiled playbook must import nothing"
            );
            self.cache.insert(key.clone(), (digest, m));
        }
        &self.cache[&key].1
    }

    fn call(
        &self,
        module: &Module,
        entry: &str,
        input: &[u8],
        fuel: u64,
    ) -> Result<Vec<u8>, String> {
        let mut store = self.store(fuel);
        let instance = Linker::new(&self.engine)
            .instantiate(&mut store, module)
            .map_err(|e| e.to_string())?;
        call_packed(&mut store, &instance, entry, input)
    }
}

fn call_packed(
    store: &mut Store<StoreLimits>,
    instance: &Instance,
    entry: &str,
    input: &[u8],
) -> Result<Vec<u8>, String> {
    let memory = instance
        .get_memory(&mut *store, "memory")
        .ok_or("no memory export")?;
    let packed = if entry == "digest" {
        let f = instance
            .get_typed_func::<(), i64>(&mut *store, "digest")
            .map_err(|e| e.to_string())?;
        f.call(&mut *store, ()).map_err(|e| e.to_string())?
    } else {
        let alloc = instance
            .get_typed_func::<u32, u32>(&mut *store, "alloc")
            .map_err(|e| e.to_string())?;
        let ptr = alloc
            .call(&mut *store, input.len() as u32)
            .map_err(|e| e.to_string())?;
        memory
            .write(&mut *store, ptr as usize, input)
            .map_err(|e| e.to_string())?;
        let run = instance
            .get_typed_func::<(u32, u32), i64>(&mut *store, entry)
            .map_err(|e| e.to_string())?;
        run.call(&mut *store, (ptr, input.len() as u32))
            .map_err(|e| format!("{e:#}"))?
    };
    let (ptr, len) = ((packed >> 32) as usize, (packed & 0xffff_ffff) as usize);
    let mut out = vec![0u8; len];
    memory
        .read(&*store, ptr, &mut out)
        .map_err(|e| e.to_string())?;
    Ok(out)
}

fn yaml_digest(file: &str) -> String {
    let y =
        std::fs::read_to_string(format!("{}/examples/{file}", env!("CARGO_MANIFEST_DIR"))).unwrap();
    noetl_orchestrate_core::catalog::playbook_digest(&y).unwrap()
}

#[test]
fn compile_load_run_and_hot_reload() {
    let (Ok(p1), Ok(p2)) = (std::env::var("PBC_V1"), std::env::var("PBC_V2")) else {
        eprintln!("skipped: PBC_V1/PBC_V2 not set (run ci/hot_reload.sh)");
        return;
    };
    let (v1, v2) = (std::fs::read(&p1).unwrap(), std::fs::read(&p2).unwrap());
    let mut host = Host::new();
    let fuel = 2_000_000_000;

    // v1: the module reports the catalog digest of the YAML it was compiled from.
    let m = host.ensure("compiled/sum", 1, &v1).clone();
    let d1 = String::from_utf8(host.call(&m, "digest", b"", fuel).unwrap()).unwrap();
    assert_eq!(d1, yaml_digest("sum.yaml"));
    let out: Value = serde_json::from_slice(
        &host
            .call(&m, "run", br#"{"workload":{"a":2,"b":3}}"#, fuel)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        (out["status"].as_str(), &out["result"]["answer"]),
        (Some("COMPLETED"), &json!(50)),
        "{out}"
    );
    eprintln!(
        "v1 {d1}: answer={} rounds={} commands={}",
        out["result"]["answer"], out["rounds"], out["commands"]
    );

    // The same bytes again: no reload.
    host.ensure("compiled/sum", 1, &v1);
    assert_eq!(host.reloads, 0);

    // Hot reload: same (path, version), new bytes → new digest → new module.
    let m2 = host.ensure("compiled/sum", 1, &v2).clone();
    assert_eq!(host.reloads, 1);
    let d2 = String::from_utf8(host.call(&m2, "digest", b"", fuel).unwrap()).unwrap();
    assert_eq!(d2, yaml_digest("sum_v2.yaml"));
    assert_ne!(d1, d2);
    let out2: Value = serde_json::from_slice(
        &host
            .call(&m2, "run", br#"{"workload":{"a":2,"b":3}}"#, fuel)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(out2["result"]["answer"], json!(500), "{out2}");
    eprintln!(
        "v2 {d2}: answer={} (hot-reloaded, reloads={})",
        out2["result"]["answer"], host.reloads
    );

    // Deterministic: the same input yields the same bytes.
    assert_eq!(
        host.call(&m2, "run", br#"{"workload":{"a":4}}"#, fuel)
            .unwrap(),
        host.call(&m2, "run", br#"{"workload":{"a":4}}"#, fuel)
            .unwrap()
    );

    // Fuel bounds a run: a starved store traps instead of running away.
    let starved = host.call(&m2, "run", b"{}", 10_000);
    assert!(
        starved
            .as_ref()
            .is_err_and(|e| e.to_lowercase().contains("fuel")),
        "{starved:?}"
    );
}

/// The worker's default plug-in fuel (`worker/src/plugin.rs`, `NOETL_WASM_FUEL`).
const WORKER_DEFAULT_FUEL: u64 = 10_000_000_000;

/// Call `run` the way the worker does, then (on the SAME instance, as a host
/// that keeps it would) read `last_error`. Returns the `run` result with its
/// wasmtime error intact, and the `last_error` text.
fn run_then_last_error(host: &Host, module: &Module, input: &[u8], fuel: u64) -> (Result<Vec<u8>, wasmtime::Error>, String, u64) {
    let mut store = host.store(fuel);
    let instance = Linker::new(&host.engine).instantiate(&mut store, module).unwrap();
    let memory = instance.get_memory(&mut store, "memory").unwrap();
    let alloc = instance.get_typed_func::<u32, u32>(&mut store, "alloc").unwrap();
    let ptr = alloc.call(&mut store, input.len() as u32).unwrap();
    memory.write(&mut store, ptr as usize, input).unwrap();
    let run = instance.get_typed_func::<(u32, u32), i64>(&mut store, "run").unwrap();
    let read = |store: &Store<StoreLimits>, packed: i64| {
        let (p, l) = ((packed >> 32) as usize, (packed & 0xffff_ffff) as usize);
        let mut out = vec![0u8; l];
        memory.read(store, p, &mut out).unwrap();
        out
    };
    let result = run.call(&mut store, (ptr, input.len() as u32)).map(|packed| read(&store, packed));
    let used = fuel - store.get_fuel().unwrap();
    // Enough fuel to copy a message out, whatever `run` left.
    store.set_fuel(100_000_000).unwrap();
    let last = instance.get_typed_func::<(), i64>(&mut store, "last_error").unwrap();
    let packed = last.call(&mut store, ()).unwrap();
    (result, String::from_utf8(read(&store, packed)).unwrap(), used)
}

/// A pure playbook that fails at run time traps `run` (the worker sees a step
/// failure), instead of returning `{"error": ...}` bytes it would report as
/// success; `last_error` then names the reason. ci/hot_reload.sh sets
/// PBC_THROW / PBC_LOOP.
#[test]
fn a_failing_compiled_playbook_traps() {
    let (Ok(throw), Ok(looping)) = (std::env::var("PBC_THROW"), std::env::var("PBC_LOOP")) else {
        eprintln!("skipped: PBC_THROW/PBC_LOOP not set (run ci/hot_reload.sh)");
        return;
    };
    let mut host = Host::new();

    let m = host.ensure("compiled/failing/throw_rhai", 1, &std::fs::read(&throw).unwrap()).clone();
    let (r, last, used) = run_then_last_error(&host, &m, b"{}", WORKER_DEFAULT_FUEL);
    let err = r.expect_err("a throwing rhai step must trap, not return output");
    assert_eq!(err.downcast_ref::<wasmtime::Trap>(), Some(&wasmtime::Trap::UnreachableCodeReached), "{err:#}");
    assert!(last.contains("step 'start'") && last.contains("Rhai error") && last.contains("refused: no snow today"), "{last}");
    eprintln!("throw_rhai: trap ({used} fuel), last_error = {last}");

    let m = host.ensure("compiled/failing/loop_forever", 1, &std::fs::read(&looping).unwrap()).clone();
    let t = std::time::Instant::now();
    let (r, last, used) = run_then_last_error(&host, &m, b"{}", WORKER_DEFAULT_FUEL);
    let took = t.elapsed();
    let err = r.expect_err("an endless rhai loop must trap, not return output");
    let trap = err.downcast_ref::<wasmtime::Trap>().copied();
    eprintln!("loop_forever: {trap:?} after {took:?} ({used} fuel), last_error = {last}");
    // Under the worker's default fuel, the module's own operations rail stops
    // it first: a deterministic rhai error, not fuel exhaustion.
    assert_eq!(trap, Some(wasmtime::Trap::UnreachableCodeReached), "{err:#}");
    assert!(last.contains("Rhai error") && last.contains("Too many operations"), "{last}");
    assert!(took < std::time::Duration::from_secs(30), "loop_forever took {took:?}");

    // Starved of fuel, the same module still traps (the host's line of defence).
    let (r, _, _) = run_then_last_error(&host, &m, b"{}", 10_000_000);
    let err = r.expect_err("starved run must trap");
    assert_eq!(err.downcast_ref::<wasmtime::Trap>(), Some(&wasmtime::Trap::OutOfFuel), "{err:#}");
}

/// The pure-rhai module (ci/hot_reload.sh sets PBC_RHAI) gives, in the
/// worker-shaped host, byte-for-byte what the native drive gives.
#[test]
fn a_compiled_rhai_playbook_matches_the_native_drive() {
    let Ok(p) = std::env::var("PBC_RHAI") else {
        eprintln!("skipped: PBC_RHAI not set (run ci/hot_reload.sh)");
        return;
    };
    let bytes = std::fs::read(&p).unwrap();
    let mut host = Host::new();
    let m = host.ensure("compiled/pure_rhai", 1, &bytes).clone();
    let digest = String::from_utf8(host.call(&m, "digest", b"", 2_000_000_000).unwrap()).unwrap();
    assert_eq!(digest, yaml_digest("pure_rhai.yaml"));
    let y = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/examples/pure_rhai.yaml")).unwrap();
    let v = noetl_orchestrate_core::catalog::playbook_value(&y).unwrap();
    let pb = noetl_orchestrate_core::dsl::canonical_json(&v);
    for input in [json!({}), json!({"workload": {"message": "rain {{ x }} tomorrow?", "limit": 2}})] {
        let wasm = host.call(&m, "run", input.to_string().as_bytes(), 2_000_000_000).unwrap();
        let native = serde_json::to_vec(&serde_json::to_value(
            noetl_playbook_wasm::drive(&pb, &digest, &input).unwrap(),
        ).unwrap()).unwrap();
        assert_eq!(String::from_utf8(wasm).unwrap(), String::from_utf8(native).unwrap(), "{input}");
    }
    eprintln!("pure_rhai.wasm == native drive ({digest})");
}

/// The memory cap the grow test uses: the worker's cap is 1 GiB
/// (`NOETL_WASM_MAX_MEMORY_MB`); a smaller one keeps the test fast.
const TEST_MEMORY_CAP: usize = 256 << 20;

/// A runaway `s += s` (examples/failing/grow_forever.yaml, ci/hot_reload.sh
/// sets PBC_GROW). The module sets no rhai size rail (`RhaiLimits`), so the
/// host's memory cap is what stops it: `memory.grow` is refused, the
/// allocation fails, the module aborts, and `run` TRAPS (a step failure), fast.
#[test]
fn unbounded_growth_traps_under_the_host_memory_cap() {
    let Ok(grow) = std::env::var("PBC_GROW") else {
        eprintln!("skipped: PBC_GROW not set (run ci/hot_reload.sh)");
        return;
    };
    let mut host = Host::with_memory_cap(TEST_MEMORY_CAP);
    let m = host.ensure("compiled/failing/grow_forever", 1, &std::fs::read(&grow).unwrap()).clone();
    let t = std::time::Instant::now();
    let mut store = host.store(WORKER_DEFAULT_FUEL);
    let instance = Linker::new(&host.engine).instantiate(&mut store, &m).unwrap();
    let r = call_packed_raw(&mut store, &instance, b"{}");
    let took = t.elapsed();
    let err = r.expect_err("unbounded growth must trap, not return output");
    let trap = err.downcast_ref::<wasmtime::Trap>().copied();
    let fuel_left = store.get_fuel().unwrap();
    eprintln!(
        "grow_forever: {trap:?} after {took:?} ({} fuel), {err:#}",
        WORKER_DEFAULT_FUEL - fuel_left
    );
    assert!(
        matches!(trap, Some(wasmtime::Trap::UnreachableCodeReached | wasmtime::Trap::OutOfFuel)),
        "expected an abort (unreachable) or fuel trap: {err:#}"
    );
    assert!(took < std::time::Duration::from_secs(5), "grow_forever took {took:?}");
    // It was the cap that stopped it: memory grew to near the cap, not past it.
    let mem = instance.get_memory(&mut store, "memory").unwrap().data_size(&store);
    eprintln!("grow_forever: linear memory {} MiB at the trap (cap {} MiB)", mem >> 20, TEST_MEMORY_CAP >> 20);
    assert!(mem >= TEST_MEMORY_CAP / 2 && mem <= TEST_MEMORY_CAP, "memory {mem} vs cap {TEST_MEMORY_CAP}");
}

/// `alloc` + `run` on `instance`, keeping the wasmtime error (to inspect the trap).
fn call_packed_raw(store: &mut Store<StoreLimits>, instance: &Instance, input: &[u8]) -> Result<i64, wasmtime::Error> {
    let memory = instance.get_memory(&mut *store, "memory").unwrap();
    let alloc = instance.get_typed_func::<u32, u32>(&mut *store, "alloc")?;
    let ptr = alloc.call(&mut *store, input.len() as u32)?;
    memory.write(&mut *store, ptr as usize, input)?;
    let run = instance.get_typed_func::<(u32, u32), i64>(&mut *store, "run")?;
    run.call(&mut *store, (ptr, input.len() as u32))
}
