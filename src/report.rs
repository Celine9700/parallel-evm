//! Benchmark each configuration and build the report from the recorded timings.
use crate::{
    bundle::{Bundle, Error, Replay},
    check,
    parallel::{self, Config, Mode},
    serial, synthetic,
};
use alloy_primitives::B256;
use serde::Deserialize;
use std::{collections::BTreeMap, fmt::Write as _, path::Path, time::Instant};

#[derive(Deserialize)]
struct Manifest {
    evaluation: Vec<Item>,
}
#[derive(Deserialize)]
struct Item {
    file: String,
    input_hash: B256,
}

/// Reject any bundle whose uncompressed contents don't match the hash in the manifest.
pub fn load(manifest: &Path) -> Result<Vec<Replay>, Error> {
    let m: Manifest = serde_json::from_slice(&std::fs::read(manifest)?)?;
    let dir = manifest.parent().unwrap_or(Path::new("."));
    m.evaluation
        .iter()
        .map(|item| {
            let (bundle, hash) = Bundle::read(&dir.join(&item.file))?;
            if hash != item.input_hash {
                return Err(format!("{} changed: expected {}, got {hash}", item.file, item.input_hash).into());
            }
            bundle.prepare()
        })
        .collect()
}

const WORKERS: [usize; 6] = [1, 2, 4, 8, 16, 32];
const HEADER: &str = "set,block,txs,mode,workers,fallback,repeat,micros,executions,retried,fee_conflicts,app_conflicts,early_failures,wasted_gas,serial_from";

