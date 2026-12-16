(() => {
  const params = new URLSearchParams(location.search);
  const urlToken = params.get('token');
  if (urlToken) {
    try { sessionStorage.setItem('lucent_token', urlToken); } catch (_) {}
    try { history.replaceState({}, '', '/'); } catch (_) {}
  }
  const token = urlToken || (() => { try { return sessionStorage.getItem('lucent_token') || ''; } catch (_) { return ''; } })();

  const $ = (id) => document.getElementById(id);
  const dot = $('dot'), statusEl = $('status'), toastEl = $('toast');
  const pcTextEl = $('pcText'), sendTextEl = $('sendText');
  const fileInput = $('fileInput'), uploadProg = $('uploadProg'), uploadBar = $('uploadBar'), uploadInfo = $('uploadInfo'), pcFilesEl = $('pcFiles');
  const volSlider = $('volSlider'), volVal = $('volVal');

  let ws = null, reconnectTimer = null, lastPcText = '', lockArmed = false, lockTimer = null;

  function toast(msg) {
    toastEl.textContent = msg;
    toastEl.classList.add('show');
    clearTimeout(toast._t);
    toast._t = setTimeout(() => toastEl.classList.remove('show'), 2200);
  }

  function setStatus(ok, text) {
    dot.className = 'dot ' + (ok === true ? 'ok' : ok === false ? 'err' : '');
    statusEl.textContent = text;
  }

  // HTTP clipboard copy fallback (browsers block navigator.clipboard on non-HTTPS LAN origins).
  function copyText(text) {
    if (!text) return false;
    if (navigator.clipboard && window.isSecureContext) {
      navigator.clipboard.writeText(text).then(() => toast('Copied')).catch(() => fallbackCopy(text));
      return true;
    }
    return fallbackCopy(text);
  }

  function fallbackCopy(text) {
    const ta = document.createElement('textarea');
    ta.value = text;
    ta.setAttribute('readonly', '');
    ta.style.position = 'fixed';
    ta.style.left = '-9999px';
    document.body.appendChild(ta);
    ta.select();
    ta.setSelectionRange(0, text.length);
    let ok = false;
    try { ok = document.execCommand('copy'); } catch (_) {}
    document.body.removeChild(ta);
    toast(ok ? 'Copied' : 'Copy failed — select manually');
    return ok;
  }

  function setPcText(txt) {
    lastPcText = txt || '';
    pcTextEl.textContent = lastPcText || 'No text sent from PC yet';
    pcTextEl.classList.toggle('empty', !lastPcText);
  }

  function fmtBytes(b) {
    if (b < 1024) return b + ' B';
    if (b < 1048576) return (b / 1024).toFixed(1) + ' KB';
    return (b / 1048576).toFixed(1) + ' MB';
  }

  function renderFiles(files) {
    pcFilesEl.innerHTML = '';
    if (!files || !files.length) {
      const p = document.createElement('div');
      p.className = 'muted';
      p.textContent = 'Drop files on the Phone Link widget on PC to download here.';
      pcFilesEl.appendChild(p);
      return;
    }
    for (const f of files) {
      const row = document.createElement('div');
      row.className = 'file-item';
      const left = document.createElement('div');
      left.style.minWidth = '0';
      const name = document.createElement('div');
      name.className = 'file-name';
      name.textContent = f.name;
      const size = document.createElement('div');
      size.className = 'file-size';
      size.textContent = fmtBytes(f.size || 0);
      left.append(name, size);
      const a = document.createElement('a');
      a.className = 'btn';
      a.style.flex = '0 0 auto';
      a.textContent = 'Download';
      a.href = '/api/files/' + encodeURIComponent(f.id) + '?token=' + encodeURIComponent(token);
      row.append(left, a);
      pcFilesEl.appendChild(row);
    }
  }

  function wsSend(obj) {
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify(obj));
      return true;
    }
    return false;
  }

  function connect() {
    if (!token) { setStatus(false, 'Missing token — scan QR'); return; }
    clearTimeout(reconnectTimer);
    setStatus(null, 'Connecting…');
    const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
    ws = new WebSocket(`${proto}//${location.host}/ws?token=${encodeURIComponent(token)}`);
    ws.onopen = () => { setStatus(true, 'Connected'); refreshFiles(); };
    ws.onclose = () => {
      setStatus(false, 'Reconnecting…');
      reconnectTimer = setTimeout(connect, 2000);
    };
    ws.onerror = () => {};
    ws.onmessage = (ev) => {
      try {
        const msg = JSON.parse(ev.data);
        if (msg.type === 'clipboard' && typeof msg.text === 'string') {
          setPcText(msg.text);
          toast('Received text from PC');
        } else if (msg.type === 'files' && Array.isArray(msg.files)) {
          renderFiles(msg.files);
        } else if (msg.type === 'audio') {
          if (typeof msg.volume === 'number') {
            volSlider.value = Math.round(msg.volume);
            volVal.textContent = Math.round(msg.volume) + '%';
          }
        }
      } catch (_) {}
    };
  }

  async function refreshFiles() {
    if (!token) return;
    try {
      const r = await fetch('/api/files', { headers: { 'X-Token': token } });
      if (r.ok) renderFiles(await r.json());
    } catch (_) {}
  }

  $('copyPcBtn').onclick = () => copyText(lastPcText);
  $('pullPcBtn').onclick = async () => {
    try {
      const r = await fetch('/api/clipboard', { headers: { 'X-Token': token } });
      if (!r.ok) { toast('Unauthorized'); return; }
      const j = await r.json();
      setPcText(j.text || '');
      if (j.text) toast('Loaded PC clipboard'); else toast('PC clipboard is empty');
    } catch (_) { toast('Connection error'); }
  };

  $('sendClipBtn').onclick = async () => {
    const text = sendTextEl.value;
    if (!text) return;
    if (wsSend({ type: 'clipboard', text })) {
      toast('Copied to PC');
      return;
    }
    try {
      const r = await fetch('/api/clipboard', { method: 'POST', headers: { 'X-Token': token, 'Content-Type': 'text/plain; charset=utf-8' }, body: text });
      toast(r.ok ? 'Copied to PC' : 'Failed (' + r.status + ')');
    } catch (_) { toast('Connection error'); }
  };

  $('uploadBtn').onclick = () => fileInput.click();
  fileInput.onchange = async () => {
    const files = Array.from(fileInput.files || []);
    fileInput.value = '';
    for (const file of files) {
      if (file.size > 256 * 1024 * 1024) {
        toast(file.name + ' exceeds 256 MB limit');
        continue;
      }
      await uploadOne(file);
    }
  };

  function uploadOne(file) {
    return new Promise((resolve) => {
      uploadProg.style.display = 'block';
      uploadBar.style.width = '0%';
      uploadInfo.textContent = 'Uploading ' + file.name + '…';
      const xhr = new XMLHttpRequest();
      xhr.open('POST', '/api/upload?name=' + encodeURIComponent(file.name));
      xhr.setRequestHeader('X-Token', token);
      xhr.setRequestHeader('X-Filename', encodeURIComponent(file.name));
      xhr.upload.onprogress = (e) => {
        if (e.lengthComputable) {
          const pct = Math.round((e.loaded / e.total) * 100);
          uploadBar.style.width = pct + '%';
          uploadInfo.textContent = `${file.name}: ${pct}% (${fmtBytes(e.loaded)} / ${fmtBytes(e.total)})`;
        }
      };
      xhr.onload = () => {
        if (xhr.status >= 200 && xhr.status < 300) {
          uploadBar.style.width = '100%';
          uploadInfo.textContent = 'Saved ' + file.name;
          toast('Sent ' + file.name);
        } else {
          uploadInfo.textContent = 'Upload failed: HTTP ' + xhr.status;
          toast('Upload failed');
        }
        resolve();
      };
      xhr.onerror = () => { uploadInfo.textContent = 'Upload error'; toast('Upload error'); resolve(); };
      xhr.send(file);
    });
  }

  let volDebounce = null;
  volSlider.oninput = () => {
    volVal.textContent = volSlider.value + '%';
    clearTimeout(volDebounce);
    volDebounce = setTimeout(() => wsSend({ type: 'volume', value: Number(volSlider.value) }), 60);
  };
  $('muteBtn').onclick = () => wsSend({ type: 'mute' });
  $('prevBtn').onclick = () => wsSend({ type: 'media', cmd: 'prev' });
  $('playBtn').onclick = () => wsSend({ type: 'media', cmd: 'play_pause' });
  $('nextBtn').onclick = () => wsSend({ type: 'media', cmd: 'next' });
  $('lockBtn').onclick = () => {
    if (!lockArmed) {
      lockArmed = true;
      $('lockBtn').textContent = 'Tap again to lock PC';
      clearTimeout(lockTimer);
      lockTimer = setTimeout(() => { lockArmed = false; $('lockBtn').textContent = 'Lock PC'; }, 3500);
      return;
    }
    lockArmed = false;
    $('lockBtn').textContent = 'Lock PC';
    wsSend({ type: 'lock' });
    toast('PC locked');
  };

  document.addEventListener('visibilitychange', () => {
    if (!document.hidden && (!ws || ws.readyState !== WebSocket.OPEN)) connect();
  });

  renderFiles([]);
  connect();
})();
