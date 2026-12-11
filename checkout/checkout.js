/* Self-contained local checkout. Wallet Standard, Solana Mainnet, one legacy instruction. */
(() => {
  'use strict';
  const $ = id => document.getElementById(id);
  const CHAIN = 'solana:mainnet';
  const PROGRAM = 'Epkj9d6m2kvFmdAtCugaae6zdecfJxi1bbPnSwd4e1Dy';
  const MINT = 'EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v';
  const MERCHANT = 'DNyBUb8kpev1rHAH4nbeRUKBY3LwYePJZj1YcKNG2Dj3';
  const DESTINATION = 'BufQ2xxv9J5Uk4HeNSKLBusqkN9Y6LwGZhcCbALDhuP4';
  const SYSTEM = '11111111111111111111111111111111';
  const TOKEN = 'TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA';
  const AMOUNT = 299_000_000;
  const LEGACY_AMOUNT = 49_000_000;
  const SIGN = 'solana:signTransaction', SEND = 'solana:signAndSendTransaction';
  const text = {
    title: ['Lifetime license', 'Бессрочная лицензия'],
    scope: ['One payment for one wallet', 'Один платёж за один кошелёк'],
    deposit: ['License record deposit', 'Залог за запись лицензии'],
    fee: ['Network fee', 'Комиссия сети'],
    solTotal: ['Charged in SOL', 'Списание в SOL'],
    reserve: ['At least {amount} stays in your wallet.', 'На кошельке останется минимум {amount}.'],
    heading: ['Payment', 'Оплата'],
    payer: ['Activation wallet', 'Кошелёк активации'],
    merchant: ['Recipient', 'Получатель'],
    wallet: ['Browser wallet', 'Кошелёк в браузере'],
    checking: ['Checking', 'Проверяем'],
    refresh: ['Check again', 'Проверить ещё раз'],
    recipientHint: ['Approve the purchase in your wallet. Sending USDC directly to this address won’t activate your license.', 'Подтвердите покупку в своём кошельке. Прямой перевод USDC на этот адрес не активирует лицензию.'],
    ready: ['Ready', 'Готово к оплате'],
    connect: ['Connect wallet', 'Подключить кошелёк'],
    connecting: ['Connecting…', 'Подключаем…'],
    prepare: ['Checking payment…', 'Проверяем платёж…'],
    approve: ['Review {price} USDC in wallet', 'Подтвердить {price} USDC в кошельке'],
    signing: ['Confirm in wallet', 'Подтвердите в кошельке'],
    signingNote: ['Verify the amount and wallet in the extension before you approve.', 'Перед подтверждением проверьте сумму и адрес кошелька в расширении.'],
    pending: ['Confirming', 'Подтверждение'],
    wait: ['Waiting for finalization', 'Ждём финализации'],
    waitNote: ['Keep this page open. Your license will appear after Solana finalizes the transaction. Do not pay again.', 'Оставьте страницу открытой. После финализации в Solana лицензия появится автоматически. Не платите повторно.'],
    active: ['Activated', 'Активировано'],
    done: ['License active', 'Лицензия активна'],
    doneNote: ['This wallet already has a lifetime license. You can close the tab. No further payment is needed.', 'У этого кошелька уже есть бессрочная лицензия. Вкладку можно закрыть. Повторно платить не нужно.'],
    unavailable: ['Unavailable', 'Недоступно'],
    offline: ['Cannot verify the license. Check the local checkout app and your network. Do not send funds manually.', 'Не удалось проверить лицензию. Проверьте локальную программу оплаты и подключение к сети. Не переводите средства вручную.'],
    checkingOrder: ['Checking the original request','Проверяем исходный запрос'],
    closed: ['Waiting for the previous request to expire. Do not approve another payment.', 'Ждём истечения предыдущего запроса. Не подтверждайте ещё один платёж.'],
    topUp: ['Add to the activation wallet', 'Пополните кошелёк активации на'],
    auto: ['The balance updates automatically.', 'Баланс обновится автоматически.'],
    unknown: ['The payment status is uncertain. Check your wallet and wait for confirmation. Do not sign a second payment.', 'Статус платежа пока неизвестен. Проверьте кошелёк и дождитесь подтверждения. Не подписывайте второй платёж.'],
    noWallet: ['No compatible wallet found', 'Совместимый кошелёк не найден'],
    noWalletNote: ['Open this local page on the same computer in a browser with a Solana wallet extension. Unlock the extension, then refresh.', 'Откройте эту локальную страницу на том же компьютере в браузере с расширением кошелька Solana. Разблокируйте его и обновите страницу.'],
    retryWallet: ['Find wallets again', 'Проверить кошельки'],
    disabled: ['Payment unavailable', 'Оплата недоступна'],
    mismatch: ['Select the activation address shown above in your wallet and reconnect.', 'Выберите в кошельке адрес активации, указанный выше, и подключитесь снова.'],
    wrongChain: ['This account must support Solana Mainnet. Switch accounts or networks in the wallet and reconnect.', 'Выберите в кошельке сеть Solana Mainnet и совместимый аккаунт, затем подключитесь снова.'],
    connectNote: ['Connect the activation wallet on this computer. Connecting does not authorize a payment.', 'На этом компьютере подключите кошелёк активации. При подключении средства не списываются.'],
    approveNote: ['The payment and license registration are one transaction. Review it in your wallet.', 'Оплата и регистрация лицензии пройдут одной транзакцией. Проверьте её в кошельке.'],
    insufficient: ['Low balance', 'Мало средств'],
    low: ['Check USDC and SOL in the activation wallet. Keep enough SOL to cover the fee, the record deposit and the wallet minimum.', 'Проверьте USDC и SOL на кошельке активации. В SOL нужны комиссия, залог и минимальный остаток кошелька.'],
    cancelled: ['You cancelled the request. No new transaction was submitted.', 'Вы отменили запрос. Новая транзакция не отправлена.'],
    disconnected: ['Wallet disconnected. Select the activation account and reconnect.', 'Кошелёк отключён. Выберите адрес активации и подключитесь снова.'],
    invalid: ['The payment details do not match this release. Close this page and check the installation.', 'Параметры оплаты расходятся с данными сборки. Закройте страницу и проверьте установку.'],
    failed: ['Not completed', 'Не завершено'],
    failedNote: ['The previous transaction failed. Verify the status again before continuing.', 'Предыдущая транзакция не прошла. Перед продолжением ещё раз проверьте статус.'],
    expired: ['Expired', 'Истекло'],
    expiredNote: ['The previous request expired. Check the license again before requesting a fresh transaction.', 'Срок прошлого запроса истёк. Проверьте лицензию ещё раз, прежде чем создавать новый запрос.'],
    error: ['The wallet did not complete the request. Check the selected account and try connecting again.', 'Кошелёк не завершил запрос. Проверьте выбранный адрес и подключитесь снова.'],
    busy: ['Checking the finalized license on Solana Mainnet…', 'Проверяем запись лицензии в Solana Mainnet…']
  };
  let ru = false;
  const t = key => text[key][Number(ru)];
  const wallets = new Set();
  let selected, bound, unbind, action, timer, invoice, notice, sending = false;
  let phase = 'checking', busy = '', revision = 0;
  let uncertain = false;

  function sol(n) {
    return Number.isSafeInteger(n) && n >= 0
      ? (n / 1e9).toLocaleString(ru ? 'ru' : 'en', { maximumFractionDigits: 9 }) + ' SOL' : '—';
  }
  function show(state, label, info, task, tone = '') {
    document.body.dataset.tone = tone;
    $('state').textContent = t(state);
    $('message').textContent = t(info);
    $('action').textContent = t(label).replace('{price}', String(AMOUNT / 1e6));
    $('action').disabled = !task;
    action = task;
  }
  function funding() {
    const {sol: balance, usdc, required_sol, fee, deposit, reserve} = invoice;
    const min = required_sol ?? fee + deposit + reserve;
    const extra = [];
    if (Number.isSafeInteger(usdc) && usdc >= 0 && usdc < AMOUNT) {
      extra.push(((AMOUNT - usdc)/1e6).toLocaleString(ru ? 'ru' : 'en', {maximumFractionDigits: 6}) + ' USDC');
    }
    if (Number.isSafeInteger(balance) && balance >= 0 && Number.isSafeInteger(min) && balance < min) extra.push(sol(min - balance));
    if (extra.length) {
      const remaining = Number.isSafeInteger(reserve) && reserve > 0 && min === fee + deposit + reserve
        ? t('reserve').replace('{amount}', sol(reserve)) + ' ' : '';
      $('message').textContent = t('topUp') + ' ' + extra.join(ru ? ' и ' : ' and ') + '. ' + remaining + t('auto');
    }
  }
  function render() {
    const canChoose = phase === 'unpaid' && !uncertain && !sending && wallets.size > 0;
    $('options').hidden = !canChoose;
    $('wallet').disabled = !!busy;
    $('refresh').hidden = true;
    $('payer').textContent = invoice?.payer || '—';
    $('merchant').textContent = invoice?.merchant || '—';
    document.querySelector('.price').hidden = phase === 'active';
    $('price').textContent = invoice ? String(invoice.amount / 1e6) : '—';
    document.querySelector('.costs').hidden = !Number.isSafeInteger(invoice?.fee) && (phase === 'active' || phase === 'pending');
    $('deposit').textContent = sol(invoice?.deposit);
    $('fee').textContent = sol(invoice?.fee);
    $('solTotal').textContent = sol(invoice?.deposit + invoice?.fee);
    if (phase === 'active') return show('active', 'done', 'doneNote', null, 'success');
    if (busy) return show('checking', busy, busy === 'signing' ? 'signingNote' : 'busy');
    if (phase === 'pending' || uncertain || sending) {
      $('refresh').hidden = false;
      const message = notice === 'cancelled' || notice === 'disconnected' ? 'closed'
        : notice === 'unknown' || (uncertain && phase !== 'pending') ? 'unknown' : 'waitNote';
      return show('pending', 'checkingOrder', message, null, message === 'unknown' ? 'warning' : '');
    }
    if (phase === 'checking') return show('checking', 'checking', 'busy');
    if (phase === 'invalid') return show('unavailable', 'disabled', 'invalid', null, 'warning');
    if (phase === 'insufficient') {
      show('insufficient', 'refresh', 'low', refresh, 'warning');
      return funding();
    }
    if (phase === 'expired' || phase === 'failed') return show(phase, 'refresh', phase + 'Note', refresh, 'warning');
    if (phase !== 'unpaid') return show('unavailable', 'refresh', 'offline', refresh, 'warning');
    if (!wallets.size) return show('noWallet', 'retryWallet', 'noWalletNote', () => location.reload());
    return show('ready', bound ? 'approve' : 'connect', notice || (bound ? 'approveNote' : 'connectNote'), bound ? pay : connect, notice ? 'warning' : '');
  }
  function setLanguage() {
    document.documentElement.lang = ru ? 'ru' : 'en';
    document.title = t('title') + ' · RUST BOT ENERGY';
    $('lang').setAttribute('aria-label', ru ? 'Переключить на английский' : 'Switch to Russian');
    $('lang').querySelector('span').textContent = ru ? 'EN' : 'RU';
    document.querySelectorAll('[data-i]').forEach(node => { node.textContent = t(node.dataset.i); });
    render();
  }

  // Register only locally installed Wallet Standard extensions. Never import wallet code or artwork.
  function forget() {
    unbind?.();
    unbind = null;
    bound = null;
  }
  function list() {
    if (!wallets.has(selected)) {
      forget();
      selected = wallets.values().next().value;
    }
    $('wallet').replaceChildren(...Array.from(wallets, (w, i) => new Option(w.name.slice(0, 60), String(i), false, w === selected)));
    render();
  }
  function method(wallet, account) {
    return [SIGN, SEND].find(key => {
      const feature = wallet.features[key];
      return (!account || account.features.includes(key)) && typeof feature?.[key.split(':')[1]] === 'function'
        && feature.supportedTransactionVersions?.includes('legacy');
    });
  }
  const registry = Object.freeze({
    register(...items) {
      const additions = items.filter(w => {
        try {
          return !wallets.has(w) && typeof w.name === 'string' && w.name.trim() &&
            w.chains.includes(CHAIN) && typeof w.features['standard:connect']?.connect === 'function' && method(w);
        } catch { return false; }
      });
      additions.forEach(w => wallets.add(w));
      list();
      return () => { additions.forEach(w => wallets.delete(w)); list(); };
    }
  });
  async function connect() {
    if (!selected || busy || phase !== 'unpaid') return;
    const wallet = selected;
    busy = 'connecting';
    notice = '';
    render();
    try {
      const { accounts } = await wallet.features['standard:connect'].connect();
      if (wallet !== selected) throw Error();
      const account = accounts.find(a => a.address === invoice.payer);
      if (!account) { notice = 'mismatch'; return; }
      if (!account.chains.includes(CHAIN) || !method(wallet, account)) { notice = 'wrongChain'; return; }
      const events = wallet.features['standard:events'];
      if (events?.on) unbind = events.on('change', change => {
        if (change.accounts || change.chains || change.features) {
          forget();
          notice = 'disconnected';
          render();
        }
      });
      bound = account;
    } catch (e) { notice = e?.code === 4001 ? 'cancelled' : 'error'; }
    finally { busy = ''; render(); schedule(); }
  }

  const alphabet = '123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz';
  function base58(bytes) {
    let n = 0n, out = '', leading = 0;
    while (leading < bytes.length && !bytes[leading]) leading++;
    for (const byte of bytes) n = n * 256n + BigInt(byte);
    while (n > 0n) { out = alphabet[Number(n % 58n)] + out; n /= 58n; }
    return '1'.repeat(leading) + out;
  }
  function insist(ok) { if (!ok) throw new Error('inconsistent-checkout'); }
  const address = value => typeof value === 'string' && /^[1-9A-HJ-NP-Za-km-z]{32,44}$/.test(value);
  function checkTerms(data) {
    insist(data?.cluster === 'mainnet-beta' && data.program === PROGRAM && data.mint === MINT &&
      data.merchant === MERCHANT && address(data.payer) && address(data.license));
    insist(data.amount === AMOUNT || (['pending', 'expired'].includes(data.status) && data.amount === LEGACY_AMOUNT));
    if (invoice) insist(data.payer === invoice.payer && data.license === invoice.license);
  }
  // Only opcode 2 authorizes a purchase with an explicit little-endian u64 price.
  function checkWire(data) {
    checkTerms(data);
    insist(data.status === 'ready' && data.amount === AMOUNT && address(data.source) && data.destination === DESTINATION &&
      data.deposit === invoice.deposit && data.fee === invoice.fee &&
      Number.isSafeInteger(data.last_valid_height) && data.last_valid_height > 0 &&
      typeof data.transaction === 'string' && data.transaction.length === 504);
    let bytes;
    try { bytes = Uint8Array.from(atob(data.transaction), c => c.charCodeAt(0)); }
    catch { insist(false); }
    insist(bytes.length === 377 && bytes[0] === 1 && bytes.slice(1, 65).every(x => x === 0) &&
      bytes[65] === 1 && bytes[66] === 0 && bytes[67] === 4 && bytes[68] === 8);
    const keys = Array.from({length: 8}, (_, i) => base58(bytes.slice(69 + 32*i, 101 + 32*i)));
    insist(new Set(keys).size === 8 && keys[0] === data.payer && bytes[357] === 1 && keys[bytes[358]] === PROGRAM &&
      bytes[359] === 7 && bytes[367] === 9 && bytes[368] === 2 &&
      new DataView(bytes.buffer).getBigUint64(369, true) === BigInt(AMOUNT));
    const expected = [data.payer, data.source, MINT, DESTINATION, data.license, SYSTEM, TOKEN];
    expected.forEach((value,i) => {
      const index = bytes[360+i];
      insist(keys[index] === value && (index < 4) === [0,1,3,4].includes(i));
    });
    return bytes;
  }
  async function api(endpoint, post) {
    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), 35000);
    try {
      const response = await fetch('./' + endpoint, {
        method: post ? 'POST' : 'GET', redirect: 'error', mode: 'same-origin', cache: 'no-store',
        headers: post ? { 'Content-Type': 'application/json' } : {},
        body: post ? JSON.stringify(post) : undefined, signal: controller.signal
      });
      const value = await response.json();
      if (!response.ok && !['pending','insufficient','active','expired','failed'].includes(value?.status)) throw Error();
      return value;
    } finally { clearTimeout(timeout); }
  }
  function track(request) {
    uncertain = request;
    try {
      if (request) sessionStorage.setItem('rbe-' + invoice.payer, request);
      else sessionStorage.removeItem('rbe-' + invoice.payer);
    } catch { /* The local service also records pending transactions. */ }
  }
  function useState(data, reconciled) {
    if (data?.status === 'unavailable' || data?.status === 'checking') {
      phase = data.status;
      return;
    }
    checkTerms(data);
    if (['unpaid','ready'].includes(data.status)) {
      insist(Number.isSafeInteger(data.deposit) && data.deposit >= 0 &&
        Number.isSafeInteger(data.fee) && data.fee > 0);
    }
    if (!invoice) {
      try { uncertain = sessionStorage.getItem('rbe-' + data.payer); } catch { /* Optional hint. */ }
    }
    invoice = {...invoice, ...data};
    phase = data.status;
    if (phase === 'active' || (uncertain && reconciled === uncertain && data.cleared_request === uncertain
        && ['unpaid','insufficient'].includes(phase))) {
      track(false);
      notice = '';
    }
    if (phase === 'active') forget();
  }
  function schedule() {
    clearTimeout(timer);
    if (phase === 'active' || phase === 'invalid' || busy) return;
    const delay = phase === 'pending' || phase === 'checking' || uncertain ? 3000 : 15000;
    timer = setTimeout(refresh, delay);
  }
  async function refresh() {
    if (busy || sending || phase === 'active' || phase === 'invalid') return;
    const request = ++revision;
    clearTimeout(timer);
    try {
      const waiting = uncertain;
      const data = waiting ? await api('reconcile', {payer:invoice.payer, waiting}) : await api('status');
      if (request === revision) useState(data, waiting);
    } catch (e) {
      if (request === revision) phase = e.message === 'inconsistent-checkout' ? 'invalid' : 'unavailable';
    }
    if (request === revision) { render(); schedule(); }
  }
  async function pay() {
    if (busy || sending || uncertain || phase !== 'unpaid' || !bound) return;
    clearTimeout(timer);
    revision++;
    const wallet = selected, payer = invoice.payer;
    let broadcastPossible = false, prepared = false, attempt;
    busy = 'prepare';
    notice = '';
    render();
    try {
      const request = await api('prepare', {payer});
      if (request.status !== 'ready') { useState(request); return; }
      prepared = true;
      const bytes = checkWire(request);
      const blockhash = base58(bytes.slice(325,357));
      attempt = blockhash + ':' + request.last_valid_height;
      const account = wallet.accounts.find(a => a.address === payer);
      if (!bound || selected !== wallet || !account || base58(account.publicKey) !== payer) {
        forget(); notice = 'mismatch'; return;
      }
      const feature = method(wallet,account);
      if (!feature || !account.chains.includes(CHAIN) || !wallet.chains.includes(CHAIN)) {
        forget(); notice = 'wrongChain'; return;
      }
      busy = 'signing';
      render();
      const input = {account,chain: CHAIN,transaction: bytes.slice()};
      let payload;
      if (feature === SIGN) {
        const [output] = await wallet.features[SIGN].signTransaction(input);
        const signed = output.signedTransaction;
        insist(signed instanceof Uint8Array && signed.length === bytes.length && signed[0] === 1 &&
          signed.slice(1,65).some(x => x) && bytes.slice(65).every((x,i) => x === signed[i+65]));
        payload = {payer, signed: btoa(String.fromCharCode(...signed))};
      } else {
        broadcastPossible = true;
        track(attempt);
        const [output] = await wallet.features[SEND].signAndSendTransaction(input);
        if (!(output.signature instanceof Uint8Array) || output.signature.length !== 64) throw Error();
        payload = {payer, signature: base58(output.signature), blockhash};
      }
      busy = '';
      sending = true;
      broadcastPossible = true;
      track(attempt);
      render();
      const reply = await api('submit',payload);
      if (['active','expired','failed'].includes(reply.status) && reply.program) useState(reply);
      else {
        phase = 'pending';
      }
    } catch(e) {
      if (sending || (broadcastPossible && e?.code !== 4001)) {
        track(attempt);
        notice = 'unknown';
        phase = 'pending';
      } else {
        track(false);
        if (e?.message === 'inconsistent-checkout') phase = 'invalid';
        else if (e?.code === 4001) notice = 'cancelled';
        else if (busy === 'prepare') phase = 'unavailable';
        else { forget(); notice = 'error'; }
      }
    } finally {
      if (prepared && phase === 'unpaid') phase = 'pending';
      busy = '';
      sending = false;
      render();
      schedule();
    }
  }
  $('wallet').onchange = () => {
    forget();
    notice = '';
    selected = [...wallets][Number($('wallet').value)];
    render();
  };
  $('lang').onclick = () => { ru = !ru; setLanguage(); };
  $('action').onclick = () => action?.();
  $('refresh').onclick = refresh;
  window.addEventListener('wallet-standard:register-wallet', e => {
    if (typeof e.detail === 'function') e.detail(registry);
  });
  window.dispatchEvent(new CustomEvent('wallet-standard:app-ready',{detail:registry}));
  setLanguage();
  refresh();
})();
