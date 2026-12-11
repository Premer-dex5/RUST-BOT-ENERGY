# Independently verify the customer archive

Keep your observations in your own working directory. For each conclusion, record the file you inspected or the command result that supports it.

<a id="market-check"></a>
## Check current quotes before purchase

After verifying `SHA256SUMS`, run `python3 scripts/check-market.py` from the package root on Linux x86-64 or WSL2 x86-64. Python reads Mainnet over HTTPS. The supplied Rust component passes the account bytes to the quote engine in the binary core. A fixed list of public pools limits the number of requests. Any buyer can repeat this check on those pools. [Command](scripts/check-market.py) · [Core call](src/bin/buyer_quote.rs) · [How RPC returns accounts and their context slot](https://solana.com/developers/docs/rpc/http/getmultipleaccounts)

In a terminal the command shows a short English summary. Use `python3 scripts/check-market.py --format json` for the per-route data used below. Redirecting the default output to a file also produces JSON.

1. Record the slot, snapshot age and input sizes. For a fully quoted cycle, the first input and final output are in WSOL lamports. Intermediate amounts use the smallest unit of each token.
2. For one route, calculate gross gain as final output minus initial input. Then subtract the modeled base fee, priority fee and tip. Pool outputs already account for swap costs. Deduct those costs only once. This sample does not measure the cost of preparing an actual wallet.
3. Compare the residual with the threshold and the recorded decision. Count complete quotes, candidates passing the threshold, and unavailable routes separately. Use `--input-lamports` to try your own size. Each new invocation reads a new market snapshot.
4. If the check fails, record the stage and reason. A count of zero candidates passing the threshold is meaningful only if at least one route had a complete quote. HTTP 429 indicates rate limiting. Test HTTPS connectivity from the environment running Python. [Public RPC endpoints and limits](https://solana.com/developers/docs/references/clusters)

`quoted_by_legs` and `quotes_calculated` count fully evaluated cycles. `candidates_passing` counts those that meet the model's threshold. `GROSS_NONPOSITIVE` means the swaps returned at most the initial input. `COSTS_CONSUME_GROSS` means the gross gain was positive and modeled costs consumed it. `NET_BELOW_MINIMUM` means the residual was positive and below the required threshold. Missing accounts and incomplete quotes are reported separately.

This check exercises calculation on observed state. A delivery ACK, on-chain outcome, payer fees and actual balance change require a separate live observation.

## 1. Check integrity and executable version

In the directory containing the downloaded archive, run `sha256sum solana-arb-pro-release.tar.gz` and compare the result with the checksum published for the archive. Extract it and enter the directory containing `Cargo.toml`. On Linux x86-64, including WSL2 x86-64, run the following commands.

```bash
sha256sum --check --quiet SHA256SUMS
BIN=./bin/musl/solana-arb-rust
"$BIN" --version
ARB_TEST_BINARY="$BIN" python3 tests/test_provider_profile.py -v
```

Check the exit status of each command. On glibc 2.39+, you can repeat them with `BIN=./bin/solana-arb-rust`. The digest check establishes integrity against the manifest. `--version` reports the application version. Verifying trading mathematics requires a separate calculation test.

## 2. Run offline checks

[test_provider_profile.py](tests/test_provider_profile.py) creates temporary TOML files and a test environment, calls the supplied binary with `--check-config`, and reads its JSON result or error message. Follow `test_default_template_and_default_path` and `test_helius_swqos`. The latter checks rejection of a missing sender key and rejection when the tip falls below the floor, among other cases. Successful configuration validation establishes compatibility of the settings. Verify wallet funding, plan access and provider responses separately. Compare the zero-tip sender configuration test with `Tracker::reserve_at` in the [tracker](src/tx/tracker.rs). That profile can pass TOML validation, while the tracker rejects a live candidate before signing.

On Linux x86-64, run the prebuilt quote self-check. Its two tests cover the fee and threshold decisions and the account row count and clock slot required for an RPC snapshot. [Self-check source](src/bin/buyer_quote.rs)

```bash
./bin/musl/quote-self-check
```

The packaged self-check works without installing Rust. To test swap arithmetic when the Rust dependencies are available, run `cargo test --release --locked --offline --test synthetic_quote`. This [quote test](tests/synthetic_quote.rs) builds a synthetic Raydium AMM v4 pool, two mints and two token vaults in memory. It supplies their bytes to the core's `dex::raydium_cpmm::amm_v4_swap_quote`. One test checks integer output after fees in both directions. The other checks how doubling the input affects the price. Its coverage is one synthetic pool type and the specified inputs. Other DEXes, a complete route, signing and execution each require separate checks.

In [observe.rs](src/network/observe.rs), `orca_admission_tests` builds Whirlpool accounts in memory. Compare how it handles fixed-fee and adaptive-fee pools, including a change to an already observed pool. If the pinned Rust toolchain, system tools and local Cargo dependencies are installed, run the following from the repository root.

```bash
cargo test --release --locked --offline --lib -p solana-arb-rust orca_admission_tests
```

The tests do not require network services. Record a missing Cargo dependency cache if it prevents an offline run. Inspect the separate [on-chain router tests](programs/arb-router/program-test/tests/execute_route.rs). They use synthetic swaps to check that the router uses the actual intermediate output and rolls back when the minimum gain is missed. This Rust project has its own dependencies. Report a test as executed only if you ran it yourself.

## 3. Trace the implementation

Use [ENGINE.md](ENGINE.md) to trace each data handoff in source, then fill in the table from your own inspection.

| Stage | File and function | Input and output | What you can verify here |
|---|---|---|---|
| Catalog and pool updates | | | |
| Bank state and input sizing | | | |
| Candidate selection and rejection rules | | | |
| Transaction construction and signature | | | |
| Submission and transport response | | | |
| Execution and finalized result | | | |

Identify the visible checks in the client and on-chain program, the calls into the binary library and the implementations the distribution does not expose. Verify two changes of your choice, one in TOML and one in the open strategy, and explain what each can affect. List your profile's required services, their one-time and recurring costs, and any items with unknown prices. [Strategy settings](STRATEGY.md) · [Budget](BUYER-COSTS.md)

## 4. Measure live behavior after activation

On your own infrastructure, link an offer to its transaction signature, sender response and finalized metadata. Verify the charges and the change in SOL + WSOL. Your observations determine opportunity frequency, latency, rejection rates, inclusion rate and financial outcome for your configuration. Incomplete metadata can leave an outcome or amount unknown. Follow the [deployment instructions](SKILL.md#deployment) only when the operator requests deployment.
