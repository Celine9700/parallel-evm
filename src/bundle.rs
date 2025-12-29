//! Both engines replay the same block from the same read-only starting state.
use alloy_consensus::{Transaction as _, Typed2718, proofs, transaction::SignerRecoverable};
use alloy_primitives::{Address, B256, Bytes, U256, keccak256, map::AddressMap, map::U256Map};
use alloy_rpc_types_eth::{Block, Header, TransactionReceipt};
use revm::{
    bytecode::Bytecode,
    context::{BlockEnv, TxEnv},
    database_interface::{DBErrorMarker, DatabaseRef},
    primitives::{KECCAK_EMPTY, hardfork::SpecId},
    state::AccountInfo,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io::Read, path::Path};

pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// The Shanghai fork covers this range of mainnet timestamps, excluding the upper bound.
const SHANGHAI: std::ops::Range<u64> = 1_681_338_455..1_710_338_135;

#[derive(Serialize, Deserialize, Clone)]
pub struct Bundle {
    pub chain_id: u64,
    pub fork: String,
    pub parent: Header,
    pub block: Block,
    pub receipts: Vec<TransactionReceipt>,
    /// Keep every account the block reads, even if all its fields are zero.
    pub prestate: BTreeMap<Address, PreAccount>,
    pub codes: BTreeMap<B256, Bytes>,
    pub ancestor_hashes: BTreeMap<u64, B256>,
}

#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
pub struct PreAccount {
    pub balance: U256,
    pub nonce: u64,
    pub code_hash: B256,
    pub storage: BTreeMap<U256, U256>,
}

/// An unknown value is an error. Zero is a perfectly good value in its own right.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Missing {
    Account(Address),
    Slot(Address, U256),
    Code(B256),
    BlockHash(u64),
}
impl std::fmt::Display for Missing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "bundle is missing {self:?}")
    }
}
impl std::error::Error for Missing {}
impl DBErrorMarker for Missing {}

/// Immutable state before the first transaction.
#[derive(Default, Clone)]
pub struct Base {
    pub accounts: AddressMap<(AccountInfo, U256Map<U256>)>,
    pub block_hashes: BTreeMap<u64, B256>,
}

impl Base {
    pub fn insert(&mut self, address: Address, info: AccountInfo, slots: &[(U256, U256)]) {
        self.accounts.insert(address, (info, slots.iter().copied().collect()));
    }
}

impl DatabaseRef for Base {
    type Error = Missing;
    fn basic_ref(&self, a: Address) -> Result<Option<AccountInfo>, Missing> {
        let (info, _) = self.accounts.get(&a).ok_or(Missing::Account(a))?;
        Ok((!info.is_empty()).then(|| info.clone()))
    }
    fn code_by_hash_ref(&self, hash: B256) -> Result<Bytecode, Missing> {
        Err(Missing::Code(hash)) // account records already include the code
    }
    fn storage_ref(&self, a: Address, key: U256) -> Result<U256, Missing> {
        let (info, slots) = self.accounts.get(&a).ok_or(Missing::Account(a))?;
        match slots.get(&key) {
            Some(v) => Ok(*v),
            None if info.code_hash == KECCAK_EMPTY => Ok(U256::ZERO), // no code, no storage
            None => Err(Missing::Slot(a, key)),
        }
    }
    fn block_hash_ref(&self, n: u64) -> Result<B256, Missing> {
        self.block_hashes.get(&n).copied().ok_or(Missing::BlockHash(n))
    }
}

/// A block ready to execute.
#[derive(Clone)]
pub struct Replay {
    pub label: String,
    pub hash: B256,
    pub env: BlockEnv,
    pub spec: SpecId,
    pub txs: Vec<TxEnv>,
    pub base: Base,
    /// Only historical blocks have canonical receipts.
    pub canonical: Option<Canonical>,
}

#[derive(Clone)]
pub struct Canonical {
    pub receipts: Vec<TransactionReceipt>,
    pub receipts_root: B256,
    pub gas_used: u64,
}

fn ensure(ok: bool, what: impl FnOnce() -> String) -> Result<(), Error> {
    if ok { Ok(()) } else { Err(what().into()) }
}

impl Bundle {
    /// Read a gzipped bundle and hash the uncompressed bytes.
    pub fn read(path: &Path) -> Result<(Self, B256), Error> {
        let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut json = Vec::new();
        flate2::read::GzDecoder::new(file).read_to_end(&mut json)?;
        Ok((serde_json::from_slice(&json)?, keccak256(&json)))
    }

