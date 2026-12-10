// 手工基准测试辅助代码（默认 #[ignore]，不参与常规测试）：
// 这里以可读性优先，允许部分 lint 的宽松写法。
#![allow(clippy::single_match, clippy::collapsible_if, clippy::type_complexity)]
#![allow(clippy::get_first, clippy::manual_flatten)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

fn fmt_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB ({} bytes)", b / GB, bytes)
    } else if b >= MB {
        format!("{:.2} MB ({} bytes)", b / MB, bytes)
    } else if b >= KB {
        format!("{:.2} KB ({} bytes)", b / KB, bytes)
    } else {
        format!("{} bytes", bytes)
    }
}

fn size_fs_recursive(path: &Path) -> u64 {
    let mut size = 0u64;
    let entries = match fs::read_dir(path) {
        Ok(e) => e,
        Err(_) => return 0,
    };
    for entry in entries.flatten() {
        let p = entry.path();
        match entry.metadata() {
            Ok(meta) => {
                if meta.is_file() {
                    size += meta.len();
                } else if meta.is_dir() {
                    size += size_fs_recursive(&p);
                }
            }
            Err(_) => {}
        }
    }
    size
}

fn size_fs_iterative(path: &Path) -> u64 {
    let mut size = 0u64;
    let mut stack: Vec<PathBuf> = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            match entry.metadata() {
                Ok(meta) => {
                    if meta.is_file() {
                        size += meta.len();
                    } else if meta.is_dir() {
                        stack.push(entry.path());
                    }
                }
                Err(_) => {}
            }
        }
    }
    size
}

fn size_walkdir(path: &Path) -> u64 {
    walkdir::WalkDir::new(path)
        .follow_links(false)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

fn size_dua_core(path: &Path, threads: usize, order: dua_core::Order) -> u64 {
    let mut total = 0u64;
    let options = dua_core::Options::default();
    for item in dua_core::walk(path, threads, order, options, |_| true) {
        if let Ok(entry) = item {
            if entry.file_type.is_file() {
                if let Some(Ok(m)) = entry.metadata.as_ref() {
                    total += m.len();
                }
            }
        }
    }
    total
}

fn size_ignore_serial(path: &Path) -> u64 {
    let mut size = 0u64;
    let walker = ignore::WalkBuilder::new(path)
        .hidden(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .ignore(false)
        .follow_links(false)
        .build();
    for entry in walker {
        if let Ok(e) = entry {
            let is_file = e.file_type().map(|t| t.is_file()).unwrap_or(false);
            if is_file {
                if let Ok(m) = e.metadata() {
                    size += m.len();
                }
            }
        }
    }
    size
}

fn size_ignore_parallel(path: &Path) -> u64 {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    let total = Arc::new(AtomicU64::new(0));
    let walker = ignore::WalkBuilder::new(path)
        .hidden(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .ignore(false)
        .follow_links(false)
        .threads(num_cpus())
        .build_parallel();
    let total_clone = Arc::clone(&total);
    walker.run(|| {
        let total = Arc::clone(&total_clone);
        Box::new(move |entry| {
            if let Ok(e) = entry {
                let is_file = e.file_type().map(|t| t.is_file()).unwrap_or(false);
                if is_file {
                    if let Ok(m) = e.metadata() {
                        total.fetch_add(m.len(), Ordering::Relaxed);
                    }
                }
            }
            ignore::WalkState::Continue
        })
    });
    total.load(Ordering::Relaxed)
}

fn size_powershell(path: &Path) -> Result<u64, String> {
    let p = path.to_string_lossy();
    let script = format!(
        "(Get-ChildItem -LiteralPath '{}' -Recurse -Force -File -ErrorAction SilentlyContinue | Measure-Object -Property Length -Sum).Sum",
        p.replace("'", "''")
    );
    let output = Command::new("pwsh")
        .args(["-NoProfile", "-Command", &script])
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).to_string());
    }
    let s = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if s.is_empty() || s.eq_ignore_ascii_case("null") {
        return Ok(0);
    }
    let cleaned = s.replace(",", "").replace(" ", "");
    cleaned
        .parse::<u64>()
        .or_else(|_| cleaned.parse::<f64>().map(|f| f as u64))
        .map_err(|e| format!("parse error: {e}, output={s:?}"))
}

fn num_cpus() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
}

#[derive(Clone)]
struct BenchResult {
    name: String,
    size: Option<u64>,
    durations: Vec<Duration>,
    error: Option<String>,
}

fn run_bench<F>(name: &str, runs: usize, mut f: F) -> BenchResult
where
    F: FnMut() -> Result<u64, String>,
{
    let mut durations = Vec::new();
    let mut size: Option<u64> = None;
    let mut error: Option<String> = None;
    for _ in 0..runs {
        let start = Instant::now();
        match f() {
            Ok(s) => {
                durations.push(start.elapsed());
                if let Some(prev) = size {
                    if prev != s {
                        error = Some(format!("size mismatch: {prev} vs {s}"));
                    }
                }
                size = Some(s);
            }
            Err(e) => {
                error = Some(e);
                break;
            }
        }
    }
    BenchResult {
        name: name.to_string(),
        size,
        durations,
        error,
    }
}

fn shuffle<T>(items: &mut [T]) {
    let mut seed = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1);
    if seed == 0 {
        seed = 1;
    }
    for i in (1..items.len()).rev() {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        items.swap(i, (seed as usize) % (i + 1));
    }
}