/// Check every configuration before timing it. Save the raw samples before computing summaries.
pub fn bench(manifest: &Path, out: &Path, repeats: usize) -> Result<(), Error> {
    if repeats == 0 {
        return Err("need at least one repeat".into());
    }
    let start = Instant::now();
    let mut blocks: Vec<_> = load(manifest)?.into_iter().map(|r| ("historical", r)).collect();
    let load_ms = start.elapsed().as_millis();
    for (label, every) in [("no shared slot", 0), ("1 in 4 shared", 4), ("all shared", 1)] {
        blocks.push(("synthetic", synthetic::load(label, 200, 150, every)));
    }
    let mut configs = vec![None];
    for mode in [Mode::Strict, Mode::Account, Mode::Slot] {
        for workers in WORKERS {
            for fallback in [false, true] {
                configs.push(Some(Config { mode, workers, window: 2 * workers, fallback, jitter: None, trace: false }));
            }
        }
    }

    let start = Instant::now();
    for (_, replay) in &blocks {
        let reference = serial::run(replay, true).map_err(|(i, e)| format!("{} tx {i}: {e}", replay.label))?;
        check::against_canonical(replay, &reference.results)?;
        for cfg in configs.iter().flatten() {
            let run = parallel::run(replay, &Config { trace: true, ..cfg.clone() }).map_err(|(i, e)| format!("{} tx {i}: {e}", replay.label))?;
            check::against_serial(replay, &reference, &run)?;
        }
    }
    let verify_ms = start.elapsed().as_millis();

    let mut raw = format!("{HEADER}\n");
    for (set, replay) in &blocks {
        for round in 0..repeats + 2 {
            for k in 0..configs.len() {
                let cfg = &configs[(k + round) % configs.len()];
                let start = Instant::now();
                let (micros, tail) = match cfg {
                    None => {
                        let run = serial::run(replay, false).map_err(|(i, e)| format!("tx {i}: {e}"))?;
                        (start.elapsed().as_micros(), format!("{},0,0,0,0,0,", run.results.len()))
                    }
                    Some(cfg) => {
                        let run = parallel::run(replay, cfg).map_err(|(i, e)| format!("tx {i}: {e}"))?;
                        let (micros, s) = (start.elapsed().as_micros(), run.stats);
                        let fee = s.conflicts.iter().filter(|c| c.fee_only).count();
                        let wasted: u64 = s.conflicts.iter().map(|c| c.wasted_gas).sum();
                        let from = s.serial_from.map(|i| i.to_string()).unwrap_or_default();
                        (micros, format!("{},{},{fee},{},{},{wasted},{from}", s.executions, s.retried, s.conflicts.len() - fee, s.early_failures))
                    }
                };
                if round < 2 {
                    continue; // warmup
                }
                let (mode, workers, fallback) = cfg.as_ref().map_or(("Serial".into(), 1, false), |c| (format!("{:?}", c.mode), c.workers, c.fallback));
                writeln!(raw, "{set},{},{},{mode},{workers},{fallback},{},{micros},{tail}", replay.label, replay.txs.len(), round - 2)?;
            }
        }
    }
    std::fs::create_dir_all(out)?;
    std::fs::write(out.join("raw.csv"), raw)?;

    // Rank conflicts by gas spent on discarded attempts.
    let mut hot: BTreeMap<_, (usize, u64)> = BTreeMap::new();
    for (_, replay) in blocks.iter().filter(|(set, _)| *set == "historical") {
        let cfg = Config { mode: Mode::Slot, workers: 8, window: 16, fallback: false, jitter: None, trace: false };
        for c in parallel::run(replay, &cfg).map_err(|(i, e)| format!("tx {i}: {e}"))?.stats.conflicts {
            let e = hot.entry(c.resource).or_default();
            *e = (e.0 + 1, e.1 + c.wasted_gas);
        }
    }
    let mut hot: Vec<_> = hot.into_iter().collect();
    hot.sort_by_key(|(_, (_, gas))| std::cmp::Reverse(*gas));
    let mut text = String::from("resource,discarded_attempts,wasted_gas\n");
    for (r, (n, gas)) in hot.iter().take(20) {
        writeln!(text, "{},{n},{gas}", format!("{r:?}").replace(", ", " "))?;
    }
    std::fs::write(out.join("conflicts.csv"), text)?;

    let info = |cmd: &str, args: &[&str]| {
        std::process::Command::new(cmd).args(args).output().map_or("unknown".into(), |o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let peak = std::fs::read_to_string("/proc/self/status")?.lines().find(|l| l.starts_with("VmHWM")).unwrap_or("VmHWM: unknown").to_string();
    let cpu = info("sh", &["-c", "lscpu | grep -E '^(Model name|CPU\\(s\\)|Core|Thread|L3)' | tr -s ' '"]);
    let env = format!("{cpu}\n{}\n{}\nload: {load_ms} ms\nverification: {verify_ms} ms\nrepeats: {repeats} after 2 warmups, caches warm\npeak memory {peak}\n", info("rustc", &["--version"]), info("uname", &["-sr"]));
    std::fs::write(out.join("environment.txt"), env)?;
    summarize(out)
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(f64::total_cmp);
    let n = v.len();
    (v[(n - 1) / 2] + v[n / 2]) / 2.0
}

fn quantile(v: &mut [f64], q: f64) -> f64 {
    v.sort_by(f64::total_cmp);
    v[((v.len() as f64 * q).ceil() as usize).clamp(1, v.len()) - 1]
}

/// Estimate a 95% interval for the median. Resample whole blocks because repeated runs share the same input.
fn bootstrap(blocks: &[f64]) -> (f64, f64) {
    let mut state = 0x5EED_u64;
    let mut draw = || {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) as usize % blocks.len()
    };
    let mut medians: Vec<f64> = (0..4000).map(|_| median(&mut (0..blocks.len()).map(|_| blocks[draw()]).collect::<Vec<_>>())).collect();
    (quantile(&mut medians, 0.025), quantile(&mut medians, 0.975))
}

/// Rebuild `summary.md` and `scaling.svg` from `raw.csv` alone.
pub fn summarize(out: &Path) -> Result<(), Error> {
    let raw = std::fs::read_to_string(out.join("raw.csv"))?;
    let rows: Vec<Vec<&str>> = raw.lines().skip(1).map(|l| l.split(',').collect()).collect();
    if raw.lines().next() != Some(HEADER) || rows.is_empty() || rows.iter().any(|r| r.len() != 15) {
        return Err("raw.csv does not have the expected columns".into());
    }
    let num = |s: &str| s.parse::<f64>().map_err(|e| format!("{s:?}: {e}"));
    let mut serial = BTreeMap::new();
    for r in rows.iter().filter(|r| r[3] == "Serial") {
        serial.insert((r[1], r[6]), num(r[7])?);
    }
    #[derive(Default)]
    struct Group<'a> {
        speedups: BTreeMap<&'a str, Vec<f64>>,
        latency: Vec<f64>,
        txs: f64,
        extra: f64,
        retried: f64,
    }
    let mut groups: BTreeMap<(&str, &str, &str, usize), Group> = BTreeMap::new();
    for r in &rows {
        let us = num(r[7])?;
        let base = serial.get(&(r[1], r[6])).ok_or("row without a paired serial run")?;
        let g = groups.entry((r[0], r[3], r[5], r[4].parse()?)).or_default();
        g.speedups.entry(r[1]).or_default().push(base / us);
        g.latency.push(us);
        g.txs += num(r[2])?;
        g.extra += num(r[8])? - num(r[2])?;
        g.retried += num(r[9])?;
    }
    let mut md = String::from("# Results\n\nGenerated by `replay summarize` from `raw.csv`. Speedup is paired with the serial run of the same round. The interval resamples whole blocks.\n");
    let mut line: BTreeMap<&str, Vec<(usize, f64)>> = BTreeMap::new();
    for set in ["historical", "synthetic"] {
        writeln!(md, "\n## {set}\n\n| Mode | Workers | Fallback | Median speedup | 95% interval | Worst block | p95 block ms | tx/s | Retried | Discarded executions |\n|---|---:|---|---:|---:|---:|---:|---:|---:|---:|")?;
        for ((_, mode, fallback, workers), g) in groups.iter_mut().filter(|(k, _)| k.0 == set) {
            let mut blocks: Vec<f64> = g.speedups.values_mut().map(|v| median(v)).collect();
            let (lo, hi) = bootstrap(&blocks);
            let worst = blocks.iter().copied().fold(f64::MAX, f64::min);
            let mid = median(&mut blocks);
            let p95 = quantile(&mut g.latency, 0.95) / 1e3;
            let tps = g.txs / (g.latency.iter().sum::<f64>() / 1e6);
            writeln!(md, "| {mode} | {workers} | {fallback} | {mid:.2} | {lo:.2}–{hi:.2} | {worst:.2} | {p95:.1} | {tps:.0} | {:.1}% | {:.1}% |", 100.0 * g.retried / g.txs, 100.0 * g.extra / g.txs)?;
            if set == "historical" && *fallback == "false" && *mode != "Serial" {
                line.entry(mode).or_default().push((*workers, mid));
            }
        }
    }
    writeln!(md, "\n## Per block, slot mode, 8 workers, always speculative\n\n| Block | Speedup |\n|---|---:|")?;
    for set in ["historical", "synthetic"] {
        for (block, v) in &mut groups.get_mut(&(set, "Slot", "false", 8)).ok_or("no slot rows")?.speedups {
            writeln!(md, "| {block} | {:.2} |", median(v))?;
        }
    }
    std::fs::write(out.join("summary.md"), md)?;
    std::fs::write(out.join("scaling.svg"), chart(&line))?;
    println!("wrote {}", out.display());
    Ok(())
}

