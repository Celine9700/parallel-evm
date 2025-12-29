//! Fetch a block and its starting state. All other replay steps work offline.
use crate::{
    bundle::{Bundle, Error, Missing, PreAccount},
    check, serial,
};
use alloy_primitives::{Address, B256, Bytes, U64, U256, keccak256};
use revm::{context::result::EVMError, primitives::KECCAK_EMPTY};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::Write,
    process::{Command, Stdio},
    time::Duration,
};

/// Public nodes can rate-limit us, so retry failed JSON-RPC calls through `curl`.
fn rpc<T: DeserializeOwned>(url: &str, method: &str, params: Value) -> Result<T, Error> {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
    let mut last = String::new();
    for attempt in 0..6u32 {
        std::thread::sleep(Duration::from_millis(if attempt == 0 { 60 } else { 700 << attempt }));
        let mut curl = Command::new("curl")
            .args(["-sS", "--compressed", "--max-time", "60", "-H", "content-type: application/json", "--data-binary", "@-", url])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        curl.stdin.take().expect("piped").write_all(body.as_bytes())?;
        let out = curl.wait_with_output()?;
        match serde_json::from_slice::<Value>(&out.stdout) {
            Ok(mut v) if v.get("result").is_some_and(|r| !r.is_null()) => return Ok(serde_json::from_value(v["result"].take())?),
            Ok(v) => last = v.to_string().chars().take(200).collect(),
            Err(e) => last = format!("{e}: {}", String::from_utf8_lossy(&out.stderr)),
        }
    }
    Err(format!("{method} failed: {last}").into())
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Traced {
    balance: U256,
    nonce: Value,
    code: Bytes,
    storage: BTreeMap<B256, B256>,
}
#[derive(Deserialize)]
struct PerTx<T> {
    result: T,
}
#[derive(Deserialize)]
struct Diff {
    post: BTreeMap<Address, Value>,
}

fn nonce(v: &Value) -> Result<u64, Error> {
    match v {
        Value::Null => Ok(0),
        Value::Number(n) => n.as_u64().ok_or_else(|| "nonce out of range".into()),
        v => Ok(serde_json::from_value::<U64>(v.clone())?.to()),
    }
}

impl Bundle {
    fn put(&mut self, address: Address, balance: U256, nonce: u64, code: Bytes) {
        let code_hash = if code.is_empty() { KECCAK_EMPTY } else { keccak256(&code) };
        if !code.is_empty() {
            self.codes.insert(code_hash, code);
        }
        let storage = self.prestate.remove(&address).map(|a| a.storage).unwrap_or_default();
        self.prestate.insert(address, PreAccount { balance, nonce, code_hash, storage });
    }

    fn fetch_account(&mut self, url: &str, a: Address, at: &str) -> Result<(), Error> {
        let balance = rpc(url, "eth_getBalance", json!([a, at]))?;
        let nonce: U64 = rpc(url, "eth_getTransactionCount", json!([a, at]))?;
        let code = rpc(url, "eth_getCode", json!([a, at]))?;
        self.put(a, balance, nonce.to(), code);
        Ok(())
    }
}

pub fn capture(url: &str, number: u64) -> Result<Bundle, Error> {
    let (at, parent) = (format!("{number:#x}"), format!("{:#x}", number - 1));
    let mut b = Bundle {
        chain_id: rpc::<U64>(url, "eth_chainId", json!([]))?.to(),
        fork: "shanghai".into(),
        parent: rpc::<alloy_rpc_types_eth::Block<B256>>(url, "eth_getBlockByNumber", json!([parent, false]))?.header,
        block: rpc(url, "eth_getBlockByNumber", json!([at, true]))?,
        receipts: rpc(url, "eth_getBlockReceipts", json!([at]))?,
        prestate: BTreeMap::new(),
        codes: BTreeMap::new(),
        ancestor_hashes: BTreeMap::new(),
    };
    let pre: Vec<PerTx<BTreeMap<Address, Traced>>> = rpc(url, "debug_traceBlockByNumber", json!([at, {"tracer": "prestateTracer"}]))?;
    let diff: Vec<PerTx<Diff>> =
        rpc(url, "debug_traceBlockByNumber", json!([at, {"tracer": "prestateTracer", "tracerConfig": {"diffMode": true}}]))?;
    if pre.len() != b.receipts.len() || diff.len() != pre.len() {
        return Err("node returned an incomplete trace".into());
    }
    // Keep the first value we see. Accounts created in this block start out empty.
    for (pre, diff) in pre.into_iter().zip(diff) {
        for (address, t) in pre.result {
            if !b.prestate.contains_key(&address) {
                b.put(address, t.balance, nonce(&t.nonce)?, t.code);
            }
            let account = b.prestate.get_mut(&address).expect("just inserted");
            for (k, v) in t.storage {
                account.storage.entry(k.into()).or_insert(v.into());
            }
        }
        for address in diff.result.post.into_keys() {
            b.prestate.entry(address).or_insert(PreAccount { code_hash: KECCAK_EMPTY, ..Default::default() });
        }
    }
    // The first trace may already include fees. Get the starting balance from the parent block.
    b.fetch_account(url, b.block.header.inner.beneficiary, &parent)?;

    for filled in 0..400 {
        let replay = b.prepare()?;
        match serial::run(&replay, false) {
            Ok(run) => {
                check::against_canonical(&replay, &run.results)?;
                eprintln!("  block {number}: {} txs, {} accounts, {filled} keys fetched individually", replay.txs.len(), b.prestate.len());
                return Ok(b);
            }
            Err((_, EVMError::Database(Missing::Account(a)))) => b.fetch_account(url, a, &parent)?,
            Err((_, EVMError::Database(Missing::Slot(a, k)))) => {
                let v: B256 = rpc(url, "eth_getStorageAt", json!([a, k, parent]))?;
                b.prestate.get_mut(&a).ok_or("slot of an unknown account")?.storage.insert(k, v.into());
            }
            Err((_, EVMError::Database(Missing::BlockHash(n)))) => {
                let h: alloy_rpc_types_eth::Block<B256> = rpc(url, "eth_getBlockByNumber", json!([format!("{n:#x}"), false]))?;
                b.ancestor_hashes.insert(n, h.header.inner.hash_slow());
            }
            Err((i, e)) => return Err(format!("transaction {i} failed during capture: {e}").into()),
        }
    }
    Err("too many missing keys: the node's trace is not usable".into())
}
