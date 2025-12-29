# Use Rust 1.91 or later. Only `make capture` contacts an Ethereum node.
CARGO ?= cargo
RPC   ?= https://eth.drpc.org
BLOCKS = 18000000 $(shell seq 17100000 200000 19300000)

test:
	$(CARGO) test --release --locked

demo:
	$(CARGO) run --release --locked -q --bin replay -- demo fixtures/18000000.json.gz

bench:
	$(CARGO) run --release --locked -q --bin replay -- bench fixtures/evaluation.json results

capture:
	$(CARGO) run --release --locked -q --bin replay -- capture $(RPC) fixtures $(BLOCKS)

.PHONY: test demo bench capture
