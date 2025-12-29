//! Replay tests use the task IDs from the acceptance criteria.
use alloy_primitives::{Address, TxKind, U256, bytes};
use parallel_evm::{
    bundle::{Base, Bundle, Missing, Replay},
    check,
    parallel::{self, Config, Mode, ParallelRun, Resource},
    report,
    serial::{self, ExecError},
    synthetic::*,
};
use revm::state::AccountInfo;
use std::path::Path;

const MODES: [Mode; 3] = [Mode::Strict, Mode::Account, Mode::Slot];

fn cfg(mode: Mode, workers: usize) -> Config {
    Config { mode, workers, window: 2 * workers, fallback: false, jitter: None, trace: true }
}

/// Check that both engines agree, then return the parallel run for more checks.
fn agree(replay: &Replay, cfg: &Config) -> ParallelRun {
    let reference = serial::run(replay, true).unwrap_or_else(|(i, e)| panic!("{} serial tx {i}: {e}", replay.label));
    let run = parallel::run(replay, cfg).unwrap_or_else(|(i, e)| panic!("{} {cfg:?} tx {i}: {e}", replay.label));
    check::against_serial(replay, &reference, &run).unwrap_or_else(|m| panic!("{} {cfg:?}: {m}", replay.label));
    run
}

fn development() -> Bundle {
    Bundle::read(Path::new("fixtures/18000000.json.gz")).expect("development block").0
}

fn slot(n: u64) -> U256 {
    U256::from(n)
}

/// Cover the five required cases and a few ways the scheduler can trip up.
fn fixtures() -> Vec<Replay> {
    let zero = [(U256::ZERO, U256::ZERO)];
    let mut all = Vec::new();

    let mut f = Fixture::new(&[]);
    for i in 0..24 {
        f.send(user(i), TxKind::Call(user(100 + i)), 5, vec![]);
    }
    all.push(f.build("disjoint transfers"));

    let mut f = Fixture::new(&[]);
    for i in 0..12 {
        f.send(user(0), TxKind::Call(user(100 + i)), 5, vec![]);
    }
    all.push(f.build("one sender, sequential nonces"));

    let mut f = Fixture::new(&[(contract(1), COUNTER, &zero)]);
    f.call(user(0), contract(1), &[]).call(user(1), contract(1), &[]);
    all.push(f.build("two writes to one slot"));

    let mut f = Fixture::new(&[(contract(1), REVERTS, &[(slot(0), slot(9))])]);
    f.call(user(0), contract(1), &[]).call(user(1), contract(1), &[]);
    all.push(f.build("revert"));

    let slots = [0, 1, 2, 3].map(|k| (slot(k), slot(10 * k)));
    let mut f = Fixture::new(&[(contract(1), COPY, &slots)]);
    f.call(user(0), contract(1), &[3, 0]).call(user(1), contract(1), &[0, 1]).call(user(2), contract(1), &[1, 2]);
    all.push(f.build("third reads second"));

    let mut f = Fixture::new(&[(contract(1), PER_CALLER, &[])]);
    for i in 0..16 {
        f.declare_slot(contract(1), user(i).into_word().into());
        f.call(user(i), contract(1), &[]);
    }
    all.push(f.build("shared contract, separate slots"));

    let mut f = Fixture::new(&[(contract(1), READS_FEES, &zero)]);
    for i in 0..8 {
        f.send(user(i), TxKind::Call(user(100 + i)), 1, vec![]);
    }
    f.call(user(50), contract(1), &[]);
    all.push(f.build("reads the fee recipient"));

    let mut f = Fixture::new(&[]);
    f.fund(BENEFICIARY, 1_000_000_000_000);
    f.send(user(0), TxKind::Call(user(9)), 1, vec![]).send(BENEFICIARY, TxKind::Call(user(8)), 7, vec![]).send(user(1), TxKind::Call(BENEFICIARY), 3, vec![]);
    all.push(f.build("fee recipient sends and receives"));

    // Write, destroy, then read again. The last call must see an empty account.
    let mut f = Fixture::new(&[(contract(1), FRAGILE, &[(slot(0), slot(41)), (slot(1), slot(7))])]);
    f.call(user(0), contract(1), &[]).call(user(1), contract(1), &[1]).call(user(2), contract(1), &[]);
    all.push(f.build("self-destruct between two readers"));

    // The initcode copies the next eight bytes to deploy COUNTER. Call it twice.
    let deployed = user(0).create(0);
    let mut f = Fixture::new(&[]);
    let init = [&bytes!("6008600a5f3960085ff3")[..], &COUNTER[..]].concat();
    f.known_empty(deployed).send(user(0), TxKind::Create, 0, init).call(user(1), deployed, &[]).call(user(2), deployed, &[]);
    all.push(f.build("create, then use"));

    all.push(load("mixed load", 40, 20, 4));
    all
}

