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

  // Serial port (ticket kiosk). Not part of the Flutter js_bridge.js: bridge-only API.
  //   WebSerial.list()                      -> ["/dev/kiosque", "/dev/ttyUSB0", ...]
  //   WebSerial.write(data, {port, baud})   data: string or Uint8Array/array of bytes
  //   var stop = WebSerial.listen(function (bytes, text) {...}, {port, baud}, function (status) {...})
  function call(method, args) { return window.flutter_inappwebview.callHandler("Serial", { method: method, args: args || {} }); }
  window.WebSerial = {
    list: function () { return call("list"); },
    write: function (data, opts) {
      var bytes = typeof data === "string" ? new TextEncoder().encode(data) : Uint8Array.from(data);
      var bin = "";
      for (var i = 0; i < bytes.length; i++) bin += String.fromCharCode(bytes[i]);
      return call("write", { data: btoa(bin), port: opts && opts.port, baud: opts && opts.baud });
    },
    listen: function (onData, opts, onStatus) {
      var q = new URLSearchParams();
      if (opts && opts.port) q.set("port", opts.port);
      if (opts && opts.baud) q.set("baud", opts.baud);
      var es = new EventSource(BASE + "/serial/events?" + q);
      var dec = new TextDecoder();
      es.addEventListener("data", function (e) {
        var bytes = Uint8Array.from(atob(e.data), function (c) { return c.charCodeAt(0); });
        onData(bytes, dec.decode(bytes, { stream: true }));
      });
      if (onStatus) es.addEventListener("status", function (e) { onStatus(JSON.parse(e.data)); });
      return function () { es.close(); };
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
