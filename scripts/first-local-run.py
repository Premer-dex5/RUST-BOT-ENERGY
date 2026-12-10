#!/usr/bin/env python3
"""Verify the local release and activation, then sample public Solana Mainnet on Linux x86-64."""
import argparse
import json
import os
from pathlib import Path
import platform
import re
import shutil
import stat
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
ENGINE = ROOT / "bin/musl/solana-arb-rust"
OFFLINE_TESTS = ("test_provider_profile", "test_check_market", "test_pay_license", "test_wallet_readiness",
                 "test_local_signer")
NETWORK_ENV = {"https_proxy", "http_proxy", "all_proxy", "no_proxy", "ssl_cert_file", "ssl_cert_dir"}


def create_report():
    state = Path(os.environ.get("XDG_STATE_HOME") or Path.home() / ".local/state")
    if not state.is_absolute():
        raise ValueError("XDG_STATE_HOME must be absolute")
    state.mkdir(parents=True, exist_ok=True)
    for name in ("rust-bot-energy", "first-local-run"):
        state /= name
        state.mkdir(mode=0o700, exist_ok=True)
        info = state.lstat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or stat.S_IMODE(info.st_mode) != 0o700:
            raise ValueError("Report storage must be an owner-private Linux directory (0700)")
    return Path(tempfile.mkdtemp(prefix="run-", dir=state))


def save(path, data):
    path.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


def run(report, name, args, *, timeout=30, cwd=None, env=None):
    try:
        result = subprocess.run(args, cwd=cwd or report, env=env, stdin=subprocess.DEVNULL,
                                capture_output=True, timeout=timeout)
        status = "passed" if result.returncode == 0 else "failed"
        code, stdout, stderr = result.returncode, result.stdout, result.stderr
    except subprocess.TimeoutExpired as exc:
        status, code, stdout, stderr = "timeout", None, exc.stdout or b"", exc.stderr or b""
    except OSError as exc:
        status, code, stdout, stderr = "unavailable", None, b"", type(exc).__name__.encode()
    record = dict(status=status, exit_code=code, stdout=stdout.decode("utf-8", "replace"),
                  stderr=stderr.decode("utf-8", "replace"))
    save(report / (name + ".json"), record)
    return record


def activation(config):
    # Import package code only after checking its digest. verify accepts the token on stdin.
    sys.dont_write_bytecode = True
    sys.path.insert(0, str(ROOT / "scripts"))
    import pay_license as pay
    try:
        raw = pay.private_read(config)
    except FileNotFoundError:
        return "skipped_no_config", None
    except (OSError, pay.CheckoutError):
        return "unreadable_config", None
    try:
        payer, token = pay.config_values(raw)
        if not token:
            return "missing_license", None
        pay.verify(token, pay.check_payer(payer))
    except (ValueError, KeyError, TypeError, pay.CheckoutError):
        return "invalid_config_or_license", None
    except (OSError, subprocess.SubprocessError):
        return "verifier_unavailable", None
    return "verified", payer


def local_signer(path, licensed_payer, expected_payer, keygen):
    if path is None:
        return "not_checked"
    if licensed_payer is None:
        return "license_unverified"
    if expected_payer is not None and expected_payer != licensed_payer:
        return "payer_mismatch"
    if not path.is_absolute():
        return "invalid_file"
    if not keygen:
        return "cli_unavailable"
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except OSError:
        return "invalid_file"
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
            return "invalid_file"
        # Pin the checked file. Only the local CLI reads its content. Never capture diagnostics about it.
        result = subprocess.run([keygen, "pubkey", f"/proc/self/fd/{fd}"], pass_fds=(fd,),
                                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                stderr=subprocess.DEVNULL, timeout=10)
    except (OSError, subprocess.SubprocessError):
        return "cli_unavailable"
    finally:
        os.close(fd)
    if result.returncode or not re.fullmatch(rb"[1-9A-HJ-NP-Za-km-z]{32,44}", result.stdout.strip()):
        return "unreadable_keypair"
    return "file_pubkey_matches" if result.stdout.strip() == licensed_payer.encode("ascii") else "payer_mismatch"


