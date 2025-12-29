//! Workers run transactions against read-only snapshots. One thread commits them in
//! block order and retries any transaction that read a value that has since changed.
use crate::{
    bundle::{Base, Missing, Replay},
    serial::{ExecError, FinalState},
};
use alloy_primitives::{Address, B256, U256, map::DefaultHashBuilder};
use revm::{
    Context, ExecuteEvm, MainBuilder, MainContext,
    bytecode::Bytecode,
    context::{Block, Cfg, ContextSetters, ContextTr, JournalTr, Transaction, TxEnv, result::{ExecutionResult, HaltReason}},
    database_interface::{Database, DatabaseRef},
    handler::{EthFrame, EvmTr, EvmTrError, FrameResult, FrameTr, Handler, MainnetContext, MainnetEvm},
    interpreter::{interpreter::EthInterpreter, interpreter_action::FrameInit},
    state::{AccountInfo, EvmState},
};
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    marker::PhantomData,
    sync::{Condvar, Mutex, MutexGuard},
};

/// After this many speculative attempts, wait for the transaction's turn to commit.
const MAX_SPECULATIVE: u8 = 2;
/// Switch to serial execution if more than half the commits in a full window needed a retry.
const FALLBACK_WINDOW: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// Track one version per account, including the fee recipient.
    Strict,
    /// Track one version per account and add fees at commit time. Earlier fees only
    /// matter to transactions that read the recipient's account.
    Account,
    /// Like `Account`, but track account details and each storage slot separately.
    Slot,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub mode: Mode,
    /// Worker count, including the thread that commits transactions.
    pub workers: usize,
    /// How many transactions workers can start ahead of the last commit.
    pub window: usize,
    pub fallback: bool,
    /// Use this seed to vary the order in which attempts finish during tests.
    pub jitter: Option<u64>,
    /// Collect the final state for comparison. Off in timed runs, as in `serial::run`.
    pub trace: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, PartialOrd, Ord)]
pub enum Resource {
    Account(Address),
    Info(Address),
    Slot(Address, U256),
}
impl Resource {
    pub fn address(&self) -> Address {
        match self {
            Self::Account(a) | Self::Info(a) | Self::Slot(a, _) => *a,
        }
    }
}

/// A discarded attempt and the commit that invalidated it.
#[derive(Clone, Debug)]
pub struct Conflict {
    pub tx: usize,
    pub writer: usize,
    pub resource: Resource,
    /// All stale reads were on the fee recipient's account.
    pub fee_only: bool,
    pub wasted_gas: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub executions: usize,
    pub retried: usize,
    /// Attempts that failed on an early snapshot, for example because of a nonce gap.
    pub early_failures: usize,
    pub conflicts: Vec<Conflict>,
    pub serial_from: Option<usize>,
}

pub struct Commit {
    pub result: ExecutionResult,
    pub state: EvmState,
    pub beneficiary_balance: U256,
}

pub struct ParallelRun {
    pub commits: Vec<Commit>,
    pub stats: Stats,
    pub final_state: FinalState,
}

type Map<K, V> = imbl::GenericHashMap<K, V, DefaultHashBuilder, imbl::shared_ptr::DefaultSharedPtr>;

/// The version is the last transaction to change a value, counting from 1. Zero means the initial state.
#[derive(Clone, Default)]
struct Entry {
    info: Option<AccountInfo>,
    info_version: u32,
    any_version: u32,
    /// Last commit to clear storage on creation or self-destruction.
    wiped: u32,
    slots: Map<U256, (U256, u32)>,
}

/// A snapshot of all commits so far. Clones share unchanged data, and the last
/// reader to drop a snapshot frees it.
#[derive(Clone)]
struct View<'a> {
    base: &'a Base,
    changed: Map<Address, Entry>,
}

