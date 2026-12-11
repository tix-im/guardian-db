#![cfg(feature = "compute")]
//! Guardian Compute benchmarks: compiling and running WASM tasks in the local sandbox.
//!
//! ```bash
//! cargo bench --features compute --bench compute_benchmarks
//! cargo bench --features compute --bench compute_benchmarks -- compute/execute
//! ```
//!
//! Only the executor is measured. Delegating a task to a peer needs two nodes and is out
//! of scope here.
//!
//! `WasmRuntime` does not cache modules itself: the reusable unit is the [`CompiledTask`]
//! a caller keeps. `compute/module_reuse` compares keeping one with compiling per run,
//! which is the saving available to any executor that caches by blob hash.

mod common;
#[path = "common/crit.rs"]
mod crit;

use common::{knobs, payload};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use guardian_db::compute::{CompiledTask, ResourceLimits, WasmRuntime};
use std::fmt::Write as _;
use std::hint::black_box;

const KI: usize = 1024;
const MI: usize = 1024 * 1024;
const ENTRYPOINT: &str = "gdb_run";

/// The least a task can do: accept an input and return an empty output.
const NOOP_WAT: &str = r#"
    (module
      (memory (export "memory") 1)
      (func (export "gdb_alloc") (param i32) (result i32) (i32.const 1024))
      (func (export "gdb_run") (param i32 i32) (result i64) (i64.const 0)))
"#;

/// A linear congruential generator stepped `n` times, `n` being the little-endian `u32`
/// in the input. Returns the 8-byte state, so the loop cannot be optimised away.
const LOOP_WAT: &str = r#"
    (module
      (memory (export "memory") 1)
      (func (export "gdb_alloc") (param i32) (result i32) (i32.const 1024))
      (func (export "gdb_run") (param $ptr i32) (param $len i32) (result i64)
        (local $n i32)
        (local $x i64)
        (local.set $n (i32.load (local.get $ptr)))
        (block $done
          (loop $next
            (br_if $done (i32.eqz (local.get $n)))
            (local.set $x
              (i64.add
                (i64.mul (local.get $x) (i64.const 6364136223846793005))
                (i64.const 1442695040888963407)))
            (local.set $n (i32.sub (local.get $n) (i32.const 1)))
            (br $next)))
        (i64.store (i32.const 2048) (local.get $x))
        (i64.const 0x0000080000000008)))
"#;

/// Returns its input unchanged. The memory holds the input plus the page the allocator
/// starts in, so no `memory.grow` is needed.
fn echo_wat(max_input: usize) -> String {
    let pages = max_input.div_ceil(64 * KI) + 1;
    format!(
        r#"
        (module
          (memory (export "memory") {pages})
          (func (export "gdb_alloc") (param i32) (result i32) (i32.const 1024))
          (func (export "gdb_run") (param $ptr i32) (param $len i32) (result i64)
            (i64.or
              (i64.shl (i64.extend_i32_u (local.get $ptr)) (i64.const 32))
              (i64.extend_i32_u (local.get $len)))))
        "#
    )
}

/// The no-op task plus `functions` exported functions of some 20 instructions each, to
/// give the compiler an amount of code that can be scaled.
fn padded_wat(functions: usize) -> String {
    let mut wat = String::from(NOOP_WAT.trim_end().strip_suffix(')').expect("module"));
    for f in 0..functions {
        write!(
            wat,
            r#"
            (func (export "pad{f}") (param $a i64) (param $b i64) (result i64)
              (local $x i64)
              (local.set $x (i64.add (local.get $a) (i64.const {f})))
              (if (i64.gt_s (local.get $x) (local.get $b))
                (then (local.set $x (i64.mul (local.get $x) (local.get $b))))
                (else (local.set $x (i64.xor (local.get $x) (i64.rotl (local.get $b) (i64.const 7))))))
              (i64.add (local.get $x) (i64.shr_u (local.get $a) (i64.const 3))))"#
        )
        .expect("write to string");
    }
    wat.push(')');
    wat
}

fn wasm(wat: &str) -> Vec<u8> {
    wat::parse_str(wat).expect("valid WAT")
}

fn compile_task(runtime: &WasmRuntime, wat: &str) -> CompiledTask {
    runtime.compile(&wasm(wat)).expect("compile")
}

/// Cranelift compilation of raw `.wasm` bytes.
fn compile(c: &mut Criterion) {
    let runtime = WasmRuntime::new().expect("runtime");
    let mut group = c.benchmark_group("compute/compile");
    for functions in knobs::sweep(&[0], &[0, 100, 1_000], &[0, 100, 1_000, 10_000]) {
        let module = wasm(&padded_wat(functions));
        group.throughput(Throughput::Bytes(module.len() as u64));
        group.bench_function(BenchmarkId::new("padding_functions", functions), |b| {
            b.iter(|| runtime.compile(black_box(&module)).expect("compile"))
        });
    }
    group.finish();
}