/// Manual comparison benchmark for directory-size scanning methods.
///
/// Run with:
///   RUTARGET_BENCH_DIR=<path-to-target-dir> cargo test -p rutarget-core --test size_scan_bench -- --ignored --nocapture
///
/// Optional:
///   RUTARGET_BENCH_RUNS=5
#[test]
#[ignore]
fn bench_directory_size_methods() {
    let dir = std::env::var("RUTARGET_BENCH_DIR")
        .expect("set RUTARGET_BENCH_DIR to the directory to measure");
    let runs: usize = std::env::var("RUTARGET_BENCH_RUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3);
    let path = Path::new(&dir);
    assert!(path.exists(), "RUTARGET_BENCH_DIR does not exist: {dir}");

    let threads = num_cpus();
    println!("Directory: {}", path.display());
    println!("Runs: {runs}, CPUs: {threads}");
    println!();

    let mut benches: Vec<(String, Box<dyn FnMut() -> Result<u64, String> + '_>)> = Vec::new();
    benches.push((
        "fs_recursive (std)".into(),
        Box::new(|| Ok(size_fs_recursive(path))),
    ));
    benches.push((
        "fs_iterative (std)".into(),
        Box::new(|| Ok(size_fs_iterative(path))),
    ));
    benches.push(("walkdir".into(), Box::new(|| Ok(size_walkdir(path)))));
    benches.push((
        "rutarget::fsutil::directory_size (prod)".into(),
        Box::new(|| Ok(rutarget_core::fsutil::directory_size(path))),
    ));
    benches.push((
        "dua_core (1 thread, ParentFirst)".into(),
        Box::new(|| Ok(size_dua_core(path, 1, dua_core::Order::ParentFirst))),
    ));
    benches.push((
        format!("dua_core ({threads} threads, ParentFirst)"),
        Box::new(move || Ok(size_dua_core(path, threads, dua_core::Order::ParentFirst))),
    ));
    benches.push((
        format!("dua_core ({threads} threads, Completion)"),
        Box::new(move || Ok(size_dua_core(path, threads, dua_core::Order::Completion))),
    ));
    benches.push((
        "ignore (serial)".into(),
        Box::new(|| Ok(size_ignore_serial(path))),
    ));
    benches.push((
        "ignore (parallel)".into(),
        Box::new(|| Ok(size_ignore_parallel(path))),
    ));
    benches.push((
        "pwsh Get-ChildItem (Windows)".into(),
        Box::new(|| size_powershell(path)),
    ));

    shuffle(&mut benches);
    println!(
        "Order (shuffled): {}",
        benches
            .iter()
            .map(|(n, _)| n.as_str())
            .collect::<Vec<_>>()
            .join(" | ")
    );

    let mut results = Vec::new();
    for (name, mut f) in benches {
        let r = run_bench(&name, runs, &mut f);
        let avg = if r.durations.is_empty() {
            "-".into()
        } else {
            format!(
                "{:.2} ms",
                r.durations
                    .iter()
                    .map(|d| d.as_secs_f64() * 1000.0)
                    .sum::<f64>()
                    / r.durations.len() as f64
            )
        };
        println!("  done: {:<42} avg={avg}", r.name);
        results.push(r);
    }

    let ref_size = results.iter().filter_map(|r| r.size).next();
    println!();
    println!(
        "{:<42} {:>12} {:>12} {:>12} {:>12}  size",
        "method", "run1(ms)", "run2(ms)", "run3(ms)", "avg(ms)"
    );
    println!("{}", "-".repeat(130));
    for r in &results {
        let ms = |d: Duration| format!("{:.2}", d.as_secs_f64() * 1000.0);
        let r1 = r
            .durations
            .get(0)
            .map(|d| ms(*d))
            .unwrap_or_else(|| "-".into());
        let r2 = r
            .durations
            .get(1)
            .map(|d| ms(*d))
            .unwrap_or_else(|| "-".into());
        let r3 = r
            .durations
            .get(2)
            .map(|d| ms(*d))
            .unwrap_or_else(|| "-".into());
        let avg = if r.durations.is_empty() {
            "-".into()
        } else {
            format!(
                "{:.2}",
                r.durations
                    .iter()
                    .map(|d| d.as_secs_f64() * 1000.0)
                    .sum::<f64>()
                    / r.durations.len() as f64
            )
        };
        let size_str = match r.size {
            Some(s) => {
                let mut out = fmt_bytes(s);
                if let Some(rs) = ref_size {
                    if rs != s {
                        out.push_str("  [MISMATCH]");
                    }
                }
                out
            }
            None => "-".into(),
        };
        println!(
            "{:<42} {:>12} {:>12} {:>12} {:>12}  {size_str}",
            r.name, r1, r2, r3, avg
        );
        if let Some(e) = &r.error {
            println!("  ERROR: {e}");
        }
    }

    let mut ranked: Vec<_> = results.iter().filter(|r| !r.durations.is_empty()).collect();
    ranked.sort_by(|a, b| {
        let aa =
            a.durations.iter().map(|d| d.as_secs_f64()).sum::<f64>() / a.durations.len() as f64;
        let bb =
            b.durations.iter().map(|d| d.as_secs_f64()).sum::<f64>() / b.durations.len() as f64;
        aa.partial_cmp(&bb).unwrap()
    });
    println!();
    println!("Ranking (fastest avg):");
    for (i, r) in ranked.iter().enumerate() {
        let avg = r
            .durations
            .iter()
            .map(|d| d.as_secs_f64() * 1000.0)
            .sum::<f64>()
            / r.durations.len() as f64;
        println!("  {}. {} ({:.2} ms)", i + 1, r.name, avg);
    }
}