impl View<'_> {
    fn version(&self, r: &Resource) -> u32 {
        let Some(e) = self.changed.get(&r.address()) else { return 0 };
        match r {
            Resource::Account(_) => e.any_version,
            Resource::Info(_) => e.info_version,
            Resource::Slot(_, k) => e.slots.get(k).map_or(e.wiped, |s| s.1),
        }
    }

    fn info(&self, a: Address) -> Result<Option<AccountInfo>, Missing> {
        self.changed.get(&a).map_or_else(|| self.base.basic_ref(a), |e| Ok(e.info.clone()))
    }

    fn slot(&self, a: Address, k: U256) -> Result<U256, Missing> {
        match self.changed.get(&a) {
            Some(e) if e.slots.contains_key(&k) => Ok(e.slots[&k].0),
            Some(e) if e.wiped > 0 => Ok(U256::ZERO),
            _ => self.base.storage_ref(a, k),
        }
    }

    fn stale(&self, reads: &[(Resource, u32)]) -> impl Iterator<Item = (Resource, u32)> {
        reads.iter().filter_map(|(r, seen)| Some((*r, self.version(r))).filter(|(_, now)| now != seen))
    }

    /// Apply the transaction and credit any fee we set aside during execution.
    fn commit(&mut self, version: u32, state: &EvmState, fee: Option<(Address, u128)>) -> Result<(), Missing> {
        for (address, account) in state.iter().filter(|(_, a)| a.is_touched()) {
            let mut e = match self.changed.get(address) {
                Some(e) => e.clone(),
                None => Entry { info: self.base.basic_ref(*address)?, ..Default::default() },
            };
            let before = e.any_version;
            if account.is_selfdestructed() || account.is_created() {
                (e.wiped, e.any_version, e.slots) = (version, version, Map::default());
            }
            // An empty touched account is removed (EIP-161).
            let info = (!account.is_selfdestructed() && !account.info.is_empty()).then(|| account.info.clone());
            if !same(&info, &e.info) {
                (e.info, e.info_version, e.any_version) = (info, version, version);
            }
            if !account.is_selfdestructed() {
                for (k, slot) in account.changed_storage_slots() {
                    e.slots.insert(*k, (slot.present_value, version));
                    e.any_version = version;
                }
            }
            if e.any_version != before {
                self.changed.insert(*address, e);
            }
        }
        if let Some((beneficiary, fee)) = fee.filter(|(_, f)| *f > 0) {
            let mut e = match self.changed.get(&beneficiary) {
                Some(e) => e.clone(),
                None => Entry { info: self.base.basic_ref(beneficiary)?, ..Default::default() },
            };
            let info = e.info.get_or_insert_with(AccountInfo::default);
            info.balance += U256::from(fee);
            (e.info_version, e.any_version) = (version, version);
            self.changed.insert(beneficiary, e);
        }
        Ok(())
    }
}

fn same(a: &Option<AccountInfo>, b: &Option<AccountInfo>) -> bool {
    let key = |i: &AccountInfo| (i.balance, i.nonce, i.code_hash);
    a.as_ref().map(key) == b.as_ref().map(key)
}

/// Record each read and its version on this worker's snapshot.
struct Tracked<'a> {
    view: View<'a>,
    reads: Vec<(Resource, u32)>,
    slots: bool,
}

impl Database for Tracked<'_> {
    type Error = Missing;
    fn basic(&mut self, a: Address) -> Result<Option<AccountInfo>, Missing> {
        let r = if self.slots { Resource::Info(a) } else { Resource::Account(a) };
        self.reads.push((r, self.view.version(&r)));
        self.view.info(a)
    }
    fn storage(&mut self, a: Address, k: U256) -> Result<U256, Missing> {
        // In whole-account mode, revm's earlier account read already covers every slot.
        if self.slots {
            let r = Resource::Slot(a, k);
            self.reads.push((r, self.view.version(&r)));
        }
        self.view.slot(a, k)
    }
    fn code_by_hash(&mut self, h: B256) -> Result<Bytecode, Missing> {
        self.view.base.code_by_hash_ref(h)
    }
    fn block_hash(&mut self, n: u64) -> Result<B256, Missing> {
        self.view.base.block_hash_ref(n)
    }
}