def market_trial(report, size, env):
    result = run(report, f"market-{size}", [sys.executable, "-I", "-B", ROOT / "scripts/check-market.py",
                                           "--input-lamports", str(size)], env=env, timeout=90)
    try:
        data = json.loads(result["stdout"] or result["stderr"])
    except ValueError:
        data = {}
    if not isinstance(data, dict):
        data = {}
    status = data.get("status", "unavailable")
    if status == "complete" and (result["exit_code"] != 0 or data.get("pools_unavailable") or data.get("quotes_unavailable")):
        status = "partial"
    return {"input_lamports": size, "status": status, **{k: data.get(k) for k in (
        "slot", "quoted_by_legs", "candidates_passing", "submitted", "error")}}


def probe(report, env):
    journal = report / "observations.jsonl"
    result = run(report, "probe", [ENGINE, "--probe", "30"], timeout=45,
                 env={**env, "ARB_NO_DASHBOARD": "1", "ARB_EVENT_LOG": str(journal)})
    scopes = {"recent_public_pool_message": "control_simulation", "own_exact_input_direct_swaps": "candidate_simulation"}
    simulations = dict.fromkeys(scopes.values(), "unavailable")
    end = {}
    decisions = 0
    if journal.exists():
        for line in journal.read_text(encoding="utf-8").splitlines():
            try:
                row = json.loads(line)
            except ValueError:
                break  # An interrupted process can leave its last line incomplete.
            if row.get("kind") == "end":
                end = row
            elif row.get("kind") == "decision":
                decisions += 1
            scope = scopes.get(row.get("simulation_scope"))
            if scope and "simulation_error" in row:
                simulations[scope] = "passed" if row["simulation_error"] is None else "transaction_error"
    quotes = end.get("quotes")
    status = "unavailable"
    if decisions or quotes or any(v != "unavailable" for v in simulations.values()):
        status = "partial"
    if result["exit_code"] == 0 and quotes and all(v == "passed" for v in simulations.values()):
        status = "complete"
    rate_limited = re.search(r"\bHTTP[^\n\"}]{0,28}\b429\b|\b429 Too Many Requests\b",
                             result["stdout"] + result["stderr"], re.I) is not None
    return dict(status=status, journal=str(journal) if journal.exists() else None, end_seen=bool(end),
                quotes=quotes, decision_events=decisions, http_429=rate_limited, **simulations)


def display(value):
    return "unavailable" if value is None else value


def trading_next_step(activation_status, signer, wallet):
    if activation_status != "verified":
        return None
    if signer == "payer_mismatch" or wallet.get("activation") == "payer_mismatch":
        return "Сверьте выбранный адрес с wallet.payer и локальным подписантом оплаченного кошелька."
    if signer == "not_checked":
        return "Сверьте адрес локального подписанта с wallet.payer. Если путь ещё неизвестен, спросите только путь к файлу на устройстве покупателя."
    if signer == "cli_unavailable":
        return "Проверьте доступность solana-keygen в Linux покупателя и повторите локальную сверку адреса."
    if signer != "file_pubkey_matches":
        return "Проверьте путь, формат и права указанного локального файла подписи и повторите сверку его публичного адреса."
    if wallet.get("status") != "observed":
        return "Повторите чтение финализированных SOL и WSOL через scripts/wallet-readiness.py с активированной конфигурацией."
    return "Покажите остатки, резерв и выбранный вход. Если покупатель переходит к торговле, проверьте его подключения и роутер и составьте смету через prepare_wallet без --execute."


def units(lamports):
    if lamports is None:
        return "нет оценки"
    whole, fraction = divmod(lamports, 1_000_000_000)
    return f"{whole}.{fraction:09d}".rstrip("0").rstrip(".")


