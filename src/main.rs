use parallel_evm::{
    bundle::{Bundle, Error, Replay},
    capture, check,
    parallel::{self, Config, Mode},
    report, serial,
};
use std::path::{Path, PathBuf};

const USAGE: &str = "usage:
  replay capture <rpc-url> <out-dir> <block>...      freeze historical blocks (network)
  replay check   <manifest> [workers] [seed]         compare every mode with serial and canonical receipts
  replay bench   <manifest> <out-dir> [repeats]      raw timings, tables and chart
  replay summarize <out-dir>                         rebuild tables and chart from raw.csv
  replay demo    <bundle>                            show one conflict and its ordered retry";

fn main() -> Result<(), Error> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |i: usize| args.get(i).map(String::as_str).ok_or(USAGE);
    match arg(0)? {
        "capture" => {
            for n in args.get(3..).filter(|n| !n.is_empty()).ok_or(USAGE)? {
                let bundle = capture::capture(arg(1)?, n.parse()?)?;
                let path = PathBuf::from(arg(2)?).join(format!("{n}.json.gz"));
                println!("{n} {} {}", bundle.write(&path)?, path.display());
            }
            Ok(())
        }
        "check" => {
            let workers = args.get(2).map_or(Ok(4), |w| w.parse())?;
            let seed = args.get(3).map(|s| s.parse()).transpose()?;
            for replay in report::load(Path::new(arg(1)?))? {
                check_block(&replay, workers, seed)?;
            }
            Ok(())
        }
        "bench" => report::bench(Path::new(arg(1)?), Path::new(arg(2)?), args.get(3).map_or(Ok(10), |r| r.parse())?),
        "summarize" => report::summarize(Path::new(arg(1)?)),
        "demo" => demo(&Bundle::read(Path::new(arg(1)?))?.0.prepare()?),
        _ => Err(USAGE.into()),
    }
}

/// Stop at the first mismatch so we never report a bad run.
fn check_block(replay: &Replay, workers: usize, jitter: Option<u64>) -> Result<(), Error> {
    let reference = serial::run(replay, true).map_err(|(i, e)| format!("serial tx {i}: {e}"))?;
    check::against_canonical(replay, &reference.results)?;
    print!("block {} {:4} txs: receipts root matches", replay.label, replay.txs.len());
    for mode in [Mode::Strict, Mode::Account, Mode::Slot] {
        let cfg = Config { mode, workers, window: 2 * workers, fallback: false, jitter, trace: true };
        let run = parallel::run(replay, &cfg).map_err(|(i, e)| format!("{mode:?} tx {i}: {e}"))?;
        check::against_serial(replay, &reference, &run).map_err(|m| format!("{m} (workers {workers}, seed {jitter:?})"))?;
        print!(" | {mode:?} equal, {} retried", run.stats.retried);
    }
    println!();
    Ok(())
}

fn demo(replay: &Replay) -> Result<(), Error> {
    check_block(replay, 4, None)?;
    let cfg = Config { mode: Mode::Slot, workers: 4, window: 8, fallback: false, jitter: None, trace: true };
    let run = parallel::run(replay, &cfg).map_err(|(i, e)| format!("tx {i}: {e}"))?;
    let c = run.stats.conflicts.iter().max_by_key(|c| c.wasted_gas).ok_or("this block had no conflict, run again or pick another")?;
    let receipt = &replay.canonical.as_ref().ok_or("demo needs a historical block")?.receipts[c.tx];
    println!("conflict : transaction {} read {:?} before transaction {} wrote it", c.tx, c.resource, c.writer);
    println!("discarded: {} gas of speculative work", c.wasted_gas);
    println!("retry    : {} gas, {} logs", run.commits[c.tx].result.tx_gas_used(), run.commits[c.tx].result.logs().len());
    println!("canonical: {} gas, {} logs, {}", receipt.gas_used, receipt.inner.logs().len(), receipt.transaction_hash);
    Ok(())
}
