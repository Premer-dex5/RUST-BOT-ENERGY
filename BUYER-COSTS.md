# RUST BOT ENERGY buyer costs · v0.1.3-rc1

**Before purchase**, your agent can check quotes on a fresh Mainnet snapshot, inspect the open strategy and CPI router, trace the binary core's public interface, and verify the program version and provider settings. These checks are free on a compatible computer you already own. You can measure live execution on your own infrastructure after activation and provider setup. [Strategy](src/strategy.rs) · [Router](programs/arb-router/src/processor.rs) · [Core interface](crates/arb-core/src/lib.rs)

| Activity | What you need | Costs and limits |
|---|---|---|
| Check quotes on the current market | Linux x86-64 or WSL2 x86-64, Python 3.11+ and access to a public HTTPS RPC. The command in the README reads one finalized account snapshot and calculates routes. | Free on an existing compatible computer. You can run it without a license, VPS or wallet funds. The report shows the modeled fees and tips. [Check the engine](README.md#check-the-engine-before-purchase) |
| Check the release offline | Any PC can read the files. To run `--version` and `--check-config config.example.toml`, use the supplied Linux x86-64 binary, including on WSL2 x86-64. The profile check accepts syntactically valid test URLs and a test token. Python 3 can open an empty local dashboard. | No rental, provider credentials, subscription, license or SOL required. A successful profile check reports zero for both `network_requests` and `submitted`. [Configuration check](src/config.rs) |
| Optional public `--probe` | With a compatible binary and internet access, you can observe Mainnet RPC data and simulation responses. The client sends no transactions. | Public RPC has rate limits and requires no subscription. Pointing `ARB_PROBE_RPC_URL` at your own provider consumes that plan's quota. Measure the live stream, delivery and execution separately. [Probe implementation](src/probe.rs) · [Solana RPC limits](https://solana.com/developers/docs/references/clusters) |
| Live trading with this release | Linux x86-64, Solana Mainnet HTTPS JSON-RPC, continuous Yellowstone gRPC updates for selected accounts and slots, and a supported transaction delivery channel. The default sender uses Jito Block Engine. You also need your own licensed payer, WSOL, token accounts, address lookup tables (ALTs) and your own CPI router. | Pay for hosting if you rent a server. Ask providers for their RPC, streaming, bandwidth and overage prices. The default delivery channel requires no separate API key. [gRPC protocol](https://github.com/rpcpool/yellowstone-grpc) · [Jito](https://docs.jito.wtf/lowlatencytxnsend/) |
| Check a service before buying its plan | Verify that RPC permits the required methods, including `getProgramAccounts` and `getMultipleAccounts`. The baseline stream needs Geyser Subscribe over HTTPS/HTTP/2 with `x-token`, zstd and updatable address filters. Check full account data with slot and `write_version`, slot status updates and replay via `from_slot` from the initial finalized RPC snapshot. Confirm the plan's address count and history cover the subscription and startup delay. | Check the profile locally first. If a trial is available, use the intended host to test actual RPC responses and updates for your accounts. Obtain terms and pricing for both services before paying. [RPC reads](src/network/rpc.rs) · [Subscriptions](src/network/laserstream.rs) · [Profile checks](STRATEGY.md#providers) |

<a id="activation-cost"></a>
## What activation costs

**A perpetual license for one wallet costs 299 USDC on Solana Mainnet**, plus network costs in native SOL. In your Wallet Standard browser extension on the machine running the client, select the same address you plan to use with the bot. If its license record already exists, the client can verify it without a second purchase. [Buy or restore](README.md#license-payment) · [License terms](LICENSE-CORE.txt)

| First purchase | Example for a new record |
|---|---:|
| License | 299 USDC |
| Rent-exempt deposit for the 64-byte on-chain license record | 0.0004944 SOL |
| Network fee for one signature with no priority fee | 0.000005 SOL |
| **Reduction in available SOL** | **0.0004994 SOL** |
| Minimum balance to retain in the system wallet | 0.0003296 SOL |
| **Starting wallet balance including that minimum** | **0.000829 SOL and 299 USDC** |

The wallet retains the minimum balance. The license record holds its storage deposit, and the licensing program has no instruction to refund it. This example assumes that your wallet already holds the required USDC in its token account. Before signing, check the SOL amounts that the checkout obtained from RPC. Network costs require native SOL. [Rent calculation](https://solana.com/developers/docs/rpc/http/getminimumbalanceforrentexemption) · [Fees](https://solana.com/developers/docs/core/fees)

## Budget for live trading

| Item | How to budget |
|---|---|
| License | Include the activation once. There is no renewal fee or publisher fee on trades. [Purchase costs](#activation-cost) |
| One-time preparation | Build the router from the supplied source with `cargo build-sbf`. Deployment requires the Solana CLI. Estimate deployment fees separately from the fees for preparing WSOL, token accounts and ALTs. Running `prepare_wallet` without `--execute` estimates wallet preparation using current RPC data. This estimate excludes router deployment. A typical setup uses four ALTs. The code accepts one to four. [Solana deployment](https://solana.com/developers/docs/programs/deploying) |
| SOL storage deposits | Budget for the program, ProgramData, a temporary deployment buffer, token accounts and ALTs. The amount depends on ELF size, account count and existing deposits. Calculate peak funding during deployment separately. The owner can recover eligible deposits by closing the corresponding accounts correctly. Network fees are nonrefundable. [Account storage](https://solana.com/developers/docs/core/accounts) |
| Recurring costs | Host rental, HTTPS RPC, gRPC streaming, bandwidth and log storage. Ask about minimum prepayment or subscription price, billing period, included traffic and overage rates. Historical signature reconciliation may require archival RPC. An additional UDP feed and parallel transaction delivery work only with supported configurations. [Profile compatibility](src/config.rs) |
| Per-attempt costs | An included transaction incurs base and priority fees, including on a revert. The default channel's tip transfer executes inside a successful transaction. The supplied profile sets a range of 15,000–150,000 lamports for tips. Other supported channels have their own minimums. The `max_session_revert_loss_lamports` budget includes network fees for all finalized attempts and fees reserved for new attempts. Check actual charges by finalized signature. If a shortened POST_RPC entry omits the tip amount, check the recipient and transfer instruction. [Tracker](src/tx/tracker.rs) · [Expense reconciliation](ENGINE.md) · [Solana fees](https://solana.com/docs/core/fees) |
| Trading capital | WSOL funds the route input. Available SOL covers preparation, reserves and fees. The three presets cap a single trade at 0.05, 0.15 and 0.4 SOL respectively. Calculate the capital needed for the strategy you choose. [Presets](presets/) |

**Choosing a host.** Compare regions by latency to the pool stream, RPC and transaction endpoint. With your network and pool count, measure p50/p95 response times, slot lag, subscription gaps, CPU utilization, peak resident memory (RSS), log growth and bandwidth. Use those measurements to size vCPUs, memory and disk and to choose a region. [Configuration](src/config.rs)

**First local trials after activation** require 0 SOL and 0 WSOL. The local wallet check reports balances and an initial funding estimate for the selected profile. [Wallet readiness](scripts/wallet-readiness.py)

**First live trade estimate.** List the paid license, infrastructure, one-time preparation fees, storage deposits, trading WSOL, network fee and tip separately. For any external plan, record the price and billing period. Request a quote from the provider if the price is unknown. [Wallet preparation](src/network/wallet_prepare.rs) · [Expense report](scripts/window-report.py)
