// Load BEFORE js_bridge.js. Emulates flutter_inappwebview.callHandler over the local printer-bridge.
(function () {
  if (window.flutter_inappwebview) return;
  var BASE = window.BRIDGE_URL || "http://127.0.0.1:9100";
  window.flutter_inappwebview = {
    callHandler: function (name, payload) {
      return fetch(BASE + "/" + name, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload || {}),
      }).then(function (r) {
        return r.json().then(function (j) {
          if (!r.ok) throw new Error(j.error || r.statusText);
          return j;
        });
      });
    },
  };
  setTimeout(function () { window.dispatchEvent(new Event("flutterInAppWebViewPlatformReady")); }, 0);
})();
