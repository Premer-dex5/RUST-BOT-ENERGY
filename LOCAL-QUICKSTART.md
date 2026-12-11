# First session on the buyer's computer

The agent checks the license binding and balances, runs two quote checks and a short observation, then opens that session's dashboard on the buyer's screen. Use x86-64 Linux or x86-64 Ubuntu in WSL2 on Windows. The computer and public RPC are sufficient for these checks.

<a id="wallet"></a>
## 1. Prepare a dedicated bot wallet before purchase

If you do not already know the address, ask for the public address the buyer can use both to approve payment and to sign future operations. Explain that the license, trading capital and trade signatures will use this address. If the buyer provided a path to an existing local key file, compare its public address using `solana-keygen pubkey "/path/to/keypair.json"`. Never request the file contents or seed phrase. Live trading in this client requires a local Solana keypair file. [Signer check](src/network/engine.rs) · [Activation](SKILL.md#activation)

Use a dedicated address with an available local signer. Before payment, check that the buyer can select that address in a Wallet Standard extension on their computer. This release cannot trade automatically with a wallet that only supports interactive signing. An existing license stays bound to its registered address.

If a new local key is needed, the owner can create it in their Linux or WSL terminal with the Solana CLI installed.

```bash
umask 077
mkdir -p "$HOME/.local/share/rust-bot-energy/wallet"
bot_key="$HOME/.local/share/rust-bot-energy/wallet/payer.json"
if [ ! -e "$bot_key" ]; then
    solana-keygen new --silent --no-bip39-passphrase --outfile "$bot_key"
fi
solana-keygen pubkey "$bot_key"
```

The owner should make a secure backup and compare the public address shown by their extension with `solana-keygen pubkey`. Creating a file does not automatically add the address to the extension. Never upload the key file to the checkout or share it in chat. [Solana CLI](https://solana.com/developers/docs/intro/installation/solana-cli-basics)

[Purchase or restore the license](README.md#license-payment) on this computer. Only a new purchase requires approval in the extension. It costs 299 USDC plus [SOL for activation](BUYER-COSTS.md#activation-cost). An ordinary USDC transfer does not create a license record.

**Already purchased?** Run the same command with the original address. The client will check the Solana Mainnet record and restore access. For a legacy `arb1.` license, keep the original `config.toml` or `license.token`. Verify the local signer separately. Creating another address does not transfer the license.

**How sessions work.** Observation runs without signing. For live trading, the buyer chooses the strategy and budget and authorizes the window. At startup, the standard profile reads the local key file specified by `SOLANA_ARB_KEYPAIR_PATH` and verifies its address against `wallet.payer`. The engine then signs qualifying transactions automatically, without individual approvals in the wallet app. [Key check](src/network/engine.rs) · [Transaction signing](src/tx/hot_path.rs)

## 2. Verify the license and balances, then run the checks

Work on the buyer's computer. License record verification and observation need a public Solana Mainnet RPC. The prebuilt binaries require x86-64 Linux or x86-64 WSL2 and Python 3.11+. Building from source also requires access to toolchains and package sources. These steps do not need SSH. A deployment to a buyer-provided server is a separate task.

Go to the root of the client repository containing `Cargo.toml` and `SHA256SUMS`. On Windows, use an installed distribution listed by `wsl -l -v`. Extract the package in the Linux home directory to preserve file permissions.

Use the activated `config.toml` path from the previous `pay_license.py --config` invocation. The public address is stored in `wallet.payer`. If you have independently obtained the local wallet's public address, pass `--expect-payer ADDRESS` to verify it. Keep the configuration accessible only to its owner. If license verification is unavailable, still run the free checks on the supplied binary and report the activation status.

```bash
# For config.toml in the package root
python3 -B scripts/first-local-run.py

# If checkout used a different path, run this command instead
# python3 -B scripts/first-local-run.py --config "/path/from/checkout/config.toml"
```

If the buyer has selected the local key file for their bot wallet, pass its absolute path with `--signer-file` in this same invocation. For the wallet created above:

```bash
python3 -B scripts/first-local-run.py --config "/path/from/checkout/config.toml" \
    --signer-file "$HOME/.local/share/rust-bot-energy/wallet/payer.json"
```

In the summary, `activation=verified` means the engine verified a license for the given address. Separately, `local_signer=file_pubkey_matches` means the Solana CLI derived the same public address from the supplied file. The command does not sign a transaction. If no path was given, report `local_signer=not_checked` and continue observation. For live trading the buyer configures this same file as the signer once.

The command verifies package SHA-256 checksums and the saved license. It reports finalized balances for the payer and its primary WSOL token account, then runs the offline tests, two quote checks and `--probe 30`. It writes `summary.json` and `observations.jsonl` to a separate report directory. These steps use the supplied binaries. [Command](scripts/first-local-run.py) · [Wallet checks](scripts/wallet-readiness.py) · [Observation mode](src/probe.rs)

**Explain the funding requirements.** Local checks require **0 SOL and 0 WSOL**. To trade, the wallet needs SOL for its reserve, account preparation, network fees and tips. WSOL supplies the route input. The example configuration reserves **0.05 SOL**, sets the minimum input to **0.01 WSOL** and caps each trade at **0.05 WSOL**. For a customized grid, use its smallest permitted input. To estimate for a different size, run `python3 -B scripts/wallet-readiness.py --config "/path/to/config.toml" --target-wsol-lamports AMOUNT`. [Configuration](config.example.toml) · [Funds reservation](src/tx/tracker.rs)

Tell the buyer their address, current SOL and WSOL balances, WSOL target and the additional SOL needed. They can fund their own Solana Mainnet address with native SOL alone. Later preparation wraps any missing WSOL while accounting for the existing WSOL balance. The total may be unknown before the preparation plan. Label a positive lower bound as a preliminary minimum top-up. A zero lower bound means the known portion is covered. If RPC is unavailable or the address differs, continue the local checks without asking for funds. After funding, check balances again with the same command. [How WSOL works](https://solana.com/docs/tokens/basics/sync-native)

For a precise preparation estimate, use `prepare_wallet` on a separate working configuration without `--execute`. Add the first trade's estimated fee and tip to the preparation costs. Include a separate router deployment estimate if needed. `required_native_lamports` already includes the reserve and missing WSOL. [Trading estimates and commands](SKILL.md#deployment) · [What the plan includes](src/network/wallet_prepare.rs)

The two quote checks use modeled inputs of 0.01 and 0.02 SOL and read separate snapshots. Report the slot, the number of fully calculated two- and three-swap cycles, and the rule applied. Fully calculated routes can yield zero eligible candidates. If RPC is unavailable or accounts are missing, record the reason and continue the offline checks.

The native probe records its observations for three predefined pools. The journal separately identifies the control simulation of a public message and the simulation of the probe's own route. Use each simulation's scope and RPC response to interpret the result. Observation makes no trade submissions. The probe's pool set is fixed. The buyer's live `config.toml` rules are evaluated later against their own market.

<a id="simulation"></a>
### Interpret partial simulation results

Even if the command exits with code 2, find the directory printed after `Report directory`, open `summary.json` and read the file named in `probe.journal`. Find the `status` and `end` events for this session. Report the quote count and give separate results for each scope.

| Scope | How to interpret the result |
|---|---|
| `recent_public_pool_message` | The probe replays a previously executed public v0 message against a later bank with signature verification disabled. `InstructionError: [i, {Custom: n}]` means the replay failed at instruction number `i+1`. Decoding the error requires the program that raised it, including any nested program, and its error table. For example, Raydium CLMM code 6011 refers to a price limit. If the journal lacks the original signature and program logs, label a match to a historical transaction as a hypothesis. |
| `own_exact_input_direct_swaps` | If `candidate_simulation_attempted=false`, read the reason from `status`. For `transaction wire size X exceeds Y bytes`, report the size, limit and excess. If the journal mentions an `extended lookup set`, also report the result of the second build with additional lookup tables. A size rejection happens before `simulateTransaction`. With `candidate_simulation_attempted=true`, a present `simulation_error` field set to `null` confirms success in the simulator. If no result is available, report the journal's RPC error or timeout. |

If you need a new observation on fresh state, run it separately and save a new journal. To display the recorded result, reuse the existing journal. If the wire size is still too large, record the limitation of the v0 build. Wallet funding and trading limits do not change the packet size. [Probe](src/probe.rs) · [RPC response](https://solana.com/docs/rpc/http/simulatetransaction) · [Transaction size](https://solana.com/docs/core/transactions) · [Raydium CLMM errors](https://github.com/raydium-io/raydium-idl/blob/master/raydium_clmm/raydium_clmm.json)

<a id="dashboard"></a>
## 3. Open the dashboard on the buyer's screen

As the final step, open the dashboard yourself, even after a partial simulation, without an extra launch prompt or message. `first-local-run.py` prepares it with `--no-browser`. A printed URL shows that the service responded at startup. Obtain the current URL and session ID from the same report directory. In Linux or WSL run these commands from the release root.

```bash
report='/path/printed/after/Report directory'
journal=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["probe"]["journal"])' "$report/summary.json") || exit 1
test -s "$journal" || exit 1
session=$(python3 -c 'import json,sys; print(next(r["session"] for r in map(json.loads,open(sys.argv[1])) if r.get("kind")=="start"))' "$journal") || exit 1
url=$(python3 scripts/start-dashboard.py --no-browser --journal "$journal") || exit 1
printf '%s\n' "$url" "$session"
```

The launcher reuses a responsive instance for this journal or selects an available port. A port recorded during an earlier session may be stale. Before opening the page, verify the response from the computer that runs the browser.

**Windows with WSL.** Run the following in PowerShell on the Windows desktop. Substitute the values from the previous step in the first two lines. If the agent controls a visible browser tab, open the same URL there in place of `Start-Process` and verify that the event feed appears.

```powershell
$panelUrl = 'URL_FROM_COMMAND'
$probeSession = 'SESSION_FROM_JOURNAL'
if ($panelUrl -notmatch '^http://127\.0\.0\.1:[0-9]{1,5}/$') { throw 'Expected a local dashboard URL' }
function Test-ProbePanel {
    $healthReply = curl.exe --noproxy '*' --fail --silent --show-error --max-time 4 "${panelUrl}health"
    if ($LASTEXITCODE -ne 0) { throw 'Dashboard /health did not respond from Windows' }
    $health = $healthReply | ConvertFrom-Json
    if ($health.app -ne 'solana-arb-pro-dashboard' -or $health.profile -ne 'local') { throw 'Unexpected service' }
    $eventsReply = curl.exe --noproxy '*' --fail --silent --show-error --max-time 4 "${panelUrl}api/events"
    if ($LASTEXITCODE -ne 0) { throw 'Event feed unavailable from Windows' }
    $events = $eventsReply | ConvertFrom-Json
    if (@($events.windows | Where-Object { $_.session -eq $probeSession }).Count -ne 1) { throw 'Wrong session' }
}
Test-ProbePanel
Start-Process -FilePath $panelUrl
Start-Sleep -Seconds 2
Test-ProbePanel
```

**Linux desktop.** Run the commands below from the same terminal. If a tab already contains this session, bring it to the foreground. If you can access the tab, verify that it displays the event feed.

```bash
panel_ok() {
  python3 - "$url" "$session" <<'PY'
import json, re, sys, urllib.request
url, session = sys.argv[1:]
if not re.fullmatch(r"http://127\.0\.0\.1:[0-9]{1,5}/", url):
    sys.exit("Unexpected panel URL")
local = urllib.request.build_opener(urllib.request.ProxyHandler({}))
def read(path):
    with local.open(url + path, timeout=4) as response:
        return json.load(response)
health = read("health")
if health.get("app") != "solana-arb-pro-dashboard" or health.get("profile") != "local":
    sys.exit("Unexpected service")
if not any(w.get("session") == session for w in read("api/events")["windows"]):
    sys.exit("Wrong session")
PY
}
panel_ok || exit 1
xdg-open "$url" >/dev/null 2>&1 &
sleep 2
panel_ok
```

**If the port is listening but HTTP does not respond**, run the launcher again for the same `$journal`. To choose another port range, specify a free local port with `--port`, check both endpoints on the new address, then open it. If the service responds inside WSL but not from Windows, and Windows Python is available, run `scripts/start-dashboard.py --no-browser --journal` from Windows using `wslpath -w` for the script and journal paths. Use the verified URL of that instance. Viewing the journal requires no wallet, trading or new market session. If the dashboard stalls again, identify the failing check. If you have no desktop access, give the verified URL and say that you could not open a tab. [Dashboard launcher](scripts/start-dashboard.py) · [HTTP server](dashboard/serve.py)

## Build the client and explore the strategy locally

Use the same computer. Check `python3 --version` (3.11+ required), `cc --version`, free disk space and Cargo availability. If Rust is already installed in the home directory, load its environment. This project pins Rust 1.94.1. The Linux linker needs a C development environment for GNU. Cargo downloads dependencies on the first fetch. A complete local cache lets you build immediately. [Rust version](rust-toolchain.toml) · [Install Rust](https://rust-lang.org/tools/install/) · [Directory toolchain selection](https://rust-lang.github.io/rustup/overrides.html)

```bash
test ! -f "$HOME/.cargo/env" || . "$HOME/.cargo/env"
rustc -Vv
# If rustup is installed but the pinned version is missing:
# rustup toolchain install 1.94.1 --profile minimal
cargo fetch --locked --target x86_64-unknown-linux-gnu  # skip if the cache is complete
cargo build --release --locked --offline --bins
"${CARGO_TARGET_DIR:-target}/release/solana-arb-rust" --version
cargo test --release --locked --offline --test synthetic_quote
cargo run --release --locked --offline --example custom_grid_strategy
```

This builds the open client with the supplied binary core library. The Cargo wrapper checks the target platform, compiler version and library SHA-256. In the last command, the optimizer applies the fixed input grid and size cap to a synthetic bank. Show which input it selected and identify the condition in the example that limited it. This lets the buyer explore their strategy locally before preparing a live wallet. [Core loading](scripts/load-core.py) · [Grid example](examples/custom_grid_strategy.rs) · [Candidate admission and ordering](src/strategy.rs) · [Settings map](README.md#strategy-settings)

If disk space, the compiler or dependency access prevents a build, name the specific obstacle and explain which checks passed on the prebuilt binary. Involve the buyer when system privileges, spending or live submission require their decision. The agent can handle routine checks, select an existing WSL installation and open the local dashboard independently.

<a id="after-activation"></a>
## What to explain after activation

Pick a route from the saved observation. Show which pool exchanges each token and how the last leg returns WSOL. A two-pool example is WSOL → A → WSOL through distinct pools. A three-pool example is WSOL → A → B → WSOL. If the observation lacks a complete route, label the example as a diagram. [Engine mechanics](ENGINE.md)

The engine recalculates the output for the chosen input against the pools' current state. The strategy compares the estimated amount remaining after costs with the threshold and enforces the configured limits. A price difference by itself is insufficient. The engine assembles an eligible cycle into one atomic transaction. During an authorized live window the local wallet signs it. The sender's acknowledgment and the execution outcome are reported separately. A finalized signature with successful on-chain execution confirms the trade. [Buyer settings](STRATEGY.md) · [Reconcile submissions](scripts/window-report.py)

In the report for a verified activation, read `next_step`. For an older observation without that field, determine the next step from the saved result.

| Current evidence | Next action for the agent |
|---|---|
| Local signer not yet checked | If the buyer already supplied a local signer path, compare its public address to `wallet.payer`. Otherwise ask only for the local path. If the addresses differ, establish which local signer belongs to the activated address. |
| Signer matches but balances were unavailable | Check the configuration and repeat the read with [wallet-readiness.py](scripts/wallet-readiness.py). Obtain a finalized snapshot before giving a top-up amount. |
| Signer and balances verified | Show available SOL, WSOL, the chosen input and the reserve. If the buyer wants to trade, check their Mainnet RPC, Yellowstone gRPC, submission channel and router. Estimate costs with `prepare_wallet` in planning mode. Agree on the input, budget and duration before spending funds. |

A brief explanation of one route and one evidence-based next step is sufficient. The buyer chooses when to start trading. Finish onboarding by opening the dashboard on their journal.

## When the buyer chooses to trade

The first session ends with the buyer's dashboard showing the results. Estimate the full trading costs and configure the buyer's market when asked.

Match the infrastructure to the buyer's goal.

| Goal | Requirements |
|---|---|
| Continue exploring strategy settings and calculations | Use the same computer. Local tests and a synthetic bank run offline. Public RPC supplies fresh snapshots within its quota. |
| Observe for longer or address repeated rate limits | Measure availability and latency on the current RPC first. A dedicated HTTPS RPC helps when a limit is confirmed. A VPS supports continuous operation. Compare Frankfurt and nearby regions by measured latency to the chosen data and submission endpoints. |
| Test a strategy in full trading mode | This requires a compatible live Yellowstone gRPC stream, Mainnet RPC, a submission channel, the buyer's CPI router, a protected local signer and funds for setup and transactions. Present the estimate and obtain separate consent before spending or live trading. This CLI version offers no full trading dry-run without those services. |

[Compatible connections](STRATEGY.md#providers) · [Infrastructure and costs](BUYER-COSTS.md) · [Authorized live deployment](SKILL.md#deployment)