fn named(label: &str) -> Replay {
    fixtures().into_iter().find(|r| r.label == label).expect(label)
}

#[test]
fn p1_01_loading_is_reproducible_and_missing_state_is_named() {
    let path = Path::new("fixtures/18000000.json.gz");
    let (bundle, hash) = Bundle::read(path).unwrap();
    assert_eq!(hash, Bundle::read(path).unwrap().1);
    let copy = std::env::temp_dir().join(format!("p1-{}.json.gz", std::process::id()));
    assert_eq!(bundle.write(&copy).unwrap(), hash, "serialization must be stable");
    std::fs::remove_file(copy).unwrap();

    let run = |b: &Bundle| serial::run(&b.prepare().unwrap(), false).map(|_| ()).map_err(|(_, e)| e);
    run(&bundle).expect("complete bundle");

    // Remove one account or slot at a time. The error must name the missing key.
    let mut checked = 0;
    let slots: Vec<_> = bundle.prestate.iter().flat_map(|(a, p)| p.storage.keys().map(|k| (*a, *k))).collect();
    for (a, k) in slots.iter().step_by(slots.len() / 12) {
        let mut b = bundle.clone();
        b.prestate.get_mut(a).unwrap().storage.remove(k);
        if let Err(e) = run(&b) {
            assert_eq!(e, ExecError::Database(Missing::Slot(*a, *k)));
            checked += 1;
        }
    }
    assert!(checked >= 8, "only {checked} removed slots were noticed");
    let sender = bundle.block.transactions.as_transactions().unwrap()[0].inner.signer();
    let mut b = bundle.clone();
    b.prestate.remove(&sender);
    assert_eq!(run(&b), Err(ExecError::Database(Missing::Account(sender))));
}

#[test]
fn p1_01_tampered_bundles_are_rejected() {
    let good = development();
    let rejects = |what: &str, edit: &dyn Fn(&mut Bundle)| {
        let mut b = good.clone();
        edit(&mut b);
        let e = b.prepare().err().unwrap_or_else(|| panic!("accepted: {what}")).to_string();
        assert!(e.contains(what), "{what}: {e}");
    };
    rejects("header does not hash", &|b| b.block.header.inner.gas_used += 1);
    rejects("parent header", &|b| b.parent.inner.gas_used += 1);
    rejects("receipt root", &|b| b.receipts.swap(0, 1));
    rejects("one receipt per", &|b| drop(b.receipts.pop()));
    rejects("code does not hash", &|b| *b.codes.first_entry().unwrap().get_mut() = bytes!("00"));
    rejects("unsupported", &|b| b.fork = "cancun".into());
    let mut json = serde_json::to_value(&good).unwrap();
    json["block"]["transactions"].as_array_mut().unwrap().swap(0, 1);
    let swapped: Bundle = serde_json::from_value(json).unwrap();
    assert!(swapped.prepare().err().unwrap().to_string().contains("transaction root"));
}

