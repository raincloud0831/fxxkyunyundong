(function () {
  if (window.__fxxkRustBridgeInstalled) return;
  window.__fxxkRustBridgeInstalled = true;

  const pending = new Map();
  let seq = 0;

  function invoke(method, args) {
    return new Promise(function (resolve) {
      const id = ++seq;
      pending.set(id, resolve);
      try {
        window.ipc.postMessage(JSON.stringify({
          id: id,
          method: method,
          args: args === undefined ? null : args
        }));
      } catch (err) {
        pending.delete(id);
        resolve({ __error: '原生桥接不可用：' + err });
      }
    });
  }

  window.__fxxkRustBridgeResolve = function (id, payloadJson) {
    const resolve = pending.get(id);
    if (!resolve) return;
    pending.delete(id);
    let value;
    try {
      value = JSON.parse(payloadJson);
    } catch (err) {
      value = { __error: '桥接返回解析失败' };
    }
    resolve(value);
  };

  // 与原 PyQt 版 window.pywebview.api 保持同一形状：任意桥接方法都返回 Promise。
  const api = new Proxy({}, {
    get: function (_target, prop) {
      if (typeof prop !== 'string') return undefined;
      return function (args) { return invoke(prop, args); };
    }
  });

  const native = {
    api: api,
    openUrl: function (url) { invoke('__open_url', String(url || '')); },
    openPath: function (path) { invoke('__open_path', String(path || '')); },
    copyText: function (text) { invoke('__copy_text', String(text || '')); }
  };

  // ── 全界面水印：固定全屏透明层，pointer-events:none，不创建任何原生窗口 ──
  const wm = { lines: ['fxxkyunyundong', '未登录 · 暂无实名信息', '登录后自动显示水印'] };
  function xmlEscape(value) {
    return String(value == null ? '' : value).replace(/[&<>"']/g, function (ch) {
      return { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&apos;' }[ch];
    });
  }
  function renderWatermark() {
    const host = document.body || document.documentElement;
    if (!host) return;
    let layer = document.getElementById('fxxk-watermark-layer');
    if (!layer) {
      layer = document.createElement('div');
      layer.id = 'fxxk-watermark-layer';
      layer.setAttribute('aria-hidden', 'true');
    }
    layer.style.cssText = [
      'position:fixed!important', 'inset:0!important', 'width:100vw!important', 'height:100vh!important',
      'display:block!important', 'visibility:visible!important', 'opacity:1!important',
      'z-index:2147483000!important', 'pointer-events:none!important',
      'user-select:none!important', '-webkit-user-select:none!important',
      'overflow:hidden!important', 'background-repeat:repeat!important',
      'background-size:520px 290px!important', 'margin:0!important', 'padding:0!important'
    ].join(';');
    const a = xmlEscape(wm.lines[0]);
    const b = xmlEscape(wm.lines[1]);
    const c = xmlEscape(wm.lines[2]);
    const svg = '<svg xmlns="http://www.w3.org/2000/svg" width="520" height="290" viewBox="0 0 520 290">' +
      '<g transform="rotate(-24 260 145)" text-anchor="middle" font-family="Microsoft YaHei UI,Microsoft YaHei,sans-serif" fill="#7b879b" fill-opacity="0.38">' +
      '<text x="260" y="136" font-size="19" font-weight="600">' + a + '</text>' +
      '<text x="260" y="162" font-size="17.5" font-weight="500">' + b + '</text>' +
      '<text x="260" y="187" font-size="17.5" font-weight="500">' + c + '</text>' +
      '</g></svg>';
    layer.style.backgroundImage = 'url("data:image/svg+xml;charset=utf-8,' + encodeURIComponent(svg) + '")';
    if (layer.parentNode !== host) host.appendChild(layer);
  }
  window.__fxxkSetWatermark = function (lines) {
    if (Array.isArray(lines) && lines.length >= 3 && lines.slice(0, 3).every(function (s) { return typeof s === 'string' && s.trim(); })) {
      wm.lines = lines.slice(0, 3).map(function (s) { return s.trim(); });
    }
    renderWatermark();
  };
  window.__fxxkEnsureWatermark = renderWatermark;
  if (document.body) renderWatermark();

  window.pywebview = native;
  document.addEventListener('DOMContentLoaded', function () {
    renderWatermark();
    document.dispatchEvent(new CustomEvent('pywebviewready', { detail: native }));
  }, { once: true });
})();