def wallet_readiness(report, config, expected_payer, target, env, signer_status):
    command = [sys.executable, "-I", "-B", ROOT / "scripts/wallet-readiness.py", "--config", config]
    if expected_payer:
        command.extend(["--expect-payer", expected_payer])
    if target is not None:
        command.extend(["--target-wsol-lamports", str(target)])
    result = run(report, "wallet-readiness", command, env=env, timeout=90)
    try:
        data = json.loads(result["stdout"])
    except ValueError:
        data = None
    if not isinstance(data, dict):
        data = {"status": "unavailable", "error": result["status"]}
    if result["exit_code"] == 0 and data.get("status") == "observed":
        print(f"Кошелёк {data['payer']}, финализированный слот {data['slot']}. "
              f"Баланс: {units(data['native_sol_lamports'])} SOL и {units(data['wsol_lamports'])} WSOL.")
        print(f"Для торгового профиля: резерв {units(data['native_reserve_lamports'])} SOL, "
              f"цель {units(data['target_wsol_lamports'])} WSOL, из неё осталось обернуть {units(data['wrap_lamports'])} SOL.")
        if data.get("wsol_unsynced_lamports"):
            print(f"Уже внесено на WSOL-счёт и ожидает SyncNative: {units(data['wsol_unsynced_lamports'])} SOL.")
        minimum = data["native_topup_lower_bound_lamports"]
        if minimum > 0 and signer_status == "file_pubkey_matches":
            print(f"Для подготовки к торговле пополните свой адрес {data['payer']} в Solana Mainnet "
                  f"как минимум на {units(minimum)} SOL. Отдельно покупать WSOL для этой суммы не требуется.")
        elif minimum > 0:
            print(f"Предварительный дефицит: {units(minimum)} SOL. Перед пополнением проверьте локальный подписант.")
        else:
            print("На резерв и выбранный вход средств хватает. Пополнение по этим статьям: 0 SOL.")
        print("Остальные счета, таблицы адресов, комиссии, чаевые и возможный деплой уточняются по плану.", flush=True)
    else:
        print(f"Состояние кошелька: {data.get('error') or data.get('status')}. Сумма пополнения не подтверждена.")
    return data


