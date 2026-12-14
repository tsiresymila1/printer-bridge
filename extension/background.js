// Main-frame load failed (no internet, DNS, server down) -> show the local offline page, like the bridge's error.html.
chrome.webNavigation.onErrorOccurred.addListener((d) => {
  if (d.frameId !== 0 || d.error === "net::ERR_ABORTED") return;
  if (d.url.startsWith("chrome-extension://") || d.url.startsWith("file://")) return;
  chrome.tabs.update(d.tabId, { url: chrome.runtime.getURL("offline.html") + "?u=" + encodeURIComponent(d.url) });
});
