  // Shared MCP Connection & QR helpers (consumed by both Desktop and Web shells)
  let _rhmMcpState = null;
  let _rhmRevealToken = false;
  let _rhmQrMode = 'url';
  let _rhmLastInlineQrSvg = null;
  let _rhmLastModalQrSvg = null;
  let _rhmCustomQrTarget = null;
  let _rhmActiveConnectClient = 'gemini';

  function _rhmT(key) {
    if (typeof t === 'function') return t(key);
    return key;
  }

  function _rhmToast(msg) {
    if (typeof showToast === 'function') showToast(msg);
  }

  function _rhmCopy(label, text) {
    if (!text) return;
    if (typeof copyWithFeedback === 'function') {
      copyWithFeedback(label, text);
      return;
    }
    if (typeof copyTextWeb === 'function') {
      copyTextWeb(text);
    } else if (navigator.clipboard && typeof navigator.clipboard.writeText === 'function') {
      navigator.clipboard.writeText(text).catch(function () {});
    }
    _rhmToast(label + _rhmT('toastCopiedSuffix'));
  }

  function _rhmNormalizeMcpState(raw) {
    const src = raw || _rhmMcpState || (typeof state !== 'undefined' ? state : (typeof appState !== 'undefined' ? appState : null));
    if (!src) return null;
    const noAuth = Boolean(src.no_auth !== undefined ? src.no_auth : src.noAuth);
    const hasCredsReady = src.credentials_ready !== undefined;
    const visible = src.visible !== undefined
      ? Boolean(src.visible)
      : (hasCredsReady ? (Boolean(src.credentials_ready) && src.status !== 'stopped') : Boolean(src.authenticated));
    const token = noAuth ? '' : (src.token || '');
    const authMode = src.auth_mode || src.authMode || (noAuth ? 'no-auth' : 'bearer');
    const canRegenerate = src.can_regenerate !== undefined
      ? Boolean(src.can_regenerate)
      : (src.canRegenerate !== undefined ? Boolean(src.canRegenerate) : (typeof send === 'function'));
    return {
      visible: visible,
      noAuth: noAuth,
      authMode: authMode,
      mcpEndpoint: src.mcp_endpoint || src.mcpEndpoint || '',
      token: token,
      clientConfigJson: src.client_config_json || src.clientConfigJson || '',
      qrUrlSvg: src.qr_url_svg || src.qr_svg || src.qrUrlSvg || src.qrSvg || '',
      qrJsonSvg: src.qr_json_svg || src.qrJsonSvg || '',
      canRegenerate: canRegenerate
    };
  }

  function renderToken() {
    const s = _rhmNormalizeMcpState();
    if (!s) return;
    const tokenEl = document.getElementById('tokenText');
    const revealBtn = document.getElementById('btnRevealToken');
    const copyBtn = document.getElementById('btnCopyToken');
    if (!tokenEl || !revealBtn || !copyBtn) return;
    if (!s.token) {
      tokenEl.textContent = _rhmT('tokenDisabled');
      revealBtn.textContent = _rhmT('reveal');
      revealBtn.disabled = true;
      copyBtn.disabled = true;
    } else {
      revealBtn.disabled = false;
      copyBtn.disabled = false;
      tokenEl.textContent = _rhmRevealToken ? s.token : '•'.repeat(28);
      revealBtn.textContent = _rhmRevealToken ? _rhmT('hide') : _rhmT('reveal');
    }
  }
  window.renderToken = renderToken;

  function renderQrModal() {
    const titleEl = document.getElementById('qrModalTitle');
    const svgBox = document.getElementById('modalQrSvg');
    const payloadBox = document.getElementById('modalPayload');
    const modeSwitch = document.getElementById('qrModeSwitch');
    const btnUrl = document.getElementById('qrModeUrl');
    const btnJson = document.getElementById('qrModeJson');

    let qrUrlSvg = '';
    let qrJsonSvg = '';
    let mcpEndpoint = '';
    let clientConfigJson = '';
    let modalTitle = _rhmT('qrModalTitle');

    if (_rhmCustomQrTarget) {
      qrUrlSvg = _rhmCustomQrTarget.url_svg || '';
      qrJsonSvg = _rhmCustomQrTarget.json_svg || '';
      mcpEndpoint = _rhmCustomQrTarget.url || _rhmCustomQrTarget.endpoint_url || '';
      clientConfigJson = _rhmCustomQrTarget.json || '';
      modalTitle = (_rhmCustomQrTarget.name || _rhmCustomQrTarget.id || 'MCP') + ' — QR';
    } else {
      const s = _rhmNormalizeMcpState();
      if (!s) return;
      qrUrlSvg = s.qrUrlSvg || '';
      qrJsonSvg = s.qrJsonSvg || '';
      mcpEndpoint = s.mcpEndpoint || '';
      clientConfigJson = s.clientConfigJson || '';
    }

    if (titleEl && modalTitle && modalTitle !== 'qrModalTitle') {
      titleEl.textContent = modalTitle;
    }

    const hasJsonQr = Boolean(qrJsonSvg);
    if (modeSwitch) {
      modeSwitch.classList.toggle('hidden', !hasJsonQr);
    }
    if (!hasJsonQr && _rhmQrMode !== 'url') {
      _rhmQrMode = 'url';
    }
    if (btnUrl) btnUrl.classList.toggle('active', _rhmQrMode === 'url');
    if (btnJson) btnJson.classList.toggle('active', _rhmQrMode === 'json');

    const nextModalSvg = _rhmQrMode === 'url' ? qrUrlSvg : qrJsonSvg;
    if (svgBox && nextModalSvg !== _rhmLastModalQrSvg) {
      _rhmLastModalQrSvg = nextModalSvg;
      svgBox.innerHTML = nextModalSvg;
    }
    if (payloadBox) {
      payloadBox.textContent = _rhmQrMode === 'url' ? mcpEndpoint : clientConfigJson;
    }
  }
  window.renderQrModal = renderQrModal;

  function renderMcpCredentials(rawState) {
    const s = _rhmNormalizeMcpState(rawState);
    if (!s) return;
    _rhmMcpState = s;

    const mcpCard = document.getElementById('mcpCredentialsCard');
    if (!mcpCard) return;
    mcpCard.classList.toggle('hidden', !s.visible);

    const regenBtn = document.getElementById('btnRegenerateToken');
    if (regenBtn) {
      regenBtn.classList.toggle('hidden', !s.canRegenerate);
    }

    if (!s.visible) {
      closeQrModal();
      closeConnectModal();
      return;
    }

    const authBadge = document.getElementById('authModeBadge');
    if (authBadge) {
      authBadge.textContent = s.authMode === 'no-auth' ? _rhmT('authModeNoAuth') : _rhmT('authModeBearer');
    }
    const endpointEl = document.getElementById('mcpEndpointText');
    if (endpointEl) {
      endpointEl.textContent = s.mcpEndpoint || '';
    }
    renderToken();

    const inlineQrEl = document.getElementById('inlineQrSvg');
    if (inlineQrEl && s.qrUrlSvg !== _rhmLastInlineQrSvg) {
      _rhmLastInlineQrSvg = s.qrUrlSvg;
      inlineQrEl.innerHTML = s.qrUrlSvg;
    }

    const modalEl = document.getElementById('qrModal');
    if (modalEl && !modalEl.classList.contains('hidden')) {
      renderQrModal();
    }

    const connectEl = document.getElementById('connectModal');
    if (connectEl && !connectEl.classList.contains('hidden')) {
      updateConnectModalContent();
    }
  }
  window.renderMcpCredentials = renderMcpCredentials;

  function toggleRevealToken() {
    _rhmRevealToken = !_rhmRevealToken;
    renderToken();
  }
  window.toggleRevealToken = toggleRevealToken;

  function copyEndpoint() {
    const s = _rhmNormalizeMcpState();
    if (!s) return;
    _rhmCopy(_rhmT('labelMcpEndpoint'), s.mcpEndpoint);
  }
  window.copyEndpoint = copyEndpoint;

  function copyToken() {
    const s = _rhmNormalizeMcpState();
    if (!s || !s.token) return;
    _rhmCopy(_rhmT('labelBearerToken'), s.token);
  }
  window.copyToken = copyToken;

  function copyClientJson() {
    const s = _rhmNormalizeMcpState();
    if (!s) return;
    _rhmCopy(_rhmT('labelClientJson'), s.clientConfigJson);
  }
  window.copyClientJson = copyClientJson;

  function onRegenerateToken() {
    if (typeof send === 'function') {
      send({ cmd: 'regenerate_token' });
    }
  }
  window.onRegenerateToken = onRegenerateToken;

  let _rhmQrOriginEl = null;
  let _rhmQrAnims = [];

  function _rhmCancelQrAnims() {
    while (_rhmQrAnims.length) {
      try { _rhmQrAnims.pop().cancel(); } catch (_) {}
    }
  }

  function _rhmReducedMotion() {
    try {
      return !!(window.matchMedia && window.matchMedia('(prefers-reduced-motion: reduce)').matches);
    } catch (_) {
      return false;
    }
  }

  function _rhmComputeQrFlip(dialogEl, originEl) {
    if (!dialogEl) return null;
    const dst = dialogEl.getBoundingClientRect();
    if (!dst.width || !dst.height) return null;
    if (originEl && document.body.contains(originEl)) {
      const src = originEl.getBoundingClientRect();
      if (src.width > 0 && src.height > 0) {
        const dx = (src.left + src.width / 2) - (dst.left + dst.width / 2);
        const dy = (src.top + src.height / 2) - (dst.top + dst.height / 2);
        const sx = Math.max(0.16, Math.min(0.9, src.width / dst.width));
        const sy = Math.max(0.16, Math.min(0.9, src.height / dst.height));
        return { dx, dy, sx, sy };
      }
    }
    return { dx: 0, dy: 28, sx: 0.84, sy: 0.84 };
  }

  function _rhmAnimateQrOpen(modal, originEl) {
    const dialog = modal.querySelector('.modal');
    if (!dialog || _rhmReducedMotion() || typeof dialog.animate !== 'function') return;
    _rhmCancelQrAnims();
    modal.style.pointerEvents = '';
    const flip = _rhmComputeQrFlip(dialog, originEl);
    if (!flip) return;
    const bgAnim = modal.animate(
      [{ opacity: 0 }, { opacity: 1 }],
      { duration: 260, easing: 'cubic-bezier(0.22, 1, 0.36, 1)', fill: 'none' }
    );
    const cardAnim = dialog.animate(
      [
        {
          opacity: 0.15,
          transform: `translate3d(${flip.dx}px, ${flip.dy}px, 0) scale(${flip.sx}, ${flip.sy})`
        },
        {
          offset: 0.68,
          opacity: 1,
          transform: `translate3d(${(flip.dx * -0.018).toFixed(1)}px, ${(flip.dy * -0.018).toFixed(1)}px, 0) scale(1.012, 1.012)`
        },
        {
          opacity: 1,
          transform: 'translate3d(0, 0, 0) scale(1, 1)'
        }
      ],
      { duration: 360, easing: 'cubic-bezier(0.16, 1, 0.3, 1)', fill: 'none' }
    );
    _rhmQrAnims.push(bgAnim, cardAnim);
  }

  function openQrModal() {
    const modal = document.getElementById('qrModal');
    if (!modal) return;
    _rhmCancelQrAnims();
    _rhmCustomQrTarget = null;
    _rhmLastModalQrSvg = null;
    _rhmQrOriginEl = document.getElementById('inlineQrBox');
    modal.style.pointerEvents = '';
    modal.classList.remove('hidden');
    renderQrModal();
    _rhmAnimateQrOpen(modal, _rhmQrOriginEl);
  }
  window.openQrModal = openQrModal;

  function openQrModalFor(target) {
    const modal = document.getElementById('qrModal');
    if (!modal || !target) return;
    _rhmCancelQrAnims();
    _rhmCustomQrTarget = target;
    _rhmQrMode = 'url';
    _rhmLastModalQrSvg = null;
    _rhmQrOriginEl = (document.activeElement && document.activeElement !== document.body)
      ? document.activeElement
      : document.getElementById('inlineQrBox');
    modal.style.pointerEvents = '';
    modal.classList.remove('hidden');
    renderQrModal();
    _rhmAnimateQrOpen(modal, _rhmQrOriginEl);
  }
  window.openQrModalFor = openQrModalFor;

  function closeQrModal() {
    const modal = document.getElementById('qrModal');
    if (!modal || modal.classList.contains('hidden')) {
      _rhmCustomQrTarget = null;
      _rhmLastModalQrSvg = null;
      return;
    }
    const dialog = modal.querySelector('.modal');
    if (!dialog || _rhmReducedMotion() || typeof dialog.animate !== 'function') {
      _rhmCancelQrAnims();
      _rhmCustomQrTarget = null;
      _rhmLastModalQrSvg = null;
      modal.classList.add('hidden');
      return;
    }
    _rhmCancelQrAnims();
    modal.style.pointerEvents = 'none';
    const origin = (_rhmQrOriginEl && document.body.contains(_rhmQrOriginEl))
      ? _rhmQrOriginEl
      : document.getElementById('inlineQrBox');
    const flip = _rhmComputeQrFlip(dialog, origin) || { dx: 0, dy: 28, sx: 0.84, sy: 0.84 };
    const bgAnim = modal.animate(
      [{ opacity: 1 }, { opacity: 0 }],
      { duration: 240, easing: 'cubic-bezier(0.4, 0, 1, 1)', fill: 'forwards' }
    );
    const cardAnim = dialog.animate(
      [
        { opacity: 1, transform: 'translate3d(0, 0, 0) scale(1, 1)' },
        {
          opacity: 0,
          transform: `translate3d(${flip.dx}px, ${flip.dy}px, 0) scale(${flip.sx}, ${flip.sy})`
        }
      ],
      { duration: 260, easing: 'cubic-bezier(0.32, 0, 0.67, 0)', fill: 'forwards' }
    );
    _rhmQrAnims.push(bgAnim, cardAnim);
    cardAnim.onfinish = function () {
      _rhmCancelQrAnims();
      _rhmCustomQrTarget = null;
      _rhmLastModalQrSvg = null;
      modal.classList.add('hidden');
      modal.style.pointerEvents = '';
    };
  }
  window.closeQrModal = closeQrModal;

  function setQrMode(mode) {
    _rhmQrMode = mode === 'json' ? 'json' : 'url';
    renderQrModal();
  }
  window.setQrMode = setQrMode;

  function copyModalPayload() {
    if (_rhmCustomQrTarget) {
      if (_rhmQrMode === 'url') {
        _rhmCopy(_rhmT('labelMcpUrl'), _rhmCustomQrTarget.url || _rhmCustomQrTarget.endpoint_url || '');
      } else {
        _rhmCopy(_rhmT('labelClientJsonShort'), _rhmCustomQrTarget.json || '');
      }
      return;
    }
    const s = _rhmNormalizeMcpState();
    if (!s) return;
    if (_rhmQrMode === 'url') {
      _rhmCopy(_rhmT('labelMcpUrl'), s.mcpEndpoint);
    } else {
      _rhmCopy(_rhmT('labelClientJsonShort'), s.clientConfigJson);
    }
  }
  window.copyModalPayload = copyModalPayload;

  function _rhmNormalizeConnectState() {
    if (typeof appState !== 'undefined' && appState) {
      let base = String(appState.baseUrl || window.location.origin).replace(/\/+$/, '');
      if (
        typeof window !== 'undefined' &&
        window.location &&
        window.location.protocol === 'https:' &&
        base.toLowerCase() === ('http://' + window.location.host).toLowerCase()
      ) {
        base = 'https://' + window.location.host;
      }
      return {
        base,
        serverName: appState.serverName || 'remote-harness',
        twoFactor: Boolean(appState.twoFactorEnabled),
        noAuth: Boolean(appState.noAuth),
        token: appState.token || ''
      };
    }
    if (typeof state !== 'undefined' && state) {
      const baseRaw = state.mcp_base_url
        ? String(state.mcp_base_url).replace(/\/mcp\/?$/, '')
        : (state.public_url || state.local_url || '');
      return {
        base: String(baseRaw).replace(/\/+$/, ''),
        serverName: state.node_name || 'remote-harness',
        twoFactor: Boolean(state.two_factor_enabled),
        noAuth: Boolean(state.no_auth),
        token: state.token || ''
      };
    }
    return null;
  }

  function _rhmBindConnectLinks() {
    const modal = document.getElementById('connectModal');
    if (!modal || modal._rhmLinksBound) return;
    modal._rhmLinksBound = true;
    modal.addEventListener('click', function (e) {
      const link = e.target && e.target.closest ? e.target.closest('a[href]') : null;
      if (!link) return;
      const href = link.getAttribute('href') || '';
      if ((href.startsWith('https://') || href.startsWith('http://')) && typeof send === 'function') {
        e.preventDefault();
        send({ cmd: 'open_url', url: href });
      }
    });
  }

  function renderConnectSteps() {
    _rhmBindConnectLinks();
    const pairs = [
      ['stepsGemini', 'stepsGemini'],
      ['stepsChatgpt', 'stepsChatgpt'],
      ['stepsClaude', 'stepsClaude'],
      ['stepsCursor', 'stepsCursor']
    ];
    for (let i = 0; i < pairs.length; i++) {
      const id = pairs[i][0];
      const key = pairs[i][1];
      const ol = document.getElementById(id);
      const items = _rhmT(key);
      if (ol && Array.isArray(items)) {
        ol.innerHTML = items.map(function (s) { return '<li>' + s + '</li>'; }).join('');
      }
    }
  }
  window.renderConnectSteps = renderConnectSteps;

  function updateConnectModalContent() {
    const cs = _rhmNormalizeConnectState();
    if (!cs) return;
    const base = cs.base;
    const twoFa = cs.twoFactor;
    const noAuth = cs.noAuth;
    const tokenPart = noAuth ? '' : (twoFa ? '<token>:<password>' : (cs.token || '<token>'));
    const httpUrl = noAuth ? (base + '/mcp') : (base + '/mcp?token=' + tokenPart);
    const sseUrl = noAuth ? (base + '/sse') : (base + '/sse?token=' + tokenPart);

    const notice = document.getElementById('connect2faNotice');
    if (notice) notice.classList.toggle('hidden', !twoFa);

    const setVal = function (id, v) {
      const el = document.getElementById(id);
      if (el) el.value = v;
    };
    const setText = function (id, v) {
      const el = document.getElementById(id);
      if (el) el.textContent = v;
    };

    setVal('connectGeminiUrl', httpUrl);
    setVal('connectChatgptUrl', httpUrl);
    setVal('connectClaudeUrl', httpUrl);
    setVal('connectRawHttp', httpUrl);
    setVal('connectRawSse', sseUrl);

    const serverKey = (cs.serverName || 'remote-harness').toLowerCase().replace(/[^a-z0-9_-]+/g, '-') || 'remote-harness';
    const headersObj = {};
    if (!noAuth) {
      headersObj['Authorization'] = 'Bearer ' + tokenPart;
    }
    if (twoFa) {
      headersObj['X-RHM-Password'] = '<password>';
    }

    const claudeObj = { mcpServers: {} };
    claudeObj.mcpServers[serverKey] = {
      url: httpUrl,
      headers: Object.keys(headersObj).length ? headersObj : undefined
    };
    const cursorObj = { mcpServers: {} };
    cursorObj.mcpServers[serverKey] = {
      url: httpUrl,
      transport: 'streamable-http',
      headers: Object.keys(headersObj).length ? headersObj : undefined
    };
    const rawObj = {
      server: cs.serverName,
      streamable_http: httpUrl,
      sse: sseUrl,
      health: base + '/health',
      headers: Object.keys(headersObj).length ? headersObj : undefined
    };

    setText('connectClaudeJson', JSON.stringify(claudeObj, null, 2));
    setText('connectCursorJson', JSON.stringify(cursorObj, null, 2));
    setText('connectRawJson', JSON.stringify(rawObj, null, 2));
  }
  window.updateConnectModalContent = updateConnectModalContent;

  function openConnectModal() {
    renderConnectSteps();
    updateConnectModalContent();
    const modal = document.getElementById('connectModal');
    if (modal) modal.classList.remove('hidden');
  }
  window.openConnectModal = openConnectModal;

  function closeConnectModal() {
    const modal = document.getElementById('connectModal');
    if (modal) modal.classList.add('hidden');
  }
  window.closeConnectModal = closeConnectModal;

  function onModalBackdropClick(e) {
    if (e.target && e.target.id === 'connectModal') {
      closeConnectModal();
    }
  }
  window.onModalBackdropClick = onModalBackdropClick;

  function switchConnectClient(client) {
    _rhmActiveConnectClient = client;
    document.querySelectorAll('.client-tab').forEach(function (btn) {
      btn.classList.toggle('active', btn.getAttribute('data-client') === client);
    });
    ['gemini', 'chatgpt', 'claude', 'cursor', 'raw'].forEach(function (name) {
      const panel = document.getElementById('connect-panel-' + name);
      if (panel) panel.classList.toggle('hidden', name !== client);
    });
  }
  window.switchConnectClient = switchConnectClient;

  function copyById(id, btn) {
    const el = document.getElementById(id);
    if (!el) return;
    const text = el.value !== undefined ? el.value : el.textContent;
    if (typeof send === 'function') {
      send({ cmd: 'copy_text', label: '', text: text });
    } else if (typeof copyTextWeb === 'function') {
      copyTextWeb(text);
    } else if (navigator.clipboard && typeof navigator.clipboard.writeText === 'function') {
      navigator.clipboard.writeText(text).catch(function () {});
    }
    if (btn) {
      const copiedLabel = _rhmT('btnCopied');
      const copyLabel = _rhmT('btnCopy');
      btn.textContent = copiedLabel === 'btnCopied' ? _rhmT('copy') : copiedLabel;
      if (btn._ct) clearTimeout(btn._ct);
      btn._ct = setTimeout(function () {
        btn.textContent = copyLabel === 'btnCopy' ? _rhmT('copy') : copyLabel;
      }, 1500);
    }
  }
  window.copyById = copyById;

  // Shared Telegram-style bottom update bar
  window._rhmLastUpdateState = null;

  const _RHM_UPDATE_ICONS = {
    download: '<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M8 2.5v7.5"/><path d="M4.75 7.25 8 10.5l3.25-3.25"/><path d="M3 13h10"/></svg>',
    spinner: '<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round"><circle cx="8" cy="8" r="5.5" stroke-opacity="0.28"/><path d="M8 2.5a5.5 5.5 0 0 1 5.5 5.5"/></svg>',
    restart: '<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M13 8a5 5 0 1 1-1.35-3.42"/><path d="M13 2.5v2.75h-2.75"/></svg>',
    error: '<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="8" cy="8" r="5.75"/><path d="M8 5.1v3.4"/><circle cx="8" cy="11.1" r="0.6" fill="currentColor" stroke="none"/></svg>'
  };

  function _rhmGetUpdateLang() {
    const raw = typeof currentLang === 'string'
      ? currentLang
      : (document.documentElement.lang || 'en');
    return String(raw).toLowerCase().indexOf('ru') === 0 ? 'ru' : 'en';
  }

  function _rhmFormatUpdateVersion(u) {
    const raw = u && (u.latest_version || u.available_version || u.version || u.tag || '');
    const trimmed = String(raw).trim();
    if (!trimmed) return '';
    return trimmed.charAt(0) === 'v' ? trimmed : ('v' + trimmed);
  }

  function _rhmTruncateUpdateError(msg) {
    const clean = String(msg || '').replace(/\s+/g, ' ').trim();
    if (!clean) return '';
    return clean.length > 60 ? (clean.slice(0, 57) + '…') : clean;
  }

  function renderUpdateBar(rawState) {
    const u = rawState && rawState.update
      ? rawState.update
      : (rawState && rawState.status ? rawState : null);
    window._rhmLastUpdateState = u;

    const bar = document.getElementById('updateBar');
    if (!bar) return;

    const shouldHide = !u ||
      u.status === 'idle' ||
      u.status === 'checking' ||
      (u.status === 'available' && u.asset_available === false);

    const stateClasses = [
      'is-available',
      'is-downloading',
      'is-verifying',
      'is-ready',
      'is-restarting',
      'is-error'
    ];

    if (shouldHide) {
      bar.classList.add('hidden');
      bar.disabled = false;
      for (let i = 0; i < stateClasses.length; i++) {
        bar.classList.remove(stateClasses[i]);
      }
      if (document.body) {
        document.body.classList.remove('has-update-bar');
      }
      return;
    }

    const lang = _rhmGetUpdateLang();
    const isRu = lang === 'ru';
    const ver = _rhmFormatUpdateVersion(u);
    const status = String(u.status || '');

    let stateClass = '';
    let progressPct = 0;
    let iconSvg = _RHM_UPDATE_ICONS.download;
    let spinning = false;
    let text = '';
    let meta = '';
    let disabled = false;

    if (status === 'available') {
      stateClass = 'is-available';
      iconSvg = _RHM_UPDATE_ICONS.download;
      text = isRu
        ? (ver ? ('Доступно обновление ' + ver) : 'Доступно обновление')
        : (ver ? ('Update available ' + ver) : 'Update available');
      meta = isRu ? 'Нажмите, чтобы скачать' : 'Click to download';
    } else if (status === 'downloading') {
      stateClass = 'is-downloading';
      iconSvg = _RHM_UPDATE_ICONS.spinner;
      spinning = true;
      disabled = true;

      const dlBytes = Number(u.downloaded_bytes) || 0;
      const totBytes = Number(u.total_bytes) || 0;
      if (totBytes > 0) {
        progressPct = (dlBytes / totBytes) * 100;
      } else if (typeof u.progress_pct === 'number' && isFinite(u.progress_pct)) { progressPct = u.progress_pct; } else if (typeof u.percent === 'number' && isFinite(u.percent)) {
        progressPct = u.percent;
      } else if (typeof u.progress === 'number' && isFinite(u.progress)) {
        progressPct = (u.progress > 0 && u.progress < 1) ? (u.progress * 100) : u.progress;
      }
      progressPct = Math.max(0, Math.min(100, progressPct));
      const pct = Math.round(progressPct);

      text = isRu
        ? ('Загрузка обновления… ' + pct + '%')
        : ('Downloading update… ' + pct + '%');
      if (totBytes > 0) {
        const dlMb = (dlBytes / (1024 * 1024)).toFixed(1);
        const totMb = (totBytes / (1024 * 1024)).toFixed(1);
        meta = dlMb + ' / ' + totMb + (isRu ? ' МБ' : ' MB');
      } else {
        meta = '';
      }
    } else if (status === 'verifying') {
      stateClass = 'is-verifying';
      progressPct = 100;
      iconSvg = _RHM_UPDATE_ICONS.spinner;
      spinning = true;
      disabled = true;
      text = isRu ? 'Проверка обновления… 100%' : 'Verifying update… 100%';
      meta = '';
    } else if (status === 'ready') {
      stateClass = 'is-ready';
      iconSvg = _RHM_UPDATE_ICONS.restart;
      text = isRu ? 'Запустить новую версию' : 'Launch new version';
      meta = ver;
    } else if (status === 'restarting') {
      stateClass = 'is-restarting';
      iconSvg = _RHM_UPDATE_ICONS.spinner;
      spinning = true;
      disabled = true;
      text = isRu ? 'Запуск новой версии…' : 'Launching new version…';
      meta = '';
    } else if (status === 'error') {
      stateClass = 'is-error';
      iconSvg = _RHM_UPDATE_ICONS.error;
      text = isRu ? 'Ошибка обновления — повторить' : 'Update failed — click to retry';
      meta = _rhmTruncateUpdateError(u.error);
    } else {
      bar.classList.add('hidden');
      bar.disabled = false;
      for (let i = 0; i < stateClasses.length; i++) {
        bar.classList.remove(stateClasses[i]);
      }
      if (document.body) {
        document.body.classList.remove('has-update-bar');
      }
      return;
    }

    for (let i = 0; i < stateClasses.length; i++) {
      bar.classList.toggle(stateClasses[i], stateClasses[i] === stateClass);
    }
    bar.classList.remove('hidden');
    bar.disabled = disabled;
    if (document.body) {
      document.body.classList.add('has-update-bar');
    }

    const widthStr = progressPct.toFixed(1) + '%';
    const progressEl = document.getElementById('updateBarProgress');
    if (progressEl) {
      progressEl.style.width = (status === 'downloading' || status === 'verifying') ? widthStr : '0%';
    }
    const topFillEl = document.getElementById('updateBarTopFill');
    if (topFillEl) {
      topFillEl.style.width = (status === 'downloading' || status === 'verifying') ? widthStr : '0%';
    }

    const iconEl = document.getElementById('updateBarIcon');
    if (iconEl) {
      iconEl.classList.toggle('is-spinning', spinning);
      if (iconEl.getAttribute('data-icon-kind') !== status) {
        iconEl.setAttribute('data-icon-kind', status);
        iconEl.innerHTML = iconSvg;
      }
    }

    const textEl = document.getElementById('updateBarText');
    if (textEl) textEl.textContent = text;

    const metaEl = document.getElementById('updateBarMeta');
    if (metaEl) metaEl.textContent = meta;
  }
  window.renderUpdateBar = renderUpdateBar;

  function onUpdateBarClick() {
    const u = window._rhmLastUpdateState;
    if (!u || !u.status) return;

    if (u.status === 'available' || u.status === 'error') {
      renderUpdateBar({
        status: 'downloading',
        latest_version: u.latest_version,
        available_version: u.available_version,
        version: u.version,
        tag: u.tag,
        downloaded_bytes: 0,
        total_bytes: 0,
        progress: 0
      });
      if (typeof send === 'function') {
        send({ cmd: 'start_update' });
      } else if (typeof postControl === 'function') {
        postControl({ action: 'start_update' })
          .then(function () {
            if (typeof fetchState === 'function') fetchState(true);
          })
          .catch(function () {
            if (typeof fetchState === 'function') fetchState(true);
          });
      }
    } else if (u.status === 'ready') {
      renderUpdateBar({
        status: 'restarting',
        latest_version: u.latest_version,
        available_version: u.available_version,
        version: u.version,
        tag: u.tag
      });
      if (typeof send === 'function') {
        send({ cmd: 'restart_to_update' });
      } else if (typeof postControl === 'function') {
        postControl({ action: 'restart_to_update' }).catch(function () {});
        if (typeof window._rhmOnWebRestarting === 'function') {
          window._rhmOnWebRestarting();
        }
      }
    }
  }
  window.onUpdateBarClick = onUpdateBarClick;

  function refreshUpdateBarLanguage() {
    if (window._rhmLastUpdateState) {
      renderUpdateBar(window._rhmLastUpdateState);
    }
  }
  window.refreshUpdateBarLanguage = refreshUpdateBarLanguage;


  // === Tools Hub (Local MCP Servers + Skills) ===
  var _toolsHubSnap = null;
  var _toolsHubEditingId = null;
  var _toolsHubSlugTouched = false;
  var _toolsHubIsDesktop = false;
  var _toolsHubRevealedKeys = {};

  function _escHtml(s) {
    return String(s == null ? '' : s)
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;');
  }

  function _slugify(raw) {
    return String(raw || '')
      .trim()
      .toLowerCase()
      .replace(/[^a-z0-9]+/g, '-')
      .replace(/^-+|-+$/g, '')
      .slice(0, 48);
  }

  function _toolsDispatch(op, payload) {
    if (typeof window.__rhmToolsHubAction === 'function') {
      window.__rhmToolsHubAction(op, payload || {});
    }
  }

  function _maskKey(key) {
    var s = String(key || '');
    if (!s) return '(not generated)';
    if (s.length <= 14) return '••••••••';
    return s.slice(0, 10) + '••••••••••••' + s.slice(-4);
  }

  function renderToolsHub(snap, tunnelLabel, isDesktop) {
    _toolsHubIsDesktop = !!isDesktop;
    _toolsHubSnap = snap || {
      skills_dir: '',
      default_skills_dir: '',
      is_default_skills_dir: true,
      skills_dir_exists: false,
      skills: [],
      mcp_servers: [],
      enabled_mcp_count: 0,
      enabled_skill_count: 0
    };

    var badge = document.getElementById('toolsTabBadge');
    if (badge) {
      var total = (_toolsHubSnap.enabled_mcp_count || 0) + (_toolsHubSnap.enabled_skill_count || 0);
      badge.textContent = String(total);
    }

    var tunnelPill = document.getElementById('toolsTunnelPill');
    if (tunnelPill && tunnelLabel) tunnelPill.textContent = tunnelLabel;

    var addMcpBtn = document.getElementById('btnAddLocalMcp');
    if (addMcpBtn) addMcpBtn.style.display = isDesktop ? '' : 'none';
    var pickBtn = document.getElementById('btnPickSkillsDir');
    if (pickBtn) pickBtn.style.display = isDesktop ? '' : 'none';
    var saveSkillsBtn = document.getElementById('btnSaveSkillsDir');
    if (saveSkillsBtn) saveSkillsBtn.style.display = isDesktop ? '' : 'none';
    var resetSkillsBtn = document.getElementById('btnResetSkillsDir');
    if (resetSkillsBtn) resetSkillsBtn.style.display = isDesktop ? '' : 'none';
    var openBtn = document.getElementById('btnOpenSkillsDir');
    if (openBtn) openBtn.style.display = isDesktop ? '' : 'none';
    var detectBtn = document.getElementById('btnDetectMcpFolder');
    if (detectBtn) detectBtn.style.display = isDesktop ? '' : 'none';
    var skillsDirRow = document.querySelector('#toolsSkillsCard .tools-dir-row');
    if (skillsDirRow) skillsDirRow.style.display = isDesktop ? '' : 'none';

    var dirInput = document.getElementById('toolsSkillsDirInput');
    if (dirInput && document.activeElement !== dirInput) {
      dirInput.value = _toolsHubSnap.skills_dir || _toolsHubSnap.default_skills_dir || '';
    }

    var skillsCount = document.getElementById('toolsSkillsCountPill');
    if (skillsCount) {
      var sk = _toolsHubSnap.skills || [];
      skillsCount.textContent = (_toolsHubSnap.enabled_skill_count || 0) + '/' + sk.length;
    }

    var harnessList = document.getElementById('toolsHarnessImportList');
    var harnessCountPill = document.getElementById('toolsHarnessCountPill');
    var harnesses = _toolsHubSnap.harness_imports || [];
    if (harnessCountPill) {
      var installedN = harnesses.filter(function (h) { return h.installed; }).length;
      var activeN = harnesses.filter(function (h) { return h.import_enabled; }).length;
      harnessCountPill.textContent = activeN + '/' + installedN + ' active';
    }
    if (harnessList) {
      if (harnesses.length === 0) {
        harnessList.innerHTML = '<div class="tools-empty">No external harnesses detected on this host.</div>';
      } else {
        window._toolsHubExpandedHarnesses = window._toolsHubExpandedHarnesses || {};
        harnessList.innerHTML = harnesses.map(function (h) {
          var safeHid = _escHtml(h.id);
          var expanded = !!window._toolsHubExpandedHarnesses[h.id];
          var totalItems = (h.mcp_count || 0) + (h.skill_count || 0);
          var statusPill = h.installed
            ? (h.import_enabled
                ? '<span class="pill pill-ok">Imported</span>'
                : '<span class="pill pill-warn">Detected</span>')
            : '<span class="pill pill-muted">Not found</span>';
          var countsPill = '<span class="pill pill-muted mono">' + (h.mcp_count || 0) + ' MCP · ' + (h.skill_count || 0) + ' Skills</span>';
          var expandBtn = totalItems > 0 || (h.config_paths && h.config_paths.length)
            ? '<button type="button" class="btn btn-sm" onclick="toggleHarnessDetails(\'' + safeHid + '\')">' + (expanded ? '▾ Hide' : '▸ Inspect') + '</button>'
            : '';
          var detailsHtml = '';
          if (expanded) {
            var mcpPreviewHtml = (h.mcp_servers && h.mcp_servers.length)
              ? '<div class="harness-preview-group"><div class="harness-preview-label">MCP Servers (' + h.mcp_servers.length + ')</div>' +
                h.mcp_servers.map(function (m) {
                  var safeMid = _escHtml(m.id);
                  var itemToggle = h.import_enabled
                    ? '<label class="tools-switch tools-switch-sm" title="Enable / Disable"><input type="checkbox" ' + (m.enabled ? 'checked' : '') + ' onchange="toggleLocalMcp(\'' + safeMid + '\', this.checked)"><span class="tools-slider"></span></label>'
                    : '';
                  return '<div class="harness-preview-item">' +
                    '<div class="harness-preview-main">' +
                      '<span class="harness-preview-name">' + _escHtml(m.name) + '</span>' +
                      '<span class="pill pill-muted mono">' + _escHtml(String(m.transport || 'stdio').toUpperCase()) + '</span>' +
                      '<span class="harness-preview-meta mono">' + _escHtml(m.detail || '') + '</span>' +
                    '</div>' +
                    itemToggle +
                  '</div>';
                }).join('') + '</div>'
              : '<div class="harness-preview-empty">No MCP servers configured in this harness.</div>';

            var skillPreviewHtml = (h.skills && h.skills.length)
              ? '<div class="harness-preview-group"><div class="harness-preview-label">Skills (' + h.skills.length + ')</div>' +
                h.skills.map(function (skItem) {
                  var safeSid = _escHtml(skItem.id);
                  var itemToggle = h.import_enabled
                    ? '<label class="tools-switch tools-switch-sm" title="Enable / Disable"><input type="checkbox" ' + (skItem.enabled ? 'checked' : '') + ' onchange="toggleSkillItem(\'' + safeSid + '\', this.checked)"><span class="tools-slider"></span></label>'
                    : '';
                  return '<div class="harness-preview-item">' +
                    '<div class="harness-preview-main">' +
                      '<span class="harness-preview-name">' + _escHtml(skItem.name) + '</span>' +
                      (skItem.description ? '<span class="harness-preview-meta">' + _escHtml(skItem.description) + '</span>' : '') +
                    '</div>' +
                    itemToggle +
                  '</div>';
                }).join('') + '</div>'
              : '<div class="harness-preview-empty">No skills found in this harness.</div>';

            var pathsMeta = [];
            if (h.config_paths && h.config_paths.length) pathsMeta.push('Config: ' + h.config_paths.join(', '));
            if (h.skills_dirs && h.skills_dirs.length) pathsMeta.push('Skills: ' + h.skills_dirs.join(', '));
            var pathsHtml = pathsMeta.length
              ? '<div class="harness-preview-paths mono">' + _escHtml(pathsMeta.join('  |  ')) + '</div>'
              : '';

            detailsHtml = '<div class="harness-import-details">' + mcpPreviewHtml + skillPreviewHtml + pathsHtml + '</div>';
          }

          return '<div class="tools-item harness-import-row ' + (h.installed ? '' : 'is-disabled') + '">' +
            '<div class="tools-item-top">' +
              '<div class="tools-item-head">' +
                '<span class="tools-item-name">' + _escHtml(h.name) + '</span>' +
                statusPill +
                countsPill +
              '</div>' +
              '<div class="tools-item-controls">' +
                expandBtn +
                '<label class="tools-switch" title="Import MCPs & Skills from ' + _escHtml(h.name) + '">' +
                  '<input type="checkbox" ' + (h.import_enabled ? 'checked' : '') + ' ' + (!h.installed && !h.import_enabled ? 'disabled' : '') + ' onchange="toggleHarnessImport(\'' + safeHid + '\', this.checked)">' +
                  '<span class="tools-slider"></span>' +
                '</label>' +
              '</div>' +
            '</div>' +
            detailsHtml +
          '</div>';
        }).join('');
      }
    }

    var mcpList = document.getElementById('toolsMcpList');
    if (mcpList) {
      var servers = _toolsHubSnap.mcp_servers || [];
      if (servers.length === 0) {
        var emptyMcpText = isDesktop
          ? (_rhmT('toolsMcpEmpty') || 'No local MCP servers yet. Click "+ Add MCP" to expose a local stdio or HTTP MCP server over your active tunnel.')
          : (_rhmT('toolsMcpEmptyWeb') || 'No local MCP servers configured. Add them from the desktop app.');
        mcpList.innerHTML = '<div class="tools-empty">' + _escHtml(emptyMcpText) + '</div>';
      } else {
        mcpList.innerHTML = servers.map(function (srv) {
          var statusClass = srv.status === 'running' ? 'pill-ok' : (srv.status === 'error' ? 'pill-err' : (srv.status === 'disabled' ? 'pill-muted' : 'pill-warn'));
          var statusText = srv.status === 'running' ? 'Running' : (srv.status === 'error' ? 'Error' : (srv.status === 'disabled' ? 'OFF' : 'Ready'));
          var meta = srv.transport === 'http'
            ? ('HTTP → ' + (srv.url || ''))
            : ('CMD → ' + (srv.command || '') + (srv.args && srv.args.length ? ' ' + srv.args.join(' ') : ''));
          var errHtml = srv.last_error ? ('<div class="tools-item-err">' + _escHtml(srv.last_error) + '</div>') : '';
          var safeId = _escHtml(srv.id);
          var revealed = !!_toolsHubRevealedKeys[srv.id];
          var shownKey = revealed ? (srv.api_key || '') : _maskKey(srv.api_key);
          var isImported = !!srv.source;
          var sourceBadgeHtml = srv.source_label
            ? '<span class="pill pill-source">' + _escHtml(srv.source_label) + '</span>'
            : '';
          var editDelHtml = (isDesktop && !isImported)
            ? ('<button type="button" class="btn btn-sm" onclick="openLocalMcpModal(\'' + safeId + '\')">Edit</button>' +
               '<button type="button" class="btn btn-sm btn-danger" onclick="deleteLocalMcp(\'' + safeId + '\')">✕</button>')
            : '';
          var regenHtml = isDesktop
            ? '<button type="button" class="btn btn-sm" onclick="regenLocalMcpKey(\'' + safeId + '\')" title="Regenerate API Key">↻</button>'
            : '';
          return '<div class="tools-item ' + (srv.enabled ? '' : 'is-disabled') + '">' +
            '<div class="tools-item-top">' +
              '<div class="tools-item-head">' +
                '<span class="tools-item-name">' + _escHtml(srv.name) + '</span>' +
                sourceBadgeHtml +
                '<span class="pill pill-muted mono">' + _escHtml(srv.transport.toUpperCase()) + '</span>' +
                '<span class="pill ' + statusClass + '">' + statusText + '</span>' +
              '</div>' +
              '<div class="tools-item-controls">' +
                '<label class="tools-switch" title="Enable / Disable"><input type="checkbox" ' + (srv.enabled ? 'checked' : '') + ' onchange="toggleLocalMcp(\'' + safeId + '\', this.checked)"><span class="tools-slider"></span></label>' +
                editDelHtml +
              '</div>' +
            '</div>' +
            '<div class="tools-endpoint-row">' +
              '<span class="tools-endpoint-url mono" title="' + _escHtml(srv.endpoint_url) + '?token=...">' + _escHtml(srv.endpoint_url + (srv.api_key ? '?token=' + (revealed ? srv.api_key : _maskKey(srv.api_key)) : '')) + '</span>' +
              '<button type="button" class="btn btn-sm" onclick="copyLocalMcpEndpoint(\'' + safeId + '\')">Copy</button>' +
              '<button type="button" class="btn btn-sm" onclick="copyLocalMcpConfig(\'' + safeId + '\')" title="Copy client JSON config">JSON</button>' +
              '<button type="button" class="btn btn-sm" onclick="openLocalMcpQr(\'' + safeId + '\')" title="Standalone QR code">QR</button>' +
            '</div>' +
            '<div class="tools-key-row">' +
              '<span class="tools-key-label">API Key</span>' +
              '<span class="tools-key-val mono">' + _escHtml(shownKey) + '</span>' +
              '<button type="button" class="btn btn-sm" onclick="toggleRevealMcpKey(\'' + safeId + '\')">' + (revealed ? 'Hide' : 'Show') + '</button>' +
              '<button type="button" class="btn btn-sm" onclick="copyLocalMcpKey(\'' + safeId + '\')">Copy</button>' +
              regenHtml +
            '</div>' +
            '<div class="tools-item-meta mono">' + _escHtml(meta) + '</div>' +
            errHtml +
          '</div>';
        }).join('');
      }
    }

    var skillsList = document.getElementById('toolsSkillsList');
    if (skillsList) {
      var skills = _toolsHubSnap.skills || [];
      if (skills.length === 0) {
        var emptySkillsText = isDesktop
          ? (_rhmT('toolsSkillsEmpty') || 'No skills found in this folder yet. Drop a <name>/SKILL.md folder or <name>.md file to add one.')
          : (_rhmT('toolsSkillsEmptyWeb') || 'No skills found. Configure the skills folder in the desktop app.');
        skillsList.innerHTML = '<div class="tools-empty">' + _escHtml(emptySkillsText) + '</div>';
      } else {
        skillsList.innerHTML = skills.map(function (sk) {
          var safeId = _escHtml(sk.id);
          var kind = sk.is_dir ? 'DIR' : 'MD';
          var sourceBadgeHtml = sk.source_label
            ? '<span class="pill pill-source">' + _escHtml(sk.source_label) + '</span>'
            : '';
          var delSkillHtml = (isDesktop && !sk.source)
            ? '<button type="button" class="btn btn-sm btn-danger" onclick="deleteSkillItem(\'' + safeId + '\')">✕</button>'
            : '';
          return '<div class="tools-item ' + (sk.enabled ? '' : 'is-disabled') + '">' +
            '<div class="tools-item-top">' +
              '<div class="tools-item-head">' +
                '<span class="tools-item-name">' + _escHtml(sk.name) + '</span>' +
                sourceBadgeHtml +
                '<span class="pill pill-muted mono">' + kind + '</span>' +
              '</div>' +
              '<div class="tools-item-controls">' +
                '<label class="tools-switch" title="Enable / Disable"><input type="checkbox" ' + (sk.enabled ? 'checked' : '') + ' onchange="toggleSkillItem(\'' + safeId + '\', this.checked)"><span class="tools-slider"></span></label>' +
                delSkillHtml +
              '</div>' +
            '</div>' +
            (sk.description ? '<div class="tools-item-meta">' + _escHtml(sk.description) + '</div>' : '') +
          '</div>';
        }).join('');
      }
    }
  }
  window.renderToolsHub = renderToolsHub;

  function _findMcpSrv(id) {
    if (!_toolsHubSnap || !_toolsHubSnap.mcp_servers) return null;
    return _toolsHubSnap.mcp_servers.find(function (s) { return s.id === id; }) || null;
  }

  function copyLocalMcpEndpoint(id) {
    var srv = _findMcpSrv(id);
    if (!srv) return;
    var full = srv.api_key ? (srv.endpoint_url + '?token=' + encodeURIComponent(srv.api_key)) : srv.endpoint_url;
    _rhmCopy('MCP Endpoint', full);
  }
  window.copyLocalMcpEndpoint = copyLocalMcpEndpoint;

  function copyLocalMcpKey(id) {
    var srv = _findMcpSrv(id);
    if (srv && srv.api_key) _rhmCopy('API Key', srv.api_key);
  }
  window.copyLocalMcpKey = copyLocalMcpKey;

  function copyLocalMcpConfig(id) {
    var srv = _findMcpSrv(id);
    if (!srv) return;
    var cfg = { mcpServers: {} };
    cfg.mcpServers[srv.id] = {
      url: srv.endpoint_url,
      headers: { Authorization: 'Bearer ' + (srv.api_key || '') }
    };
    _rhmCopy('MCP Config JSON', JSON.stringify(cfg, null, 2));
  }
  window.copyLocalMcpConfig = copyLocalMcpConfig;

  function openLocalMcpQr(id) {
    _toolsDispatch('qr', { id: id });
  }
  window.openLocalMcpQr = openLocalMcpQr;

  function toggleRevealMcpKey(id) {
    _toolsHubRevealedKeys[id] = !_toolsHubRevealedKeys[id];
    var tunnelPill = document.getElementById('toolsTunnelPill');
    renderToolsHub(_toolsHubSnap, tunnelPill ? tunnelPill.textContent : '', _toolsHubIsDesktop);
  }
  window.toggleRevealMcpKey = toggleRevealMcpKey;

  function regenLocalMcpKey(id) {
    if (!_toolsHubIsDesktop) return;
    if (!confirm('Regenerate API key for "' + id + '"? Existing clients using the old key will need to update.')) return;
    _toolsDispatch('regenerate_mcp_key', { id: id });
  }
  window.regenLocalMcpKey = regenLocalMcpKey;

  function toggleLocalMcp(id, enabled) { _toolsDispatch('toggle_mcp', { id: id, enabled: !!enabled }); }
  window.toggleLocalMcp = toggleLocalMcp;

  function toggleHarnessImport(harness, enabled) {
    _toolsDispatch('toggle_harness_import', { harness: harness, enabled: !!enabled });
  }
  window.toggleHarnessImport = toggleHarnessImport;

  function refreshHarnessImports() {
    var btn = document.getElementById('btnRefreshHarnessImports');
    if (btn) {
      btn.disabled = true;
      setTimeout(function() { btn.disabled = false; }, 600);
    }
    _toolsDispatch('refresh_harnesses', {});
  }
  window.refreshHarnessImports = refreshHarnessImports;

  function toggleHarnessDetails(harnessId) {
    window._toolsHubExpandedHarnesses = window._toolsHubExpandedHarnesses || {};
    window._toolsHubExpandedHarnesses[harnessId] = !window._toolsHubExpandedHarnesses[harnessId];
    var tunnelPill = document.getElementById('toolsTunnelPill');
    renderToolsHub(_toolsHubSnap, tunnelPill ? tunnelPill.textContent : '', _toolsHubIsDesktop);
  }
  window.toggleHarnessDetails = toggleHarnessDetails;

  function deleteLocalMcp(id) {
    if (!_toolsHubIsDesktop) return;
    if (!confirm('Delete local MCP server "' + id + '"?')) return;
    _toolsDispatch('delete_mcp', { id: id });
  }
  window.deleteLocalMcp = deleteLocalMcp;

  function toggleSkillItem(id, enabled) { _toolsDispatch('toggle_skill', { id: id, enabled: !!enabled }); }
  window.toggleSkillItem = toggleSkillItem;

  function deleteSkillItem(id) {
    if (!_toolsHubIsDesktop) return;
    if (!confirm('Delete skill "' + id + '" from disk?')) return;
    _toolsDispatch('delete_skill', { id: id });
  }
  window.deleteSkillItem = deleteSkillItem;

  function onSaveSkillsDir() {
    if (!_toolsHubIsDesktop) return;
    var el = document.getElementById('toolsSkillsDirInput');
    var val = el ? el.value.trim() : '';
    _toolsDispatch('set_skills_dir', { path: val || null });
  }
  window.onSaveSkillsDir = onSaveSkillsDir;

  function onResetSkillsDir() {
    if (!_toolsHubIsDesktop) return;
    _toolsDispatch('set_skills_dir', { path: null });
  }
  window.onResetSkillsDir = onResetSkillsDir;

  function onPickSkillsDir() { _toolsDispatch('pick_skills_dir', {}); }
  window.onPickSkillsDir = onPickSkillsDir;

  function onOpenSkillsDir() { _toolsDispatch('open_skills_dir', {}); }
  window.onOpenSkillsDir = onOpenSkillsDir;

  function onPickMcpFolder() { _toolsDispatch('pick_mcp_folder', {}); }
  window.onPickMcpFolder = onPickMcpFolder;

  function toggleMcpJsonPaste() {
    var box = document.getElementById('mcpJsonPasteBox');
    if (box) box.classList.toggle('hidden');
  }
  window.toggleMcpJsonPaste = toggleMcpJsonPaste;

  function _fillMcpFormFields(srv) {
    if (!srv) return;
    document.getElementById('mcpFieldName').value = srv.name || srv.id || '';
    var slugEl = document.getElementById('mcpFieldSlug');
    if (!slugEl.readOnly) {
      slugEl.value = srv.id || _slugify(srv.name || '');
    }
    var tr = (srv.transport === 'http' || (!srv.command && srv.url)) ? 'http' : 'stdio';
    document.getElementById('mcpFieldTransport').value = tr;
    document.getElementById('mcpFieldCommand').value = srv.command || '';
    document.getElementById('mcpFieldArgs').value = Array.isArray(srv.args)
      ? srv.args.map(function (a) { return /\s/.test(a) ? ('"' + a + '"') : a; }).join(' ')
      : '';
    document.getElementById('mcpFieldCwd').value = srv.cwd || '';
    document.getElementById('mcpFieldEnv').value = srv.env
      ? Object.keys(srv.env).map(function (k) { return k + '=' + srv.env[k]; }).join('\n')
      : '';
    document.getElementById('mcpFieldUrl').value = srv.url || '';
    document.getElementById('mcpFieldHeaders').value = srv.headers
      ? Object.keys(srv.headers).map(function (k) { return k + ': ' + srv.headers[k]; }).join('\n')
      : '';
    onMcpTransportChange();
  }
  window.__rhmFillMcpModal = function (detected) {
    var modal = document.getElementById('localMcpModal');
    if (modal && modal.classList.contains('hidden')) openLocalMcpModal(null);
    _fillMcpFormFields(detected);
  };

  function applyMcpJsonPaste() {
    var raw = (document.getElementById('mcpJsonInput') || {}).value || '';
    var errEl = document.getElementById('mcpModalError');
    if (errEl) { errEl.textContent = ''; errEl.classList.add('hidden'); }
    var parsed;
    try {
      parsed = JSON.parse(raw.trim());
    } catch (e) {
      if (errEl) { errEl.textContent = 'Invalid JSON: ' + e.message; errEl.classList.remove('hidden'); }
      return;
    }

    var entries = [];
    var map = parsed && (parsed.mcpServers || parsed.servers);
    if (map && typeof map === 'object' && !Array.isArray(map)) {
      Object.keys(map).forEach(function (key) {
        var cfg = map[key];
        if (cfg && typeof cfg === 'object') {
          entries.push({
            id: _slugify(key),
            name: key,
            transport: cfg.url && !cfg.command ? 'http' : 'stdio',
            enabled: true,
            command: cfg.command || '',
            args: Array.isArray(cfg.args) ? cfg.args.map(String) : [],
            env: cfg.env && typeof cfg.env === 'object' ? cfg.env : {},
            cwd: cfg.cwd || null,
            url: cfg.url || null,
            headers: cfg.headers && typeof cfg.headers === 'object' ? cfg.headers : {}
          });
        }
      });
    } else if (parsed && typeof parsed === 'object' && (parsed.command || parsed.url)) {
      entries.push({
        id: _slugify(parsed.id || parsed.name || 'mcp-server'),
        name: parsed.name || parsed.id || 'MCP Server',
        transport: parsed.url && !parsed.command ? 'http' : 'stdio',
        enabled: true,
        command: parsed.command || '',
        args: Array.isArray(parsed.args) ? parsed.args.map(String) : [],
        env: parsed.env && typeof parsed.env === 'object' ? parsed.env : {},
        cwd: parsed.cwd || null,
        url: parsed.url || null,
        headers: parsed.headers && typeof parsed.headers === 'object' ? parsed.headers : {}
      });
    }

    if (entries.length === 0) {
      if (errEl) { errEl.textContent = 'No mcpServers entries found in JSON.'; errEl.classList.remove('hidden'); }
      return;
    }

    if (entries.length === 1) {
      _fillMcpFormFields(entries[0]);
      var box = document.getElementById('mcpJsonPasteBox');
      if (box) box.classList.add('hidden');
      _rhmToast('Parsed "' + entries[0].name + '" — click Save to create endpoint');
    } else {
      entries.forEach(function (srv) { _toolsDispatch('upsert_mcp', srv); });
      closeLocalMcpModal();
      _rhmToast('Imported ' + entries.length + ' MCP servers');
    }
  }
  window.applyMcpJsonPaste = applyMcpJsonPaste;

  function onMcpNameInput() {
    if (_toolsHubEditingId || _toolsHubSlugTouched) return;
    var nameEl = document.getElementById('mcpFieldName');
    var slugEl = document.getElementById('mcpFieldSlug');
    if (nameEl && slugEl) slugEl.value = _slugify(nameEl.value);
  }
  window.onMcpNameInput = onMcpNameInput;

  function onMcpTransportChange() {
    var tr = (document.getElementById('mcpFieldTransport') || {}).value || 'stdio';
    var stdioEl = document.getElementById('mcpStdioFields');
    var httpEl = document.getElementById('mcpHttpFields');
    if (stdioEl) stdioEl.classList.toggle('hidden', tr !== 'stdio');
    if (httpEl) httpEl.classList.toggle('hidden', tr !== 'http');
  }
  window.onMcpTransportChange = onMcpTransportChange;

  function openLocalMcpModal(editId) {
    var modal = document.getElementById('localMcpModal');
    if (!modal) return;
    _toolsHubEditingId = editId || null;
    _toolsHubSlugTouched = !!editId;
    var existing = editId ? _findMcpSrv(editId) : null;
    var titleEl = document.getElementById('localMcpModalTitle');
    if (titleEl) titleEl.textContent = existing ? 'Edit Local MCP Server' : (_rhmT('toolsModalAddTitle') || 'Add Local MCP Server');
    var errEl = document.getElementById('mcpModalError');
    if (errEl) { errEl.textContent = ''; errEl.classList.add('hidden'); }
    var box = document.getElementById('mcpJsonPasteBox');
    if (box) box.classList.add('hidden');
    var jIn = document.getElementById('mcpJsonInput');
    if (jIn) jIn.value = '';
    var detectBtn = document.getElementById('btnDetectMcpFolder');
    if (detectBtn) detectBtn.style.display = _toolsHubIsDesktop ? '' : 'none';

    var slugEl = document.getElementById('mcpFieldSlug');
    slugEl.readOnly = !!existing;
    slugEl.oninput = function () { _toolsHubSlugTouched = true; };

    if (existing) {
      _fillMcpFormFields(existing);
    } else {
      document.getElementById('mcpFieldName').value = '';
      slugEl.value = '';
      document.getElementById('mcpFieldTransport').value = 'stdio';
      document.getElementById('mcpFieldCommand').value = '';
      document.getElementById('mcpFieldArgs').value = '';
      document.getElementById('mcpFieldCwd').value = '';
      document.getElementById('mcpFieldEnv').value = '';
      document.getElementById('mcpFieldUrl').value = '';
      document.getElementById('mcpFieldHeaders').value = '';
      onMcpTransportChange();
    }
    modal.classList.remove('hidden');
  }
  window.openLocalMcpModal = openLocalMcpModal;

  function closeLocalMcpModal() {
    var modal = document.getElementById('localMcpModal');
    if (modal) modal.classList.add('hidden');
  }
  window.closeLocalMcpModal = closeLocalMcpModal;

  function _parseKvLines(raw, sep) {
    var out = {};
    String(raw || '').split(/\r?\n/).forEach(function (line) {
      var idx = line.indexOf(sep);
      if (idx > 0) {
        var k = line.slice(0, idx).trim();
        var v = line.slice(idx + 1).trim();
        if (k) out[k] = v;
      }
    });
    return out;
  }

  function _splitArgs(raw) {
    var out = [];
    var cur = '';
    var quote = null;
    var s = String(raw || '').trim();
    for (var i = 0; i < s.length; i++) {
      var ch = s[i];
      if (quote) {
        if (ch === quote) quote = null;
        else cur += ch;
      } else if (ch === '"' || ch === "'") {
        quote = ch;
      } else if (/\s/.test(ch)) {
        if (cur) { out.push(cur); cur = ''; }
      } else {
        cur += ch;
      }
    }
    if (cur) out.push(cur);
    return out;
  }

  function saveLocalMcpModal() {
    var name = document.getElementById('mcpFieldName').value.trim();
    var id = document.getElementById('mcpFieldSlug').value.trim() || _slugify(name);
    var transport = document.getElementById('mcpFieldTransport').value;
    var errEl = document.getElementById('mcpModalError');

    if (!name) {
      errEl.textContent = 'Name is required.';
      errEl.classList.remove('hidden');
      return;
    }
    var payload = { id: id, name: name, transport: transport, enabled: true };
    if (transport === 'http') {
      var url = document.getElementById('mcpFieldUrl').value.trim();
      if (!url) {
        errEl.textContent = 'Local URL is required for HTTP transport.';
        errEl.classList.remove('hidden');
        return;
      }
      payload.url = url;
      payload.headers = _parseKvLines(document.getElementById('mcpFieldHeaders').value, ':');
    } else {
      var cmd = document.getElementById('mcpFieldCommand').value.trim();
      if (!cmd) {
        errEl.textContent = 'Command is required for Stdio transport.';
        errEl.classList.remove('hidden');
        return;
      }
      payload.command = cmd;
      payload.args = _splitArgs(document.getElementById('mcpFieldArgs').value);
      var cwd = document.getElementById('mcpFieldCwd').value.trim();
      if (cwd) payload.cwd = cwd;
      payload.env = _parseKvLines(document.getElementById('mcpFieldEnv').value, '=');
    }
    _toolsDispatch('upsert_mcp', payload);
    closeLocalMcpModal();
  }
  window.saveLocalMcpModal = saveLocalMcpModal;

  // ==========================================================================
  // RHM v2 Theme Engine — Light / Dark + Telegram-style Color Schemes
  // ==========================================================================
  var _RHM_THEME_KEY = 'rhm_theme_v1';
  var _RHM_THEME_PRESETS = {
    teal:     { label: 'Teal',     dark: '#80CBC4', light: '#0F766E' },
    arctic:   { label: 'Arctic',   dark: '#64B5F6', light: '#2481CC' },
    graphite: { label: 'Graphite', dark: '#E4E4E7', light: '#18181B' },
    emerald:  { label: 'Emerald',  dark: '#34D399', light: '#059669' },
    amber:    { label: 'Amber',    dark: '#FBBF24', light: '#B45309' },
    rose:     { label: 'Rose',     dark: '#FB7185', light: '#E11D48' },
    violet:   { label: 'Violet',   dark: '#A5B4FC', light: '#4F46E5' }
  };
  var _RHM_DEFAULT_THEME = {
    mode: 'dark',
    preset: 'teal',
    customAccent: '',
    surface: 'neutral',
    radius: 'balanced'
  };
  var _rhmThemeState = null;

  function _rhmClamp(v, lo, hi) { return Math.max(lo, Math.min(hi, v)); }

  function _rhmNormHex(raw) {
    var s = String(raw || '').trim();
    if (!s) return '';
    if (s[0] !== '#') s = '#' + s;
    if (/^#[0-9a-fA-F]{3}$/.test(s)) {
      s = '#' + s[1] + s[1] + s[2] + s[2] + s[3] + s[3];
    }
    return /^#[0-9a-fA-F]{6}$/.test(s) ? s.toUpperCase() : '';
  }

  function _rhmHexToRgb(hex) {
    var h = _rhmNormHex(hex) || '#80CBC4';
    return [
      parseInt(h.slice(1, 3), 16),
      parseInt(h.slice(3, 5), 16),
      parseInt(h.slice(5, 7), 16)
    ];
  }

  function _rhmRgbToHex(r, g, b) {
    return '#' + [r, g, b].map(function (n) {
      return _rhmClamp(Math.round(n), 0, 255).toString(16).padStart(2, '0');
    }).join('').toUpperCase();
  }

  function _rhmMixHex(hexA, hexB, weightA) {
    var a = _rhmHexToRgb(hexA);
    var b = _rhmHexToRgb(hexB);
    var w = _rhmClamp(weightA, 0, 1);
    return _rhmRgbToHex(
      a[0] * w + b[0] * (1 - w),
      a[1] * w + b[1] * (1 - w),
      a[2] * w + b[2] * (1 - w)
    );
  }

  function _rhmLuminance(hex) {
    var rgb = _rhmHexToRgb(hex).map(function (c) {
      var s = c / 255;
      return s <= 0.03928 ? s / 12.92 : Math.pow((s + 0.055) / 1.055, 2.4);
    });
    return 0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2];
  }

  function _rhmResolveMode(mode) {
    if (mode === 'light' || mode === 'dark') return mode;
    try {
      if (window.matchMedia && window.matchMedia('(prefers-color-scheme: light)').matches) {
        return 'light';
      }
    } catch (_) {}
    return 'dark';
  }

  function _rhmSanitizeTheme(parsed) {
    var cfg = Object.assign({}, _RHM_DEFAULT_THEME);
    if (parsed && typeof parsed === 'object') {
      if (['system', 'light', 'dark'].indexOf(parsed.mode) !== -1) cfg.mode = parsed.mode;
      if (parsed.preset === 'custom' || _RHM_THEME_PRESETS[parsed.preset]) cfg.preset = parsed.preset;
      var ca = _rhmNormHex(parsed.customAccent);
      if (ca) cfg.customAccent = ca;
      if (['neutral', 'tinted', 'contrast'].indexOf(parsed.surface) !== -1) cfg.surface = parsed.surface;
      if (['sharp', 'balanced', 'soft'].indexOf(parsed.radius) !== -1) cfg.radius = parsed.radius;
    }
    return cfg;
  }

  function _rhmLoadTheme() {
    var cfg = Object.assign({}, _RHM_DEFAULT_THEME);
    try {
      var raw = localStorage.getItem(_RHM_THEME_KEY);
      if (raw) {
        cfg = _rhmSanitizeTheme(JSON.parse(raw));
      }
    } catch (_) {}
    _rhmThemeState = cfg;
    return cfg;
  }

  function _rhmSaveTheme(cfg) {
    _rhmThemeState = cfg;
    try { localStorage.setItem(_RHM_THEME_KEY, JSON.stringify(cfg)); } catch (_) {}
    if (typeof window.__rhmPersistTheme === 'function') {
      try { window.__rhmPersistTheme(cfg); } catch (_) {}
    }
  }

  window.__rhmApplyPersistedTheme = function (raw) {
    var cfg = _rhmSanitizeTheme(raw);
    _rhmThemeState = cfg;
    try { localStorage.setItem(_RHM_THEME_KEY, JSON.stringify(cfg)); } catch (_) {}
    applyRhmTheme(cfg);
  };

  function _rhmSyncQuickThemeIcon(resolvedMode) {
    var btn = document.getElementById('btnQuickTheme');
    if (!btn) return;
    if (resolvedMode === 'light') {
      // Show moon icon to switch to dark
      btn.innerHTML = '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M21 12.79A9 9 0 1 1 11.21 3 7 7 0 0 0 21 12.79z"/></svg>';
      btn.title = _rhmT('themeSwitchToDark') !== 'themeSwitchToDark' ? _rhmT('themeSwitchToDark') : 'Switch to Dark mode';
    } else {
      // Show sun icon to switch to light
      btn.innerHTML = '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="4"/><path d="M12 2v2M12 20v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2 12h2M20 12h2M6.34 17.66l-1.41 1.41M19.07 4.93l-1.41 1.41"/></svg>';
      btn.title = _rhmT('themeSwitchToLight') !== 'themeSwitchToLight' ? _rhmT('themeSwitchToLight') : 'Switch to Light mode';
    }
  }

  function _rhmSyncThemeModalControls(cfg, accentHex) {
    ['system', 'light', 'dark'].forEach(function (m) {
      var el = document.getElementById('themeMode-' + m);
      if (el) el.classList.toggle('active', cfg.mode === m);
    });
    ['neutral', 'tinted', 'contrast'].forEach(function (s) {
      var el = document.getElementById('themeSurface-' + s);
      if (el) el.classList.toggle('active', cfg.surface === s);
    });
    ['sharp', 'balanced', 'soft'].forEach(function (r) {
      var el = document.getElementById('themeRadius-' + r);
      if (el) el.classList.toggle('active', cfg.radius === r);
    });
    var grid = document.getElementById('themePresetGrid');
    if (grid) {
      grid.querySelectorAll('.theme-swatch-btn').forEach(function (btn) {
        var active = cfg.preset === btn.getAttribute('data-preset');
        btn.classList.toggle('active', active);
        btn.setAttribute('aria-checked', active ? 'true' : 'false');
      });
    }
    var tag = document.getElementById('themeActivePresetName');
    if (tag) {
      tag.textContent = cfg.preset === 'custom'
        ? ('Custom ' + accentHex)
        : ((_RHM_THEME_PRESETS[cfg.preset] && _RHM_THEME_PRESETS[cfg.preset].label) || 'Teal');
    }
    var picker = document.getElementById('themeCustomColorInput');
    var hexIn = document.getElementById('themeCustomHexInput');
    var chip = document.getElementById('themeCustomColorPreview');
    if (picker) picker.value = accentHex;
    if (hexIn && document.activeElement !== hexIn) hexIn.value = accentHex;
    if (chip) chip.style.background = accentHex;
  }

  function applyRhmTheme(cfg) {
    if (!cfg) cfg = _rhmThemeState || _rhmLoadTheme();
    _rhmThemeState = Object.assign({}, cfg);
    var root = document.documentElement;
    var resolved = _rhmResolveMode(cfg.mode);
    root.setAttribute('data-theme', resolved);
    root.setAttribute('data-surface', cfg.surface || 'neutral');
    root.setAttribute('data-radius', cfg.radius || 'balanced');

    var presetObj = _RHM_THEME_PRESETS[cfg.preset] || _RHM_THEME_PRESETS.teal;
    var accent = (cfg.preset === 'custom' && _rhmNormHex(cfg.customAccent))
      ? _rhmNormHex(cfg.customAccent)
      : presetObj[resolved];

    var lum = _rhmLuminance(accent);
    var onPrimary = lum > 0.36 ? '#0A1010' : '#FFFFFF';
    var primaryHover = resolved === 'dark'
      ? _rhmMixHex(accent, '#FFFFFF', 0.84)
      : _rhmMixHex(accent, '#000000', 0.86);
    var container = resolved === 'dark'
      ? _rhmMixHex(accent, '#0B1014', 0.24)
      : _rhmMixHex(accent, '#FFFFFF', 0.14);
    var containerHover = resolved === 'dark'
      ? _rhmMixHex(accent, '#0B1014', 0.34)
      : _rhmMixHex(accent, '#FFFFFF', 0.22);
    var onContainer = resolved === 'dark'
      ? _rhmMixHex(accent, '#FFFFFF', 0.62)
      : _rhmMixHex(accent, '#000000', 0.58);

    root.style.setProperty('--primary', accent);
    root.style.setProperty('--primary-hover', primaryHover);
    root.style.setProperty('--on-primary', onPrimary);
    root.style.setProperty('--primary-container', container);
    root.style.setProperty('--primary-container-hover', containerHover);
    root.style.setProperty('--on-primary-container', onContainer);

    // Live-theme Designer SVG QR tokens while keeping high camera-scan contrast
    var qrDeep = _rhmMixHex(accent, '#050A0C', 0.28);
    var qrMid = _rhmMixHex(accent, '#081216', 0.45);
    var qrEnd = _rhmMixHex(accent, '#0F172A', 0.38);
    var qrBg = _rhmMixHex(accent, '#FFFFFF', 0.05);
    root.style.setProperty('--qr-bg', qrBg);
    root.style.setProperty('--qr-fg-start', qrDeep);
    root.style.setProperty('--qr-fg-mid', qrMid);
    root.style.setProperty('--qr-fg-end', qrEnd);
    root.style.setProperty('--qr-eye-outer', qrDeep);
    root.style.setProperty('--qr-eye-inner', _rhmMixHex(accent, '#000000', 0.72));
    root.style.setProperty('--qr-logo-bg', qrMid);
    root.style.setProperty('--qr-logo-edge', _rhmMixHex(accent, '#FFFFFF', 0.78));
    root.style.setProperty('--qr-logo-node', _rhmMixHex(accent, '#FFFFFF', 0.55));

    _rhmSyncQuickThemeIcon(resolved);
    _rhmSyncThemeModalControls(cfg, accent);
  }
  window.applyRhmTheme = applyRhmTheme;

  function openThemeModal() {
    var modal = document.getElementById('themeModal');
    if (!modal) return;
    applyRhmTheme(_rhmThemeState || _rhmLoadTheme());
    modal.classList.remove('hidden');
  }
  window.openThemeModal = openThemeModal;

  function closeThemeModal() {
    var modal = document.getElementById('themeModal');
    if (modal) modal.classList.add('hidden');
  }
  window.closeThemeModal = closeThemeModal;

  function toggleQuickTheme() {
    var cfg = Object.assign({}, _rhmThemeState || _rhmLoadTheme());
    var current = _rhmResolveMode(cfg.mode);
    cfg.mode = current === 'dark' ? 'light' : 'dark';
    _rhmSaveTheme(cfg);
    applyRhmTheme(cfg);
  }
  window.toggleQuickTheme = toggleQuickTheme;

  function setThemeMode(mode) {
    if (['system', 'light', 'dark'].indexOf(mode) === -1) return;
    var cfg = Object.assign({}, _rhmThemeState || _rhmLoadTheme(), { mode: mode });
    _rhmSaveTheme(cfg);
    applyRhmTheme(cfg);
  }
  window.setThemeMode = setThemeMode;

  function setThemePreset(preset) {
    if (!_RHM_THEME_PRESETS[preset]) return;
    var cfg = Object.assign({}, _rhmThemeState || _rhmLoadTheme(), { preset: preset, customAccent: '' });
    _rhmSaveTheme(cfg);
    applyRhmTheme(cfg);
  }
  window.setThemePreset = setThemePreset;

  function setThemeCustomAccent(raw) {
    var hex = _rhmNormHex(raw);
    if (!hex) return;
    var cfg = Object.assign({}, _rhmThemeState || _rhmLoadTheme(), { preset: 'custom', customAccent: hex });
    _rhmSaveTheme(cfg);
    applyRhmTheme(cfg);
  }
  window.setThemeCustomAccent = setThemeCustomAccent;

  function setThemeSurface(surface) {
    if (['neutral', 'tinted', 'contrast'].indexOf(surface) === -1) return;
    var cfg = Object.assign({}, _rhmThemeState || _rhmLoadTheme(), { surface: surface });
    _rhmSaveTheme(cfg);
    applyRhmTheme(cfg);
  }
  window.setThemeSurface = setThemeSurface;

  function setThemeRadius(radius) {
    if (['sharp', 'balanced', 'soft'].indexOf(radius) === -1) return;
    var cfg = Object.assign({}, _rhmThemeState || _rhmLoadTheme(), { radius: radius });
    _rhmSaveTheme(cfg);
    applyRhmTheme(cfg);
  }
  window.setThemeRadius = setThemeRadius;

  function copyThemeJson() {
    var cfg = _rhmThemeState || _rhmLoadTheme();
    _rhmCopy('Theme JSON', JSON.stringify(cfg, null, 2));
  }
  window.copyThemeJson = copyThemeJson;

  function importThemeJson() {
    var raw = window.prompt('Paste RHM Theme JSON:', JSON.stringify(_rhmThemeState || _RHM_DEFAULT_THEME));
    if (!raw) return;
    try {
      var parsed = JSON.parse(raw);
      if (!parsed || typeof parsed !== 'object') throw new Error('Invalid JSON');
      var next = Object.assign({}, _RHM_DEFAULT_THEME);
      if (['system', 'light', 'dark'].indexOf(parsed.mode) !== -1) next.mode = parsed.mode;
      if (parsed.preset === 'custom' || _RHM_THEME_PRESETS[parsed.preset]) next.preset = parsed.preset;
      var ca = _rhmNormHex(parsed.customAccent);
      if (ca) next.customAccent = ca;
      if (['neutral', 'tinted', 'contrast'].indexOf(parsed.surface) !== -1) next.surface = parsed.surface;
      if (['sharp', 'balanced', 'soft'].indexOf(parsed.radius) !== -1) next.radius = parsed.radius;
      _rhmSaveTheme(next);
      applyRhmTheme(next);
      _rhmToast('Theme imported');
    } catch (_) {
      _rhmToast('Invalid theme JSON');
    }
  }
  window.importThemeJson = importThemeJson;

  function resetTheme() {
    var next = Object.assign({}, _RHM_DEFAULT_THEME);
    _rhmSaveTheme(next);
    applyRhmTheme(next);
    _rhmToast('Theme reset');
  }
  window.resetTheme = resetTheme;

  // Apply saved theme immediately & subscribe to OS color-scheme changes
  applyRhmTheme(_rhmLoadTheme());
  try {
    if (window.matchMedia) {
      var _rhmMq = window.matchMedia('(prefers-color-scheme: dark)');
      var _rhmOnScheme = function () {
        if (_rhmThemeState && _rhmThemeState.mode === 'system') applyRhmTheme(_rhmThemeState);
      };
      if (typeof _rhmMq.addEventListener === 'function') _rhmMq.addEventListener('change', _rhmOnScheme);
      else if (typeof _rhmMq.addListener === 'function') _rhmMq.addListener(_rhmOnScheme);
    }
  } catch (_) {}

  document.addEventListener('keydown', function (ev) {
    if (ev.key === 'Escape') {
      var tm = document.getElementById('themeModal');
      if (tm && !tm.classList.contains('hidden')) closeThemeModal();
    }
  });
