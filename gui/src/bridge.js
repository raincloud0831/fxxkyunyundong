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

  window.pywebview = native;
  document.addEventListener('DOMContentLoaded', function () {
    document.dispatchEvent(new CustomEvent('pywebviewready', { detail: native }));
  }, { once: true });
})();