#[test]
fn p1_02_serial_run_matches_canonical_receipts() {
    let replay = development().prepare().unwrap();
    let run = serial::run(&replay, true).unwrap();
    assert!(replay.txs.len() > 50);
    check::against_canonical(&replay, &run.results).unwrap();

    // Break one field at a time to check the comparison itself.
    use revm::context::result::ExecutionResult::Success;
    let i = run.results.iter().position(|r| !r.logs().is_empty()).unwrap();
    let mut bad = run.results.clone();
    if let Success { logs, .. } = &mut bad[i] {
        logs.pop();
    }
    let m = check::against_canonical(&replay, &bad).unwrap_err();
    assert_eq!((m.tx_index, m.field), (Some(i), "logs"));
    bad.swap(0, i);
    assert!(check::against_canonical(&replay, &bad).is_err());
}

#[test]
fn p1_03_controlled_fixtures_match_serial() {
    for replay in fixtures() {
        for mode in MODES {
            for workers in [1, 2, 4] {
                for fallback in [false, true] {
                    agree(&replay, &Config { fallback, ..cfg(mode, workers) });
                }
            }
        }
    }
}

#[test]
fn p1_03_expected_values() {
    let slots_of = |label: &str| agree(&named(label), &cfg(Mode::Slot, 4)).final_state;
    assert_eq!(slots_of("two writes to one slot")[&contract(1)].1[&slot(0)], slot(2));
    let s = &slots_of("third reads second")[&contract(1)].1;
    assert_eq!([s[&slot(0)], s[&slot(1)], s[&slot(2)]], [slot(31), slot(32), slot(33)]);
    assert!(!slots_of("revert").contains_key(&contract(1)), "a reverted call changes nothing");
    assert_eq!(slots_of("self-destruct between two readers")[&contract(1)].0, None);
    assert_eq!(slots_of("create, then use")[&user(0).create(0)].1[&slot(0)], slot(2));
    // Eight transfers use 21,000 gas each and pay a tip of 3 per gas.
    assert_eq!(slots_of("reads the fee recipient")[&contract(1)].1[&slot(0)], U256::from(8 * 21_000 * 3));
}

/// Vary the delays until transaction 1 reads the slot before transaction 0 commits.
#[test]
fn p1_03_induced_stale_dependency_reruns() {
    let replay = named("two writes to one slot");
    let stale = (0..40).find_map(|seed| {
        let run = agree(&replay, &Config { jitter: Some(seed), ..cfg(Mode::Slot, 3) });
        run.stats.conflicts.first().cloned().map(|c| (c, run.stats))
    });
    let (c, stats) = stale.expect("no schedule produced a stale read in 40 seeds");
    assert_eq!((c.tx, c.writer, c.resource), (1, 0, Resource::Slot(contract(1), U256::ZERO)));
    assert!(!c.fee_only && c.wasted_gas > 21_000);
    assert!(stats.retried == 1 && stats.executions >= 3, "{stats:?}");
}

/// Even unrelated transfers pay the same fee recipient. Strict mode sees that conflict.
/// Deferring the fees should remove it unless a transaction actually reads the balance.
#[test]
fn p1_03_fee_dependency_is_reported_not_hidden() {
    let seeds = |label: &str, mode| -> Vec<_> {
        let replay = named(label);
        (0..12).flat_map(|s| agree(&replay, &Config { jitter: Some(s), ..cfg(mode, 4) }).stats.conflicts).collect()
    };
    let strict = seeds("disjoint transfers", Mode::Strict);
    assert!(!strict.is_empty() && strict.iter().all(|c| c.fee_only && c.resource.address() == BENEFICIARY));
    assert!(seeds("disjoint transfers", Mode::Account).is_empty());
    assert!(seeds("reads the fee recipient", Mode::Account).iter().any(|c| c.tx == 8 && c.fee_only));
    assert!(!seeds("shared contract, separate slots", Mode::Account).is_empty());
    assert!(seeds("shared contract, separate slots", Mode::Slot).is_empty());
}