def dashboard_link(report, journal):
    if not journal:
        return {"status": "no_journal", "url": None}
    result = run(report, "dashboard", [sys.executable, "-I", "-B", ROOT / "scripts/start-dashboard.py",
                                       "--journal", journal, "--no-browser"])
    url = result["stdout"].strip()
    if result["exit_code"] == 0 and re.fullmatch(r"http://127\.0\.0\.1:[0-9]+/", url):
        print(f"Открыть дашборд этого прогона: {url}", flush=True)
        return {"status": "ready", "url": url}
    print(f"Дашборд недоступен. Сохранён журнал: {journal}", flush=True)
    return {"status": "unavailable", "url": None}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", type=Path, default=Path("config.toml"), help="read-only activated TOML (0600)")
    parser.add_argument("--expect-payer", help="public address of the buyer's chosen local wallet, if known")
    parser.add_argument("--signer-file", type=Path, help="optional absolute path to the buyer's private local keypair (Linux)")
    parser.add_argument("--target-wsol-lamports", type=int, help="first intended trade size for wallet planning")
    args = parser.parse_args()
    if sys.version_info < (3, 11) or platform.system() != "Linux" or platform.machine() != "x86_64":
        parser.exit(2, "Use Linux x86-64 or WSL x86-64 with Python 3.11+.\n")
    os.umask(0o077)
    report = create_report()
    print(f"Report directory: {report}", flush=True)
    network = {k: v for k, v in os.environ.items() if k.lower() in NETWORK_ENV}
    # Use standard Agave/Cargo and system installations. Never discover wallets from PATH or env.
    cli_dirs = [Path.home()/".local/share/solana/install/active_release/bin", Path.home()/".cargo/bin",
                Path("/usr/local/bin"), Path("/usr/bin")]
    keygen = shutil.which("solana-keygen", path=os.pathsep.join(map(str, cli_dirs))) if args.signer_file else None
    # The verifier inherits this process environment. Keep RPC credentials, wallet and sender settings out.
    os.environ.clear()
    os.environ.update(PATH=os.defpath, LANG="C.UTF-8", HOME=str(report))
    network = {**os.environ, **network}
    checks = {}
    summary = dict(status="partial", activation="not_checked", checks=checks, market_trials=[], probe=None)
    integrity = run(report, "integrity", ["sha256sum", "--check", "--strict", "--quiet", "SHA256SUMS"],
                    cwd=ROOT, timeout=120)
    checks["integrity"] = integrity["status"]
    if checks["integrity"] != "passed":
        save(report / "summary.json", summary)
        print("Integrity check failed. See integrity.json.")
        return 2
    summary["activation"], payer = activation(args.config)
    print(f"Integrity: passed. Activation: {summary['activation']}", flush=True)
    print("Для локальных проб нужно 0 SOL и 0 WSOL.", flush=True)
    signer = local_signer(args.signer_file, payer, args.expect_payer, keygen)
    summary["local_signer"] = signer
    if signer == "file_pubkey_matches":
        print("Публичный адрес локального ключа совпал с лицензией. После согласованного старта live "
              "бот сам подписывает допущенные сделки.", flush=True)
    elif signer == "not_checked":
        print("Локальный подписант не проверялся. Для проверки передайте --signer-file с путём в Linux.", flush=True)
    else:
        print(f"Проверка локального подписанта: {signer}. Локальные пробы продолжатся.", flush=True)
    if summary["activation"] == "verified":
        summary["wallet"] = wallet_readiness(report, args.config.absolute(), args.expect_payer,
                                            args.target_wsol_lamports, network, signer)
    else:
        summary["wallet"] = {"status": "skipped_activation_unverified"}
    next_step = trading_next_step(summary["activation"], signer, summary["wallet"])
    if next_step:
        summary["next_step"] = next_step
        print(f"Следующий шаг: {next_step}\nПамятка агенту: LOCAL-QUICKSTART.md#after-activation", flush=True)
    offline = [("version", [ENGINE, "--version"]), ("quote-self-check", [ROOT / "bin/musl/quote-self-check"])]
    offline.extend((name, [sys.executable, "-I", "-B", ROOT / f"tests/{name}.py"]) for name in OFFLINE_TESTS)
    for name, command in offline:
        result = run(report, name, command, env={**os.environ, "ARB_TEST_BINARY": str(ENGINE)})
        checks[name] = result["status"]
        counts = re.search(r"^Ran (\d+) tests? in ", result["stderr"], re.M)
        detail = f" ({counts[1]} tests)" if counts else ""
        if name == "version" and result["status"] == "passed":
            detail = f" ({result['stdout'].strip()})"
        print(f"{name}: {checks[name]}{detail}", flush=True)
    for size in (10_000_000, 20_000_000):
        row = market_trial(report, size, network)
        summary["market_trials"].append(row)
        legs = row["quoted_by_legs"] or {}
        print(f"Market {size} lamports: {row['status']}, slot={display(row['slot'])}, "
              f"2-leg={display(legs.get('2'))}, 3-leg={display(legs.get('3'))}, "
              f"selected={display(row['candidates_passing'])}, submitted={display(row['submitted'])}", flush=True)
    sample = summary["probe"] = probe(report, network)
    rate_limit = ", HTTP 429 observed" if sample["http_429"] else ""
    print(f"Native probe: {sample['status']}, end={sample['end_seen']}, quotes={display(sample['quotes'])}, "
          f"control={sample['control_simulation']}, candidate={sample['candidate_simulation']}{rate_limit}", flush=True)
    print(f"Dashboard journal: {display(sample['journal'])}")
    summary["dashboard"] = dashboard_link(report, sample["journal"])
    complete = (summary["activation"] == "verified" and all(v == "passed" for v in checks.values()) and
                signer in ("not_checked", "file_pubkey_matches") and
                summary["wallet"].get("status") == "observed" and summary["dashboard"]["status"] == "ready" and
                all(t["status"] == "complete" for t in summary["market_trials"]) and sample["status"] == "complete")
    summary["status"] = "complete" if complete else "partial"
    save(report / "summary.json", summary)
    print(f"Overall: {summary['status']}")
    return 0 if complete else 2


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError) as err:
        sys.exit(f"Could not prepare or save the local report ({type(err).__name__}). Check state directory permissions.")
