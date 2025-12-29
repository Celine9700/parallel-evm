//! Run transactions in order with revm's own cache, independently of the scheduler.
use crate::bundle::{Missing, Replay};
use alloy_primitives::{Address, B256, U256};
use revm::{
    Context, ExecuteCommitEvm, ExecuteEvm, MainBuilder, MainContext,
    context::result::{EVMError, ExecutionResult},
    database::{AccountState, CacheDB},
    database_interface::WrapDatabaseRef,
    state::EvmState,
};
use std::collections::BTreeMap;

pub type ExecError = EVMError<Missing>;

/// Final value of every account the block touched. `None` means the account does not exist.
pub type FinalState = BTreeMap<Address, (Option<(U256, u64, B256)>, BTreeMap<U256, U256>)>;

pub struct SerialRun {
    pub results: Vec<ExecutionResult>,
    /// Per-transaction state changes, only kept when tracing.
    pub states: Vec<EvmState>,
    pub final_state: FinalState,
}

/// Execute in block order. Turn on `trace` for comparisons and leave it off for timing.
pub fn run(replay: &Replay, trace: bool) -> Result<SerialRun, (usize, ExecError)> {
    let mut evm = Context::mainnet()
        .with_db(CacheDB::new(WrapDatabaseRef(&replay.base)))
        .modify_cfg_chained(|c| c.set_spec_and_mainnet_gas_params(replay.spec))
        .with_block(replay.env.clone())
        .build_mainnet();
    let (mut results, mut states) = (Vec::with_capacity(replay.txs.len()), Vec::new());
    for (i, tx) in replay.txs.iter().enumerate() {
        let out = evm.transact(tx.clone()).map_err(|e| (i, e))?;
        if trace {
            states.push(out.state.clone());
        }
        evm.commit(out.state);
        results.push(out.result);
    }
    let mut final_state = FinalState::new();
    if trace {
        let touched: std::collections::BTreeSet<_> =
            states.iter().flat_map(|s| s.iter().filter(|(_, a)| a.is_touched()).map(|(a, _)| *a)).collect();
        let cache = &evm.ctx.journaled_state.database.cache.accounts;
        for address in touched {
            let account = &cache[&address];
            let gone = account.account_state == AccountState::NotExisting || account.info.is_empty();
            let info = (!gone).then_some((account.info.balance, account.info.nonce, account.info.code_hash));
            let written: std::collections::BTreeSet<_> = states
                .iter()
                .filter_map(|s| s.get(&address))
                .flat_map(|a| a.changed_storage_slots().map(|(k, _)| *k))
                .collect();
            let slots = written.into_iter().map(|k| (k, account.storage.get(&k).copied().unwrap_or_default())).collect();
            final_state.insert(address, (info, slots));
        }
    }
    Ok(SerialRun { results, states, final_state })
}
