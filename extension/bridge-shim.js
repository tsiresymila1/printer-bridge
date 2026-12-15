// Load BEFORE js_bridge.js. Emulates flutter_inappwebview.callHandler over the local printer-bridge,
// and the "OnPrinterFound" event that the Flutter app sends to the page (here fed by the bridge's SSE /events).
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

  function listen() {
    try {
      var es = new EventSource(BASE + "/events");   // reconnects by itself; first message = current list
      es.addEventListener("printers", function (e) {
        try { window.dispatchEvent(new CustomEvent("OnPrinterFound", { detail: JSON.parse(e.data) })); } catch (x) {}
      });
    } catch (x) {}
  }
  function ready() { window.dispatchEvent(new Event("flutterInAppWebViewPlatformReady")); listen(); }
  // fire after the page's inline scripts have registered their listeners (Flutter fires it once the webview is ready)
  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", function () { setTimeout(ready, 0); });
  else setTimeout(ready, 0);
})();