    pub fn write(&self, path: &Path) -> Result<B256, Error> {
        let json = serde_json::to_vec(self)?;
        let tmp = path.with_extension("tmp");
        let mut gz = flate2::write::GzEncoder::new(std::fs::File::create(&tmp)?, flate2::Compression::best());
        std::io::Write::write_all(&mut gz, &json)?;
        gz.finish()?.sync_all()?;
        std::fs::rename(tmp, path)?;
        Ok(keccak256(&json))
    }

    /// Validate the bundle offline and prepare it for replay.
    ///
    /// Recompute the header hash and the transaction and receipt roots. The bundle has
    /// no pre-state proofs. Replay checks the resulting receipts against the header.
    pub fn prepare(&self) -> Result<Replay, Error> {
        let (h, hash) = (&self.block.header.inner, self.block.header.hash);
        ensure(self.chain_id == 1 && self.fork == "shanghai", || format!("unsupported {} {}", self.chain_id, self.fork))?;
        ensure(SHANGHAI.contains(&h.timestamp), || format!("block {} is outside the Shanghai fork", h.number))?;
        ensure(h.hash_slow() == hash, || format!("header does not hash to {hash}"))?;
        ensure(self.parent.inner.hash_slow() == h.parent_hash, || "parent header does not match parent_hash".into())?;

        let txs = self.block.transactions.as_transactions().ok_or("bundle needs full transactions")?;
        let envelopes: Vec<_> = txs.iter().map(|t| t.inner.inner().clone()).collect();
        ensure(proofs::calculate_transaction_root(&envelopes) == h.transactions_root, || "transaction root mismatch: order or content changed".into())?;
        ensure(self.receipts.len() == txs.len(), || "one receipt per transaction required".into())?;
        let receipts: Vec<_> = self.receipts.iter().map(|r| r.inner.clone().into_primitives_receipt()).collect();
        ensure(proofs::calculate_receipt_root(&receipts) == h.receipts_root, || "receipt root mismatch".into())?;

        let mut envs = Vec::with_capacity(txs.len());
        for (i, tx) in txs.iter().enumerate() {
            let caller = tx.inner.inner().recover_signer()?;
            ensure(caller == tx.inner.signer(), || format!("transaction {i}: sender {} is not the signer {caller}", tx.inner.signer()))?;
            ensure(self.receipts[i].transaction_hash == *tx.inner.inner().tx_hash(), || format!("receipt {i} belongs to another transaction"))?;
            let t = tx.inner.inner();
            envs.push(TxEnv {
                tx_type: t.ty(),
                caller,
                gas_limit: t.gas_limit(),
                gas_price: t.max_fee_per_gas(),
                gas_priority_fee: t.max_priority_fee_per_gas(),
                kind: t.kind(),
                value: t.value(),
                data: t.input().clone(),
                nonce: t.nonce(),
                chain_id: t.chain_id(),
                access_list: t.access_list().cloned().unwrap_or_default(),
                ..Default::default()
            });
        }

        let mut codes = BTreeMap::new();
        for (hash, code) in &self.codes {
            ensure(keccak256(code) == *hash, || format!("code does not hash to {hash}"))?;
            codes.insert(*hash, Bytecode::new_raw_checked(code.clone())?);
        }
        let mut base = Base { block_hashes: self.ancestor_hashes.clone(), ..Default::default() };
        base.block_hashes.insert(self.parent.inner.number, h.parent_hash);
        for (address, a) in &self.prestate {
            let code = if a.code_hash == KECCAK_EMPTY { Bytecode::default() } else { codes.get(&a.code_hash).cloned().ok_or(Missing::Code(a.code_hash))? };
            let info = AccountInfo { balance: a.balance, nonce: a.nonce, code_hash: a.code_hash, code: Some(code), ..Default::default() };
            base.accounts.insert(*address, (info, a.storage.iter().map(|(k, v)| (*k, *v)).collect()));
        }

        Ok(Replay {
            label: h.number.to_string(),
            hash,
            env: BlockEnv {
                number: U256::from(h.number),
                beneficiary: h.beneficiary,
                timestamp: U256::from(h.timestamp),
                gas_limit: h.gas_limit,
                basefee: h.base_fee_per_gas.ok_or("post-London header needs a base fee")?,
                difficulty: U256::ZERO,
                prevrandao: Some(h.mix_hash),
                ..Default::default()
            },
            spec: SpecId::SHANGHAI,
            txs: envs,
            base,
            canonical: Some(Canonical { receipts: self.receipts.clone(), receipts_root: h.receipts_root, gas_used: h.gas_used }),
        })
    }
}
