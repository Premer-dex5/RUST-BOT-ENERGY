(() => {
  'use strict';
  const $ = id => document.getElementById(id);
  const i18n = window.energyI18n;
  const t = i18n.t;
  const modeKeys = {replay:'modeReplay', probe:'modeProbe', live:'modeLive'};
  const dexNames = {orca_whirlpool:'Orca Whirlpool', raydium_clmm:'Raydium CLMM', raydium_cpmm:'Raydium CPMM', raydium_amm_v4:'Raydium v4', meteora_dlmm:'Meteora DLMM', pumpswap:'PumpSwap', pump_swap:'PumpSwap'};
  const fixedStatus = new Map([
    ['Воспроизведение архива','archiveReplay'], ['Котировка воспроизведена','quoteExact'],
    ['Расхождение с архивной котировкой','quoteMismatch'], ['Пропущено: адаптивная комиссия Orca','adaptive'],
    ['Наблюдение за публичным RPC Mainnet','probing'],
    ['Котировка по финализированным счетам. Комиссия сообщения и чаевые не назначены.','probeQuote'],
    ['Контрольная симуляция публичного сообщения по пулу','publicControl'],
    ['Собственный маршрут: симуляция прошла','routePassed'], ['Собственный маршрут: симуляция вернула ошибку','routeSimError'],
    ['Срок ожидания полного банка истёк','bankTimeout'], ['Истекло время проверки собственного маршрута','routeTimeout'],
    ['Поток подключён','streamConnected'], ['Поступает телеметрия','telemetry'], ['Начало POST','post'],
    ['Получен ACK','ack'], ['Откат в блоке','revert'], ['Исполнено в блоке','executed'],
    ['Истекло','expired'], ['Сверка подписи','checking'], ['Задержка выше лимита','hotRejected'], ['Пакет отклонён','blocked']
  ]);
  const statusPrefixes = [
    ['Котировка недоступна: ', 'quoteUnavailable'],
    ['RPC не подтвердил результат симуляции собственного маршрута: ', 'simUnconfirmed'],
    ['Контрольная симуляция недоступна: ', 'controlUnavailable'],
    ['Нет полной котировки: ', 'noQuote'],
    ['Не удалось собрать или проверить собственный маршрут: ', 'routeUnavailable'],
    ['Окно завершено · ', 'engineStopped']
  ];
  const keyOf = w => w.session + '/' + w.window;
  const set = (id, text) => {const el = $(id); if (el.textContent !== text) el.textContent = text;};
  let windows = [], host = null, connected = null;
  let previousFeed = '', previousPicker = '';
  let fmt, duration, decimals, percent, clock;

  function setFormatters() {
    const locale = i18n.locale;
    fmt = new Intl.NumberFormat(locale);
    duration = new Intl.NumberFormat(locale, {maximumFractionDigits:2});
    decimals = new Intl.NumberFormat(locale, {maximumFractionDigits:9});
    percent = new Intl.NumberFormat(locale, {style:'percent', maximumFractionDigits:1});
    clock = new Intl.DateTimeFormat(locale, {timeZone:'UTC',hour:'2-digit',minute:'2-digit',second:'2-digit',fractionalSecondDigits:3,hourCycle:'h23'});
  }
  const value = (x, f=fmt) => Number.isFinite(x) ? f.format(x) : '—';
  const amount = x => Number.isFinite(x) ? decimals.format(x / 1e9) : '—';
  const signed = n => Number.isFinite(n) ? (n > 0 ? '+' : '') + fmt.format(n) : '—';
  const timeUTC = x => Number.isFinite(x) && Math.abs(x) <= 8.64e15 ? clock.format(new Date(x)) : '—';
  function translateStatus(raw) {
    if (!raw) return '';
    if (fixedStatus.has(raw)) return t(fixedStatus.get(raw));
    const replay = /^Совпало с архивом (\d+)\/(\d+)\. Пропущено для Orca с адаптивной комиссией: (\d+)\.$/.exec(raw);
    if (replay) return t('archiveSummary', ...replay.slice(1).map(n=>value(Number(n))));
    const probe = /^Завершено\. Полных котировок: (\d+)$/.exec(raw);
    if (probe) return t('probeSummary', value(Number(probe[1])));
    for (const [prefix,key] of statusPrefixes) {
      if (raw.startsWith(prefix)) return [t(key),raw.slice(prefix.length)].filter(Boolean).join(' · ');
    }
    return raw; // Preserve an unrecognised event or diagnostic from a newer producer.
  }
  function chart(values) {
    const canvas = $('spark'), ctx = canvas.getContext('2d');
    if (!ctx) return;
    ctx.clearRect(0,0,canvas.width,canvas.height);
    if (!values.length) return;
    const peak = Math.max(.01,...values);
    ctx.lineWidth = 2; ctx.strokeStyle = '#b3bdff'; ctx.beginPath();
    values.forEach((v,i) => {
      const x = 1+(canvas.width-2)*i/Math.max(values.length-1,1);
      const y = canvas.height-2-(canvas.height-4)*v/peak;
      if (i===0) ctx.moveTo(x,y); else ctx.lineTo(x,y);
    });
    ctx.stroke();
  }
  function drawRows(w) {
    const digest = JSON.stringify([i18n.locale, keyOf(w), w.feed]);
    if (digest === previousFeed) return;
    previousFeed = digest;
    const frag = document.createDocumentFragment();
    const timeLabel = w.mode==='replay' ? t('replayTime') : t('eventTime');
    set('event-time-heading', timeLabel);
    for (const e of w.feed) {
      const tr = document.createElement('tr');
      const archive = {executed:'archiveExecuted',reverted:'archiveReverted'}[e.historical_outcome];
      const route = e.dexes?.length ? e.dexes.map(n=>dexNames[n]||n).join(' → ') :
          e.route_kind==='two_pool' ? t('two') : e.route_kind==='three_pool' ? t('three') : '—';
      const quote = Number.isFinite(e.net_lamports) ? signed(e.net_lamports) :
          Number.isFinite(e.gross_lamports) ? signed(e.gross_lamports)+' '+t('gross') : '—';
      const outcome = archive ? t(archive) + (Number.isFinite(e.historical_net_lamports) ? ' · '+signed(e.historical_net_lamports)+' '+t('lamports') : '') : translateStatus(e.simulation_status) || '—';
      const td = document.createElement('td');
      td.dataset.label = t(w.mode==='replay'?'shortReplayTime':'shortEventTime');
      const time = document.createElement('time');
      time.textContent = timeUTC(e.unix_ms);
      if (time.textContent !== '—') time.dateTime = new Date(e.unix_ms).toISOString();
      const slot = document.createElement('div');
      slot.className = 'meta';
      slot.textContent = Number.isSafeInteger(e.slot) ? t('rowSlot', String(e.slot)) : '—';
      td.append(time,slot); tr.append(td);
      const fields = [['route',route],['entry',amount(e.amount_in)],['quoteAmount',quote],['outcome',outcome],['status',translateStatus(e.status)||'—']];
      for (const [key,label] of fields) {
        const col = document.createElement('td');
        col.textContent = label;
        col.dataset.label = t(key);
        if (key === 'quoteAmount' && Number.isFinite(e.net_lamports)) col.dataset.tone = e.net_lamports>0?'positive':e.net_lamports<0?'negative':'';
        tr.append(col);
      }
      frag.append(tr);
    }
    $('rows').replaceChildren(frag);
  }
  function drawHost() {
    // Metrics refer to this customer's dashboard host and are sampled only in VPS mode.
    $('host-bar').hidden = !host || host.profile !== 'vps';
    if ($('host-bar').hidden) return;
    for (const key of ['cpu','ram','disk']) set('host-'+key, Number.isFinite(host[key]) ? percent.format(host[key]/100) : '—');
    set('host-free', Number.isFinite(host.free_bytes) ? value(host.free_bytes / 2**30,duration)+' GiB' : '—');
  }
  function draw() {
    drawHost();
    const w=windows.find(x=>keyOf(x)===$('picker').value)||windows.at(-1);
    $('rust-window-content').hidden=!w;
    if (!w) {
      set('notice',connected===false?'':t(connected===null?'loading':'emptyJournal'));
      set('state',t(connected===false?'disconnected':'awaitJournal'));
      $('state').removeAttribute('data-state');
      set('sol','—');set('wsol','—');set('time','');set('wallet-source',t('awaitWallet'));
      return;
    }
    set('state',connected===false?t('disconnected'):t(modeKeys[w.mode])+' · '+t(w.finished?'completed':'observing'));
    $('state').dataset.state=connected===false?'draining':w.finished?'finished':'live';
    set('notice',translateStatus(w.status)||t(modeKeys[w.mode]));
    const sims=Object.entries(w.simulations||{}).map(([kind,s])=>{
      const label=kind==='own_exact_input_direct_swaps'?t('route'):t('publicMessage');
      if (!Object.hasOwn(s,'simulation_error'))return label+' · '+translateStatus(s.status);
      return label+' · '+(s.simulation_error==null?t('simPassed'):t('simError',JSON.stringify(s.simulation_error)))+
          (Number.isFinite(s.units_consumed)?' · '+value(s.units_consumed)+' CU':'');
    });
    set('simulations',sims.join(' | '));$('simulations').hidden=sims.length===0;
    set('time',Number.isFinite(w.updated)?timeUTC(w.updated)+' UTC':'');
    set('wallet-source',t(w.mode==='replay'?'noWallet':Number.isFinite(w.sol_lamports)||Number.isFinite(w.wsol_lamports)?'walletObserved':'noBalance'));
    set('sol',amount(w.sol_lamports));set('wsol',amount(w.wsol_lamports));
    for (const id of ['count','quoted','positive','unknown']) set(id,value(w[id]));
    if(w.count>0 && w.unknown===w.count) set('positive','—');
    set('slot',Number.isFinite(w.slot)?t('slot',String(w.slot)):'');
    set('timing-label',t(w.mode==='replay'?'replayLatency':w.mode==='live'?'liveLatency':'probeLatency'));
    set('rust-latency',w.p50_ms!=null?value(w.p50_ms,duration)+' / '+value(w.p95_ms,duration)+' '+t('ms'):'—');
    chart(w.latencies);
    for(const [id,k] of [['two','two_pool'],['three','three_pool']]){
      for(const [suffix,metric] of [['n','observed'],['q','quoted'],['p','positive']])set(id+'-'+suffix,value(w.routes[k][metric]||0));
      if(w.routes[k].observed && !w.routes[k].known_net)set(id+'-p','—');
    }
    set('empty',w.feed.length?'':t(w.mode==='probe'?'waitRoute':'waitDecisions'));
    $('empty').hidden=!!w.feed.length;
    set('shown',w.count?t('shown',value(w.feed.length),value(w.count)):'');drawRows(w);
  }
  function picker() {
    const select=$('picker'), prev=select.value;
    const digest=JSON.stringify([i18n.locale,windows.map(w=>[keyOf(w),w.finished])]);
    if(digest===previousPicker) return;
    previousPicker=digest;
    select.replaceChildren(new Option(t('latest'),''));
    for (const w of windows) {
      const sessionNumber=/^(?:run|session) (\d+)$/i.exec(w.window);
      const title=w.mode==='live' && w.window.startsWith('Live · ') ? t('modeLive')+' · '+w.window.slice(7) :
          sessionNumber ? t('sessionNumber',sessionNumber[1]) : w.window;
      select.add(new Option(title+' · '+t(w.finished?'completed':'observing'),keyOf(w)));
    }
    if(windows.some(w=>keyOf(w)===prev))select.value=prev;
  }
  async function poll() {
    try {
      const r=await fetch('/api/events',{cache:'no-store'});
      if(!r.ok)throw Error('journal');
      const data=await r.json();windows=data.windows;host=data.host;connected=true;picker();draw();
    } catch {connected=false;draw();}
    setTimeout(poll,document.hidden?2500:600);
  }
  $('picker').addEventListener('change',draw);
  window.addEventListener('energy-language-change',()=>{setFormatters();picker();draw();});
  setFormatters();poll();
})();

