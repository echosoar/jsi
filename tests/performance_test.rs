use jsi::{JSI, value::Value};
use std::hint::black_box;
use std::time::{Duration, Instant};

const FIBONACCI_SOURCE: &str = "\
  function fibonacci(n) {\n\
    if (n <= 1) return n;\n\
    return fibonacci(n - 1) + fibonacci(n - 2);\n\
  }\n\
  fibonacci(25)\n\
";
const EXPECTED_RESULT: Value = Value::Number(75025.0);
const RECURSIVE_CALLS: u64 = 242_785;
const WARMUP_RUNS: usize = 1;
const SAMPLE_COUNT: usize = 5;
const RUNS_PER_SAMPLE: u64 = 1;

fn time_runtime(run: &mut impl FnMut() -> Value, label: &str, sample_index: usize) -> Duration {
  let started = Instant::now();
  for _ in 0..RUNS_PER_SAMPLE {
    let result = black_box(run());
    assert_eq!(result, EXPECTED_RESULT, "sample {sample_index} produced an incorrect result for {label}");
  }
  started.elapsed().div_f64(RUNS_PER_SAMPLE as f64)
}

fn print_runtime_summary(label: &str, samples: &[Duration]) -> Duration {
  let mean = samples.iter().copied().sum::<Duration>().div_f64(samples.len() as f64);
  let min = samples.iter().copied().min().unwrap();
  let mut sorted_samples = samples.to_vec();
  sorted_samples.sort();
  let median = sorted_samples[sorted_samples.len() / 2];
  let calls_per_second = RECURSIVE_CALLS as f64 / median.as_secs_f64();
  let nanoseconds_per_call = median.as_nanos() as f64 / RECURSIVE_CALLS as f64;
  let sample_ms = samples.iter()
    .map(|duration| format!("{:.3}", duration.as_secs_f64() * 1000.0))
    .collect::<Vec<_>>()
    .join(", ");

  println!(
    "{label}: median={:.3} ms/run, mean={:.3} ms/run, min={:.3} ms/run, {:.0} calls/s, {:.0} ns/call, samples_ms=[{}]",
    median.as_secs_f64() * 1000.0,
    mean.as_secs_f64() * 1000.0,
    min.as_secs_f64() * 1000.0,
    calls_per_second,
    nanoseconds_per_call,
    sample_ms,
  );
  median
}

fn run_fibonacci_benchmark() {
  let mut parser = JSI::new();
  let parse_started = Instant::now();
  let program = parser.parse(FIBONACCI_SOURCE.to_string()).unwrap();
  let parse_duration = parse_started.elapsed();

  let mut ast_runtime = JSI::new();
  let mut run_ast = || ast_runtime.run_program(black_box(&program)).unwrap();
  for _ in 0..WARMUP_RUNS {
    assert_eq!(run_ast(), EXPECTED_RESULT);
  }

  let mut bytecode_runtime = JSI::new();
  let mut run_bytecode = || bytecode_runtime.run_program_with_bytecode(black_box(&program)).unwrap();
  for _ in 0..WARMUP_RUNS {
    assert_eq!(run_bytecode(), EXPECTED_RESULT);
  }

  let mut ast_samples = Vec::with_capacity(SAMPLE_COUNT);
  let mut bytecode_samples = Vec::with_capacity(SAMPLE_COUNT);
  for sample_index in 0..SAMPLE_COUNT {
    if sample_index % 2 == 0 {
      ast_samples.push(time_runtime(&mut run_ast, "AST", sample_index));
      bytecode_samples.push(time_runtime(&mut run_bytecode, "Bytecode", sample_index));
    } else {
      bytecode_samples.push(time_runtime(&mut run_bytecode, "Bytecode", sample_index));
      ast_samples.push(time_runtime(&mut run_ast, "AST", sample_index));
    }
  }

  let ast_median = print_runtime_summary("AST", &ast_samples);
  let bytecode_median = print_runtime_summary("Bytecode", &bytecode_samples);

  let profile = if cfg!(debug_assertions) { "debug" } else { "release" };
  println!("Fibonacci(25): profile={profile}, parse={:.3} ms, AST/Bytecode median ratio={:.2}x",
    parse_duration.as_secs_f64() * 1000.0,
    ast_median.as_secs_f64() / bytecode_median.as_secs_f64(),
  );
}

#[test]
fn run_fibonacci_performance() {
  std::thread::Builder::new()
    .name(String::from("fibonacci-performance"))
    .stack_size(16 * 1024 * 1024)
    .spawn(run_fibonacci_benchmark)
    .unwrap()
    .join()
    .unwrap();
}
