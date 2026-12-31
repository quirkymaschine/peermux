// Peermux in a browser. The terminal area is the peermux client itself,
// running in `peermux web` and drawn here by xterm.js; this file is the
// connection to it and the page around it: tabs to click, a start page,
// a view of what programs opened, keys for a touch screen.
"use strict";
(() => {
  const $ = (id) => document.getElementById(id);
  const small = window.matchMedia("(max-width: 700px)");
  let S = {}; // the page's words, from the server's catalogue
  let state = { sessions: [], aliases: [], hosts: [], hints: true };
  let term, fit, ws;
  let view = null; // what the client says is on screen: session and tabs
  let menuAt = () => {}; // show the menu of a pane, at a point of the page
  let menuView = () => {}; // the view changed: what the menu makes of it
  let touched = 0; // when a finger was last on the terminal
  let shownTab = ""; // the active tab last scrolled into view
  let renewing = false; // trading the sign-in for a new one, about to reload
  let pending = null; // a command to say once attached
  let sticky = { ctrl: false, alt: false };
  let watching = null; // the timer of the programs' view
  let offerCopy = () => {}; // show or hide the button that copies a selection
  let refit = () => {}; // size the terminal to the room it has

  // An element: tag, properties, children. Text only, never markup.
  function el(tag, props, ...kids) {
    const e = document.createElement(tag);
    for (const [k, v] of Object.entries(props || {})) {
      if (k === "class") e.className = v;
      else if (k === "on") for (const [name, f] of Object.entries(v)) e.addEventListener(name, f);
      else e[k] = v;
    }
    for (const kid of kids.flat()) if (kid != null) e.append(kid);
    return e;
  }

  // Text with `commands` in it: the commands set apart as code.
  function rich(text) {
    return String(text || "").split("`").map((part, i) => (i % 2 ? el("code", { textContent: part }) : part));
  }

  // A line above the page: something that went wrong, or ("info") news.
  function notice(text, kind) {
    const n = $("notice");
    n.className = kind === "info" ? "info" : "error";
    n.setAttribute("role", kind === "info" ? "status" : "alert");
    n.replaceChildren(...rich(text));
    n.hidden = !text;
  }

  // The terminal client's last words, "[detached]", as a sentence.
  function sentence(text) {
    const t = String(text || "").replace(/^\[(.*)\]$/, "$1");
    return t ? t[0].toUpperCase() + t.slice(1) + (/[.!?]$/.test(t) ? "" : ".") : "";
  }

  // Who this browser is to the server, since signing in: an id, when it
  // runs out, and from when it can be renewed. Kept for this origin alone
  // (the port is part of that) and sent by the page itself: a cookie would
  // go to every port of this host.
  const KEY = "peermux-session";
  function signed() {
    try {
      const s = JSON.parse(localStorage.getItem(KEY) || "null");
      return s && typeof s.session === "string" ? s : null;
    } catch (_) {
      return null;
    }
  }
  const who = () => (signed() || {}).session || "";

  async function api(method, path, body) {
    const headers = body ? { "content-type": "application/json" } : {};
    const sent = who();
    if (sent) headers.authorization = `Bearer ${sent}`;
    const r = await fetch(path, { method, credentials: "omit", headers, body: body ? JSON.stringify(body) : undefined });
    const data = await r.json().catch(() => ({}));
    // Another tab has put a newer sign-in there meanwhile: with that, then.
    if (r.status === 401 && sent && who() && who() !== sent) return api(method, path, body);
    if (r.status === 401) localStorage.removeItem(KEY);
    if (!r.ok) throw Object.assign(new Error(data.error || r.statusText), { status: r.status });
    return data;
  }

  const time = (unix) => new Date(unix * 1000).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });

  // The form a browser signs in with.
  function signInForm(note) {
    if (ws) {
      ws.onclose = null;
      ws.close();
      ws = null;
    }
    view = null;
    show("login");
    $("top").hidden = true;
    drawFoot();
    notice(note || "", "info");
    const box = el("input", { type: "password", id: "passphrase", autocomplete: "off", autocapitalize: "off", spellcheck: false });
    box.setAttribute("autocorrect", "off");
    const seen = el("input", { type: "checkbox", on: { change: () => { box.type = seen.checked ? "text" : "password"; } } });
    const form = el(
      "form",
      {
        on: {
          submit: async (e) => {
            e.preventDefault();
            try {
              localStorage.setItem(KEY, JSON.stringify(await api("POST", "/api/login", { passphrase: box.value })));
            } catch (err) {
              box.select();
              return notice(err.message);
            }
            boot();
          },
        },
      },
      el("label", { htmlFor: "passphrase", class: "over", textContent: S.passphrase }),
      box,
      el("label", null, seen, S.show),
      el("button", { type: "submit", class: "main", textContent: S.sign_in }),
    );
    $("login").replaceChildren(el("section", null, el("h1", { textContent: "Peermux" }), el("p", null, ...rich(S.sign_in_what)), form));
    box.focus();
  }

  // The line at the bottom, in the last stretch of a sign-in: until when,
  // and the way to stay.
  function drawFoot() {
    const s = signed();
    const due = !!s && !!s.renew_from && Date.now() / 1000 >= s.renew_from && $("login").hidden;
    $("foot").hidden = !due;
    if (!due) return;
    const stay = el("button", { type: "button", class: "link", textContent: S.stay, on: { click: renew } });
    $("foot").replaceChildren(`${S.until} ${time(s.expires)} · `, stay);
  }

  // Trade the sign-in for a new one and load the page again, into the
  // session that is on screen.
  async function renew() {
    // The old sign-in ends with the trade, and the terminal on it is told
    // so: that goodbye is expected here and must not sign the page out.
    const session = view && view.session ? `?session=${encodeURIComponent(view.session)}` : "";
    renewing = true;
    try {
      localStorage.setItem(KEY, JSON.stringify(await api("POST", "/api/renew")));
    } catch (e) {
      renewing = false;
      return e.status === 401 ? signInForm(S.ran_out) : notice(e.message);
    }
    location.replace(location.pathname + session);
  }

  async function refresh() {
    state = await api("GET", "/api/state");
    S = state.strings;
  }

  // ---- the terminal ------------------------------------------------------

  function copy(text) {
    if (navigator.clipboard && window.isSecureContext) {
      navigator.clipboard.writeText(text).catch(() => {});
      return;
    }
    // Not a secure context (plain http from another machine): the old way.
    const t = el("textarea", { value: text });
    t.style.position = "fixed";
    t.style.opacity = "0";
    document.body.append(t);
    t.select();
    try { document.execCommand("copy"); } catch (_) { /* nothing more to try */ }
    t.remove();
    term.focus();
  }

  function send(data) {
    if (ws && ws.readyState === WebSocket.OPEN) ws.send(data);
  }

  // Pasted text goes marked as pasted, so that nothing in it is read as
  // keys: the client always understands the marks. Without escapes, which
  // could end the marking early. The page does this itself: xterm.js marks
  // a paste only in some modes and leaves escapes in.
  function paste(text) {
    const clean = (text || "").replace(/\x1b/g, "").replace(/\r?\n/g, "\r");
    if (clean) send(new TextEncoder().encode(`\x1b[200~${clean}\x1b[201~`));
  }

  const command = (text) => send(JSON.stringify({ type: "command", text }));
  const bytes = (text) => send(new TextEncoder().encode(text));

  // A word of a command: quoted, if it can be.
  function word(text) {
    return /^[^'\s\x00-\x1f]+$/.test(text) ? `'${text}'` : null;
  }

  function startTerminal() {
    const mono = getComputedStyle(document.documentElement).getPropertyValue("--mono");
    term = new Terminal({
      // The user's font first, if they named one: a name, nothing more.
      fontFamily: (/^[\w .-]+$/.test(state.font || "") ? `"${state.font}", ` : "") + mono,
      fontSize: small.matches ? 12 : 14,
      scrollback: 0,
      cursorBlink: true,
      macOptionIsMeta: true,
      theme: { background: "#1c1c1c" },
    });
    fit = new FitAddon.FitAddon();
    term.loadAddon(fit);
    term.open($("screen"));
    term.onData((d) => {
      // The keys of the key row that hold for the next key typed.
      if (d.length === 1 && sticky.ctrl) d = String.fromCharCode(d.toUpperCase().charCodeAt(0) & 31);
      if (sticky.alt) d = "\x1b" + d;
      if (sticky.ctrl || sticky.alt) {
        sticky = { ctrl: false, alt: false };
        drawKeys();
      }
      bytes(d);
    });
    touchMouse($("screen"));
    paneMenu($("screen"));
    filesDrop($("screen"));
    term.onBinary((d) => send(Uint8Array.from(d, (c) => c.charCodeAt(0))));
    term.onResize(({ rows, cols }) => send(JSON.stringify({ type: "resize", rows, cols })));
    // Once the room has stopped changing: every new size is a resize for
    // each program on screen, and a bar slides through many.
    let fitting = 0;
    refit = () => {
      clearTimeout(fitting);
      fitting = setTimeout(() => { if (!$("term").hidden) fit.fit(); }, 60);
    };
    new ResizeObserver(refit).observe($("screen"));
    // Before xterm.js sees it.
    $("screen").addEventListener(
      "paste",
      (e) => {
        e.preventDefault();
        e.stopPropagation();
        paste(e.clipboardData.getData("text/plain"));
      },
      true,
    );
  }

  // ---- a finger as a mouse ----------------------------------------------

  // xterm.js gives a finger no mouse. While the client asks for the mouse,
  // a tap is a click, a swipe up or down the wheel, and a press held and
  // then dragged a selection: sent as the reports a terminal's mouse makes.
  function touchMouse(box) {
    const HOLD = 500; // ms a finger rests before it drags a selection
    const SLOP = 8; // px a finger may wander and still be a tap
    let t = null;
    let dragged = false; // the last touch was a press held and dragged
    const button = el("button", { id: "copysel", type: "button", hidden: true });
    // Offered only while the client says text is selected: the same key
    // anywhere else would be typed into the program.
    offerCopy = () => {
      button.textContent = S.copy_selection;
      button.hidden = !(dragged && view && view.selecting);
    };
    button.addEventListener("click", () => {
      if (view && view.selecting) bytes("y");
      dragged = false;
      offerCopy();
      term.focus();
    });
    $("term").append(button);

    const wanted = () => term.modes.mouseTrackingMode !== "none";
    const grid = () => (box.querySelector(".xterm-screen") || box).getBoundingClientRect();
    const cell = (touch) => {
      const r = grid();
      const at = (px, size, n) => Math.min(n, Math.max(1, Math.floor((px / size) * n) + 1));
      return { x: at(touch.clientX - r.left, r.width, term.cols), y: at(touch.clientY - r.top, r.height, term.rows) };
    };
    const report = (b, c, up) => bytes(`\x1b[<${b};${c.x};${c.y}${up ? "m" : "M"}`);
    const mine = (e) => t && Array.from(e.changedTouches).find((f) => f.identifier === t.id);
    const end = () => {
      if (!t) return;
      clearTimeout(t.timer);
      if (t.mode === "drag") report(0, t.cell, true);
      t = null;
    };

    box.addEventListener("touchstart", (e) => {
      touched = Date.now();
      dragged = false;
      offerCopy();
      // A second finger: not a gesture of ours.
      if (t || e.touches.length !== 1 || !wanted()) return end();
      const f = e.changedTouches[0];
      const now = { id: f.identifier, x: f.clientX, y: f.clientY, cell: cell(f), mode: null, timer: 0, moved: false };
      now.timer = setTimeout(() => {
        if (t !== now) return;
        now.mode = "drag";
        report(0, now.cell, false);
        if (navigator.vibrate) navigator.vibrate(10);
      }, HOLD);
      t = now;
    }, { passive: true });

    box.addEventListener("touchmove", (e) => {
      const f = mine(e);
      if (!f) return;
      e.preventDefault();
      if (!t.mode && Math.hypot(f.clientX - t.x, f.clientY - t.y) > SLOP) {
        clearTimeout(t.timer);
        t.mode = "swipe";
      }
      if (t.mode === "swipe") {
        // The text follows the finger: a turn of the wheel is three
        // rows, so one for each three the finger travels. Down shows
        // what is above, as the screen under a finger does.
        const step = (grid().height / term.rows) * 3;
        while (Math.abs(f.clientY - t.y) >= step) {
          const down = f.clientY > t.y;
          report(down ? 64 : 65, t.cell, false);
          t.y += down ? step : -step;
        }
      } else if (t.mode === "drag") {
        const c = cell(f);
        if (c.x !== t.cell.x || c.y !== t.cell.y) {
          t.moved = true;
          t.cell = c;
          report(32, c, false);
        }
      }
    }, { passive: false });

    box.addEventListener("touchend", (e) => {
      if (!mine(e)) return;
      touched = Date.now();
      // No mouse events made up from this touch: xterm.js would report
      // them a second time.
      e.preventDefault();
      const was = t;
      end();
      if (!was.mode) {
        report(0, was.cell, false);
        report(0, was.cell, true);
      } else if (was.mode === "drag" && !was.moved) {
        // Held and let go where it was: the menu of the pane under it.
        return menuAt(was.x, was.y, true);
      } else if (was.mode === "drag") {
        dragged = true;
        offerCopy();
      }
      term.focus();
    }, { passive: false });

    box.addEventListener("touchcancel", end, { passive: true });
  }

  // Attach: to a session by name, to a new one, or to the first of the
  // user's own.
  function connect(how, then) {
    show("term");
    if (ws) {
      ws.onclose = null;
      ws.close();
    }
    view = null;
    pending = then || null;
    drawTop();
    term.reset();
    fit.fit();
    const q = new URLSearchParams({ rows: term.rows, cols: term.cols });
    if (how && how.session) q.set("session", how.session);
    if (how && how.fresh) q.set("new", "1");
    if (small.matches) q.set("hints", "0");
    const scheme = location.protocol === "https:" ? "wss" : "ws";
    const used = who();
    const mine = (ws = new WebSocket(`${scheme}://${location.host}/ws?${q}`));
    ws.binaryType = "arraybuffer";
    ws.onopen = () => {
      mine.send(JSON.stringify({ type: "auth", session: used }));
      // The size may have changed while this was connecting, and that was not sent.
      mine.send(JSON.stringify({ type: "resize", rows: term.rows, cols: term.cols }));
    };
    let said = "";
    let out = false;
    ws.onmessage = (e) => {
      if (typeof e.data !== "string") return term.write(new Uint8Array(e.data));
      const m = JSON.parse(e.data);
      if (m.type === "copy") copy(m.text);
      else if (m.type === "bye") {
        if (m.signed_out) out = true;
        said = m.text;
      }
      else if (m.type === "view") {
        view = m.view;
        offerCopy();
        menuView();
        // Attached, once the client knows its session.
        if (pending && view.session) {
          command(pending);
          pending = null;
        }
        drawTop();
      }
    };
    ws.onclose = async () => {
      if (ws !== mine || renewing) return;
      const session = view && view.session ? `?session=${encodeURIComponent(view.session)}` : "";
      ws = null;
      view = null;
      if (out) {
        // Another tab of this browser may have traded the sign-in for a new
        // one, and be about to put it where this one finds it: carry on
        // with that.
        if (who() === used) await new Promise((r) => setTimeout(r, 1500));
        if (who() && who() !== used) return location.replace(location.pathname + session);
        if (ws) return;
        localStorage.removeItem(KEY);
        return signInForm(S.ran_out);
      }
      await home();
      // The client's last words: detached, or the session ended.
      notice(sentence(said), "info");
    };
    notice("");
    term.focus();
  }

  // ---- the bar on top ----------------------------------------------------

  // A tab: its name, which goes to it, and a button that closes it, after
  // asking.
  function tab(w) {
    const name = `${w.index} ${w.name}`;
    const close = el("button", { type: "button", class: "x", textContent: "×", title: S.close_tab.replace("{tab}", () => name) });
    close.setAttribute("aria-label", close.title);
    close.addEventListener("click", () => {
      ask(S.close_tab_ask.replace("{tab}", () => name), S.close, () => {
        // Still the tab that was asked about, not another that took its number.
        if (view && view.session && view.windows.some((now) => now.index === w.index && now.name === w.name)) command(`kill-window -t ${w.index}`);
      });
    });
    return el("span", { class: w.active ? "tab active" : "tab" },
      el("button", {
        type: "button",
        class: "name",
        textContent: name,
        // From the start page or the program tabs too: back to the terminal.
        on: { click: () => { show("term"); command(`select-window -t ${w.index}`); term.focus(); } },
      }),
      close,
    );
  }

  // A question in a box of its own: `label` does it, Cancel and Esc do not.
  function ask(text, label, act, otherwise) {
    const box = $("ask");
    // Esc closes it as Cancel does.
    box.oncancel = () => { if (otherwise) otherwise(); };
    const done = (yes) => {
      box.close();
      if (yes) act();
      else if (otherwise) otherwise();
    };
    box.replaceChildren(
      el("p", { textContent: text }),
      el("div", { class: "row" },
        el("button", { type: "button", textContent: S.cancel, on: { click: () => done(false) } }),
        el("button", { type: "button", class: "danger", textContent: label, on: { click: () => done(true) } }),
      ),
    );
    if (box.open) box.close();
    box.showModal();
  }

  // ---- files -------------------------------------------------------------

  const fill = (text, vars) => String(text).replace(/\{(\w+)\}/g, (all, k) => (k in vars ? vars[k] : all));
  const enc = encodeURIComponent;
  const fileUrl = (pane, path, more) => `/api/pane/${pane}/file?path=${enc(path)}${more || ""}`;
  let lastFolder = "";

  // A question with a line to type the answer on.
  function askText(text, value, label, act) {
    const box = $("ask");
    box.oncancel = null;
    const done = (yes) => {
      box.close();
      if (yes) act(input.value);
    };
    const input = el("input", {
      type: "text", value, autocapitalize: "off", spellcheck: false,
      on: { keydown: (e) => { if (e.key === "Enter") { e.preventDefault(); done(true); } } },
    });
    input.setAttribute("aria-label", text);
    box.replaceChildren(
      el("p", { textContent: text }),
      input,
      el("div", { class: "row" },
        el("button", { type: "button", textContent: S.cancel, on: { click: () => done(false) } }),
        el("button", { type: "button", textContent: label, on: { click: () => done(true) } }),
      ),
    );
    if (box.open) box.close();
    box.showModal();
    input.focus();
  }

  // One file into a folder on the machine the pane is on. The browser
  // sends it as it is read, and says how far it is.
  function sendFile(pane, file, folder, force) {
    return new Promise((resolve) => {
      const x = new XMLHttpRequest();
      x.open("POST", fileUrl(pane, folder, `&name=${enc(file.name)}${force ? "&force=1" : ""}`));
      x.setRequestHeader("authorization", `Bearer ${who()}`);
      x.upload.onprogress = (e) => {
        if (e.lengthComputable && e.total) notice(fill(S.sending, { name: file.name, percent: Math.floor((e.loaded * 100) / e.total) }), "info");
      };
      x.onload = () => {
        let data = {};
        try { data = JSON.parse(x.responseText); } catch (_) { /* not ours */ }
        if (x.status === 200) notice(fill(S.sent, { to: data.to }), "info");
        else if (x.status === 401) { localStorage.removeItem(KEY); signInForm(S.ran_out); }
        else if (x.status === 409 && !force) return ask(fill(S.replace_ask, { name: file.name }), S.replace, () => sendFile(pane, file, folder, true).then(resolve));
        else notice(data.error || fill(S.send_failed, { name: file.name }));
        resolve();
      };
      x.onerror = () => { notice(fill(S.send_failed, { name: file.name })); resolve(); };
      x.send(file);
    });
  }

  // Files the user chose or dropped: asked where to, then one after another.
  function sendFiles(files) {
    if (!files.length || !view || view.pane == null) return;
    const pane = view.pane;
    askText(fill(S.send_ask, { host: view.host }), lastFolder, S.send, async (folder) => {
      lastFolder = folder.trim();
      for (const file of files) {
        // What is there is not replaced without a word.
        const at = lastFolder ? `${lastFolder.replace(/\/+$/, "")}/${file.name}` : file.name;
        let there = false;
        try { there = !!(await api("GET", fileUrl(pane, at, "&look=1"))).found; } catch (e) {
          if (e.status === 401) return signInForm(S.ran_out);
        }
        if (there) await new Promise((next) => ask(fill(S.replace_ask, { name: file.name }), S.replace, () => sendFile(pane, file, lastFolder, true).then(next), next));
        else await sendFile(pane, file, lastFolder, false);
      }
      term.focus();
    });
  }

  // Files dropped on the terminal go to the pane that has the focus.
  function filesDrop(box) {
    const files = (e) => e.dataTransfer && [...e.dataTransfer.types].includes("Files");
    box.addEventListener("dragover", (e) => { if (files(e)) e.preventDefault(); });
    box.addEventListener("drop", (e) => {
      if (!files(e)) return;
      e.preventDefault();
      sendFiles([...e.dataTransfer.files]);
    });
  }

  function pickFiles() {
    const input = el("input", { type: "file", multiple: true, on: { change: () => sendFiles([...input.files]) } });
    input.click();
  }

  // A file from the machine the pane is on, saved by the browser as it
  // comes: the page asks for a ticket, and the browser fetches by it. A
  // folder comes as a tar.
  async function getFile(path) {
    path = path.trim();
    if (!path || !view || view.pane == null) return;
    try {
      const got = await api("POST", fileUrl(view.pane, path, "&ticket=1"));
      const a = el("a", { href: `/api/file/${got.ticket}`, download: got.name, hidden: true });
      document.body.append(a);
      a.click();
      a.remove();
      notice(fill(S.got, { name: got.name }), "info");
    } catch (e) {
      if (e.status === 401) return signInForm(S.ran_out);
      notice(e.message || fill(S.get_failed, { name: path }));
    }
    term.focus();
  }

  // The menu of a pane: on a right-click, or a finger held still. Shift
  // with the right button leaves the browser its own menu.
  function paneMenu(box) {
    const WAIT = 150; // ms for the client to say which pane the press fell on
    const menu = $("menu");
    let waiting = null;
    const close = () => {
      if (waiting) clearTimeout(waiting.timer);
      waiting = null;
      menu.hidden = true;
    };
    const item = (label, act, kind) => {
      const b = el("button", { type: "button", class: kind || "", textContent: label, on: { click: () => { close(); act(); } } });
      b.setAttribute("role", "menuitem");
      return b;
    };
    const run = (text) => () => { command(text); term.focus(); };
    const open = ({ x, y, touch }) => {
      waiting = null;
      // A program that has the mouse has its right button too.
      if (!view || !view.session || view.grabbed || $("term").hidden || $("ask").open) return;
      menu.replaceChildren(
        item(S.menu_split_right, run("split-window -h")),
        item(S.menu_split_down, run("split-window -v")),
        item(view.zoomed ? S.menu_unzoom : S.menu_zoom, run("resize-pane -Z")),
        el("hr"),
        item(S.menu_copy, run("copy-mode")),
        item(S.menu_paste, async () => {
          term.focus();
          try { paste(await navigator.clipboard.readText()); } catch (_) { notice(S.no_paste); }
        }),
        el("hr"),
        item(S.menu_send, pickFiles),
        item(S.menu_get, () => askText(fill(S.get_ask, { host: view.host }), "", S.get, getFile)),
        el("hr"),
        item(S.menu_close, () => ask(S.close_pane_ask, S.close, () => { command("kill-pane"); term.focus(); }), "danger"),
      );
      menu.setAttribute("aria-label", S.menu);
      menu.hidden = false;
      const r = menu.getBoundingClientRect();
      menu.style.left = `${Math.max(0, Math.min(x, innerWidth - r.width - 4))}px`;
      menu.style.top = `${Math.max(0, Math.min(y, innerHeight - r.height - 4))}px`;
      // A finger has no use for the focus, and moving it would fold the
      // keyboard away.
      if (!touch) menu.querySelector("button").focus();
    };
    // The press itself went to the client, which brings the pane under it
    // forward and says so: what that pane's program wants is known then.
    menuAt = (x, y, touch) => {
      close();
      waiting = { x, y, touch, timer: setTimeout(() => waiting && open(waiting), WAIT) };
    };
    menuView = () => {
      if (waiting) {
        clearTimeout(waiting.timer);
        open(waiting);
      } else if (!menu.hidden && (!view || view.grabbed)) close();
    };
    box.addEventListener("contextmenu", (e) => {
      if (e.shiftKey) return e.stopPropagation();
      e.preventDefault();
      // A finger held down says so itself, when it is lifted.
      if (e.pointerType !== "touch" && Date.now() - touched > 1000) menuAt(e.clientX, e.clientY, false);
    }, true);
    menu.addEventListener("contextmenu", (e) => e.preventDefault());
    menu.addEventListener("keydown", (e) => {
      const items = Array.from(menu.querySelectorAll("button"));
      const at = items.indexOf(document.activeElement);
      if (e.key === "Escape") {
        close();
        term.focus();
      } else if (e.key === "ArrowDown") items[(at + 1) % items.length].focus();
      else if (e.key === "ArrowUp") items[(at + items.length - 1) % items.length].focus();
      else return;
      e.preventDefault();
    });
    const away = (e) => { if (!menu.contains(e.target)) close(); };
    document.addEventListener("pointerdown", away, true);
    document.addEventListener("keydown", (e) => { if (!menu.hidden && !menu.contains(e.target)) close(); }, true);
    window.addEventListener("blur", close);
    window.addEventListener("resize", close);
  }

  function drawTop() {
    const attached = !!(view && view.session);
    $("tabs").replaceChildren(
      ...(attached ? view.windows : []).map((w) =>
        tab(w),
      ),
    );
    // The tab that was gone to, where it can be seen; not on every
    // redraw, which would undo a scroll through the tabs.
    const on = attached ? `${view.session}:${(view.windows.find((w) => w.active) || {}).index}` : "";
    if (on !== shownTab) {
      shownTab = on;
      const active = $("tabs").querySelector(".active");
      if (active) active.scrollIntoView({ block: "nearest", inline: "nearest" });
    }
    $("add").hidden = !attached;
    const pick = $("sessions");
    pick.hidden = !attached || view.sessions.length < 2;
    if (attached) pick.replaceChildren(...view.sessions.map((s) => el("option", { value: s, textContent: s, selected: s === view.session })));
    $("keyboard").hidden = !attached;
    $("agents").textContent = S.programs || "";
    $("keyboard").textContent = S.keys || "";
    for (const [id, name] of [["add", S.new_tab], ["sessions", S.session]]) {
      $(id).setAttribute("aria-label", name || "");
      $(id).title = name || "";
    }
  }

  // ---- keys for a touch screen -------------------------------------------

  function arrow(letter) {
    return (term.modes.applicationCursorKeysMode ? "\x1bO" : "\x1b[") + letter;
  }

  function drawKeys() {
    // `on` is given for the keys that hold: said to a screen reader too.
    const key = (label, act, on, name) => {
      const b = el("button", { type: "button", textContent: label, class: on ? "on" : "", on: { click: () => { act(); term.focus(); } } });
      if (on !== undefined) b.setAttribute("aria-pressed", String(!!on));
      if (name) b.setAttribute("aria-label", name);
      return b;
    };
    const hold = (name) => () => { sticky[name] = !sticky[name]; drawKeys(); };
    $("keys").replaceChildren(
      key(S.key_esc, () => bytes("\x1b")),
      key(S.key_tab, () => bytes("\t")),
      key(S.key_ctrl, hold("ctrl"), sticky.ctrl),
      key(S.key_alt, hold("alt"), sticky.alt),
      key("←", () => bytes(arrow("D")), undefined, S.key_left),
      key("↑", () => bytes(arrow("A")), undefined, S.key_up),
      key("↓", () => bytes(arrow("B")), undefined, S.key_down),
      key("→", () => bytes(arrow("C")), undefined, S.key_right),
      key(S.key_prefix, () => send(JSON.stringify({ type: "prefix" }))),
      key(S.key_zoom, () => command("resize-pane -Z")),
      key("‹", () => command("previous-window"), undefined, S.prev_tab),
      key("›", () => command("next-window"), undefined, S.next_tab),
      key(S.key_split, () => command("split-window")),
      key(S.key_copy, () => command("copy-mode")),
      key(S.key_paste, async () => {
        try { paste(await navigator.clipboard.readText()); } catch (_) { notice(S.no_paste); }
      }),
    );
  }

  // ---- the start page ----------------------------------------------------

  function show(which) {
    for (const id of ["login", "start", "watch", "term"]) $(id).hidden = id !== which;
    if (which !== "watch" && watching) {
      clearInterval(watching);
      watching = null;
    }
    $("top").hidden = false;
    // The name on top leads to the start page, or back from it.
    const where = which !== "term" && ws ? S.to_terminal : S.to_start;
    $("agents").setAttribute("aria-pressed", String(which === "watch"));
    $("agents").classList.toggle("on", which === "watch");
    $("home").setAttribute("aria-label", where || "");
    $("home").title = where || "";
  }

  // A button that asks once more before it acts.
  // A button that asks once more before it acts, saying what it will do.
  function sure(label, ask, act) {
    const b = el("button", { type: "button", textContent: label });
    // Wide enough for the question, so that nothing beside it moves.
    b.style.minWidth = `${Math.max(label.length, ask.length) + 3}ch`;
    b.addEventListener("click", () => {
      if (b.classList.contains("danger")) return act();
      b.classList.add("danger");
      b.textContent = ask;
      setTimeout(() => { b.classList.remove("danger"); b.textContent = label; }, 3000);
    });
    return b;
  }

  // A field with its name above it.
  function field(label, input) {
    return el("label", { class: "field" }, el("span", { textContent: label }), input);
  }

  async function act(f) {
    try {
      notice("");
      await f();
    } catch (e) {
      notice(e.message);
    }
  }

  // Open a target as a tab of the user's session.
  function open(target) {
    const w = word(target.trim());
    if (!w) return notice(S.bad_target);
    if (ws && view && view.session) {
      command(`new-window ${w}`);
      show("term");
      term.focus();
    } else {
      connect(null, `new-window ${w}`);
    }
  }

  function section(title, ...kids) {
    return el("section", null, el("h2", { textContent: title }), ...kids);
  }

  function rows(list, none) {
    return el("div", { class: "rows" }, list.length ? list : el("div", { class: "empty", textContent: none }));
  }

  function aliasRow(a) {
    const name = el("span", { class: "name", textContent: a.target });
    const row = el("div", { class: "row" }, name, el("span", { class: "what", textContent: a.route.join(" › ") }));
    const rename = el("button", { type: "button", textContent: S.rename });
    rename.addEventListener("click", () => {
      const box = el("input", { value: a.name, spellcheck: false, autocapitalize: "off" });
      box.setAttribute("aria-label", S.alias_name);
      const save = () => act(async () => {
        if (box.value !== a.name) await api("POST", "/api/alias", { op: "rename", name: a.name, to: box.value });
        await home();
      });
      box.addEventListener("keydown", (e) => { if (e.key === "Enter") save(); else if (e.key === "Escape") home(); });
      row.replaceChildren(box, el("button", { type: "button", class: "main", textContent: S.save, on: { click: save } }));
      box.focus();
    });
    row.append(
      el("button", { type: "button", class: "main", textContent: S.open, on: { click: () => open(a.target) } }),
      rename,
      sure(S.delete, S.delete_sure, () => act(async () => { await api("POST", "/api/alias", { op: "delete", name: a.name }); await home(); })),
    );
    return row;
  }

  async function home() {
    try {
      await refresh();
    } catch (e) {
      return e.status === 401 ? signInForm(S.ran_out) : notice(e.message);
    }
    show("start");
    drawFoot();
    drawTop();
    const own = state.sessions.filter((s) => !s.outside);
    const target = el("input", { placeholder: S.target_hint, spellcheck: false, autocapitalize: "off", autocomplete: "off" });
    target.setAttribute("aria-label", S.target_label);
    target.addEventListener("keydown", (e) => { if (e.key === "Enter") open(target.value); });
    const name = el("input", { value: state.suggest, spellcheck: false, autocapitalize: "off" });
    const route = el("input", { placeholder: S.target_hint, spellcheck: false, autocapitalize: "off" });
    const add = () => act(async () => {
      await api("POST", "/api/alias", { op: "add", name: name.value, target: route.value });
      await home();
    });
    route.addEventListener("keydown", (e) => { if (e.key === "Enter") add(); });
    $("start").replaceChildren(
      section(
        S.sessions,
        rows(
          own.map((s) =>
            el(
              "div",
              { class: "row" },
              el("span", { class: "name", textContent: s.name }),
              el("span", { class: "what", textContent: s.windows.map((w) => `${w.index} ${w.name}`).join("  ") }),
              s.attached ? el("span", { class: "tag", textContent: S.attached }) : null,
              el("button", { type: "button", class: "main", textContent: S.attach, on: { click: () => connect({ session: s.name }) } }),
            ),
          ),
          S.no_sessions,
        ),
        el("div", { class: "row" }, el("button", { type: "button", class: own.length ? "" : "main", textContent: S.new_session, on: { click: () => connect(own.length ? { fresh: true } : null) } })),
      ),
      section(S.open_target, el("div", { class: "rows" }, el("div", { class: "row" }, target, el("button", { type: "button", class: "main", textContent: S.open, on: { click: () => open(target.value) } })))),
      section(
        S.aliases,
        rows(state.aliases.map(aliasRow), S.no_aliases),
        el("h3", { textContent: S.add_alias }),
        el("div", { class: "rows" }, el("div", { class: "row end" }, field(S.name, name), field(S.route, route), el("button", { type: "button", class: "main", textContent: S.add_alias_do, on: { click: add } }))),
      ),
      section(
        S.hosts,
        rows(
          state.hosts.map((h) => el("div", { class: "row" }, el("span", { class: "name", textContent: h }), el("span", { class: "what" }), el("button", { type: "button", class: "main", textContent: S.open, on: { click: () => open(h) } }))),
          S.no_hosts,
        ),
      ),
    );
  }

  // ---- what programs opened ----------------------------------------------

  async function watch() {
    show("watch");
    const shown = new Map(); // pane id → its <pre>
    const draw = async () => {
      try {
        await refresh();
      } catch (e) {
        return notice(e.message);
      }
      const panes = [];
      for (const s of state.sessions) for (const w of s.windows) for (const p of w.panes) if (p.outside) panes.push({ s, w, p });
      const cards = panes.map(({ s, w, p }) => {
        const pre = shown.get(p.id) || el("pre");
        shown.set(p.id, pre);
        api("GET", `/api/pane/${p.id}`).then((c) => { pre.textContent = c.text.replace(/\s+$/, ""); }, () => {});
        return el(
          "div",
          { class: "pane" },
          el(
            "div",
            { class: "row" },
            el("span", { class: `dot ${p.state}` }),
            el("span", { class: "name", textContent: p.label }),
            el("span", { class: "what", textContent: `${S[`state_${p.state}`] || p.state} · ${S.word_session} ${s.name}, ${S.word_tab} ${w.index} · ${S.word_pane} %${p.id}` }),
            el("button", { type: "button", textContent: S.attach, on: { click: () => connect({ session: s.name }, `select-window -t ${w.index}`) } }),
            sure(S.close, S.close_sure, () => act(async () => { await api("DELETE", `/api/pane/${p.id}`); await draw(); })),
          ),
          pre,
        );
      });
      // Not under a button that is being pressed twice.
      if (!$("watch").querySelector("button.danger") || cards.length !== $("watch").querySelectorAll(".pane").length) {
        $("watch").replaceChildren(section(S.programs, el("p", { class: "empty", textContent: S.programs_what }), ...(cards.length ? cards : [el("div", { class: "rows" }, el("div", { class: "empty", textContent: S.no_programs }))])));
      }
    };
    await draw();
    if (watching) clearInterval(watching);
    watching = setInterval(draw, 1500);
  }

  // ---- start -------------------------------------------------------------

  // The page fills what is visible: less when a keyboard is up, more
  // when the browser's bars fold away.
  const seen = window.visualViewport;
  if (seen) {
    const root = document.documentElement;
    // The height with the browser's bars up, kept by an observer so that
    // measuring it never forces a layout.
    let barsUp = 0;
    const probe = el("div");
    Object.assign(probe.style, { position: "fixed", top: "0", left: "0", width: "0", height: "100svh", visibility: "hidden", pointerEvents: "none" });
    document.body.append(probe);
    // Safari on an iPhone folds its bar away while a field has the focus
    // and a keyboard is plugged in, yet goes on reporting the height with
    // the bar up: the space is there, so take it.
    const safari = CSS.supports("-webkit-touch-callout", "none") && !/CriOS|FxiOS|EdgiOS/.test(navigator.userAgent);
    let was = ""; // what was last set: nothing is written twice
    const size = () => {
      const a = document.activeElement;
      const typing = !!a && /^(INPUT|TEXTAREA)$/.test(a.tagName);
      const folded = safari && typing && barsUp > 0 && seen.height >= barsUp - 1;
      const now = `${folded}|${seen.height}|${seen.offsetTop}`;
      if (now !== was) {
        was = now;
        root.classList.toggle("folded", folded);
        root.style.setProperty("--app-h", `${seen.height}px`);
        root.style.setProperty("--app-top", `${seen.offsetTop}px`);
      }
      if (folded && scrollY) scrollTo(0, 0);
    };
    // At most once a frame, however many events ask.
    let due = 0;
    const soon = () => { if (!due) due = requestAnimationFrame(() => { due = 0; size(); }); };
    // The bars and the keyboard slide for a moment after the focus moves or
    // the screen turns, and say nothing while they do: look each frame for
    // that long, then stop.
    let until = 0;
    const settle = () => {
      const more = until > performance.now();
      until = performance.now() + 700;
      if (more) return;
      const step = () => { size(); if (performance.now() < until) requestAnimationFrame(step); };
      requestAnimationFrame(step);
    };
    new ResizeObserver((all) => { barsUp = all[0].contentRect.height; soon(); }).observe(probe);
    seen.addEventListener("resize", soon);
    seen.addEventListener("scroll", soon);
    window.addEventListener("scroll", soon, { passive: true });
    window.addEventListener("resize", soon);
    for (const e of ["focusin", "focusout"]) document.addEventListener(e, settle);
    for (const e of ["orientationchange", "pageshow"]) window.addEventListener(e, settle);
    document.addEventListener("visibilitychange", settle);
    size();
  }
  // Safari on a phone pinches a page whatever its viewport says.
  document.addEventListener("gesturestart", (e) => e.preventDefault());

  let started = false;

  async function boot() {
    try {
      // The page's words first: the sign-in form needs them too.
      S = await api("GET", "/api/strings");
      if (!who()) return signInForm();
      await refresh();
    } catch (e) {
      return e.status === 401 ? signInForm() : notice(e.message);
    }
    notice("");
    if (started) return home();
    started = true;
    startTerminal();
    drawKeys();
    $("keys").hidden = !small.matches;
    small.addEventListener("change", () => {
      $("keys").hidden = !small.matches;
      term.options.fontSize = small.matches ? 12 : 14;
      fit.fit();
    });
    // Each leads back to the terminal from wherever it led to.
    const back = () => (ws ? (show("term"), term.focus()) : home());
    $("home").addEventListener("click", () => ($("term").hidden ? back() : home()));
    $("agents").addEventListener("click", () => ($("watch").hidden ? watch() : back()));
    $("add").addEventListener("click", () => { command("new-window"); show("term"); term.focus(); });
    $("keyboard").addEventListener("click", () => { $("keys").hidden = !$("keys").hidden; fit.fit(); term.focus(); });
    $("sessions").addEventListener("change", (e) => {
      const w = word(e.target.value);
      // A name that cannot be written in a command: attach to it afresh.
      if (!w) return connect({ session: e.target.value });
      command(`switch-client -t ${w}`);
      show("term");
      term.focus();
    });
    const session = new URLSearchParams(location.search).get("session");
    if (session) connect({ session });
    else await home();
  }

  // Signed in from another tab of this browser while this one asks for the
  // passphrase: this one is signed in too.
  window.addEventListener("storage", (e) => { if (e.key === KEY && e.newValue && !$("login").hidden) location.reload(); });
  setInterval(drawFoot, 20000);
  boot();
})();