#[test]
fn p1_03_contention_falls_back_to_serial() {
    let replay = load("hot slot", 80, 50, 1);
    let run = (0..20)
        .map(|s| agree(&replay, &Config { fallback: true, jitter: Some(s), ..cfg(Mode::Slot, 4) }))
        .find(|r| r.stats.serial_from.is_some())
        .expect("a fully contended block must trip the fallback");
    assert!(run.stats.serial_from.unwrap() >= 16);
    let calm = agree(&load("calm", 80, 50, 0), &Config { fallback: true, ..cfg(Mode::Slot, 4) });
    assert_eq!(calm.stats.serial_from, None);
}

/// Both engines must reject the same transaction at the same index.
#[test]
fn p1_03_invalid_transaction_is_rejected_at_its_turn() {
    let mut replay = named("disjoint transfers");
    replay.txs[7].nonce = 5;
    let serial_error = serial::run(&replay, false).err().unwrap();
    assert_eq!(serial_error.0, 7);
    for workers in [1, 4] {
        assert_eq!(parallel::run(&replay, &cfg(Mode::Slot, workers)).err().unwrap(), serial_error);
    }
    replay.base = Base::default();
    replay.base.insert(replay.txs[0].caller, AccountInfo::from_balance(U256::from(u64::MAX)), &[]);
    let TxKind::Call(to) = replay.txs[0].kind else { unreachable!() };
    assert_eq!(parallel::run(&replay, &cfg(Mode::Slot, 4)).err().unwrap(), (0, ExecError::Database(Missing::Account(to))));
}

#[test]
fn p1_04_historical_blocks_match_under_varied_completion_order() {
    let blocks = report::load(Path::new("fixtures/evaluation.json")).unwrap();
    assert!(blocks.len() >= 10, "{} blocks", blocks.len());
    std::thread::scope(|scope| {
        for replay in &blocks {
            scope.spawn(move || {
                let reference = serial::run(replay, true).unwrap_or_else(|(i, e)| panic!("{} tx {i}: {e}", replay.label));
                check::against_canonical(replay, &reference.results).unwrap();
                for (mode, workers, jitter) in [
                    (Mode::Strict, 2, None),
                    (Mode::Account, 4, Some(1)),
                    (Mode::Slot, 2, Some(2)),
                    (Mode::Slot, 4, Some(3)),
                    (Mode::Slot, 8, None),
                ] {
                    let run = parallel::run(replay, &Config { jitter, ..cfg(mode, workers) })
                        .unwrap_or_else(|(i, e)| panic!("{} {mode:?} tx {i}: {e}", replay.label));
                    check::against_serial(replay, &reference, &run).unwrap_or_else(|m| panic!("{mode:?} {workers}: {m}"));
                    check::against_canonical(replay, run.commits.iter().map(|c| &c.result)).unwrap();
                }
            });
        }
    });
}

#[test]
fn p1_04_altered_results_halt_reporting() {
    let replay = named("mixed load");
    let reference = serial::run(&replay, true).unwrap();
    let fresh = || parallel::run(&replay, &cfg(Mode::Slot, 2)).unwrap();
    let field = |run: &ParallelRun| check::against_serial(&replay, &reference, run).unwrap_err();

    let mut run = fresh();
    run.commits[5].beneficiary_balance += U256::from(1);
    assert_eq!((field(&run).tx_index, field(&run).field), (Some(5), "beneficiary_balance"));

    let mut run = fresh();
    run.commits[3].state.get_mut(&user(3)).unwrap().info.balance -= U256::from(1);
    assert_eq!((field(&run).tx_index, field(&run).field), (Some(3), "writes"));

    let mut run = fresh();
    run.final_state.remove(&contract(2) as &Address);
    assert_eq!(field(&run).field, "final_state");

    let mut run = fresh();
    run.commits.pop();
    assert_eq!(field(&run).field, "transactions");
}
