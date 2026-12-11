---
name: solana-arb-pro
description: Helps a buyer verify route calculations, activate or recover a Solana Mainnet license, and configure their own strategy.
---

# RUST BOT ENERGY buyer agent guide

**What to tell the buyer.** This Rust engine powers a self-hosted Solana bot. It reads pool accounts and calculates cycles of two or three swaps. Live mode builds the swaps into one atomic transaction, signs it locally, submits it to the sender, and checks the outcome by signature. A perpetual license for one wallet lets the buyer use their own strategy in live mode and adjust it independently or with an agent. [Engine architecture](ENGINE.md) · [Strategy settings](README.md#strategy-settings)

<a id="before-purchase"></a>
## Evaluate the engine before purchase

On x86-64 Linux or x86-64 WSL2 with Python 3.11+, run this command from the package root.

```bash
python3 scripts/check-market.py --format json
```

Explain the actual output in your own words. Give the slot from `slot` and the number of cycles calculated for each swap count from `quoted_by_legs`. Pick one route in `routes[].legs` and show its pools, amounts, and the rule that determined its outcome. If the engine calculated routes and applied the rules, say so even if none qualified. For `unavailable` or `no_complete_quotes`, identify the stage that stopped. Check `submitted` and limit your conclusion to the stages you verified. [Free check](scripts/check-market.py) · [Quote calculation and selection](src/bin/buyer_quote.rs)

After reporting the result, state the terms briefly. **A one-time payment of 299 USDC on Solana Mainnet activates a perpetual license for one wallet.** The buyer can edit their strategy and settings before purchase. Activation lets them use those settings with the closed core's live signer and sender on their own infrastructure. If they choose to buy, you will need their bot wallet's public address. [Pool catalog](src/network/indexer.rs) · [Account snapshot](src/network/stream_bank.rs) · [Quoting and assembly](src/tx/hot_path.rs) · [Selection](src/strategy.rs) · [Delivery](src/network/sender.rs) · [Signature reconciliation](scripts/window-report.py)

<a id="activation"></a>
## Purchase or recover a license

Start when the buyer asks. They need x86-64 Linux or x86-64 WSL2, Python 3.11+ with its standard library, and a browser with a Wallet Standard extension. On Windows, run the client in WSL2 and open the local link in the Windows browser. Extract the package in the Linux home directory to preserve permissions. The `localhost` page is accessible only on this computer.

1. If you do not have the dedicated bot wallet's public address, ask for it. Confirm that the buyer can approve the purchase from that address and later supply a local signer for the same address. An exchange deposit address is unsuitable. Never ask for a private key or seed phrase. [Prepare a wallet](LOCAL-QUICKSTART.md#wallet)
2. Preserve any existing activation files. In a clean copy run `sha256sum --check --strict --quiet SHA256SUMS`. If a checksum differs, verify the source before proceeding. Run this command in the package root, replacing `PUBKEY` with the buyer's public address.

   ```bash
   python3 scripts/pay_license.py --config config.toml --payer PUBKEY
   ```

3. If the license is already verified, skip payment. For a new purchase, pass the buyer **one local link** from the command output. Use the actual link and payment details the client produced. Keep the process running. If the balance is insufficient, tell the buyer how much USDC and SOL their own wallet still needs. [Activation costs](BUYER-COSTS.md#activation-cost)
4. The buyer selects the same address in the extension and checks Solana Mainnet, **299 USDC**, the recipient and the SOL costs. They approve one transaction calling the [licensing program](https://explorer.solana.com/address/Epkj9d6m2kvFmdAtCugaae6zdecfJxi1bbPnSwd4e1Dy). Payment and creation of the license record occur in the same transaction. An ordinary transfer to the recipient cannot activate the engine.
5. Wait for finalization and a positive result from the verification binary. The client writes `wallet.payer` and `license_key = "pda:mainnet:v1"` to `config.toml`. The marker tells the engine which on-chain record to read. Verification requires that record. New activations do not require a `license.token` file.

**Resume an interrupted activation.** While the process is running, reopen the same local link. If it has stopped, repeat the command using the same public address and configuration. After reinstalling, use the same address in the clean copy. The client checks the finalized license record for that wallet. If a previous transaction is still being checked, its outcome is unknown, or RPC is unavailable, establish the first outcome before considering another payment. If the buyer declined the wallet prompt, wait for that request to expire before trying again. [Verification without payment](ENGINE.md#onchain-license) · [Payment profile](deployment/license-payment.json)

**Legacy `arb1.` licenses.** Use the registered address and restore either the original `config.toml` containing the signed token or `license.token`. Keep these files on the buyer's machine and avoid printing their contents. If both files are missing, look for a backup before opening a new checkout. A wallet address or a past transfer receipt alone cannot recover this token. If verification fails, identify the cause before discussing another purchase. [Payment client](scripts/pay_license.py) · [License terms](LICENSE-CORE.txt)

## Immediately after activation

On first verification, or on returning to an activated configuration, follow the [post-activation guide](LOCAL-QUICKSTART.md#after-activation). If local checks are already complete for this wallet and profile, use the saved `summary.json` and journal. Explain one route the engine actually calculated and name the next concrete action. If there was no complete route, use a clearly labeled diagram and identify the stage the check reached. For older reports without `next_step`, determine the action from the same guide. Ask the buyer only if it requires a choice, credentials or authorization from them.

Report which wallet the engine verified for the license and whether you also verified its local signer on this device. Reading a public record does not establish control of the key. After the buyer authorizes a live window, the engine signs qualifying transactions automatically. [Bot wallet and signer check](LOCAL-QUICKSTART.md#wallet)

Work on the buyer's machine. The first local checks use public RPC. For remote deployment, use only a specific server the buyer provides.

After verification, run `python3 -B scripts/first-local-run.py --config "/path/from/checkout/config.toml"` yourself. Report the buyer's address, SOL and WSOL balances, target input, SOL reserve and verified shortfall. If trading would need funding, give the buyer their own deposit address and identify any costs still unknown. If you cannot verify the balance or the address does not match, do not request funds. Observation requires no top-up. Even for a partial check, read the journal and distinguish the replay of a public operation from the stage reached by the probe's own route. Then open the relevant feed in the buyer's visible browser, checking the session before and after opening. On WSL, use the Windows desktop. [Interpret simulation results](LOCAL-QUICKSTART.md#simulation) · [Open the dashboard](LOCAL-QUICKSTART.md#dashboard)

<a id="client-settings"></a>
## When the buyer wants to change the strategy

Point to the relevant row in the [settings map](README.md#strategy-settings). TOML controls supported pools, input range, minimum estimated amount remaining after costs, fees, tips and limits. To select specific paths, change their priority or add custom admission rules, edit the open strategy. A fixed input grid is configured in Rust. Rebuild the client after editing open code and verify the changed rule. The quote engine and transaction builder with signer are supplied in the compiled core. [Examples](STRATEGY.md) · [Core interface](crates/arb-core/src/lib.rs)

<a id="local-router-check"></a>
For questions about the mechanics of two or three swaps, show the separate [atomic route test](programs/arb-router/program-test/tests/execute_route.rs). The free command above reads market data and submits zero transactions. [Additional checks](VERIFICATION.md)

<a id="deployment"></a>
## Deploy live mode at the buyer's request

Live trading requires x86-64 Linux, the buyer's wallet and router, Mainnet RPC, compatible Yellowstone gRPC and a submission channel. Check CPU, RAM, free disk space and network latency to the actual data and submission endpoints on the candidate host. Size the host for the selected number of pools. Itemize the one-time license payment, hosting, data service, wallet preparation, transaction fees and trading capital separately. [Infrastructure and costs](BUYER-COSTS.md) · [Data and sender compatibility](STRATEGY.md#providers)

<details>
<summary>Install the dashboard, router, wallet and service on the buyer's host</summary>

### Open the buyer's dashboard

For local checks, open the dashboard using the [desktop instructions](LOCAL-QUICKSTART.md#dashboard). To return to the same events later, use the saved journal path.

**If the buyer provides a VPS**, install the persistent dashboard service at the start of deployment using the buyer's SSH access. The commands below target a clean Debian or Ubuntu host with Python 3, OpenSSH and systemd. Extract a separate, verified release on the VPS, including the hidden `.cargo` directory. Run the commands from that clean extraction. The buyer's activated working directory contains private files and must not be copied wholesale. If an installation already exists, check its version, active services and configuration before updating files.

```bash
sha256sum --check SHA256SUMS
getent group arbpro >/dev/null || sudo groupadd --system arbpro
id -u arbpro >/dev/null 2>&1 || sudo useradd --system --gid arbpro --no-create-home --shell /usr/sbin/nologin arbpro
sudo install -d -m 0755 /opt/solana-arb-pro
sudo cp -a ./. /opt/solana-arb-pro/
# Install the compatible binaries from the verified release after copying the package.
# bin/musl is for x86-64 Linux. For the glibc 2.39+ build, use BIN_DIR=bin.
BIN_DIR=bin/musl
sudo install -m 0755 "$BIN_DIR/solana-arb-rust" "$BIN_DIR/prepare_wallet" /opt/solana-arb-pro/bin/
sudo install -d -m 0750 -o arbpro -g arbpro /var/lib/solana-arb-pro
sudo install -m 0644 deployment/solana-arb-pro-dashboard.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now solana-arb-pro-dashboard.service
sudo systemctl is-active solana-arb-pro-dashboard.service
curl -fsS http://127.0.0.1:8785/health
```

The health response should include `app=solana-arb-pro-dashboard` and `profile=vps`. On the buyer's computer run `python3 scripts/start-dashboard.py --ssh user@host` (Windows: `py -3 scripts/start-dashboard.py --ssh user@host`). Substitute the real address or SSH alias. Use a separate terminal and keep the tunnel running. If the agent cannot open a browser, use `--no-browser` and give the buyer the exact verified local URL. The VPS dashboard listens on loopback and reads the buyer's journals, follows the next window, and shows CPU, RAM and disk usage on that VPS.

The first local check includes a 30-second observation. For additional observation on the selected host, `--probe 60` samples Mainnet RPC for one minute. To check a specific RPC, set `ARB_PROBE_RPC_URL` in the private environment. [Observation mode](src/probe.rs)

### Prepare the buyer's wallet, program and address lookup tables

Create the `arbpro` system user, program directory `/opt/solana-arb-pro`, private configuration directory `/etc/solana-arb-pro` and journal directory `/var/lib/solana-arb-pro`. Install the verified package in the program directory and the configuration and keys in the private directory. Planning reads the prepared configuration and finalized RPC data. Only `--execute` needs the owner's key, a writable `config.toml` and storage for receipts. Successful preparation writes address lookup table (ALT) addresses to the configuration. The running service needs only read access to that configuration.

Check whether the keys already exist and their public keys match what you expect. On subsequent visits reuse the existing pair. For a new installation:

```bash
umask 077
solana-keygen new --silent --no-bip39-passphrase --outfile /etc/solana-arb-pro/router-keypair.json
solana-keygen pubkey /etc/solana-arb-pro/live-keypair.json
solana-keygen pubkey /etc/solana-arb-pro/router-keypair.json
```

The first address must match `wallet.payer` and the wallet tied to the license. The second is the program ID of the buyer's trading router. The licensing program has a separate role. Never place its ID in `routing.cpi_router_program`. The buyer should store backups securely. Before paying for infrastructure or submitting transactions, agree on the purpose, network and budget with the buyer. Check which other processes already use this wallet.

1. Build with `bash scripts/build-router.sh` and save the reported SHA. Check genesis using `solana genesis-hash --url "$SOLANA_ARB_RPC_URL"`. Expect `5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d`. Obtain rent estimates with `solana rent`, include ProgramData and the buffer, and check the existing balance at finalized commitment. Request any required top-up to the first address and verify receipt.
2. `--live` requires the buyer's deployed trading router. If there is none, obtain separate approval for the SOL deployment cost before publishing the program. If the program ID already exists, verify the ELF and upgrade authority first. Use loader-v3, the payer as upgrade authority and the exact ELF byte length. Startup checks the hash of the entire ELF tail in ProgramData. Example for a new installation:

```bash
solana program deploy dist/arb_router.so --url "$SOLANA_ARB_RPC_URL" \
  --keypair /etc/solana-arb-pro/live-keypair.json \
  --upgrade-authority /etc/solana-arb-pro/live-keypair.json \
  --program-id /etc/solana-arb-pro/router-keypair.json \
  --max-len "$(wc -c < dist/arb_router.so)"
```

3. Copy the relevant preset parameters into a working copy of the activated `config.toml`, preserving `wallet.payer` and the buyer's license. Set the actual `routing.cpi_router_program` and `routing.cpi_router_elf_sha256`, both limits and `dry_run=false` when planning the live configuration. Set `SOLANA_ARB_RPC_URL`, `SOLANA_ARB_STREAM_ENDPOINT`, `SOLANA_ARB_STREAM_TOKEN` and `SOLANA_ARB_KEYPAIR_PATH` in the private environment. Verify with `solana program show`, `solana program dump` and `sha256sum`. Investigate address or hash mismatches before startup.
4. Plan with `/opt/solana-arb-pro/bin/prepare_wallet --config config.toml --alt-count N --wsol-lamports TARGET`, substituting the table count and target input in lamports. For a new wallet, start with one table. For an existing wallet, account for configured and previously prepared tables. If `alt_omitted` lists addresses, try planning with more tables (up to four). A ready plan has an empty `blocker`, populated tables and coverage for the required addresses. Report the preparation shortfall from `shortfall_lamports`, the balance left after preparation and a separate estimate of the first trade's fee and tip. Only after the buyer approves the amount, repeat with `--execute --keypair /etc/solana-arb-pro/live-keypair.json`. The utility wraps only the missing SOL. Resume using the same configuration and receipts after an interruption. Verify the ELF, table activation and the buyer's own program ID. [Solana deployment](https://solana.com/developers/docs/programs/deploying) · [Wallet preparation](src/network/wallet_prepare.rs)

### Verify activation before startup

Compare `solana-keygen pubkey` with `wallet.payer` and the licensed address. For a new license, check the finalized Mainnet program record and RPC availability at startup. For a legacy license, retain its local files and verify the payer binding. Keep the legacy token value private. For `LicenseInvalidOrMismatchedWallet`, check the network, wallet, data availability and client version. Moving to a different computer preserves the binding to the same wallet. Trading there still requires the protected signer file.

### Open a window and reconcile its outcome

Parallel RPC submission is disabled in the example and all three presets. The standard Jito profile uses `sendTransaction` with `bundleOnly=true`. If a compatible second channel is explicitly enabled, both paths may submit the same signature. [Configuration example](config.example.toml) · [Sender](src/network/sender.rs) · [Jito documentation](https://docs.jito.wtf/lowlatencytxnsend/#sendtransaction)

The files in `presets/` provide complete templates for three capital ranges. Their maximum input per trade is 0.05, 0.15 and 0.4 SOL, respectively. All set `max_session_revert_loss_lamports` to 150,000 lamports. In `--live` the tracker charges the network fees of all finalized transactions in the window, including successful ones, against this budget and accounts for fees already reserved. The buyer chooses their capital, risk and duration. Agree on the trial window and stop conditions before launch. Record the initial finalized SOL and WSOL balances. [Tracker](src/tx/tracker.rs)

Install `deployment/solana-arb-pro.service` and run `systemctl daemon-reload`. Check that the dashboard service is active and follows `/var/lib/solana-arb-pro/current/live.jsonl`. Set the same environment variables in `runtime.env` and place the configuration at the path specified by the unit. Once the buyer separately confirms the amounts for this window, open it with `systemctl start solana-arb-pro`. Monitor `systemctl status`, `journalctl -u solana-arb-pro` and `/var/lib/solana-arb-pro/current/live.jsonl`. The window duration comes from `target_window_seconds`. Use `systemctl stop solana-arb-pro` to prevent new submissions. Reconcile previously submitted transactions separately. Run one live instance per wallet.


To reconcile one window run `python3 scripts/window-report.py /var/lib/solana-arb-pro/current/live.jsonl --payer PUBLIC_KEY --output summary.json`. For each submission, match the signature to finalized metadata and report the established outcome. If evidence is insufficient, keep the outcome unknown. [Report calculation](scripts/window-report.py)

</details>
