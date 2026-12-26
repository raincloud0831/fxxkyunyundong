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
  const WM_TILE_W = 260;
  const WM_TILE_H = 160;
  // 开源免费标语层相对个人信息水印层错开半个格子，正好落在个人信息块之间的缝隙里
  const WM_SLOGAN_OFFSET_X = WM_TILE_W / 2;
  const WM_SLOGAN_OFFSET_Y = WM_TILE_H / 2;
  const WM_SLOGAN = '本软件完全开源免费';
  const WM_MAX_TEXT_W = 220;
  const WM_FONT_SIZE = 14;
  const WM_SLOGAN_FONT_SIZE = 14;
  const WM_LINE_GAP = 15;
  function xmlEscape(value) {
    return String(value == null ? '' : value).replace(/[&<>"']/g, function (ch) {
      return { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&apos;' }[ch];
    });
  }
  function watermarkTextWidth(text, fontSize) {
    let width = 0;
    for (const ch of String(text || '')) {
      const code = ch.codePointAt(0);
      if (ch === ' ') width += fontSize * 0.32;
      else if (code > 0x2e7f) width += fontSize;
      else if (code >= 48 && code <= 57) width += fontSize * 0.58;
      else if (code >= 65 && code <= 90) width += fontSize * 0.68;
      else width += fontSize * 0.55;
    }
    return width;
  }
  function wmText(text, fontSize, weight, y) {
    const est = watermarkTextWidth(text, fontSize);
    // 行过长时横向压缩到固定宽度，保证不会超出平铺单元被裁掉
    const fit = est > WM_MAX_TEXT_W
      ? ' textLength="' + WM_MAX_TEXT_W + '" lengthAdjust="spacingAndGlyphs"'
      : '';
    return '<text x="0" y="' + y.toFixed(1) + '" font-size="' + fontSize +
      '" font-weight="' + weight + '"' + fit + '>' + xmlEscape(text) + '</text>';
  }
  function wmBlock(cx, cy, angle, inner) {
    return '<g transform="translate(' + cx + ' ' + cy + ') rotate(' + angle + ')" text-anchor="middle">' + inner + '</g>';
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
      'overflow:hidden!important',       'background-repeat:repeat!important',
      'background-size:' + WM_TILE_W + 'px ' + WM_TILE_H + 'px,' + WM_TILE_W + 'px ' + WM_TILE_H + 'px!important',
      'background-position:0 0,' + WM_SLOGAN_OFFSET_X + 'px ' + WM_SLOGAN_OFFSET_Y + 'px!important',
      'margin:0!important', 'padding:0!important'
    ].join(';');
    const lines = wm.lines.slice(0, 4);
    const firstY = 5 - ((lines.length - 1) * WM_LINE_GAP) / 2;
    let personal = '';
    for (let i = 0; i < lines.length; i++) {
      const fontSize = i === 0 ? WM_FONT_SIZE : WM_FONT_SIZE - 1;
      const weight = i === 0 ? 600 : 500;
      personal += wmText(lines[i], fontSize, weight, firstY + i * WM_LINE_GAP);
    }
    const slogan = wmText(WM_SLOGAN, WM_SLOGAN_FONT_SIZE, 600, 5);
    const svgHead = '<svg xmlns="http://www.w3.org/2000/svg" width="' + WM_TILE_W + '" height="' + WM_TILE_H +
      '" viewBox="0 0 ' + WM_TILE_W + ' ' + WM_TILE_H + '">' +
      '<g font-family="Microsoft YaHei UI,Microsoft YaHei,sans-serif" fill="#7b879b" fill-opacity="0.40">';
    // 两层水印：个人信息层与开源免费标语层同向倾斜（向右斜），标语层错开半格落在缝隙里
    // 个人信息水印向右上斜(-24°)；标语层错开半格、反向倾斜(+24°)穿在四块个人水印之间的菱形缝隙里
    const personalSvg = svgHead + wmBlock(WM_TILE_W / 2, WM_TILE_H / 2, -24, personal) + '</g></svg>';
    const sloganSvg = svgHead + wmBlock(WM_TILE_W / 2, WM_TILE_H / 2, 24, slogan) + '</g></svg>';
    layer.style.backgroundImage =
      'url("data:image/svg+xml;charset=utf-8,' + encodeURIComponent(personalSvg) + '"),' +
      'url("data:image/svg+xml;charset=utf-8,' + encodeURIComponent(sloganSvg) + '")';
    layer.setAttribute('data-lines', String(lines.length));
    if (layer.parentNode !== host) host.appendChild(layer);
  }
  window.__fxxkSetWatermark = function (lines) {
    if (Array.isArray(lines) && (lines.length === 3 || lines.length === 4) &&
        lines.every(function (s) { return typeof s === 'string' && s.trim(); })) {
      wm.lines = lines.map(function (s) { return s.trim(); });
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
