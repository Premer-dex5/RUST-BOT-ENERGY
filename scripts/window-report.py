"""Reconcile one stopped live journal against finalized RPC, with no signing or send methods."""
import argparse
import collections
import json
import os
import pathlib
import time
import urllib.request

WSOL = "So11111111111111111111111111111111111111112"

def call(url, method, params):
    payload = json.dumps(dict(jsonrpc="2.0", id=1, method=method, params=params)).encode()
    for attempt in range(3):
        try:
            request = urllib.request.Request(url, data=payload, headers={"Content-Type": "application/json"})
            with urllib.request.urlopen(request, timeout=15) as response:
                result = json.load(response)
            if "error" in result:
                raise ValueError(f"{method} returned RPC code {result['error'].get('code')}")
            return result["result"]
        except (OSError, KeyError, ValueError):
            if attempt == 2:
                raise RuntimeError(f"{method} unavailable")
            time.sleep(attempt+1)

def token_total(meta, side, payer):
    rows = meta.get(side+"TokenBalances")
    if rows is None or any(row.get("mint")==WSOL and not row.get("owner") for row in rows):
        return None
    return sum(int(row["uiTokenAmount"]["amount"]) for row in rows if row.get("mint")==WSOL and row.get("owner")==payer)

def report(journal, payer, rpc):
    posted,acks,expired={},set(),set()
    for line in journal.open(encoding="utf-8"):
        if not line.strip(): continue
        row=json.loads(line)
        s,stage=row.get("signature"),row.get("stage")
        if not s: continue
        if stage in ("POST","POST_RPC"): posted.setdefault(s, row)
        if stage=="ACK": acks.add(s)
        if (row.get("observation") or {}).get("outcome")=="verified_expired": expired.add(s)
    rows=[]; blocks={}
    for s,offer in posted.items():
        rec={"signature":s,"ack":s in acks,"execution_index":None,"posted_slot":offer.get("slot"),
             "outcome":"unknown","wallet_net_lamports":None,"fee_lamports":None,"tip_lamports":None}
        rows.append(rec)
        try:
            tx=call(rpc,"getTransaction",[s,{"commitment":"finalized","encoding":"jsonParsed","maxSupportedTransactionVersion":0}])
            if tx is None:
                if s in expired: rec.update(outcome="expired", wallet_net_lamports=0,fee_lamports=0,tip_lamports=0)
                continue
            if s!=tx["transaction"]["signatures"][0]: continue
            msg=tx["transaction"]["message"]; meta=tx.get("meta")
            if not meta or msg["accountKeys"][0]["pubkey"]!=payer: continue
            success=meta["err"] is None
            before,after=(token_total(meta,side,payer) for side in ("pre","post"))
            delta=meta["postBalances"][0]-meta["preBalances"][0]
            rec.update(outcome="executed" if success else "reverted",slot=tx["slot"],error=meta["err"],
                       fee_lamports=meta["fee"],wallet_net_lamports=(delta+after-before if None not in (before,after) else None))
            tip=0
            if success and offer.get("tip_lamports",0):
                # The sender places its tip last. Require exact payer, destination and amount.
                ix=msg["instructions"][-1]
                parsed=ix.get("parsed",{}); info=parsed.get("info",{})
                if (ix.get("program")=="system" and parsed.get("type")=="transfer" and info.get("source")==payer
                    and info.get("lamports")==offer["tip_lamports"] and
                    (not offer.get("tip_account") or info.get("destination")==offer["tip_account"])):
                    tip=info["lamports"]
                else: tip=None
            rec["tip_lamports"]=tip
            slot=tx["slot"]
            if slot not in blocks:
                block=call(rpc,"getBlock",[slot,{"commitment":"finalized","transactionDetails":"signatures","rewards":False,"maxSupportedTransactionVersion":0}])
                blocks[slot]=block.get("signatures",[]) if block else []
            if s in blocks[slot]:rec["execution_index"]=blocks[slot].index(s)
        except (ValueError, KeyError, IndexError, RuntimeError) as err:
            rec["coverage_error"]=str(err)
    known=[r['wallet_net_lamports'] for r in rows if r['wallet_net_lamports'] is not None]
    counts=collections.Counter(r['outcome'] for r in rows)
    return {"posted":len(rows),"acks":len(acks&posted.keys()),"final_outcomes":dict(counts),"known_wallet_net_lamports":sum(known),
            "all_posted_wallet_deltas_known":len(known)==len(rows),"attempts":rows,
            "scope":"sum of distinct bot transaction deltas in native SOL plus payer-owned WSOL; external transfers excluded"}

if __name__=="__main__":
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("journal",type=pathlib.Path);p.add_argument("--payer",required=True);p.add_argument("--output",type=pathlib.Path,default=pathlib.Path("summary.json"))
    a=p.parse_args()
    result=report(a.journal,a.payer,os.getenv("ARB_REPORT_RPC_URL","https://api.mainnet-beta.solana.com"))
    a.output.write_text(json.dumps(result,indent=2)+"\n",encoding="utf-8")
    print(f"{result['posted']} unique posts; {result['final_outcomes']}; {a.output}")
