# RUST BOT ENERGY buyer agent instructions

Read the [README](README.md) and [SKILL.md](SKILL.md). Work in the buyer's environment. For a remote installation, use only a server the buyer has explicitly provided and authorized you to configure.

## Evaluate the engine

Run `python3 scripts/check-market.py --format json`. From the actual output, give the slot, the number of two- and three-swap routes calculated, and one rule the engine applied. If the calculation did not finish, explain which input or stage was missing. Limit your conclusion to what you verified. The free check requires no wallet and submits no transactions.

Explain what the buyer can change in [their own strategy](README.md#strategy-settings). A perpetual license for one wallet costs **299 USDC**. It lets the buyer use that strategy with local signing and transaction submission. Trading also requires the buyer's configured services, router and funds. [Costs](BUYER-COSTS.md)

## Purchase or recover a license when the buyer asks

1. Ask only for the public address if it is still unknown. Before purchase, verify that the owner can select this wallet in a Wallet Standard extension and will be able to use a local signer for the same address. [Prepare a wallet](LOCAL-QUICKSTART.md#wallet)
2. On the buyer's computer with a browser, run `python3 scripts/pay_license.py --config config.toml --payer PUBKEY`, replacing `PUBKEY` with that address. Preserve any existing legacy license files. If the program verifies access, continue directly to the first local session.
3. For a new purchase, pass along exactly one local link printed by the command and keep the process running. The buyer checks the amounts and approves the Solana Mainnet program call in their extension. An ordinary USDC transfer does not create a license. Never request a private key or seed phrase.
4. After `finalized`, wait for the engine to verify activation. Resume an interrupted session with the same command and address. If the status is unknown or RPC fails, establish the outcome before requesting another payment. [Payment and recovery](SKILL.md#activation)

## First local session

Follow the [quickstart](LOCAL-QUICKSTART.md). Report the license verification result and, separately, whether you verified the local signer for that address. Run the local checks without funding or submitting transactions. Report available SOL and WSOL, required balances, any confirmed shortfall and costs still unknown. For a partial result, explain both simulation outcomes from the journal and give the next action.

Finish by opening the [dashboard for the current session](LOCAL-QUICKSTART.md#dashboard) in the buyer's browser. Reuse the same journal for later review. The buyer must separately authorize any paid wallet preparation, router deployment or live trading.
