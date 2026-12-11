# RUST BOT ENERGY

[![Language: Rust](dashboard/badges/rust.svg)](https://www.rust-lang.org/) [![Solana Mainnet](dashboard/badges/solana.svg)](https://solana.com/) [![Core license terms](dashboard/badges/core-license.svg)](LICENSE-CORE.txt)

![RUST BOT ENERGY · Solana atomic arbitrage engine](dashboard/repository-header.svg)

**A Rust engine for your own Solana arbitrage bot.** Choose the pools, input sizes and rules for your strategy. The engine quotes two- and three-swap cycles after costs. You can try the quote engine on fresh Mainnet data for free. **Pay 299 USDC once for a lifetime license for one wallet.** The license lets you use your strategy in live mode, sign locally, submit an atomic transaction and track its outcome on chain.

**0.1.3-rc1** · Linux x86-64 and WSL2 x86-64 · [Check the engine](#check-the-engine-before-purchase) · [Download the archive](https://github.com/Premer-dex5/RUST-BOT-ENERGY/releases/download/v0.1.3-rc1-public.12/solana-arb-pro-release.tar.gz) · [Release and checksums](https://github.com/Premer-dex5/RUST-BOT-ENERGY/releases/tag/v0.1.3-rc1-public.12) · [Agent guide](SKILL.md) · [Buy or restore](#license-payment) · [Strategy settings](#strategy-settings) · [Costs](BUYER-COSTS.md)

## Check the engine before purchase

Use Linux x86-64 or WSL2 x86-64 with Python 3.11 or later. Choose one of the two paths below. Both run the same free check. In WSL2, work in your Linux home directory to preserve file permissions.

### Start from the release archive

Download the [archive](https://github.com/Premer-dex5/RUST-BOT-ENERGY/releases/download/v0.1.3-rc1-public.12/solana-arb-pro-release.tar.gz) and its [SHA256SUMS](https://github.com/Premer-dex5/RUST-BOT-ENERGY/releases/download/v0.1.3-rc1-public.12/SHA256SUMS) into the same empty directory. Open a terminal there. This verifies the download, extracts it, verifies its contents and runs the check.

```bash
sha256sum --check --strict SHA256SUMS &&
tar -xzf solana-arb-pro-release.tar.gz &&
cd solana-arb-pro-release &&
sha256sum --check --strict --quiet SHA256SUMS &&
python3 scripts/check-market.py
```

Already reading this from the extracted `solana-arb-pro-release` directory? From that directory, run `sha256sum --check --strict --quiet SHA256SUMS && python3 scripts/check-market.py`.

### Start with Git

Clone the repository and run the check from its root. If your agent already has the clone open, it can run `python3 scripts/check-market.py` there.

```bash
cd ~
git clone --depth 1 https://github.com/Premer-dex5/RUST-BOT-ENERGY.git
cd RUST-BOT-ENERGY
python3 scripts/check-market.py
```

The command reads a finalized snapshot of four Raydium and Orca pools from a public Mainnet RPC and passes it to the local quote engine. In a terminal, the summary shows the slot, available pools, and how many two- and three-swap routes were calculated. Under each swap count it explains which routes passed, were rejected or could not be quoted. Use `--format json` for the full agent report with per-swap amounts. Piping or redirecting the default output also gives JSON. Use `--format summary` to capture the short report. This check requires no wallet and sends no transactions. Building, signing and executing trades are separate steps. [Verification guide](VERIFICATION.md#market-check) · [Quote entry point](src/bin/buyer_quote.rs) · [Engine design](ENGINE.md)

<a id="license-payment"></a>
## Buy or restore a license

Before purchasing, run `sha256sum --check --strict --quiet SHA256SUMS` from the root of a clean copy. If it reports a mismatch, check the download source and get a fresh copy.

Choose a dedicated [bot wallet](LOCAL-QUICKSTART.md#wallet) in a browser extension that supports Wallet Standard on the same computer. Future automated trading requires a local signer for that same address. Give your agent only the **public address**, or run the command yourself with your address in place of `PUBKEY`.

```bash
python3 scripts/pay_license.py --config config.toml --payer PUBKEY
```

**Lost your `config.toml`?** If you bought an on-chain license, run the command above with the same wallet address. The client restores your finalized license without another payment, even on a fresh installation. To recover your custom strategy and connection settings, restore a backup of your `config.toml`.

**Have a legacy `arb1.` license?** Use the original wallet address. Restore either a backup of the `config.toml` that contains your signed token or a backup of `license.token`. Place `license.token` next to `config.toml` if you restore it separately. [Restore an activation](SKILL.md#activation)

**Buying a new license?** Open the local checkout link printed by the command on the same computer. Check that the price is **299 USDC** and that the **Recipient** address matches `merchant` in the [published payment settings](deployment/license-payment.json). Check your activation wallet, Solana Mainnet and the SOL costs shown separately. When those details match, **you approve the payment in your own wallet**. Your agent needs only your public address for checkout.

The transaction calls the [licensing program](https://explorer.solana.com/address/Epkj9d6m2kvFmdAtCugaae6zdecfJxi1bbPnSwd4e1Dy), which transfers USDC and creates your lifetime license record in the same transaction. An ordinary USDC transfer cannot activate a license. [SOL needed for activation](BUYER-COSTS.md#activation-cost)

Wait for `finalized` and the engine's confirmation. The client saves your settings in `config.toml`. If interrupted, repeat the command with the same address. If the payment status is unknown, wait for the existing transaction to resolve before signing again. If you declined the wallet prompt, let that request expire before trying again.

After activation, your agent checks SOL and WSOL balances, runs the local checks and opens the dashboard. These checks require **0 SOL and 0 WSOL**. [First local session](LOCAL-QUICKSTART.md#after-activation) · [Core license terms](LICENSE-CORE.txt)

<a id="strategy-settings"></a>
## Configure your strategy

| Task | Where to configure it |
|---|---|
| Add a supported pool or discover pools for a pair | In `[routing]`, set pool addresses in `pool_seeds`, mint pairs in `active_pairs`, and the pool count, depth and fee limits. [Example TOML](config.example.toml#L23-L33) · [Pool index](src/network/indexer.rs) |
| Select routes | `two_pool_excluded_mints` applies to WSOL → A → WSOL. `stablecoin_bridges_only` applies to WSOL → A → B → WSOL. To select a specific path or route length, or change the evaluation order, edit `admits` and `compare` in the open strategy and rebuild the client. [Strategy source](src/strategy.rs) |
| Choose input sizes | `min_amount_in_lamports` is the minimum and `max_trade_input_lamports` is the per-trade ceiling. A custom Rust build can specify up to four exact inputs using `InputPolicy::fixed_grid`. [Configuration](config.example.toml#L33-L41) · [Fixed-grid example](examples/custom_grid_strategy.rs) |
| Set thresholds and limits | In `[routing]`, set the gross threshold, the minimum estimated gain after costs, the input ceiling and the session's network-fee budget. Set the SOL reserve in `[wallet]` and the window duration in `target_window_seconds`. [Example TOML](config.example.toml) · [Limit checks](src/tx/tracker.rs) |
| Set fees and connections | `[fees]` controls the compute-unit price, tip share and tip bounds. `[network]` and `[sender]` select compatible data sources and the submission channel. [Configuration](config.example.toml) · [Supported connections](STRATEGY.md#providers) |

The quote engine, optimizer and transaction builder with local signing are supplied as a compiled core. Supporting a new DEX type or a changed DEX ABI requires a compatible core release. [Open and closed components](ENGINE.md) · [Strategy examples](STRATEGY.md)

## From a pool update to a block

The default profile builds two or three swaps into one transaction and signs it on the buyer's machine. The sender calls Jito `sendTransaction` with `bundleOnly=true`. After submission the engine tracks the outcome by transaction signature. [Sender](src/network/sender.rs) · [Settlement tracker](src/tx/tracker.rs)

```mermaid
flowchart TD
    G["Account updates · Yellowstone gRPC"] --> Q["Quote routes through 2 or 3 pools"]
    S["Optional signal · ShredStream"] -.-> Q
    Q --> R{"Does the route meet the strategy rules?"}
    R -->|No| K["Record the reason for skipping"]
    R -->|Yes| T["Build and sign locally"]
    T --> J["Jito · sendTransaction · bundleOnly=true"]
    J --> C["Track the signature"]
    C --> A["Executed in a block"]
    C --> E["Reverted in a block · network fee charged"]
    C --> X["Expiry verified"]
```

A Jito acknowledgement confirms receipt. The outcome stays open until the tracker establishes execution, an error in a block or blockhash expiry. [How settlement works](ENGINE.md)

### Measured time to submission

Across a historical sample the engine submitted **313 transactions on 126 distinct directed pool routes**. Both measurements below end when the local sender starts its HTTP POST. Server receipt and block inclusion happen later.

| Start event | Submissions | Median | Distribution |
|---|---:|---:|---|
| gRPC frame received | 310 | **8.759 ms** | Minimum 0.971 ms · P95 29.982 ms |
| ShredStream UDP packet received | 3 | **11.678 ms** | All three observations: 8.259 / 11.678 / 18.848 ms |

For one 809-byte, three-pool transaction, message building took 0.348 ms and signing and serialization took 0.147 ms, or **0.495 ms** together. On another transaction, building the message alone took 0.632 ms.

Reconciliation of those submissions found **2 successful executions, 277 in-block reverts and 34 expiries**. The host, network and market state affect both timing and outcome. Buyers can repeat the measurements on their own infrastructure. [What you can verify](VERIFICATION.md)

<a id="launch-costs"></a>
## Deployment

Local checks use the supplied engine and a public RPC. Live trading requires compatible Mainnet HTTPS RPC, a live Yellowstone gRPC stream, a submission channel, your own router and a prepared wallet. ShredStream can supply additional early signals. For continuous operation, use a Linux host or VPS with low measured latency to your chosen data and submission endpoints. [Local setup](LOCAL-QUICKSTART.md) · [Live setup](SKILL.md#deployment) · [Infrastructure and costs](BUYER-COSTS.md) · [Presets](presets/)

After the local checks, your agent opens the dashboard on your desktop and verifies that it shows the intended session. To view it again later, you only need the saved journal. [Dashboard guide](LOCAL-QUICKSTART.md#dashboard) · [Dashboard launcher](scripts/start-dashboard.py)
