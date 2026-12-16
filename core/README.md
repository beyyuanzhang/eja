# eja Core

EJA is a continuous assistant that can build a lasting relationship with one person. It uses a language model to make decisions, remembers what it has experienced, keeps track of things that matter, and can take actions within the permissions it has been given. Its goal is to help people keep up with more than they can personally attend to at any one moment.

## How it works

A single event log holds the history of one EJA instance. Each immutable fact may carry an optional causal parent (`cause`), and action receipts inherit it. Each model call handles the decision at hand; it does not define a new assistant or a new history. Feedback from the person, ongoing concerns, actions, and their outcomes all inform future decisions. The host application decides which events EJA can see and which actions it is allowed to take.

## Using the core in an application

`eja-core` is a small, self-contained Rust crate. It has no machine-learning, vector-search, scheduling, or user-interface dependencies. An application opens an identity with `eja::open(path)`, decides when to wake it and which actions to authorize, and uses the core's atomic operations to read and write its history. See `examples/loop.rs` for an offline example.

See [`Fact`, `Entry`, `Outcome`, and `Error`](src/lib.rs) for the data types and the [core API implementation](src/journal.rs) for the operations. `cargo doc -p eja-core --no-deps` builds API reference pages from those definitions. The host authorizes actions and interprets application metadata. Facts and associated metadata can commit together, which lets the host resume processing without replaying a settled action.

Full-history keyword and semantic search are provided by the separate `eja-memory` crate in `../memory`. It depends only on `eja-core`'s public read-only API.

During ordinary search, the host learns useful search cues from existing `Acted` and `Returned` facts and transaction metadata. Search changes cite the source facts and previous version; the core treats these writes as generic actions.

## Verify

```sh
cargo test -p eja-core --all-targets
cargo run -p eja-core --example loop
```

The [core integration tests](tests/subject.rs) exercise timestamp ordering, causal links, the v4 to v5 schema upgrade, the fact byte budget, competing writers, and receipt settlement.

Long-running checks cover four generations of search updates across restarts. Offline replay also checks that degraded candidates are rejected and retrieval stays bounded as history grows. On the same log, evaluation compares an inherited version with the original query and records the first request that surfaces a held-out receipt, the number of model calls, and answer correctness.

```sh
cargo test -p eja-host search_replay_rsi_from_identity -- --nocapture
eja_EVAL_CONFIG=/path/to/config.json cargo test -p eja-host search_live_rsi_from_identity -- --ignored --nocapture
```
