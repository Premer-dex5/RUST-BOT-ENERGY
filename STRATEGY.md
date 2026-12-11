# Configure your strategy

Inspect the settings in TOML before running the engine. Provider compatibility can be checked offline on Linux x86-64 or WSL2 x86-64.

| What you want to change | Where to change it |
|---|---|
| Token pairs, seed pools, minimum depth, number of active pools, two-pool route exclusions | `[routing]` in a copy of [config.example.toml](config.example.toml) |
| Input range, minimum and maximum gross gain, minimum net, and the window's network fee budget for successful and reverted trades | `[routing]`. The default optimizer searches across available WSOL. The fixed grid applies the input cap before quoting. Live submission enforces a per-trade limit. |
| SOL reserve, share of the estimated residual allocated to tips, minimum and maximum tip, compute-unit price, window duration | `[wallet]`, `[fees]` and `target_window_seconds` |
| Which quoted candidates to admit and in which order | Edit [src/strategy.rs](src/strategy.rs) and rebuild the open client. |
| Account data source, transaction delivery and dashboard | `[network]`, `[sender]`, the open [network modules](src/network) and the [dashboard](dashboard) |

### Select input amounts in a custom Rust build

By default, `InputPolicy::DefaultOptimizer` compares gross gains across sizes within available WSOL. A tie goes to the smaller input. The per-trade cap does not set the upper bound of that search.

`InputPolicy::FixedGrid` accepts up to four input amounts in lamports. Its lower bound is `min_amount_in`. Its upper bound is the smaller of available WSOL and `max_trade_input_lamports`. For each eligible size, the engine calculates exact output, fee and tip. Among sizes that pass the thresholds, the highest net wins, with ties going to the smaller input. Set this policy in a custom Rust build. The standard TOML has no grid field. [Grid example](examples/custom_grid_strategy.rs)

The grid examines the first four supplied values. A single size `[A]` is valid. In a mixed grid such as `[A, A, B]`, each eligible size is quoted once. A duplicate-only list such as `[A, A]`, an empty list, or a list with no eligible sizes produces zero quotes. All values are in lamports. Run `cargo run --release --example custom_grid_strategy` to see the selection on two synthetic pools without connecting to the network.

### Example strategy change

To skip three-pool candidates with an estimated net below 30,000 lamports while keeping the usual thresholds for two-pool candidates, change the body of `admits` in `src/strategy.rs`.

```rust
candidate.route.legs().len() != 3 || candidate.economics.net_lamports >= 30_000
```

Rename the argument `_candidate` to `candidate` for this example. The engine calls this function before reserving an attempt. In the stock build it returns `true`. The `strategy_rejected` counter records rejections under your rule. The `compare` function orders candidates in a single batch. By default, it ranks highest expected net first, then smaller input, then pool addresses. Both hooks receive the quote and route. Use data they already hold to keep latency low. Move long computations and provider requests into background preparation. Test changes in a separate checkout and rebuild with `cargo build --release --locked` using the pinned Rust toolchain. The build output is in `target/release/`.

The binary [arb-core library](crates/arb-core) provides supported DEX quotes, built-in route construction, input optimization and the transaction builder. The publisher retains the implementation source. You can inspect the public [on-chain router](programs/arb-router) to see how it enforces minimum gain and when swaps revert. Supporting a new DEX or changing a core formula requires a compatible release from the publisher. You control the executable on your own machine. Binary distribution keeps the implementation source private while allowing the program's behavior to be examined. [Distribution terms](LICENSE-CORE.txt)

### Check a change

Compare your TOML settings with the [configuration parser](src/config.rs). Trace a new admission rule to its call site in [engine.rs](src/network/engine.rs). For the example above, a synthetic three-leg candidate below the threshold should be rejected. A two-leg candidate with the same net should pass this additional condition. Test both in your own build. The offline `--check-config` command checks provider settings for compatibility. Measure the effect on actual opportunities with your own data.

<a id="providers"></a>
### Connect your RPC and stream

**Configure data and delivery separately.** The engine reads Solana Mainnet HTTPS RPC and a compatible Yellowstone gRPC stream. Different providers can supply the two services. The default sender accepts a specific Jito HTTPS endpoint in Frankfurt. Compare host regions by measured latency to your stream, RPC and sender endpoint. [Stream protocol](https://github.com/rpcpool/yellowstone-grpc/blob/master/yellowstone-grpc-proto/proto/geyser.proto) · [Allowed sender endpoints](src/network/sender.rs)

1. Copy your working TOML. Select a `stream_provider` implemented in this release and supply endpoints and credentials from your own provider account. Set `SOLANA_ARB_RPC_URL`, `SOLANA_ARB_STREAM_ENDPOINT` and `SOLANA_ARB_STREAM_TOKEN` in a separate environment. Treat a URL containing an API key as a secret.
2. To keep the default sender, preserve both `sender.provider` and `sender.endpoint` from the [example](config.example.toml). The example disables parallel RPC delivery and has no `[shreds]` section. Configure HTTPS RPC and the primary stream independently. Verify bidirectional `Subscribe` over HTTP/2 with TLS, `x-token` metadata, support for Zstd-compressed requests, full updates for selected accounts and slot status updates. At startup, the engine subscribes via `from_slot` from the initial RPC snapshot. Confirm that the service retains enough update history. [Subscription request](src/network/laserstream.rs) · [Snapshot setup](src/network/engine.rs)
3. Run the following local profile check in the same environment. It requires no wallet key file or provider requests.

```bash
./bin/musl/solana-arb-rust --check-config candidate.toml
```

Check `status`, `stream_provider`, `sender_provider` and tip bounds in the output. When using Jito, expect the selected data source, `jito_frankfurt` and `submitted: 0`. Success establishes that the settings are compatible. Verify network access and subscription permissions separately. From the VPS, check the Mainnet genesis hash, TLS and fresh updates for several known accounts. Compare slots, p50/p95 latency, gaps and 429 responses against the previous provider over comparable periods. The optional `--probe` uses its own data source for a general public RPC check. Verify your configured gRPC connection and sender independently. Before switching profiles, reconcile previously submitted signatures. Use one trading instance per wallet.

**Helius Sender is optional.** To use it, set `sender.provider` to `"helius"` and replace the Jito endpoint with a supported Helius Sender endpoint, for example `https://beta.helius-rpc.com/fast`. Supply the name of the environment variable holding the key, for example `sender.api_key_env = "SOLANA_ARB_SENDER_KEY"`. SWQoS-only mode (`swqos_only = true`) requires a tip of at least 5,000 lamports. Max mode requires at least 1,000,000. The build requires a positive priority price for both profiles. The stock 150,000-lamport cap is incompatible with Max. The operator sets the budget for the chosen mode. [Helius Sender](https://www.helius.dev/docs/sending-transactions/sender) · [SWQoS-only](https://www.helius.dev/docs/sending-transactions/sender-swqos-only)

Start with a separate profile for another compatible HTTPS RPC provider. A new gRPC format or delivery method needs its own adapter and tests. If the provider requires a new tip recipient, verify core support before buying the service. A timeout after transmission starts can leave the outcome unknown. Check the same signature on chain first. Record a provider error separately from an observation with no market candidates.
