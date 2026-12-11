(() => {
  'use strict';
  const codes = ['en','zh','ru','de','fr','pt'];
  const storageKey = 'rust-bot-energy.language';
  let current = 'en';
  try {
    const saved = (localStorage.getItem(storageKey) || '').toLowerCase().split('-')[0];
    if (codes.includes(saved)) current = saved;
  } catch { /* The English default also works when storage is disabled. */ }
  const labels = {
    "skip": ["Select a window","选择观测窗口","К выбору окна","Zum Zeitfenster","Choisir une fenêtre","Selecionar janela"],
    "context": ["Solana arbitrage","Solana 套利","Арбитраж Solana","Solana-Arbitrage","Arbitrage sur Solana","Arbitragem na Solana"],
    "language": ["Interface language","界面语言","Язык интерфейса","Sprache der Oberfläche","Langue de l’interface","Idioma da interface"],
    "walletSection": ["Wallet and session","钱包和会话","Кошелёк и состояние окна","Wallet und Sitzung","Portefeuille et session","Carteira e sessão"],
    "wallet": ["Wallet balance","钱包余额","Баланс кошелька","Wallet-Guthaben","Solde du portefeuille","Saldo da carteira"],
    "awaitWallet": ["Awaiting an observation","等待观测数据","Ждём наблюдения","Warte auf Messdaten","En attente d’une observation","Aguardando uma observação"],
    "awaitJournal": ["Waiting for the journal","等待日志","Ждём журнал","Warte auf das Protokoll","En attente du journal","Aguardando o registro"],
    "thisServer": ["Dashboard server","面板所在服务器","Сервер этой панели","Server dieses Dashboards","Serveur du tableau de bord","Servidor deste painel"],
    "disk": ["Disk used","磁盘使用率","Диск занят","Datenträger belegt","Disque utilisé","Disco usado"],
    "freeSpace": ["Free space","可用空间","Свободно","Freier Speicher","Espace libre","Espaço livre"],
    "windowDecisions": ["Decisions in window","窗口内的决策","Решения за окно","Entscheidungen im Zeitfenster","Décisions de la fenêtre","Decisões na janela"],
    "loading": ["Loading journal…","正在加载日志…","Загрузка журнала…","Protokoll wird geladen…","Chargement du journal…","Carregando o registro…"],
    "window": ["Observation window","观测窗口","Окно наблюдения","Beobachtungsfenster","Fenêtre d’observation","Janela de observação"],
    "latest": ["Latest window","最新窗口","Последнее окно","Letztes Zeitfenster","Dernière fenêtre","Última janela"],
    "observed": ["Observations","观测数","Наблюдения","Beobachtungen","Observations","Observações"],
    "quoted": ["Quoted","已报价","С котировкой","Mit Kursberechnung","Avec cotation","Com cotação"],
    "positive": ["Positive after costs","扣费后为正","Плюс после расходов","Positiv nach Kosten","Positives après frais","Positivas após custos"],
    "unknown": ["Net uncalculated","未计算净额","Без расчёта net","Netto ungeklärt","Résultat net inconnu","Sem cálculo líquido"],
    "latency": ["Latency · p50 / p95","延迟 · p50 / p95","Задержка · p50 / p95","Latenz · p50 / p95","Latence · p50 / p95","Latência · p50 / p95"],
    "recentMeasures": ["Recent measurements","最近测量","Последние замеры","Letzte Messungen","Dernières mesures","Últimas medições"],
    "chart": ["Recent measurement durations","最近测量的耗时","Длительность последних измерений","Dauer der letzten Messungen","Durée des dernières mesures","Duração das últimas medições"],
    "routeStats": ["Route calculations","路径计算","Расчёты по маршрутам","Routenberechnungen","Calculs par parcours","Cálculos por rota"],
    "route": ["Route","路径","Маршрут","Route","Parcours","Rota"],
    "positiveShort": ["Positive","正净额","В плюсе","Positiv","Positives","Positivas"],
    "two": ["2 pools","2 个池","2 пула","2 Pools","2 pools","2 pools"],
    "three": ["3 pools","3 个池","3 пула","3 Pools","3 pools","3 pools"],
    "feed": ["Decision feed","决策记录","Лента решений","Entscheidungsverlauf","Fil des décisions","Fluxo de decisões"],
    "recentDecisions": ["Recent decisions","最近决策","Последние решения","Letzte Entscheidungen","Dernières décisions","Decisões recentes"],
    "eventTime": ["Observation UTC / slot","观测时间 UTC / 槽位","Наблюдение UTC / слот","Beobachtung UTC / Slot","Observation UTC / slot","Observação UTC / slot"],
    "replayTime": ["Replay UTC / historical slot","回放时间 UTC / 历史槽位","Время реплея UTC / архивный слот","Replay UTC / Archiv-Slot","Relecture UTC / slot historique","Reprodução UTC / slot histórico"],
    "shortReplayTime": ["Replay UTC / slot","回放 UTC / 槽位","Реплей UTC / слот","Replay UTC / Slot","Relecture UTC / slot","Reprodução UTC / slot"],
    "shortEventTime": ["Time UTC / slot","时间 UTC / 槽位","Время UTC / слот","Zeit UTC / Slot","Heure UTC / slot","Hora UTC / slot"],
    "sessionNumber": ["Session {0}","会话 {0}","Сессия {0}","Sitzung {0}","Session {0}","Sessão {0}"],
    "entry": ["Input, SOL","投入（SOL）","Вход, SOL","Einsatz, SOL","Entrée, SOL","Entrada, SOL"],
    "quoteAmount": ["Quote, lamports","报价（lamports）","Расчёт, ламп.","Kalkulation, Lamports","Cotation, lamports","Cotação, lamports"],
    "outcome": ["Outcome","结果","Результат","Ergebnis","Résultat","Resultado"],
    "status": ["Status","状态","Статус","Status","Statut","Estado"],
    "modeReplay": ["Mainnet archive","主网存档","Архив Mainnet","Mainnet-Archiv","Archive Mainnet","Arquivo Mainnet"],
    "modeProbe": ["Network probe","网络测试","Проба сети","Netzwerktest","Test réseau","Teste da rede"],
    "modeLive": ["Live trading","实盘交易","Торговля","Live-Handel","Trading réel","Negociação real"],
    "completed": ["finished","已结束","завершено","abgeschlossen","terminée","concluída"],
    "observing": ["observing","观测中","наблюдение","aktiv","en observation","em observação"],
    "archiveExecuted": ["Executed in archive","历史执行成功","Исполнено в архиве","Im Archiv ausgeführt","Exécuté dans l’archive","Executada no histórico"],
    "archiveReverted": ["Reverted in archive","历史已回滚","Откат в архиве","Im Archiv zurückgerollt","Annulé dans l’archive","Revertida no histórico"],
    "lamports": ["lamports","lamports","ламп.","Lamports","lamports","lamports"],
    "gross": ["gross","毛额","до расходов","brutto","brut","bruto"],
    "ms": ["ms","毫秒","мс","ms","ms","ms"],
    "emptyJournal": ["Events from your journal will appear here.","此处将显示您日志中的事件。","Здесь появятся события из вашего журнала.","Hier erscheinen die Ereignisse aus Ihrem Protokoll.","Les événements de votre journal apparaîtront ici.","Os eventos do seu registro aparecerão aqui."],
    "noWallet": ["Replay uses no wallet","回放不使用钱包","Реплей без кошелька","Replay ohne Wallet","Relecture sans portefeuille","Reprodução sem carteira"],
    "walletObserved": ["Balance from the journal","来自日志的余额","Баланс по журналу","Guthaben laut Protokoll","Solde relevé dans le journal","Saldo registrado no diário"],
    "noBalance": ["Balance not measured","尚未测量余额","Баланс ещё не измерен","Guthaben noch nicht gemessen","Solde pas encore mesuré","Saldo ainda não medido"],
    "slot": ["Slot {0}","槽位 {0}","Слот {0}","Slot {0}","Slot {0}","Slot {0}"],
    "rowSlot": ["Slot {0}","槽位 {0}","Слот {0}","Slot {0}","Slot {0}","Slot {0}"],
    "replayLatency": ["Leg calculation · p50 / p95","每条路径各步计算耗时 · p50 / p95","Расчёт ног · p50 / p95","Swap-Berechnung · p50 / p95","Calcul des swaps · p50 / p95","Cálculo das etapas · p50 / p95"],
    "liveLatency": ["Frame → POST · p50 / p95","帧 → POST · p50 / p95","Кадр → POST · p50 / p95","Frame → POST · p50 / p95","Trame → POST · p50 / p95","Quadro → POST · p50 / p95"],
    "probeLatency": ["Probe duration · p50 / p95","测试耗时 · p50 / p95","Замер пробы · p50 / p95","Testdauer · p50 / p95","Durée du test · p50 / p95","Duração do teste · p50 / p95"],
    "waitRoute": ["Waiting for route data.","等待路径数据。","Ждём данные для оценки маршрута.","Warte auf Routendaten.","En attente des données du parcours.","Aguardando dados da rota."],
    "waitDecisions": ["No decisions yet.","暂无决策。","Решения ещё не поступили.","Bisher keine Entscheidungen.","Aucune décision pour le moment.","Ainda não há decisões."],
    "shown": ["Showing {0} of {1}","显示 {0} 条，共 {1} 条","Показано {0} из {1}","{0} von {1} angezeigt","{0} affichées sur {1}","Exibindo {0} de {1}"],
    "disconnected": ["Journal unavailable","无法连接日志","Связь с журналом прервана","Protokoll nicht erreichbar","Journal inaccessible","Registro indisponível"],
    "publicMessage": ["Public message","公共消息","Публичное сообщение","Öffentliche Nachricht","Message public","Mensagem pública"],
    "simPassed": ["simulation passed","模拟通过","симуляция прошла","Simulation erfolgreich","simulation réussie","simulação bem-sucedida"],
    "simError": ["simulation error {0}","模拟错误 {0}","ошибка симуляции {0}","Simulationsfehler {0}","erreur de simulation {0}","erro na simulação {0}"],
    "archiveReplay": ["Replaying the archive","正在回放存档","Воспроизведение архива","Archiv wird abgespielt","Relecture de l’archive","Reproduzindo o arquivo"],
    "quoteExact": ["Quote matches the archive","报价与存档一致","Котировка воспроизведена","Kurs stimmt mit dem Archiv überein","Cotation reproduite","Cotação reproduzida"],
    "quoteMismatch": ["Quote differs from the archive","报价与存档不符","Расхождение с архивной котировкой","Abweichung vom Archivkurs","Écart avec la cotation archivée","Diferença em relação à cotação arquivada"],
    "adaptive": ["Skipped · Orca adaptive fee","已跳过 · Orca 动态费率","Пропущено · адаптивная комиссия Orca","Übersprungen · adaptive Orca-Gebühr","Ignoré · frais adaptatifs Orca","Ignorada · taxa adaptativa da Orca"],
    "quoteUnavailable": ["Quote unavailable","无法报价","Котировка недоступна","Kurs nicht verfügbar","Cotation indisponible","Cotação indisponível"],
    "archiveSummary": ["Archive matches {0}/{1} · Orca adaptive fee skips {2}","存档匹配 {0}/{1} · Orca 动态费率跳过 {2} 条","Совпало с архивом {0}/{1} · пропущено для Orca с адаптивной комиссией {2}","Archivtreffer {0}/{1} · wegen adaptiver Orca-Gebühr übersprungen {2}","Concordances avec l’archive {0}/{1} · frais adaptatifs Orca exclus {2}","Cotações coincidentes {0}/{1} · ignoradas por taxa adaptativa da Orca {2}"],
    "probing": ["Observing public Mainnet RPC","正在观测主网公共 RPC","Наблюдение за публичным RPC Mainnet","Öffentlicher Mainnet-RPC wird beobachtet","Observation du RPC public Mainnet","Observando o RPC público da Mainnet"],
    "probeQuote": ["Finalized account quote · network fee and tip unset","已最终确认的账户报价 · 未设网络费和小费","Котировка финализированных счетов · комиссия сети и чаевые ещё не рассчитаны","Kurs aus finalisierten Konten · Netzwerkgebühr und Trinkgeld offen","Cotation des comptes finalisés · frais réseau et pourboire non fixés","Cotação das contas finalizadas · taxa de rede e gorjeta pendentes"],
    "publicControl": ["Control simulation of a public pool message","池公共消息的对照模拟","Контрольная симуляция публичного сообщения по пулу","Kontrollsimulation einer öffentlichen Poolnachricht","Simulation témoin d’un message public du pool","Simulação de controle de uma mensagem pública do pool"],
    "routePassed": ["Own route simulation passed","自建路径模拟通过","Симуляция своего маршрута прошла","Simulation der eigenen Route erfolgreich","Simulation du parcours propre réussie","Simulação da rota própria concluída"],
    "routeSimError": ["Own route simulation returned an error","自建路径模拟返回错误","Симуляция своего маршрута вернула ошибку","Fehler bei der Simulation der eigenen Route","Erreur de simulation du parcours propre","Erro na simulação da rota própria"],
    "simUnconfirmed": ["RPC did not confirm the own route simulation","RPC 未确认自建路径模拟结果","RPC не подтвердил симуляцию своего маршрута","RPC bestätigt die Simulation der eigenen Route nicht","Le RPC n’a pas confirmé la simulation du parcours propre","O RPC não confirmou a simulação da rota própria"],
    "controlUnavailable": ["Control simulation unavailable","对照模拟不可用","Контрольная симуляция недоступна","Kontrollsimulation nicht verfügbar","Simulation témoin indisponible","Simulação de controle indisponível"],
    "noQuote": ["No complete quote","无完整报价","Нет полной котировки","Kein vollständiger Kurs","Aucune cotation complète","Sem cotação completa"],
    "bankTimeout": ["Timed out waiting for a full bank","等待完整状态快照超时","Истёк срок ожидания полного банка","Zeitüberschreitung beim Warten auf vollständigen Bankzustand","Délai dépassé pour l’état complet de la banque","Tempo esgotado ao aguardar o estado completo"],
    "routeUnavailable": ["Could not build or simulate own route","无法构建或模拟自建路径","Не удалось собрать или проверить свой маршрут","Eigene Route konnte nicht erstellt oder simuliert werden","Impossible de construire ou de simuler le parcours propre","Falha ao montar ou simular a rota própria"],
    "routeTimeout": ["Own route simulation timed out","自建路径校验超时","Истёк срок проверки своего маршрута","Zeitüberschreitung bei der Prüfung der eigenen Route","Délai de vérification du parcours dépassé","Tempo de verificação da rota esgotado"],
    "probeSummary": ["Finished · {0} complete quotes","已结束 · {0} 条完整报价","Завершено · полных котировок {0}","Abgeschlossen · {0} vollständige Kurse","Terminé · {0} cotations complètes","Concluído · {0} cotações completas"],
    "streamConnected": ["Stream connected","数据流已连接","Поток подключён","Datenstrom verbunden","Flux connecté","Fluxo conectado"],
    "engineStopped": ["Window finished","窗口已结束","Окно завершено","Zeitfenster beendet","Fenêtre terminée","Janela concluída"],
    "telemetry": ["Receiving telemetry","正在接收遥测数据","Поступает телеметрия","Telemetrie wird empfangen","Réception des mesures","Recebendo telemetria"],
    "post": ["POST started","开始 POST","Начало POST","POST gestartet","Début du POST","POST iniciado"],
    "ack": ["Delivery acknowledged","已收到送达回执","Получен ACK доставки","Zustellung bestätigt","Réception confirmée","Recebimento confirmado"],
    "revert": ["Reverted in block","区块内回滚","Откат в блоке","Im Block zurückgerollt","Annulé dans le bloc","Revertida no bloco"],
    "executed": ["Executed in block","已在区块中执行","Исполнено в блоке","Im Block ausgeführt","Exécuté dans le bloc","Executada no bloco"],
    "expired": ["Expired","已过期","Истекло","Abgelaufen","Expiré","Expirou"],
    "checking": ["Checking signature","正在核对签名","Сверка подписи","Signatur wird geprüft","Vérification de la signature","Verificando a assinatura"],
    "hotRejected": ["Latency exceeded limit","延迟超限","Задержка выше лимита","Latenz über dem Limit","Latence supérieure à la limite","Latência acima do limite"],
    "blocked": ["Packet rejected","数据包被拒绝","Пакет отклонён","Paket abgelehnt","Paquet rejeté","Pacote rejeitado"]
  };
  // Keep archived journals readable in all interface languages.
  const journalLabels = new Map([
    ['Quote from finalized accounts. Message fee and tip are unset.','probeQuote'],
    ['Route simulation passed','routePassed'], ['Route simulation returned an error','routeSimError'],
    ['Route simulation timed out','routeTimeout'],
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
    ['Could not build or simulate the route: ', 'routeUnavailable'],
    ['RPC did not confirm the route simulation: ', 'simUnconfirmed'],
    ['Window finished · ', 'engineStopped'], ['Quote unavailable: ', 'quoteUnavailable'],
    ['Control simulation unavailable: ', 'controlUnavailable'], ['No complete quote: ', 'noQuote'],
    ['Котировка недоступна: ', 'quoteUnavailable'],
    ['RPC не подтвердил результат симуляции собственного маршрута: ', 'simUnconfirmed'],
    ['Контрольная симуляция недоступна: ', 'controlUnavailable'],
    ['Нет полной котировки: ', 'noQuote'],
    ['Не удалось собрать или проверить собственный маршрут: ', 'routeUnavailable'],
    ['Окно завершено · ', 'engineStopped']
  ];
  for (const key of new Set(journalLabels.values())) journalLabels.set(labels[key][0], key);

  function journalStatus(raw, formatNumber) {
    if (!raw) return '';
    const key = journalLabels.get(raw);
    if (key) return t(key);
    const replay = /^Совпало с архивом (\d+)\/(\d+)\. Пропущено для Orca с адаптивной комиссией: (\d+)\.$/.exec(raw);
    if (replay) return t('archiveSummary', ...replay.slice(1).map(formatNumber));
    const probe = /^(?:Complete quotes: |Завершено\. Полных котировок: )(\d+)$/.exec(raw);
    if (probe) return t('probeSummary', formatNumber(probe[1]));
    for (const [prefix, label] of statusPrefixes) {
      if (raw.startsWith(prefix)) return [t(label),raw.slice(prefix.length)].filter(Boolean).join(' · ');
    }
    return raw; // Preserve diagnostics from unrecognized or newer producers.
  }
  function t(key, ...args) {
    const row = labels[key];
    if (!row) throw new Error('Unknown label: ' + key);
    return row[codes.indexOf(current)].replace(/\{(\d+)\}/g, (_, i) => String(args[Number(i)]));
  }
  function apply(lang) {
    if (!codes.includes(lang)) return;
    current = lang;
    document.documentElement.lang = current === 'zh' ? 'zh-Hans' : current;
    const picker = document.getElementById('energy-language');
    picker.value = current;
    if (typeof Intl.DisplayNames === 'function') {
      const languageNames = new Intl.DisplayNames([document.documentElement.lang], {type:'language'});
      for (const option of picker.options) option.textContent = languageNames.of(option.value);
    }
    document.querySelectorAll('[data-msg]').forEach(el => {el.textContent = t(el.dataset.msg);});
    document.querySelectorAll('[data-aria]').forEach(el => {el.setAttribute('aria-label', t(el.dataset.aria));});
  }
  apply(current);
  document.getElementById('energy-language').addEventListener('change', event => {
    apply(event.target.value);
    try { localStorage.setItem(storageKey, current); } catch { /* Selection still applies to this page. */ }
    window.dispatchEvent(new Event('energy-language-change'));
  });
  window.energyI18n = {t, journalStatus, get locale() { return document.documentElement.lang; }};
})();