/// Use mainnet rules but save the fee for the commit step.
struct FeeDelta<EVM, ERROR, FRAME> {
    fee: Cell<u128>,
    _types: PhantomData<(EVM, ERROR, FRAME)>,
}

impl<EVM, ERROR, FRAME> Handler for FeeDelta<EVM, ERROR, FRAME>
where
    EVM: EvmTr<Context: ContextTr<Journal: JournalTr<State = EvmState>>, Frame = FRAME>,
    ERROR: EvmTrError<EVM>,
    FRAME: FrameTr<FrameResult = FrameResult, FrameInit = FrameInit>,
{
    type Evm = EVM;
    type Error = ERROR;
    type HaltReason = HaltReason;

    fn reward_beneficiary(&self, evm: &mut EVM, result: &mut FrameResult) -> Result<(), ERROR> {
        let (gas, ctx) = (result.gas(), evm.ctx());
        debug_assert!(!ctx.cfg().is_fee_charge_disabled());
        let basefee = ctx.block().basefee() as u128;
        let tip = ctx.tx().effective_gas_price(basefee) - basefee; // validation already checked that the price covers the base fee
        self.fee.set(tip * gas.used().saturating_sub(gas.reservoir()) as u128);
        Ok(())
    }
}

type Evm<'a> = MainnetEvm<MainnetContext<Tracked<'a>>>;

struct Attempt {
    reads: Vec<(Resource, u32)>,
    outcome: Result<(ExecutionResult, EvmState), ExecError>,
    fee: Option<u128>,
}

fn build<'a>(replay: &Replay, mode: Mode, view: View<'a>) -> Evm<'a> {
    Context::mainnet()
        .with_db(Tracked { view, reads: Vec::new(), slots: mode == Mode::Slot })
        .modify_cfg_chained(|c| c.set_spec_and_mainnet_gas_params(replay.spec))
        .with_block(replay.env.clone())
        .build_mainnet()
}

fn execute<'a>(evm: &mut Evm<'a>, tx: &TxEnv, view: View<'a>, mode: Mode) -> Attempt {
    evm.ctx.journaled_state.database.view = view;
    let (outcome, fee) = if mode == Mode::Strict {
        (evm.transact(tx.clone()).map(|r| (r.result, r.state)), None)
    } else {
        let mut handler = FeeDelta::<_, ExecError, EthFrame<EthInterpreter>> { fee: Cell::new(0), _types: PhantomData };
        evm.ctx.set_tx(tx.clone());
        let result = handler.run(evm);
        let state = evm.finalize();
        (result.map(|r| (r, state)), Some(handler.fee.get()))
    };
    Attempt { reads: std::mem::take(&mut evm.ctx.journaled_state.database.reads), outcome, fee }
}

struct Sched<'a> {
    view: View<'a>,
    ready: BTreeSet<usize>,
    /// First transaction outside the current window.
    limit: usize,
    head: usize,
    done: Vec<Option<Attempt>>,
    tries: Vec<u8>,
    stop: bool,
}

struct Shared<'a> {
    sched: Mutex<Sched<'a>>,
    work: Condvar,
    done: Condvar,
}

