//! Build small test blocks where we know which transactions depend on each other.
use crate::bundle::{Base, Replay};
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, bytes};
use revm::{
    bytecode::Bytecode,
    context::{BlockEnv, TxEnv},
    primitives::hardfork::SpecId,
    state::AccountInfo,
};

pub const BENEFICIARY: Address = Address::repeat_byte(0xfe);
const BASE_FEE: u64 = 7;

pub fn user(i: usize) -> Address {
    Address::left_padding_from(&(0x1000_0000 + i as u64).to_be_bytes())
}
pub fn contract(i: u8) -> Address {
    Address::repeat_byte(0xc0 | i)
}

/// `slot[0] += 1`
pub const COUNTER: Bytes = bytes!("5f546001015f5500");
/// `slot[calldata[1]] = slot[calldata[0]] + 1`
pub const COPY: Bytes = bytes!("5f35546001016020355500");
/// `slot[caller] += 1` gives each caller a separate slot in the same contract.
pub const PER_CALLER: Bytes = bytes!("3354600101335500");
/// Write a slot, then revert.
pub const REVERTS: Bytes = bytes!("60015f555f5ffd");
/// `slot[0] = balance(coinbase)` makes the result depend on every earlier fee.
pub const READS_FEES: Bytes = bytes!("41315f5500");
/// Self-destruct if the call has data. Otherwise set `slot[1] = slot[0] + 1`.
pub const FRAGILE: Bytes = bytes!("36600d575f54600101600155005b33ff");
/// Hashes `calldata[0]` times, then writes `slot[caller]`
pub const WORK: Bytes = bytes!("5f355b60205f205f526001900380600257505f51335500");
/// Hashes `calldata[0]` times, then `slot[0] += hash`
pub const WORK_SHARED: Bytes = bytes!("5f355b60205f205f526001900380600257505f515f54015f5500");

pub fn word(v: u64) -> [u8; 32] {
    U256::from(v).to_be_bytes()
}

pub struct Fixture {
    base: Base,
    txs: Vec<TxEnv>,
    nonces: std::collections::HashMap<Address, u64>,
}

impl Fixture {
    pub fn new(contracts: &[(Address, Bytes, &[(U256, U256)])]) -> Self {
        let mut base = Base::default();
        base.insert(BENEFICIARY, AccountInfo::default(), &[]);
        for (address, code, slots) in contracts {
            let code = Bytecode::new_raw(code.clone());
            let info = AccountInfo { nonce: 1, code_hash: code.hash_slow(), code: Some(code), ..Default::default() };
            base.insert(*address, info, slots);
        }
        Self { base, txs: Vec::new(), nonces: Default::default() }
    }

    pub fn declare_slot(&mut self, address: Address, key: U256) {
        self.base.accounts.get_mut(&address).expect("known contract").1.entry(key).or_default();
    }

    pub fn fund(&mut self, address: Address, wei: u64) {
        self.base.insert(address, AccountInfo { balance: U256::from(wei), ..Default::default() }, &[]);
    }

    pub fn send(&mut self, from: Address, to: TxKind, value: u64, data: Vec<u8>) -> &mut Self {
        if !self.base.accounts.contains_key(&from) {
            self.fund(from, 1_000_000_000_000);
        }
        if let TxKind::Call(to) = to && !self.base.accounts.contains_key(&to) {
            self.base.insert(to, AccountInfo::default(), &[]);
        }
        let nonce = self.nonces.entry(from).or_default();
        self.txs.push(TxEnv {
            caller: from,
            gas_limit: 5_000_000,
            gas_price: 10,
            kind: to,
            value: U256::from(value),
            data: data.into(),
            nonce: *nonce,
            chain_id: Some(1),
            ..Default::default()
        });
        *nonce += 1;
        self
    }

    pub fn call(&mut self, from: Address, to: Address, words: &[u64]) -> &mut Self {
        self.send(from, TxKind::Call(to), 0, words.iter().flat_map(|w| word(*w)).collect())
    }

    /// Record an empty account so a later creation can distinguish it from missing data.
    pub fn known_empty(&mut self, address: Address) -> &mut Self {
        self.base.insert(address, AccountInfo::default(), &[]);
        self
    }

    pub fn build(self, label: &str) -> Replay {
        Replay {
            label: label.into(),
            hash: B256::ZERO,
            env: BlockEnv {
                number: U256::from(17_100_000),
                beneficiary: BENEFICIARY,
                timestamp: U256::from(1_681_338_455u64),
                gas_limit: 30_000_000,
                basefee: BASE_FEE,
                prevrandao: Some(B256::ZERO),
                difficulty: U256::ZERO,
                ..Default::default()
            },
            spec: SpecId::SHANGHAI,
            txs: self.txs,
            base: self.base,
            canonical: None,
        }
    }
}

/// Give all `n` calls the same work. With `every = 4`, every fourth call shares a slot. Zero turns sharing off.
pub fn load(label: &str, n: usize, hashes: u64, every: usize) -> Replay {
    let (own, shared) = (contract(1), contract(2));
    let mut f = Fixture::new(&[(own, WORK, &[]), (shared, WORK_SHARED, &[(U256::ZERO, U256::ZERO)])]);
    for i in 0..n {
        f.declare_slot(own, user(i).into_word().into());
        let to = if every > 0 && i % every == 0 { shared } else { own };
        f.call(user(i), to, &[hashes]);
    }
    f.build(label)
}
