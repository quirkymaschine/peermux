// Peermux in a browser. The terminal area is the peermux client itself,
// running in `peermux web` and drawn here by xterm.js; this file is the
// connection to it and the page around it.
"use strict";
(() => {
  const $ = (id) => document.getElementById(id);

  function notice(text) {
    $("notice").textContent = text || "";
    $("notice").hidden = !text;
  }

  async function api(method, path, body) {
    const r = await fetch(path, {
      method,
      credentials: "same-origin",
      headers: body ? { "content-type": "application/json" } : {},
      body: body ? JSON.stringify(body) : undefined,
    });
    const data = await r.json().catch(() => ({}));
    if (!r.ok) throw Object.assign(new Error(data.error || r.statusText), { status: r.status });
    return data;
  }

  // The secret of the link: used once, then gone from the address bar.
  async function signIn() {
    const m = location.hash.match(/token=([0-9a-fA-F]{64})/);
    if (!m) return;
    history.replaceState(null, "", location.pathname);
    await api("POST", "/api/login", { token: m[1] });
  }

  let term, fit, ws;

  function copy(text) {
    if (navigator.clipboard && window.isSecureContext) {
      navigator.clipboard.writeText(text).catch(() => {});
      return;
    }
    // Not a secure context (plain http from another machine): the old way.
    const t = document.createElement("textarea");
    t.value = text;
    t.style.position = "fixed";
    t.style.opacity = "0";
    document.body.appendChild(t);
    t.select();
    try { document.execCommand("copy"); } catch (_) { /* nothing more to try */ }
    t.remove();
    term.focus();
  }

  function connect(session) {
    term.reset();
    fit.fit();
    const q = new URLSearchParams({ rows: term.rows, cols: term.cols });
    if (session) q.set("session", session);
    const scheme = location.protocol === "https:" ? "wss" : "ws";
    ws = new WebSocket(`${scheme}://${location.host}/ws?${q}`);
    ws.binaryType = "arraybuffer";
    ws.onmessage = (e) => {
      if (typeof e.data !== "string") return term.write(new Uint8Array(e.data));
      const m = JSON.parse(e.data);
      if (m.type === "copy") copy(m.text);
      else if (m.type === "bye") notice(m.text);
      else if (m.type === "view") document.dispatchEvent(new CustomEvent("peermux-view", { detail: m.view }));
    };
    ws.onclose = () => document.dispatchEvent(new CustomEvent("peermux-closed"));
    notice("");
    term.focus();
  }

  function send(data) {
    if (ws && ws.readyState === WebSocket.OPEN) ws.send(data);
  }

  function startTerminal() {
    term = new Terminal({
      fontFamily: 'ui-monospace, "SF Mono", Menlo, Consolas, "DejaVu Sans Mono", monospace',
      fontSize: 14,
      scrollback: 0,
      cursorBlink: true,
      macOptionIsMeta: true,
      theme: { background: "#1c1c1c" },
    });
    fit = new FitAddon.FitAddon();
    term.loadAddon(fit);
    term.open($("screen"));
    const enc = new TextEncoder();
    term.onData((d) => send(enc.encode(d)));
    term.onBinary((d) => send(Uint8Array.from(d, (c) => c.charCodeAt(0))));
    term.onResize(({ rows, cols }) => send(JSON.stringify({ type: "resize", rows, cols })));
    new ResizeObserver(() => fit.fit()).observe($("screen"));
  }

  window.peermux = { api, connect, send, notice, command: (text) => send(JSON.stringify({ type: "command", text })) };

  (async () => {
    try {
      await signIn();
      await api("GET", "/api/state");
    } catch (e) {
      return notice(e.message);
    }
    startTerminal();
    connect(new URLSearchParams(location.search).get("session"));
  })();
})();