impl<'a> Shared<'a> {
    fn lock(&self) -> MutexGuard<'_, Sched<'a>> {
        self.sched.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Wake the other threads on exit, even if this one panicked.
struct StopOnExit<'s, 'a>(&'s Shared<'a>);
impl Drop for StopOnExit<'_, '_> {
    fn drop(&mut self) {
        self.0.lock().stop = true;
        self.0.work.notify_all();
        self.0.done.notify_all();
    }
}

fn jitter(seed: u64, i: usize, attempt: u8) {
    let mut z = seed ^ ((i as u64) << 8 | attempt as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    std::thread::sleep(std::time::Duration::from_micros((z >> 40) % 300));
}

/// Claim the earliest ready transaction. Release the lock while the EVM runs it.
fn speculate<'s, 'a>(
    replay: &'a Replay,
    cfg: &Config,
    shared: &'s Shared<'a>,
    evm: &mut Evm<'a>,
    mut s: MutexGuard<'s, Sched<'a>>,
) -> Result<MutexGuard<'s, Sched<'a>>, MutexGuard<'s, Sched<'a>>> {
    let Some(i) = s.ready.first().copied().filter(|i| *i < s.limit) else { return Err(s) };
    s.ready.remove(&i);
    s.tries[i] += 1;
    let (view, attempt) = (s.view.clone(), s.tries[i]);
    drop(s);
    if let Some(seed) = cfg.jitter {
        jitter(seed, i, attempt);
    }
    let out = execute(evm, &replay.txs[i], view, cfg.mode);
    let mut s = shared.lock();
    s.done[i] = Some(out);
    if s.head == i {
        shared.done.notify_one();
    }
    Ok(s)
}

fn worker<'a>(replay: &'a Replay, cfg: &Config, shared: &Shared<'a>) {
    let _stop = StopOnExit(shared);
    let mut evm = build(replay, cfg.mode, View { base: &replay.base, changed: Map::default() });
    let mut s = shared.lock();
    while !s.stop {
        s = speculate(replay, cfg, shared, &mut evm, s).unwrap_or_else(|s| shared.work.wait(s).unwrap_or_else(|e| e.into_inner()));
    }
}

/// Run a block with speculative workers and commit in block order.
/// Retry failed attempts in order before returning a transaction error.
pub fn run(replay: &Replay, cfg: &Config) -> Result<ParallelRun, (usize, ExecError)> {
    assert!(cfg.workers >= 1 && cfg.window >= 1, "need at least one worker and a window of one");
    let n = replay.txs.len();
    let shared = Shared {
        sched: Mutex::new(Sched {
            view: View { base: &replay.base, changed: Map::default() },
            ready: (0..n).collect(),
            limit: cfg.window.min(n),
            head: 0,
            done: (0..n).map(|_| None).collect(),
            tries: vec![0; n],
            stop: false,
        }),
        work: Condvar::new(),
        done: Condvar::new(),
    };
    std::thread::scope(|scope| {
        for _ in 1..cfg.workers {
            scope.spawn(|| worker(replay, cfg, &shared));
        }
        let _stop = StopOnExit(&shared);
        coordinate(replay, cfg, &shared)
    })
}

fn coordinate<'a>(replay: &'a Replay, cfg: &Config, shared: &Shared<'a>) -> Result<ParallelRun, (usize, ExecError)> {
    let (n, beneficiary) = (replay.txs.len(), replay.env.beneficiary);
    let mut view = View { base: &replay.base, changed: Map::default() };
    let mut evm = build(replay, cfg.mode, view.clone());
    let mut stats = Stats::default();
    let mut commits = Vec::with_capacity(n);
    let mut recent = VecDeque::with_capacity(FALLBACK_WINDOW + 1);

    let discard = |stats: &mut Stats, view: &View<'a>, tx: usize, a: &Attempt| {
        let stale: Vec<_> = view.stale(&a.reads).collect();
        let app = stale.iter().find(|(r, _)| r.address() != beneficiary);
        if let Some((resource, writer)) = app.or(stale.first()) {
            let wasted_gas = a.outcome.as_ref().map_or(0, |(r, _)| r.tx_gas_used());
            stats.conflicts.push(Conflict { tx, writer: *writer as usize - 1, resource: *resource, fee_only: app.is_none(), wasted_gas });
        }
    };

