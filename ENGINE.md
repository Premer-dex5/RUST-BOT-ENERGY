# How to inspect the engine

**Engine 0.1.3-rc1 · customer distribution.** All files linked below are in the archive. Search for the function names in your editor to follow the implementation. You can trace the calls locally without a key, a VPS or network access.

## From a pool update to the wallet result

| Stage | What you can inspect |
|---|---|
| 1. Discover pools and receive updates | In [indexer.rs](src/network/indexer.rs), `refresh_with_route_policy` builds the catalog and passes admitted pools to `RouteGraph`. [laserstream.rs](src/network/laserstream.rs) receives gRPC updates. In [stream_bank.rs](src/network/stream_bank.rs), `build_market_route` prepares a consistent view of the route accounts. Background preparation uses RPC. The [configuration](config.example.toml) sets the gRPC source, pair selection and pool-depth threshold. |
| 2. Quote a route and select an input | Find `available_wsol` and `evaluate_market_group` in [engine.rs](src/network/engine.rs). Available WSOL accounts for funds already reserved. The grid receives a separate trade input cap. In [hot_path.rs](src/tx/hot_path.rs), `evaluate_with_cpi` checks frame age and consistency with the bank before invoking `Optimizer::evaluate_routes_with_cpi`. The binary core implements the optimizer and the individual swap quotes. |
| 3. Select a candidate | In `engine.rs`, the open [compare and admits hooks](src/strategy.rs) receive candidates that have already been quoted. The default order uses highest estimated net first, then smaller input, then pool addresses. The engine calls `admits` before reserving an attempt. Rebuild and test any changes to this rule. |
| 4. Admit and build the transaction | Trace the age and blockhash checks, `prepare_bank`, `check_traversed` in [engine.rs](src/network/engine.rs), and fund reservation in [tracker.rs](src/tx/tracker.rs). In [hot_path.rs](src/tx/hot_path.rs), `prepare_signed` passes the bank, candidate, blockhash, address tables, fees and local signer to `build_and_sign_live_tx`. [tx/mod.rs](src/tx/mod.rs) shows where execution enters the proprietary builder. The operator's machine signs the transaction. |
| 5. Send the transaction | In [sender.rs](src/network/sender.rs), inspect `send_with_post_hook` and `send_dual_with_post_hook`. When enabled, the second transport receives the same signed transaction. The journal in [engine.rs](src/network/engine.rs) records a local rejection before transmission as `POST_BLOCKED` and an uncertain result after transmission starts as `SEND_RESULT_UNKNOWN`. POST marks the start of an attempted send. ACK records a transport response. |
| 6. Execute and reconcile | The deployed [on-chain router](programs/arb-router/src/processor.rs) processes an included transaction in `execute`. It checks permitted programs, intermediate balances and minimum gain. [abi.rs](programs/arb-router/src/abi.rs) restricts routes to two or three legs. In [tracker.rs](src/tx/tracker.rs), `finalized_outcome` associates the signature with a finalized outcome. In [window-report.py](scripts/window-report.py), `report` groups POST entries by signature and calculates the change in SOL + WSOL when metadata is available. An outcome or amount can remain unknown when records are incomplete. The balance change already includes actual fees and tips. |

**Reading the tip field.** The [report script](scripts/window-report.py) uses the first POST or POST_RPC entry for each signature. Without an expected recipient, it can classify a transfer of the same amount to a different address as the tip. If the only entry is POST_RPC and it omits the tip amount, even a successful transaction can show `tip_lamports=0`. Verify the finalized transfer instruction and the transport's tip recipient to attribute a tip. Record the amount as unknown if evidence is missing. With complete metadata, the separate SOL + WSOL balance change already includes the actual debits.

## What the buyer can inspect and change

`crates/arb-core/` contains the [public interface](crates/arb-core/src/lib.rs) and [precompiled libraries for two Linux targets](crates/arb-core/vendor). `libarb_core_impl.rlib` implements routing, default input optimization, supported DEX quote mathematics and the live transaction builder. You can inspect the exposed module types and call sites and examine a call's output for a chosen input. The implementation source of those algorithms is proprietary.

In TOML, you control thresholds, input limits, providers, tips and the trading window. In Rust, you can change candidate admission and ranking, pool discovery and transport. By default, `InputPolicy::DefaultOptimizer` searches for the largest gross gain using available WSOL. A custom build can supply `InputPolicy::FixedGrid`. This policy filters up to four proposed sizes by available WSOL and the trade input cap, quotes the eligible sizes, and selects the admissible input with the highest net. [Custom grid example](examples/custom_grid_strategy.rs)