// The header follows the pointer independently of market polling.
(() => {
  const optic = document.querySelector('.energy-optics');
  const header = document.querySelector('.masthead');
  if (!optic || !header) return;
  const motion = matchMedia('(min-width:800px) and (prefers-reduced-motion:no-preference) and (hover:hover) and (pointer:fine)');
  function aim(event) {
    const rect = header.getBoundingClientRect();
    const relativeY = (event.clientY - rect.top) / Math.max(1, rect.height);
    const angle = Math.min(1, Math.max(-1, relativeY * 2 - 1));
    optic.style.setProperty('--energy-beam-angle', (angle * 3.6).toFixed(2) + 'deg');
    optic.style.setProperty('--energy-fan-angle', (-angle * 2.8).toFixed(2) + 'deg');
  }
  function center() {
    optic.style.removeProperty('--energy-beam-angle');
    optic.style.removeProperty('--energy-fan-angle');
  }
  function sync() {
    header.removeEventListener('pointermove', aim);
    header.removeEventListener('pointerleave', center);
    center();
    optic.toggleAttribute('data-paused', document.hidden);
    if (motion.matches && !document.hidden) {
      header.addEventListener('pointermove', aim, {passive:true});
      header.addEventListener('pointerleave', center);
    }
  }
  motion.addEventListener('change', sync);
  document.addEventListener('visibilitychange', sync);
  sync();
})();