    for i in 0..n {
        // Use a finished attempt or take the transaction if it is still in the queue.
        let (attempt, tries) = if stats.serial_from.is_some() {
            (None, 0)
        } else {
            let mut s = shared.lock();
            s.head = i;
            loop {
                if let Some(a) = s.done[i].take() {
                    break (Some(a), s.tries[i]);
                }
                if s.ready.remove(&i) {
                    break (None, s.tries[i]);
                }
                assert!(!s.stop, "a worker thread died");
                // Another worker has this one. The commit thread can pitch in while it waits.
                s = speculate(replay, cfg, shared, &mut evm, s)
                    .unwrap_or_else(|s| shared.done.wait(s).unwrap_or_else(|e| e.into_inner()));
            }
        };
        stats.executions += tries as usize;

        let mut retried = tries > 1 || (attempt.is_none() && tries > 0);
        let valid = attempt.filter(|a| {
            let fresh = view.stale(&a.reads).next().is_none();
            if !fresh {
                discard(&mut stats, &view, i, a);
            } else if a.outcome.is_err() {
                stats.early_failures += 1;
            }
            let keep = fresh && a.outcome.is_ok();
            retried |= !keep;
            keep
        });
        // All earlier transactions have committed. A retry now sees exactly the serial state.
        let attempt = valid.unwrap_or_else(|| {
            stats.executions += 1;
            execute(&mut evm, &replay.txs[i], view.clone(), cfg.mode)
        });
        let (result, state) = attempt.outcome.map_err(|e| (i, e))?;
        view.commit(i as u32 + 1, &state, attempt.fee.map(|f| (beneficiary, f))).map_err(|e| (i, e.into_db()))?;
        let beneficiary_balance = view.info(beneficiary).map_err(|e| (i, e.into_db()))?.unwrap_or_default().balance;
        commits.push(Commit { result, state, beneficiary_balance });
        stats.retried += retried as usize;

        if stats.serial_from.is_some() || i + 1 == n {
            continue;
        }
        recent.push_back(retried);
        if recent.len() > FALLBACK_WINDOW {
            recent.pop_front();
        }
        let mut s = shared.lock();
        if cfg.fallback && recent.len() == FALLBACK_WINDOW && recent.iter().filter(|r| **r).count() * 2 > FALLBACK_WINDOW {
            stats.serial_from = Some(i + 1);
            // Count the work we discard when we switch to serial execution.
            stats.executions += s.tries[i + 1..].iter().map(|t| *t as usize).sum::<usize>();
            s.stop = true;
            shared.work.notify_all();
            continue;
        }
        // Share the new snapshot and queue retries for stale reads within the retry limit.
        s.view = view.clone();
        let old_limit = std::mem::replace(&mut s.limit, (i + 1 + cfg.window).min(n));
        let mut wake = s.limit - old_limit;
        for j in i + 1..s.limit {
            let stale = s.done[j].as_ref().is_some_and(|a| view.stale(&a.reads).next().is_some());
            if stale && s.tries[j] < MAX_SPECULATIVE {
                let a = s.done[j].take().expect("checked above");
                discard(&mut stats, &view, j, &a);
                s.ready.insert(j);
                wake += 1;
            }
        }
        drop(s);
        for _ in 0..wake {
            shared.work.notify_one();
        }
    }
    let final_state = if cfg.trace { final_state(&view, &commits, beneficiary).map_err(|e| (n, e.into_db()))? } else { FinalState::new() };
    Ok(ParallelRun { commits, stats, final_state })
}

fn final_state(view: &View<'_>, commits: &[Commit], beneficiary: Address) -> Result<FinalState, Missing> {
    let mut written: BTreeMap<Address, BTreeSet<U256>> = BTreeMap::new();
    if !commits.is_empty() {
        written.entry(beneficiary).or_default();
    }
    for (address, account) in commits.iter().flat_map(|c| &c.state).filter(|(_, a)| a.is_touched()) {
        written.entry(*address).or_default().extend(account.changed_storage_slots().map(|(k, _)| *k));
    }
    written
        .into_iter()
        .map(|(a, keys)| {
            let info = view.info(a)?.map(|i| (i.balance, i.nonce, i.code_hash));
            let slots = keys.into_iter().map(|k| Ok((k, view.slot(a, k)?))).collect::<Result<_, Missing>>()?;
            Ok((a, (info, slots)))
        })
        .collect()
}

impl Missing {
    fn into_db(self) -> ExecError {
        ExecError::Database(self)
    }
}
