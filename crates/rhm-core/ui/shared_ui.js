  // Shared MCP Connection & QR helpers (consumed by both Desktop and Web shells)
  let _rhmMcpState = null;
  let _rhmRevealToken = false;
  let _rhmQrMode = 'url';
  let _rhmLastInlineQrSvg = null;
  let _rhmLastModalQrSvg = null;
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
    const s = _rhmNormalizeMcpState();
    if (!s) return;
    const svgBox = document.getElementById('modalQrSvg');
    const payloadBox = document.getElementById('modalPayload');
    const modeSwitch = document.getElementById('qrModeSwitch');
    const btnUrl = document.getElementById('qrModeUrl');
    const btnJson = document.getElementById('qrModeJson');
    const hasJsonQr = Boolean(s.qrJsonSvg);
    if (modeSwitch) {
      modeSwitch.classList.toggle('hidden', !hasJsonQr);
    }
    if (!hasJsonQr && _rhmQrMode !== 'url') {
      _rhmQrMode = 'url';
    }
    if (btnUrl) btnUrl.classList.toggle('active', _rhmQrMode === 'url');
    if (btnJson) btnJson.classList.toggle('active', _rhmQrMode === 'json');

    const nextModalSvg = _rhmQrMode === 'url' ? (s.qrUrlSvg || '') : (s.qrJsonSvg || '');
    if (svgBox && nextModalSvg !== _rhmLastModalQrSvg) {
      _rhmLastModalQrSvg = nextModalSvg;
      svgBox.innerHTML = nextModalSvg;
    }
    if (payloadBox) {
      payloadBox.textContent = _rhmQrMode === 'url' ? (s.mcpEndpoint || '') : (s.clientConfigJson || '');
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

  function openQrModal() {
    const modal = document.getElementById('qrModal');
    if (!modal) return;
    modal.classList.remove('hidden');
    renderQrModal();
  }
  window.openQrModal = openQrModal;

  function closeQrModal() {
    const modal = document.getElementById('qrModal');
    if (modal) modal.classList.add('hidden');
  }
  window.closeQrModal = closeQrModal;

  function setQrMode(mode) {
    _rhmQrMode = mode === 'json' ? 'json' : 'url';
    renderQrModal();
  }
  window.setQrMode = setQrMode;

  function copyModalPayload() {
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
      return {
        base: String(appState.baseUrl || window.location.origin).replace(/\/+$/, ''),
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

    setVal('connectGeminiUrl', sseUrl);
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
    ['gemini', 'claude', 'cursor', 'raw'].forEach(function (name) {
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