This release has no facility for exporting an individual customer trading episode. A new DEX or a change to a proprietary formula requires a core release. Supporting a fourth leg would also require changes to the client and the on-chain program. [Settings and examples](STRATEGY.md)

## Two live admission limits

- One of the optional sender profiles sets external tips to zero. Its settings pass `--check-config`, but `Tracker::reserve_at` rejects a zero-tip candidate before signing. Use a supported profile with positive tips for live submission in this release. These restrictions apply to the sender. You choose the pool data service separately. [Configuration](src/config.rs) · [Attempt reservation](src/tx/tracker.rs)
- In `--live`, `routing.max_session_revert_loss_lamports` is the network fee budget for the window. In `with_window_stop_limits`, the tracker counts fees on finalized successful and reverted transactions and reserves the expected fee for the next attempt. Tips, deposits and trading capital are accounted for separately. [Live call site](src/network/engine.rs) · [Tracker accounting](src/tx/tracker.rs)

## What the license activates

- Before purchase, [check-market.py](scripts/check-market.py) reads a finalized snapshot of four public pools and the network clock. [buyer_quote.rs](src/bin/buyer_quote.rs) identifies the accounts, supplies them to the production graph and quote engine, and compares the residual after modeled costs with the threshold. It reports per-leg outputs, rejection reasons and missing data.
- The command dispatcher in [main.rs](src/main.rs) separates the local `--version` and `--check-config` commands from the networked `--probe` and `--live` commands. The optional [probe](src/probe.rs) observes via RPC and can request simulation without a live signature.
- To buy a license, enter the public wallet address in the [local checkout client](scripts/pay_license.py). The client opens a page in the buyer's browser. The wallet owner signs one transaction calling the [Mainnet licensing program](https://explorer.solana.com/address/Epkj9d6m2kvFmdAtCugaae6zdecfJxi1bbPnSwd4e1Dy). In that transaction, the program transfers 299 USDC and creates a wallet-bound record at a [program-derived address](https://solana.com/developers/docs/core/pda). A plain USDC transfer does not create this record. [Payment profile](deployment/license-payment.json)
- The Rust client verifies the finalized record and saves `wallet.payer` and the marker `pda:mainnet:v1` in `config.toml`. Anyone can check for a license using the public address. Signing still requires the wallet's private key. Existing `arb1.` licenses are checked against the saved token. [Core license terms](LICENSE-CORE.txt)
- For `--live`, the client invokes `Settings::from_live_path`. In [config.rs](src/config.rs), the license field and public key are passed to `configure_live_license`. On-chain licenses require Mainnet RPC access at startup. The signer's key must match the payer. [main.rs](src/main.rs) separately checks `dry_run=false`, the operator's trading CPI router and the window duration. The licensing program and trading router serve separate purposes. The internal validator ships in the binary core.
- [prepare_wallet](src/bin/prepare_wallet.rs) is a separate maintenance utility. It reads configuration through `Settings::from_path`. Its planning mode queries finalized RPC and returns before reading a key. With `--execute`, it signs and submits real WSOL, ATA and ALT preparation operations, can spend SOL and writes receipts. These operations are independent of the live builder license. For an offline archive review, use the commands in [SKILL.md](SKILL.md). [Preparation implementation](src/network/wallet_prepare.rs)

## Scope of offline verification

The open files expose the inputs, the calls into the binary library and how the client handles their results. Synthetic data lets you test specific admission or rejection branches and record their inputs and outputs. A buyer can observe network inclusion, instruction outcomes and wallet changes on their own infrastructure after activation and provider setup. A transport acknowledgment alone cannot establish those outcomes. [Verification procedure](VERIFICATION.md) · [Buyer costs](BUYER-COSTS.md)

<a id="onchain-license"></a>
## Check a Mainnet license without paying

From the release directory, replace `PUBKEY` with the bot wallet's public address.

```bash
./bin/musl/solana-arb-rust --check-onchain-license PUBKEY
```

The engine reads the finalized record from the [licensing program](https://explorer.solana.com/address/Epkj9d6m2kvFmdAtCugaae6zdecfJxi1bbPnSwd4e1Dy) on Solana Mainnet. This query requires no signature and submits no transaction. A successful lookup establishes that the address is licensed. It cannot establish who controls the wallet key. An RPC error leaves the license status unknown. For a legacy `arb1.` license, keep the original `config.toml` or `license.token` and follow the [recovery instructions](SKILL.md#activation).
