//! Public finalized-bank sampling. No private key and no send transport.
use arb_core::tx::{
    builder::payer_dependencies,
    probe_simulation::{PROBE_INPUT_LAMPORTS, unsigned_probe},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use solana_address_lookup_table_interface::state::AddressLookupTable;
use solana_arb_rust::{
    dex,
    network::{
        indexer::{self, IndexSnapshot},
        maintenance::LOOKUP_TABLE_PROGRAM,
        rpc::Rpc,
    },
    state::{Bank, Pubkey, StateStore},
};
use solana_message::{AddressLookupTableAccount, VersionedMessage};
use solana_signature::Signature;
use solana_transaction::versioned::VersionedTransaction;
use std::{
    env, fs,
    io::Write,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::time::timeout;
type Error = Box<dyn std::error::Error + Send + Sync>;
const ENDPOINT: &str = "https://api.mainnet-beta.solana.com";
const POOLS: [&str; 3] = [
    "2AXXcN6oN9bBT5owwmTH53C7QHUXvhLeu718Kqt8rvY2",
    "7DFVkReyQT52W1ocZ6Xuva1QSqa6KeGuk9boGALi9C4H",
    "Czfq3xZZDmsdGdUyrNLtRhGc47cXcZtLG4crryfu44zE",
];
fn millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}
struct Journal {
    file: fs::File,
    session: String,
}
impl Journal {
    fn open() -> Result<Self, Error> {
        let p = crate::dashboard::journal_path();
        if let Some(dir) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
            fs::create_dir_all(dir)?;
        }
        Ok(Self {
            file: fs::OpenOptions::new().create(true).append(true).open(p)?,
            session: format!("probe-{}-{}", millis(), std::process::id()),
        })
    }
    fn event(&mut self, kind: &str, mut data: Value) -> Result<(), Error> {
        data["mode"] = json!("probe");
        data["session"] = json!(self.session);
        data["window"] = json!("Mainnet RPC");
        data["unix_ms"] = json!(millis() as u64);
        data["kind"] = json!(kind);
        let mut bytes = serde_json::to_vec(&data)?;
        bytes.push(b'\n');
        self.file.write_all(&bytes)?;
        self.file.flush()?;
        println!("{}", data);
        Ok(())
    }
}
async fn sample(
    rpc: &Rpc,
    index: &IndexSnapshot,
    seeds: &[Pubkey],
    j: &mut Journal,
) -> Result<usize, Error> {
    let routes = index.graph.routes_for_update(&seeds[0]);
    if routes.is_empty() {
        return Err("no closed route on these live pool states".into());
    }
    let mut count = 0;
    for route in routes.iter().take(2) {
        let now = Instant::now();
        let bank = indexer::route_bank(rpc, index, route, None).await?;
        let amount_in = 10_000_000u64;
        let mut out = amount_in;
        let mut legs = Vec::new();
        for leg in route.legs() {
            let quote = dex::quote_exact_in(&bank, leg.dex, leg.pool, leg.mint_in, out)?;
            legs.push(json!({"dex":leg.dex,"amount_in":out,"amount_out":quote.amount_out}));
            out = quote.amount_out;
        }
        j.event("decision",json!({"slot":bank.slot(),"route_kind":if legs.len()==2{"two_pool"}else{"three_pool"},
            "amount_in":amount_in,"amount_out":out,"gross_lamports":i128::from(out)-i128::from(amount_in),"legs":legs,
            "latency_ms":now.elapsed().as_secs_f64()*1000.0,"status":"Котировка по финализированным счетам. Комиссия сообщения и чаевые не назначены."}))?;
        count += 1;
    }
    Ok(count)
}
// Simulation control: a public recent message involving a sampled pool. Zero the
// signature before the only permitted call, simulateTransaction. Never rebroadcast.
async fn read_rpc(
    client: &reqwest::Client,
    endpoint: &str,
    method: &'static str,
    params: Value,
) -> Result<Value, Error> {
    let reply: Value = client
        .post(endpoint)
        .json(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
        .send()
        .await
        .map_err(|error| {
            let stage = if error.is_timeout() {
                "request timed out"
            } else if error.is_connect() {
                "connection failed (check DNS, TLS and proxy settings)"
            } else {
                "request failed before an HTTP response"
            };
            format!("{method}: {stage}")
        })?
        .error_for_status()
        .map_err(|e| format!("{method}: RPC HTTP status {:?}", e.status()))?
        .json()
        .await
        .map_err(|_| format!("{method}: invalid RPC JSON"))?;
    if let Some(e) = reply.get("error") {
        return Err(format!("{} RPC code {}", method, e["code"]).into());
    }
    reply
        .get("result")
        .cloned()
        .ok_or_else(|| "missing RPC result".into())
}
struct SimAccounts {
    payer: Pubkey,
    tables: Vec<Pubkey>,
}

async fn recent_public_message(
    client: &reqwest::Client,
    endpoint: &str,
    pool: &str,
) -> Result<(VersionedTransaction, u64), Error> {
    let rows = read_rpc(
        client,
        endpoint,
        "getSignaturesForAddress",
        json!([pool,{"limit":4,"commitment":"finalized"}]),
    )
    .await?;
    for row in rows
        .as_array()
        .ok_or("invalid history")?
        .iter()
        .filter(|v| v["err"].is_null())
    {
        let sig = row["signature"]
            .as_str()
            .ok_or("missing history signature")?;
        let Ok(tx)=read_rpc(client,endpoint,"getTransaction",json!([sig,{"commitment":"finalized","encoding":"base64","maxSupportedTransactionVersion":0}])).await else {continue};
        let Some(s) = tx["transaction"][0].as_str() else {
            continue;
        };
        if s.len() > 1644 {
            continue;
        }
        let wire = STANDARD.decode(s)?;
        let Ok(mut tx) = wincode::deserialize::<VersionedTransaction>(&wire) else {
            continue;
        };
        if !matches!(&tx.message,VersionedMessage::V0(m) if m.header.num_required_signatures==1)
            || tx.signatures.len() != 1
        {
            continue;
        }
        tx.signatures[0] = Signature::default();
        return Ok((tx, row["slot"].as_u64().ok_or("missing history slot")?));
    }
    Err("no recent compatible v0 message for unsigned simulation".into())
}
fn message_accounts(tx: &VersionedTransaction) -> Result<SimAccounts, Error> {
    let VersionedMessage::V0(m) = &tx.message else {
        return Err("v0 diagnostic message required".into());
    };
    Ok(SimAccounts {
        payer: *m.account_keys.first().ok_or("public fee payer missing")?,
        tables: m
            .address_table_lookups
            .iter()
            .map(|t| t.account_key)
            .collect(),
    })
}
async fn simulation_control(
    rpc: &Rpc,
    client: &reqwest::Client,
    endpoint: &str,
) -> Result<(Value, SimAccounts), Error> {
    let (tx, slot) = recent_public_message(client, endpoint, POOLS[0]).await?;
    let account_refs = message_accounts(&tx)?;
    let result = rpc.simulate_unsigned_v0(&tx, slot).await?;
    Ok((
        json!({"status":"Контрольная симуляция публичного сообщения по пулу","simulation_scope":"recent_public_pool_message","slot":result.slot,"simulation_error":result.value.err,"units_consumed":result.value.units_consumed}),
        account_refs,
    ))
}
async fn candidate_simulation(
    rpc: &Rpc,
    index: &IndexSnapshot,
    seeds: &[Pubkey],
    refs: &SimAccounts,
) -> Result<Value, Error> {
    let routes = index.graph.routes_for_update(&seeds[0]);
    let route = routes
        .first()
        .ok_or("no current closed route to simulate")?;
    let quoted = indexer::route_bank(rpc, index, route, None).await?;
    let mut keys: std::collections::BTreeSet<_> = quoted.entries().map(|(key, _)| *key).collect();
    keys.extend(payer_dependencies(&quoted, route, refs.payer)?);
    keys.extend(&refs.tables);
    let keys: Vec<_> = keys.into_iter().collect();
    if keys.len() > 100 {
        return Err("combined simulation bank exceeds 100 accounts".into());
    }
    let response = rpc
        .get_multiple_accounts(&keys, Some(quoted.slot()))
        .await?;
    let bank = Bank::new(
        response.slot,
        keys.into_iter()
            .zip(response.rows)
            .filter_map(|(key, a)| a.map(|a| (key, a))),
    );
    if bank.clock().is_none_or(|c| c.slot != response.slot) {
        return Err("simulation bank clock mismatch".into());
    }
    let mut tables = Vec::new();
    for key in &refs.tables {
        let Some(a) = bank.get(key) else { continue };
        if a.executable || a.owner != LOOKUP_TABLE_PROGRAM {
            continue;
        }
        let table = AddressLookupTable::deserialize(&a.data)
            .map_err(|_| "invalid table in finalized bank")?;
        let meta = table.meta;
        if meta.deactivation_slot != u64::MAX || meta.last_extended_slot > bank.slot() {
            continue;
        }
        let len = if meta.last_extended_slot == bank.slot() {
            usize::from(meta.last_extended_slot_start_index)
        } else {
            table.addresses.len()
        };
        if len > table.addresses.len() || len > 256 {
            return Err("invalid lookup table length".into());
        }
        tables.push(AddressLookupTableAccount {
            key: *key,
            addresses: table.addresses[..len].to_vec(),
        });
    }
    let tx = unsigned_probe(&bank, route, refs.payer, &tables)?;
    let wire_len = wincode::serialize(&tx)?.len();
    let mut out = PROBE_INPUT_LAMPORTS;
    let mut legs = Vec::new();
    for leg in route.legs() {
        let q = dex::quote_exact_in(&bank, leg.dex, leg.pool, leg.mint_in, out)?;
        legs.push(json!({"dex":leg.dex,"amount_in":out,"expected_out":q.amount_out}));
        out = q.amount_out;
    }
    let sim = match rpc.simulate_unsigned_v0(&tx, bank.slot()).await {
        Ok(sim) => sim,
        Err(e) => return Ok(json!({"status":format!("RPC не подтвердил результат симуляции собственного маршрута: {e}"),
            "simulation_scope":"own_exact_input_direct_swaps","candidate_simulation_attempted":true,
            "quote_slot":bank.slot(),"wire_bytes":wire_len,"wallet_state_committed":false,"live_cpi":false})),
    };
    Ok(
        json!({"status":if sim.value.err.is_some(){"Собственный маршрут: симуляция вернула ошибку"}else{"Собственный маршрут: симуляция прошла"},"simulation_scope":"own_exact_input_direct_swaps","candidate_simulation_attempted":true,
        "quote_slot":bank.slot(),"slot":sim.slot,"legs":legs,"amount_in":PROBE_INPUT_LAMPORTS,
        "amount_out":out,"gross_lamports":i128::from(out)-i128::from(PROBE_INPUT_LAMPORTS),
        "wire_bytes":wire_len,"units_consumed":sim.value.units_consumed,"simulation_error":sim.value.err,
        "wallet_state_committed":false,"live_cpi":false}),
    )
}
pub async fn run(seconds: u64) -> Result<(), Error> {
    if seconds == 0 || seconds > 86_400 {
        return Err("probe duration must be 1..86400 seconds".into());
    }
    let mut j = Journal::open()?;
    j.event(
        "start",
        json!({"status":"Наблюдение за публичным RPC Mainnet"}),
    )?;
    crate::dashboard::ensure_dashboard()?;
    let endpoint = env::var("ARB_PROBE_RPC_URL").unwrap_or_else(|_| ENDPOINT.into());
    let rpc = Rpc::new(&endpoint)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let genesis = read_rpc(&client, &endpoint, "getGenesisHash", json!([])).await?;
    if genesis.as_str() != Some("5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d") {
        return Err("mainnet genesis mismatch".into());
    }
    let seeds = POOLS
        .iter()
        .map(|p| p.parse())
        .collect::<Result<Vec<Pubkey>, _>>()?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(seconds);
    let mut index = None;
    let mut quoted = 0;
    let control = simulation_control(&rpc, &client, &endpoint);
    tokio::pin!(control);
    let mut control_done = false;
    let mut candidate_refs = None;
    let mut candidate_done = false;
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _=tokio::time::sleep_until(deadline)=>break,
            result=&mut control, if !control_done=>{
                control_done=true;
                match result{
                    Ok((v,refs))=>{j.event("status",v)?;candidate_refs=Some(refs);},
                    Err(e)=>j.event("status",json!({"status":format!("Контрольная симуляция недоступна: {e}")}))?,
                }
            },
            _=tick.tick()=>{
                let time_left=deadline.saturating_duration_since(tokio::time::Instant::now());
                if time_left.is_zero(){break;}
                let result=timeout(time_left.min(Duration::from_secs(15)),async {
                    if index.is_none(){index=Some(indexer::refresh(&rpc,&StateStore::default(),&seeds,&[],1).await?);}
                    sample(&rpc,index.as_ref().unwrap(),&seeds,&mut j).await
                }).await;
                match result{
                    Ok(Ok(n))=>quoted+=n,
                    Ok(Err(e))=>{index=None;j.event("status",json!({"status":format!("Нет полной котировки: {e}")}))?;},
                    Err(_)=>j.event("status",json!({"status":"Срок ожидания полного банка истёк"}))?,
                }
                if let Some(i)=index.as_ref() && let Some(refs)=candidate_refs.take(){
                    let remaining=deadline.saturating_duration_since(tokio::time::Instant::now());
                    let attempt=timeout(remaining.min(Duration::from_secs(10)),async {
                        match candidate_simulation(&rpc,i,&seeds,&refs).await{
                            Ok(row)=>Ok::<Value,Error>(row),
                            Err(first)=>{
                                let mut refs=refs;
                                for pool in &POOLS[1..]{
                                    if let Ok((tx,_))=recent_public_message(&client,&endpoint,pool).await{
                                        refs.tables.extend(message_accounts(&tx)?.tables);
                                    }
                                }
                                refs.tables.sort();refs.tables.dedup();refs.tables.truncate(12);
                                candidate_simulation(&rpc,i,&seeds,&refs).await.map_err(|e|format!("{first}; extended lookup set: {e}").into())
                            }
                        }
                    }).await;
                    match attempt{
                        Ok(Ok(row))=>{candidate_done=row.get("simulation_error").is_some();j.event("status",row)?;},
                        Ok(Err(e))=>j.event("status",json!({"simulation_scope":"own_exact_input_direct_swaps","candidate_simulation_attempted":false,"status":format!("Не удалось собрать или проверить собственный маршрут: {e}")}))?,
                        Err(_)=>j.event("status",json!({"simulation_scope":"own_exact_input_direct_swaps","status":"Истекло время проверки собственного маршрута"}))?,
                    }
                }
                if tokio::time::Instant::now()>=deadline{break;}
            }
        }
    }
    j.event("end",json!({"status":format!("Завершено. Полных котировок: {quoted}"),"quotes":quoted,"simulation_control_completed":control_done,"own_route_simulation_returned":candidate_done,"deadline_seconds":seconds}))?;
    if quoted == 0 {
        return Err("public RPC window produced no complete quote; see the journal".into());
    }
    Ok(())
}
