// Run with node --test tests/checkout_recovery.cjs. No wallet, network or third-party packages.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const script = fs.readFileSync(path.join(__dirname, '../checkout/checkout.js'), 'utf8');
const payer = 'BBUu9sWGVrBKUn39WLKvGUUaZ3VAWt46AHHQr97gE5zF';
const attempt = '11111111111111111111111111111112:120';
const invoice = {
  cluster: 'mainnet-beta', mint: 'EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v',
  program: 'Epkj9d6m2kvFmdAtCugaae6zdecfJxi1bbPnSwd4e1Dy',
  merchant: 'DNyBUb8kpev1rHAH4nbeRUKBY3LwYePJZj1YcKNG2Dj3', payer,
  license: '4udFAQhZqarKfG6FWVaBip6C2VYQmgr3zmM4ZNhAiZhZ', amount: 299000000,
  fee: 5000, deposit: 494400,
};

async function reopen(saved, wallet) {
  const fields = new Map(), calls = [];
  function field(key) {
    if (!fields.has(key)) fields.set(key, {dataset:{}, setAttribute(){}, querySelector:field, replaceChildren(){}});
    return fields.get(key);
  }
  const storage = new Map([['rbe-' + payer, saved]]);
  let reply = {status:'unpaid', cleared_request:saved}; // A stale ordinary GET must never clear the hint.
  vm.runInNewContext(script, {
    document: {body:field('body'), documentElement:field('html'), querySelector:field,
               querySelectorAll:()=>[], getElementById:field},
    window:{addEventListener(){}, dispatchEvent(event){ if (wallet) event.detail.register(wallet); }},
    CustomEvent:class {constructor(type, options) {this.detail = options.detail;}}, Option:class {}, AbortController,
    setTimeout:()=>0, clearTimeout(){},
    sessionStorage:{getItem:k=>storage.get(k), removeItem:k=>storage.delete(k), setItem:(k,v)=>storage.set(k,v)},
    fetch: async (url, opts) => {
      calls.push([url, opts.body && JSON.parse(opts.body)]);
      const state = await reply;
      return {ok:true, json:async()=>({...invoice, ...state})};
    },
  });
  await new Promise(resolve=>setImmediate(resolve));
  return {
    calls, storage,
    action:()=>field('action').textContent,
    poll(state) { reply = state; return field('refresh').onclick(); },
    click(state) { reply = state; return field('action').onclick(); },
  };
}

for (const saved of ['waiting', attempt]) {
  test('recovers a missed expiry from a fresh reconciliation of ' + saved, async () => {
    const tab = await reopen(saved);
    assert.equal(tab.action(), 'Checking the original request');
    for (const data of [{status:'unpaid'}, {status:'unavailable'}, {status:'expired'},
                        {status:'pending'}, {status:'unpaid', cleared_request:'different request'}]) {
      await tab.poll(data);
      assert.equal(tab.action(), 'Checking the original request');
      assert.equal(tab.storage.size, 1);
    }
    await tab.poll({status:'unpaid', cleared_request:saved});
    assert.equal(tab.storage.size, 0);
    assert.equal(tab.action(), 'Find wallets again');
    assert.deepEqual(tab.calls[0], ['./status', undefined]);
    for (const call of tab.calls.slice(1)) assert.deepEqual(call, ['./reconcile', {payer, waiting:saved}]);
  });
}

test('a reopened legacy tab can recover without ever observing the transient expired status', async () => {
  const tab = await reopen('waiting');
  await tab.poll({status:'unpaid'});
  assert.equal(tab.action(), 'Checking the original request');
  await tab.poll({status:'unpaid', cleared_request:'waiting'});
  assert.equal(tab.action(), 'Find wallets again');
});

test('a late expiry response cannot override a more recent pending response', async () => {
  const tab = await reopen(attempt);
  let resolveExpiry;
  const previous = tab.poll(new Promise(resolve=>{ resolveExpiry = resolve; }));
  await tab.poll({status:'pending'});
  resolveExpiry({status:'unpaid', cleared_request:attempt});
  await previous;
  assert.equal(tab.action(), 'Checking the original request');
  assert.equal(tab.storage.size, 1);
});

test('a different tab preparing after expiry prevents even a second wallet prompt', async () => {
  const chains = ['solana:mainnet'], feature = 'solana:signTransaction';
  const accounts = [{address:payer, chains, features:[feature]}];
  let signatures = 0;
  const tab = await reopen(attempt, {name:'Test wallet', accounts, chains, features:{
    'standard:connect':{connect:async()=>({accounts})},
    [feature]:{supportedTransactionVersions:['legacy'], signTransaction(){ signatures++; }},
  }});
  await tab.poll({status:'unpaid', cleared_request:attempt});
  await tab.click();
  assert.equal(tab.action(), 'Review 299 USDC in wallet');
  await tab.click({status:'pending'});
  assert.equal(tab.calls.at(-1)[0], './prepare');
  assert.equal(tab.action(), 'Checking the original request');
  assert.equal(signatures, 0);
  assert.equal(tab.calls.filter(([url])=>url==='./submit').length, 0);
});