/// A task that does nothing (the fixed price of a run: a fresh store, linking,
/// instantiation, two guest calls) with the module kept, and compiled for every run.
fn module_reuse(c: &mut Criterion) {
    let runtime = WasmRuntime::new().expect("runtime");
    let limits = ResourceLimits::default();
    let module = wasm(NOOP_WAT);
    let task = runtime.compile(&module).expect("compile");

    let mut group = c.benchmark_group("compute/module_reuse");
    group.bench_function("precompiled", |b| {
        b.iter(|| {
            runtime
                .execute(black_box(&task), ENTRYPOINT, b"", &limits)
                .expect("execute")
        })
    });
    group.bench_function("compile_every_run", |b| {
        b.iter(|| {
            let task = runtime.compile(black_box(&module)).expect("compile");
            runtime
                .execute(&task, ENTRYPOINT, b"", &limits)
                .expect("execute")
        })
    });
    group.finish();
}

/// Copying bytes into and out of the guest. The echo task runs the same few instructions
/// for any size, so growth is the two copies plus faulting in fresh guest memory.
fn echo(c: &mut Criterion) {
    let runtime = WasmRuntime::new().expect("runtime");
    let limits = ResourceLimits::default();
    let task = compile_task(&runtime, &echo_wat(MI));

    let mut group = c.benchmark_group("compute/execute_echo");
    for size in knobs::sweep(&[64], &[64, 16 * KI, MI], &[64, KI, 16 * KI, 256 * KI, MI]) {
        let input = payload::bytes(size as u64, size);
        let execution = runtime
            .execute(&task, ENTRYPOINT, &input, &limits)
            .expect("execute");
        assert_eq!(execution.output, input);

        group.throughput(Throughput::Bytes(size as u64));
        group.bench_with_input(
            BenchmarkId::from_parameter(payload::size_label(size)),
            &input,
            |b, input| {
                b.iter(|| {
                    runtime
                        .execute(&task, ENTRYPOINT, black_box(input), &limits)
                        .expect("execute")
                })
            },
        );
    }
    group.finish();
}

/// The loop task on a plain `wasmtime` engine: no fuel, no epoch checks, no memory
/// limiter, otherwise the same steps as `WasmRuntime::execute`.
struct Unmetered {
    engine: wasmtime::Engine,
    module: wasmtime::Module,
}

impl Unmetered {
    fn new(wasm: &[u8]) -> Self {
        let engine = wasmtime::Engine::default();
        let module = wasmtime::Module::new(&engine, wasm).expect("compile");
        Self { engine, module }
    }

    fn execute(&self, input: &[u8]) -> Vec<u8> {
        let mut store = wasmtime::Store::new(&self.engine, ());
        let instance = wasmtime::Linker::new(&self.engine)
            .instantiate(&mut store, &self.module)
            .expect("instantiate");
        let memory = instance.get_memory(&mut store, "memory").expect("memory");
        let alloc = instance
            .get_typed_func::<i32, i32>(&mut store, "gdb_alloc")
            .expect("gdb_alloc");
        let run = instance
            .get_typed_func::<(i32, i32), i64>(&mut store, ENTRYPOINT)
            .expect("entrypoint");
        let len = input.len() as i32;
        let ptr = alloc.call(&mut store, len).expect("allocate");
        memory
            .write(&mut store, ptr as usize, input)
            .expect("write input");
        let packed = run.call(&mut store, (ptr, len)).expect("run");
        let mut output = vec![0u8; packed as u32 as usize];
        memory
            .read(&store, (packed >> 32) as usize, &mut output)
            .expect("read output");
        output
    }
}

/// A CPU-bound task, sandboxed and on an engine without metering. The distance between
/// the two at high iteration counts is what fuel accounting and epoch checks cost; this
/// loop body is tiny, so it is close to the worst case.
fn cpu_bound(c: &mut Criterion) {
    let runtime = WasmRuntime::new().expect("runtime");
    let module = wasm(LOOP_WAT);
    let task = runtime.compile(&module).expect("compile");
    let unmetered = Unmetered::new(&module);
    // The default budget would stop the longest loop of the full profile.
    let limits = ResourceLimits {
        fuel: u64::MAX,
        ..ResourceLimits::default()
    };

    let mut group = c.benchmark_group("compute/cpu_loop");
    for iterations in knobs::sweep(
        &[1_000u32],
        &[1_000, 100_000, 1_000_000],
        &[1_000, 100_000, 1_000_000, 100_000_000],
    ) {
        let input = iterations.to_le_bytes();
        let execution = runtime
            .execute(&task, ENTRYPOINT, &input, &limits)
            .expect("execute");
        assert_eq!(execution.output, unmetered.execute(&input));
        assert!(execution.metrics.fuel_consumed > u64::from(iterations));

        group.throughput(Throughput::Elements(u64::from(iterations)));
        group.bench_with_input(
            BenchmarkId::new("sandboxed", iterations),
            &input,
            |b, input| {
                b.iter(|| {
                    runtime
                        .execute(&task, ENTRYPOINT, black_box(input), &limits)
                        .expect("execute")
                })
            },
        );
        group.bench_with_input(
            BenchmarkId::new("unmetered_wasmtime", iterations),
            &input,
            |b, input| b.iter(|| unmetered.execute(black_box(input))),
        );
    }
    group.finish();
}

criterion_group! {
    name = benches;
    config = crit::criterion();
    targets = compile, module_reuse, echo, cpu_bound
}
criterion_main!(benches);
