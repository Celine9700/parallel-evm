# Parallel Ethereum execution

Replays historical mainnet blocks with stock [revm](https://github.com/bluealloy/revm), serially and with a speculative scheduler, and refuses to report a timing unless both agree exactly. revm is the interpreter. This project adds the scheduler, capture tools and benchmarks.

```text
make test      # 11 acceptance tests, offline
make demo      # a real conflict, its ordered retry and the canonical receipt
make bench     # verify every configuration, then write results/
make capture   # re-freeze the blocks from an archive node (network)
```

Needs Rust 1.91.

## How it works

| File | Job |
|---|---|
| `src/bundle.rs` | Frozen input. Recomputes header hash, transaction root, receipts root, senders and code hashes. Missing state is an error that names the key. |
| `src/serial.rs` | Ordered baseline on revm's own cache. Shares no code with the scheduler. |
| `src/parallel.rs` | Workers execute against immutable snapshots and record each value read with its version. One thread commits in canonical order and re-executes anything stale. |
| `src/check.rs` | Compares results, logs, every write, fees and final state, and rebuilds the receipts root. |
| `src/report.rs` | Timings to `raw.csv`. Tables and chart are derived from that file alone. |
| `src/capture.rs` | The only code that uses the network. |

A snapshot is a persistent map, so a commit publishes a new version cheaply and an old one is freed when its last reader drops it. A transaction gets at most two speculative tries, then waits for its turn. With fallback on, the rest of a block runs serially once more than half of the last 16 commits needed a retry.

**The fee recipient.** Every transaction credits it, so with plain whole-account versions every transaction depends on the previous one. `Strict` mode measures exactly that. `Account` and `Slot` add the fee at commit as an exact delta, and still treat any real read of that balance as a dependency (`p1_03_fee_dependency_is_reported_not_hidden`). `Slot` also versions each storage slot separately.

## Data

`fixtures/evaluation.json` lists 12 evaluation blocks, every 200,000th from 17,100,000 to 19,300,000, chosen before any timing. Block 18,000,000 is for development. All 13 reproduce their canonical receipts root. None was excluded. Fork: Shanghai only.

Pre-state values come from an archive node and carry no Merkle proof. The evidence for them is that status, gas and logs of every transaction match the header's receipts root. The state root is not checked, because the bundles hold no trie data. Withdrawals are outside the comparison.

## Acceptance

| Task | Test | Status |
|---|---|---|
| P1-01 | `p1_01_loading_is_reproducible_and_missing_state_is_named`, `p1_01_tampered_bundles_are_rejected` | pass |
| P1-02 | `p1_02_serial_run_matches_canonical_receipts` | pass |
| P1-03 | `p1_03_*` (6 tests, workers 1, 2, 4) | pass |
| P1-04 | `p1_04_historical_blocks_match_under_varied_completion_order`, `p1_04_altered_results_halt_reporting` | pass |
| P1-05 | `make bench` | see Results |

## Deviations

- One crate with modules instead of a four-crate workspace. Nothing else would import them.
- The benchmark runner is Rust, not Python, at the owner's request.
- The optional Go indexer and networking tasks (P1-06 to P1-09) are not built.

## Results

**On these 12 mainnet blocks, no parallel configuration beat serial execution.** The best with more than one worker was 0.89× (slot versions, 4 workers, fallback on). Independent synthetic transactions reached about 3.5× at 8 workers, so the scheduler can scale. These blocks do not let it.

i7-1370P (10 cores, 20 threads) under WSL2, 10 repeats after 2 warmups, warm caches. Speedup is the median against the serial run of the same round. Intervals and every configuration are in `results/summary.md`, raw timings in `results/raw.csv`, chart in `results/scaling.svg`.

| Mode, always speculative | 1 worker | 2 | 4 | 8 | 16 | 32 |
|---|---:|---:|---:|---:|---:|---:|
| Strict | 0.92 | 0.56 | 0.57 | 0.54 | 0.52 | 0.52 |
| Account | 0.91 | 0.84 | 0.86 | 0.83 | 0.72 | 0.65 |
| Slot | 0.91 | 0.85 | 0.88 | 0.82 | 0.72 | 0.62 |
| Slot, fallback on | 0.91 | 0.88 | 0.89 | 0.86 | 0.79 | 0.63 |

Why:

- **Conflicts.** At 8 workers, 38% of transactions needed a retry and discarded executions equalled 64% of the block. The largest single cause is the WETH contract's account record: 520 discarded attempts (`results/conflicts.csv`). A deposit or withdrawal changes its ether balance, and every other call to WETH reads that record to get the code. Versioning balance and code separately is the obvious next experiment. It is not built.
- **Short transactions.** Blocks take about 15 ms or less serially, around 70 µs per transaction, so waking a thread and tracking reads is a visible cost. One worker alone loses 8–9%.
- **Fallback limits the damage** when conflicts are frequent, but cannot create a speedup.

**Profile and the change tested.** `perf` in user space (17,566 samples over load, verification and all configurations) puts 25% in Keccak and most of the rest in revm and signature recovery. The commit loop is about 1%. The change tested: the committing thread now executes other transactions while it waits, where before N workers did N−1 threads of work. Measured old, new, old:

| Slot, always speculative | Before | After | Before again |
|---|---:|---:|---:|
| Mainnet, 2 workers | 0.72 | 0.85 | 0.71 |
| Mainnet, 4 workers | 0.86 | 0.88 | 0.84 |
| Mainnet, 8 workers | 0.84 | 0.82 | 0.80 |
| Synthetic, 2 workers | 0.91 | 1.89 | 0.90 |

It helps clearly at 2 workers. From 4 workers up the difference is within the noise. The before runs used 4 repeats.

Limits: 12 blocks from one fork, one laptop with mixed fast and slow cores, state already in memory. A node that reads state from disk would gain more from speculation than this shows.

## License

The original code and documentation are licensed under [Apache 2.0](LICENSE).
The license excludes the Ethereum mainnet data and third-party contract bytecode
in `fixtures/*.json.gz`. See the [capture manifest](fixtures/evaluation.json) for the source and block selection.