/// Plot each mode's median speedup by worker count. Serial execution sets the baseline at 1.
fn chart(lines: &BTreeMap<&str, Vec<(usize, f64)>>) -> String {
    let top = lines.values().flatten().map(|p| p.1).fold(1.0, f64::max).ceil().max(2.0);
    let x = |w: usize| 70.0 + 96.0 * (w as f64).log2();
    let y = |v: f64| 330.0 - 250.0 * v / top;
    let mut s = String::from("<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 720 390\" font-family=\"system-ui,sans-serif\" font-size=\"12\" fill=\"#666666\"><rect width=\"720\" height=\"390\" fill=\"#ffffff\"/><text x=\"24\" y=\"28\" font-size=\"16\" fill=\"#191919\">Median speedup over serial, historical blocks</text>");
    let ticks = if top > 4.0 { 1.0 } else { 0.5 };
    for k in 0..=(top / ticks) as usize {
        let v = k as f64 * ticks;
        let ink = if v == 1.0 { "#666666" } else { "#e6e6e6" };
        let _ = write!(s, "<path d=\"M70 {0:.1}H550\" stroke=\"{ink}\"/><text x=\"60\" y=\"{1:.1}\" text-anchor=\"end\">{v}×</text>", y(v), y(v) + 4.0);
    }
    for w in WORKERS {
        let _ = write!(s, "<text x=\"{}\" y=\"350\" text-anchor=\"middle\">{w}</text>", x(w));
    }
    s += "<text x=\"310\" y=\"374\" text-anchor=\"middle\">Workers</text>";
    let mut last = Vec::new();
    for (mode, color) in [("Strict", "#257de0"), ("Account", "#f47230"), ("Slot", "#00b894")] {
        let Some(points) = lines.get(mode) else { continue };
        let path: Vec<String> = points.iter().map(|(w, v)| format!("{:.1} {:.1}", x(*w), y(*v))).collect();
        let _ = write!(s, "<path d=\"M{}\" fill=\"none\" stroke=\"{color}\" stroke-width=\"2\"/>", path.join("L"));
        for (w, v) in points {
            let _ = write!(s, "<circle cx=\"{:.1}\" cy=\"{:.1}\" r=\"4\" fill=\"{color}\" stroke=\"#ffffff\" stroke-width=\"2\"><title>{mode}, {w} workers: {v:.2}×</title></circle>", x(*w), y(*v));
        }
        last.push((y(points[points.len() - 1].1), mode, color, points[points.len() - 1].1));
    }
    // Move the labels at the ends of the lines apart so they don't overlap.
    last.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut floor = 0.0f64;
    for (at, mode, color, v) in last {
        floor = at.max(floor + 18.0);
        let _ = write!(s, "<circle cx=\"568\" cy=\"{floor:.1}\" r=\"4\" fill=\"{color}\"/><text x=\"578\" y=\"{:.1}\" fill=\"#191919\">{mode} {v:.2}×</text>", floor + 4.0);
    }
    s + "</svg>\n"
}
