//! Check the receipts against the chain and the parallel results against the serial run.
use crate::{bundle::Replay, parallel::ParallelRun, serial::SerialRun};
use alloy_consensus::{Receipt, ReceiptEnvelope, TxType, proofs};
use alloy_primitives::{Address, B256, U256};
use revm::{context::result::ExecutionResult, state::EvmState};
use std::{collections::BTreeMap, fmt::Debug};

#[derive(Debug, Clone, PartialEq)]
pub struct Mismatch {
    pub block_hash: B256,
    pub tx_index: Option<usize>,
    pub field: &'static str,
    pub expected: String,
    pub actual: String,
}
impl std::fmt::Display for Mismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "block {} tx {:?} {}: expected {}, got {}", self.block_hash, self.tx_index, self.field, self.expected, self.actual)
    }
}
impl std::error::Error for Mismatch {}

fn same<T: PartialEq + Debug>(replay: &Replay, tx: Option<usize>, field: &'static str, expected: T, actual: T) -> Result<(), Mismatch> {
    if expected == actual {
        return Ok(());
    }
    let clip = |v: &T| format!("{v:?}").chars().take(400).collect();
    Err(Mismatch { block_hash: replay.hash, tx_index: tx, field, expected: clip(&expected), actual: clip(&actual) })
}

/// Check status, gas and logs in transaction order, then rebuild the receipts root.
pub fn against_canonical<'r>(replay: &Replay, results: impl IntoIterator<Item = &'r ExecutionResult>) -> Result<(), Mismatch> {
    let Some(canonical) = &replay.canonical else { return Ok(()) };
    let (mut cumulative, mut ours) = (0u64, Vec::new());
    for (i, r) in results.into_iter().enumerate() {
        let want = &canonical.receipts[i];
        cumulative += r.tx_gas_used();
        same(replay, Some(i), "status", want.inner.status(), r.is_success())?;
        same(replay, Some(i), "gas_used", want.gas_used, r.tx_gas_used())?;
        same(replay, Some(i), "cumulative_gas", want.inner.cumulative_gas_used(), cumulative)?;
        let logs: Vec<_> = want.inner.logs().iter().map(|l| l.inner.clone()).collect();
        same(replay, Some(i), "logs", &logs[..], r.logs())?;
        let ty = TxType::try_from(replay.txs[i].tx_type).expect("type was decoded from an envelope");
        let receipt = Receipt { status: r.is_success().into(), cumulative_gas_used: cumulative, logs: r.logs().to_vec() };
        ours.push(ReceiptEnvelope::from_typed(ty, receipt.with_bloom()));
    }
    same(replay, None, "transactions", canonical.receipts.len(), ours.len())?;
    same(replay, None, "block_gas", canonical.gas_used, cumulative)?;
    same(replay, None, "receipts_root", canonical.receipts_root, proofs::calculate_receipt_root(&ours))
}

type Writes = BTreeMap<Address, (bool, U256, u64, B256, BTreeMap<U256, U256>)>;

/// Collect the writes to touched accounts. We check the fee recipient's balance separately.
fn writes(state: &EvmState, beneficiary: Address) -> Writes {
    state
        .iter()
        .filter(|(a, acc)| acc.is_touched() && **a != beneficiary)
        .map(|(a, acc)| {
            let slots = acc.changed_storage_slots().map(|(k, s)| (*k, s.present_value)).collect();
            (*a, (acc.is_selfdestructed(), acc.info.balance, acc.info.nonce, acc.info.code_hash, slots))
        })
        .collect()
}

/// Compare results, writes, fee credits and final state. Run `serial` with tracing enabled.
pub fn against_serial(replay: &Replay, serial: &SerialRun, parallel: &ParallelRun) -> Result<(), Mismatch> {
    let beneficiary = replay.env.beneficiary;
    same(replay, None, "transactions", serial.results.len(), parallel.commits.len())?;
    assert_eq!(serial.states.len(), serial.results.len(), "serial run must be traced");
    for (i, c) in parallel.commits.iter().enumerate() {
        same(replay, Some(i), "result", &serial.results[i], &c.result)?;
        same(replay, Some(i), "writes", writes(&serial.states[i], beneficiary), writes(&c.state, beneficiary))?;
        same(replay, Some(i), "beneficiary_balance", serial.states[i][&beneficiary].info.balance, c.beneficiary_balance)?;
    }
    same(replay, None, "final_state", &serial.final_state, &parallel.final_state)
}
