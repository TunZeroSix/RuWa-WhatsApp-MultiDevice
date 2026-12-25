"use strict";

// ---- small helpers ----

const BASE = new URL(".", location.href);
const $ = (selector) => document.querySelector(selector);
let ids = 0;

/** Builds an element. Text always goes in as text, so names and messages can never become markup. */
function h(tag, props, ...kids) {
  const el = document.createElement(tag);
  const { value, ...rest } = props || {};
  for (const [key, val] of Object.entries(rest)) {
    if (val == null || val === false) continue;
    if (key.startsWith("on")) el.addEventListener(key.slice(2), val);
    else el.setAttribute(key, val === true ? "" : val);
  }
  el.append(...kids.flat(Infinity).filter((kid) => kid != null && kid !== false));
  if (value != null) el.value = value; // after the options of a select exist
  return el;
}

async function api(method, path, { body, form, query, device } = {}) {
  const url = new URL(path.slice(1), BASE);
  for (const [key, val] of Object.entries(query || {})) if (val !== "" && val != null) url.searchParams.set(key, val);
  const headers = device ? { "X-Device-Id": encodeURIComponent(device) } : {};
  if (body) headers["Content-Type"] = "application/json";
  let res;
  try {
    res = await fetch(url, { method, headers, body: form || (body && JSON.stringify(body)) });
  } catch {
    throw new Error("The server does not answer. Is it still running?");
  }
  const text = await res.text();
  let data;
  try { data = JSON.parse(text); } catch { data = text; }
  if (!res.ok) {
    const err = new Error(data.message || `The server answered with error ${res.status}`);
    throw Object.assign(err, { code: data.code, data });
  }
  return data;
}
const mine = (method, path, options) => api(method, path, { ...options, device: current });
const devicePath = (id, rest = "") => `/devices/${encodeURIComponent(id)}${rest}`;

let toastTimer;
function toast(text, bad) {
  const el = $("#toast");
  el.textContent = text;
  el.dataset.bad = !!bad;
  if (el.matches(":popover-open")) el.hidePopover();
  el.showPopover(); // again on top of any open dialog
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => el.hidePopover(), bad ? 8000 : 3500);
}

/** Runs an action with its button switched off, and shows what went wrong. */
async function run(button, action) {
  if (button) button.disabled = true;
  try {
    return await action();
  } catch (err) {
    toast(err.code === "DEVICE_NOT_READY" ? "This account is not connected. Sign in or reconnect it under Accounts." : err.message, true);
  } finally {
    if (button) button.disabled = false;
  }
}
const button = (label, action, cls, extra) =>
  h("button", { type: "button", class: cls, onclick: (e) => run(e.currentTarget, action), ...extra }, label);

function form(fields, label, submit, ...more) {
  const send = h("button", { class: "btn-main" }, label);
  const el = h("form", { class: "stack", onsubmit: (e) => { e.preventDefault(); run(send, () => submit(el)); } },
    fields, h("div", { class: "row" }, send, more));
  return el;
}

/** One labelled input: {name, label, type, hint, req, options, value}. */
function field(f) {
  const id = `f${++ids}`;
  const props = { id, name: f.name, required: f.req, placeholder: f.ph, "aria-describedby": f.hint && `${id}h`, list: f.list, autocomplete: "off" };
  const hint = f.hint && h("small", { id: `${id}h`, class: "block text-sm font-normal text-soft" }, f.hint);
  if (f.type === "check") {
    return h("div", { class: "flex items-start gap-2.5" }, h("input", { ...props, type: "checkbox", checked: !!f.value }), h("label", { for: id }, f.label, hint));
  }
  let input;
  if (f.type === "area") input = h("textarea", { ...props, value: f.value });
  else if (f.type === "select") input = h("select", { ...props, value: f.value }, f.options.map(([val, text]) => h("option", { value: val }, text)));
  else input = h("input", { ...props, type: f.type || "text", accept: f.accept, min: f.min, max: f.max, step: f.step, value: f.value });
  return h("div", { class: "grid content-start gap-1" }, h("label", { for: id, class: "text-sm font-semibold" }, f.label), input, hint);
}

function dialog(title, ...kids) {
  const id = `f${++ids}`;
  const el = h("dialog", { "aria-labelledby": id },
    h("header", { class: "mb-4 flex items-start justify-between gap-4" }, h("h2", { id }, title), h("button", { type: "button", class: "btn-plain", onclick: () => el.close() }, "Close")), kids);
  el.addEventListener("close", () => el.remove());
  document.body.append(el);
  el.showModal();
  return el;
}

function ask(title, text, yes) {
  return new Promise((resolve) => {
    const el = dialog(title, h("div", { class: "stack" }, h("p", {}, text), h("div", { class: "row" },
      h("button", { type: "button", class: "btn-main", onclick: () => { resolve(true); el.close(); } }, yes),
      h("button", { type: "button", onclick: () => el.close() }, "Cancel"))));
    el.addEventListener("close", () => resolve(false));
  });
}

const page = (title, about, ...actions) =>
  h("div", { class: "mb-5 flex flex-wrap items-end justify-between gap-x-5 gap-y-3" }, h("div", {}, h("h1", {}, title), about && h("p", { class: "mt-1 max-w-[62ch] text-soft" }, about)), h("div", { class: "row" }, actions));
const empty = (text, ...more) => h("div", { class: "grid justify-items-center gap-3 px-5 py-10 text-center text-soft" }, h("p", {}, text), more);
const lines = (text) => text.split("\n").map((s) => s.trim()).filter(Boolean);
const when = (iso) => {
  const date = new Date(iso);
  if (!iso || date.getFullYear() < 2000) return "";
  const today = date.toDateString() === new Date().toDateString();
  return date.toLocaleString([], today ? { timeStyle: "short" } : { dateStyle: "medium", timeStyle: "short" });
};
async function copy(text) {
  try {
    await navigator.clipboard.writeText(text);
    toast("Copied");
  } catch {
    toast("The browser did not allow copying. Select the text and copy it yourself.", true);
  }
}

// ---- accounts ----

let devices = [];
let current = localStorage.getItem("account") || "";
/** What the open page wants to hear about: devices, chats, schedules. */
let listeners = {};

const title = (d) => d.display_name || d.phone_number || d.id;
function tint(el, id) {
  let n = 0;
  for (const c of id) n = (n * 31 + c.codePointAt(0)) % 360;
  el.style.setProperty("--tint", id ? `hsl(${n} 60% 48%)` : "");
  return el;
}
function state(d) {
  if (d.state === "logged_in") return ["Online", "text-good"];
  if (!d.jid) return ["Not signed in", "text-soft"];
  return d.state === "disconnected" ? ["Offline", "text-bad"] : ["Connecting", "text-warn"];
}
const badge = (d) => h("span", { class: `text-sm font-semibold whitespace-nowrap before:mr-1.5 before:inline-block before:size-2 before:rounded-full before:bg-current ${state(d)[1]}` }, state(d)[0]);

async function loadDevices() {
  devices = (await api("GET", "/devices")).results;
  const known = devices.some((d) => d.id === current);
  const before = current;
  if (!known) current = devices[0]?.id || "";
  $("#account").replaceChildren(...(devices.length ? devices.map((d) => h("option", { value: d.id }, title(d) + (d.state === "logged_in" ? "" : " (offline)"))) : [h("option", { value: "" }, "No account yet")]));
  $("#account").value = current;
  tint($("#acting"), current);
  if (before !== current) render();
  else listeners.devices?.();
}

function accounts() {
  const box = h("div", { class: "grid grid-cols-[repeat(auto-fill,minmax(min(100%,21rem),1fr))] gap-4" });
  const draw = () => box.replaceChildren(...(devices.length ? devices.map(card) : [
    h("div", { class: "panel" }, empty("Add your first account, then scan a QR code with your phone.", button("Add account", addAccount, "btn-main")))]));
  listeners.devices = draw;
  draw();
  return [page("Accounts", "Every WhatsApp number this server looks after. Each one works on its own.", button("Add account", addAccount, "btn-main")), box];
}

function card(d) {
  const linked = !!d.jid;
  return tint(h("article", { class: "panel tinted grid content-between gap-4" },
    h("div", {}, h("div", { class: "row mb-1 justify-between" }, h("h2", { class: "wrap-anywhere" }, title(d)), badge(d)),
      h("p", { class: "code-id" }, linked ? `+${d.phone_number}` : "No number linked"), h("p", { class: "code-id wrap-anywhere" }, `ID ${d.id}`)),
    h("div", { class: "row" },
      linked ? button("Open chats", () => use(d.id, "chats"), "btn-main") : button("Sign in", () => signIn(d), "btn-main"),
      linked && button("Reconnect", async () => { await api("POST", devicePath(d.id, "/reconnect")); toast("Reconnecting"); await loadDevices(); }),
      button("Settings", () => accountSettings(d)),
      linked && button("Sign out", async () => {
        if (!await ask(`Sign out ${title(d)}?`, "The number is unlinked from this server. You have to scan a new QR code to use it again.", "Sign out")) return;
        await api("POST", devicePath(d.id, "/logout"));
        await loadDevices();
      }),
      button("Delete", async () => {
        if (!await ask(`Delete ${title(d)}?`, "This unlinks the number and deletes its chats, scheduled messages and settings from this server. It cannot be undone. Your phone keeps everything.", "Delete account")) return;
        await api("DELETE", devicePath(d.id));
        toast("Account deleted");
        await loadDevices();
      }, "text-bad"))), d.id);
}

function use(id, view) {
  current = id;
  localStorage.setItem("account", id);
  $("#account").value = id;
  tint($("#acting"), id);
  if (location.hash === `#/${view}`) render();
  else location.hash = `#/${view}`;
}

function addAccount() {
  const box = dialog("Add account", form([
    field({ name: "display_name", label: "Name", ph: "Shop", hint: "Only you see this name." }),
    field({ name: "device_id", label: "ID", ph: "shop", hint: "Used by the API and by AI assistants. Leave it empty to get one." }),
  ], "Add and sign in", async (el) => {
    const made = (await api("POST", "/devices", { body: Object.fromEntries(new FormData(el)) })).results;
    box.close();
    await loadDevices();
    signIn(made);
  }));
}

function signIn(d) {
  const qr = h("div", { class: "grid size-66 place-items-center justify-self-center rounded-lg border border-line bg-white p-2 text-center text-neutral-600" }, "Getting a QR code");
  const code = h("div", { class: "stack", role: "status" });
  const extra = h("div", { class: "stack", role: "status" });
  let timer;
  const next = async () => {
    try {
      const { qr_link, qr_duration } = (await api("GET", devicePath(d.id, "/login"))).results;
      qr.replaceChildren(h("img", { class: "size-full [image-rendering:pixelated]", src: qr_link, alt: "QR code to scan with the phone" }));
      timer = setTimeout(() => box.open && next(), qr_duration * 1000);
    } catch (err) {
      if (err.code !== "ALREADY_LOGGED_IN" && box.open) qr.replaceChildren(h("div", { class: "stack" }, h("span", {}, err.message), button("Try again", next)));
    }
  };
  const box = dialog(`Sign in ${title(d)}`, h("div", { class: "stack" },
    h("p", {}, "On the phone, open WhatsApp, go to Settings, then Linked devices, tap Link a device and scan this code."), qr, extra, h("hr"),
    form([field({ name: "phone", label: "Or sign in with a code", req: true, ph: "628123456789", hint: "The number of the phone, with its country code. WhatsApp asks for the code under Link with phone number." })],
      "Get a code", async (el) => {
        const { pair_code } = (await api("POST", devicePath(d.id, "/login/code"), { body: { phone: el.phone.value } })).results;
        code.replaceChildren(h("p", { class: "text-center font-mono text-3xl font-bold tracking-widest" }, pair_code));
      }), code));
  const poll = setInterval(async () => {
    try {
      const status = (await api("GET", devicePath(d.id, "/status"))).results;
      if (status.is_logged_in) {
        box.close();
        toast(`${title(d)} is signed in`);
        await loadDevices();
        return;
      }
      const step = (await api("GET", devicePath(d.id, "/passkey"))).results;
      if (step.status === "awaiting_confirmation" && !extra.childElementCount) {
        extra.replaceChildren(h("p", {}, "Check that the phone shows this code:"), h("p", { class: "text-center font-mono text-3xl font-bold tracking-widest" }, step.code),
          button("The codes match", async () => { await api("POST", devicePath(d.id, "/passkey/confirm")); extra.replaceChildren(); }, "btn-main"));
      } else if (step.status === "awaiting_response") {
        extra.replaceChildren(h("p", {}, "WhatsApp asks for the passkey of this number. A web page cannot answer that, so try the code sign-in below, or answer it through the API."));
      } else if (step.status === "none") extra.replaceChildren();
    } catch { /* the next round tries again */ }
  }, 3000);
  box.addEventListener("close", () => { clearInterval(poll); clearTimeout(timer); });
  next();
}

const EVENTS = "message, message.reaction, message.edited, message.revoked, message.deleted, message.ack, chat_presence, presence, group.info, group.participants, group.joined, label.edit, label.association, newsletter.message, call.offer, call.reject, device.connected, device.disconnected, device.logged_out, device.qr";
const headerText = (text) => Object.fromEntries(lines(text).map((line) => {
  const at = line.indexOf(":");
  if (at < 1) throw new Error(`"${line}" must look like Name: value`);
  return [line.slice(0, at).trim(), line.slice(at + 1).trim()];
}));
/** Secrets are never sent to the browser, so an empty box means "keep it". */
function secretFields(now) {
  const kept = (set) => (set ? "Set. Leave empty to keep it." : "Not set.");
  return [
    field({ name: "webhook_secret", label: "Signing secret", type: "password", hint: `${kept(now.webhook_secret_set)} Your server uses it to check that a delivery is real.` }),
    field({ name: "webhook_headers", label: "Extra headers", type: "area", ph: "Authorization: Bearer …", hint: `${kept(now.webhook_headers_set)} One per line.` }),
    (now.webhook_secret_set || now.webhook_headers_set) && field({ name: "forget", label: "Remove the saved secret and headers", type: "check" }),
  ];
}
function secretValues(el) {
  const out = el.forget?.checked ? { webhook_secret: "", webhook_headers: {} } : {};
  if (el.webhook_secret.value) out.webhook_secret = el.webhook_secret.value;
  if (el.webhook_headers.value.trim()) out.webhook_headers = headerText(el.webhook_headers.value);
  return out;
}

async function accountSettings(d) {
  const [hook, proxy] = await Promise.all(["/webhook", "/proxy"].map(async (p) => (await api("GET", devicePath(d.id, p))).results));
  const result = h("p", { class: "text-sm", role: "status" });
  const box = dialog(`Settings of ${title(d)}`, h("div", { class: "stack" },
    form([field({ name: "display_name", label: "Name", value: d.display_name })], "Save name", async (el) => {
      await api("PATCH", devicePath(d.id), { body: { display_name: el.display_name.value } });
      toast("Name saved");
      await loadDevices();
    }), h("hr"),
    form([
      h("h3", {}, "Webhook"),
      field({ name: "webhook_url", label: "Address", type: "url", value: hook.webhook_url, hint: "Gets the events of this account instead of the general webhook. Empty uses the general one." }),
      field({ name: "webhook_events", label: "Only these events", value: hook.webhook_events, hint: `Separate with commas, empty means all. ${EVENTS}` }),
      secretFields(hook),
      field({ name: "webhook_insecure_skip_verify", label: "Accept an invalid certificate", type: "check", value: hook.webhook_insecure_skip_verify }),
    ], "Save webhook", async (el) => {
      await api("PATCH", devicePath(d.id, "/webhook"), { body: {
        webhook_url: el.webhook_url.value, webhook_events: el.webhook_events.value, webhook_insecure_skip_verify: el.webhook_insecure_skip_verify.checked, ...secretValues(el),
      } });
      box.close();
      toast("Webhook saved");
    }), h("hr"),
    form([h("h3", {}, "Proxy"),
      field({ name: "proxy_url", label: "Address", value: proxy.proxy_url, ph: "socks5://user:password@host:1080", hint: "Empty uses the general proxy. Saving reconnects the account." })],
    "Save proxy", async (el) => {
      if (el.proxy_url.value !== proxy.proxy_url) await api("PUT", devicePath(d.id, "/proxy"), { body: { proxy_url: el.proxy_url.value } });
      box.close();
      toast("Proxy saved");
    }, button("Test the saved connection", async () => {
      const r = (await api("POST", devicePath(d.id, "/proxy/check"), { body: {} })).results;
      result.textContent = r.reachable ? `WhatsApp answers in ${r.latency_ms} ms.` : `WhatsApp cannot be reached: ${r.error}`;
    })), result));
}

// ---- chats ----

const KINDS = { image: "picture", video: "video", audio: "sound", ptt: "voice note", document: "file", sticker: "sticker" };
let openChat = ""; // the chat to show when the page opens

function chats() {
  let shown = [], total = 0, active = openChat;
  openChat = "";
  const items = h("div");
  const talk = h("section", { class: "grid min-h-0 min-w-0 grid-rows-[auto_minmax(0,1fr)_auto] max-md:not-group-data-open:hidden", "aria-label": "Conversation" });
  const search = h("input", { type: "search", placeholder: "Search chats", "aria-label": "Search chats", oninput: () => { clearTimeout(search.timer); search.timer = setTimeout(() => load(), 300); } });
  const archived = h("select", { "aria-label": "Which chats", onchange: () => load() }, h("option", { value: "false" }, "Active"), h("option", { value: "true" }, "Archived"));
  const box = h("div", { class: "group panel grid h-[calc(100dvh-9rem)] min-h-105 grid-cols-[19rem_minmax(0,1fr)] overflow-hidden p-0 max-md:h-[78dvh] max-md:grid-cols-1" }, h("div", { class: "overflow-auto border-r border-line max-md:group-data-open:hidden" }, h("div", { class: "sticky top-0 z-1 grid gap-2 border-b border-line bg-panel p-3" }, search, archived), items), talk);

  const load = (more) => run(null, async () => {
    const limit = more ? 50 : Math.min(Math.max(shown.length, 50), 100);
    const r = (await mine("GET", "/chats", { query: { limit, offset: more ? shown.length : 0, search: search.value, archived: archived.value } })).results;
    shown = more ? [...shown, ...r.data] : r.data;
    total = r.pagination.total;
    draw();
  });
  const draw = () => items.replaceChildren(...shown.map((c) =>
    h("button", { type: "button", class: "grid w-full grid-cols-[minmax(0,1fr)_auto] gap-x-2.5 rounded-none border-0 border-b border-line px-3 py-2.5 text-left hover:bg-ground aria-current:bg-ground aria-current:shadow-[inset_3px_0_var(--color-rust)]", "aria-current": c.jid === active && "true", onclick: () => open(c.jid) },
      h("b", { class: "truncate font-semibold" }, c.name || c.jid), h("span", { class: "text-sm text-soft" }, when(c.last_message_time)),
      h("span", { class: "code-id truncate" }, [c.pinned && "pinned", c.muted && "muted", c.jid].filter(Boolean).join(" · ")),
      c.unread_count > 0 && h("span", { class: "justify-self-end rounded-full bg-rust px-2 text-xs/5 font-semibold text-on-rust", "aria-label": `${c.unread_count} unread` }, c.unread_count))),
  !shown.length && empty(search.value ? "No chat matches." : "No chats yet. They appear after signing in, once the phone has sent them."),
  shown.length < total && h("div", { class: "p-4 text-center" }, button("More chats", () => load(true))));

  let refresh = () => {};
  function open(jid) {
    active = jid;
    box.dataset.open = "";
    draw();
    refresh = conversation(talk, jid, () => { active = ""; refresh = () => {}; delete box.dataset.open; talk.replaceChildren(empty("Choose a chat.")); draw(); load(); });
  }
  listeners.chats = () => { load(); refresh(); };
  if (active) open(active);
  else talk.replaceChildren(empty("Choose a chat."));
  load();
  return [page("Chats", null, button("New message", () => { location.hash = "#/send"; })), box];
}

function conversation(talk, jid, leave) {
  let shown = [], total = 0, info = {}, reply = null;
  const list = h("div", { class: "flex flex-col gap-2 overflow-auto bg-ground p-4 *:[button]:self-center", tabindex: "0", role: "log", "aria-label": "Messages" });
  const head = h("header", { class: "flex flex-wrap justify-between gap-2 border-b border-line px-4 py-3" });
  const quoting = h("div", { class: "row text-sm text-soft" });
  const path = `/chat/${encodeURIComponent(jid)}`;
  const text = h("textarea", { class: "h-10 min-h-10", "aria-label": "Message", placeholder: "Write a message", onkeydown: (e) => {
    if (e.key === "Enter" && !e.shiftKey && !e.isComposing) { e.preventDefault(); e.target.form.requestSubmit(); }
  } });
  const file = h("input", { type: "file", "aria-label": "Attach a file" });
  const send = h("button", { class: "btn-main" }, "Send");

  const load = async (older) => {
    const atEnd = list.scrollHeight - list.scrollTop - list.clientHeight < 80;
    const r = (await mine("GET", `${path}/messages`, { query: { limit: older ? 50 : Math.min(Math.max(shown.length, 50), 100), offset: older ? shown.length : 0 } })).results;
    const first = !shown.length;
    shown = older ? [...shown, ...r.data] : r.data;
    total = r.pagination.total;
    info = r.chat_info;
    const height = list.scrollHeight;
    draw();
    if (older) list.scrollTop += list.scrollHeight - height;
    else if (first || atEnd) list.scrollTop = list.scrollHeight;
  };
  const change = (action, body, done) => async () => { await mine("POST", `${path}/${action}`, { body }); toast(done); listeners.chats?.(); };
  const quote = (m) => {
    reply = m;
    quoting.replaceChildren(...(m ? [h("span", {}, `Replying to: ${(m.content || KINDS[m.media_type] || "message").slice(0, 80)}`), button("Cancel reply", () => quote(null), "btn-plain")] : []));
    if (m) text.focus();
  };
  const media = {}; // downloaded files stay visible while the list refreshes

  const bubble = (m) => {
    const kind = KINDS[m.media_type];
    const about = (action, body) => mine("POST", `/message/${encodeURIComponent(m.id)}/${action}`, { body: { phone: jid, ...body } });
    return h("article", { class: `max-w-[min(75%,60ch)] rounded-lg border border-line px-3 py-2 wrap-anywhere max-md:max-w-[88%] ${m.is_from_me ? "self-end bg-mine" : "self-start bg-panel"}` },
      !m.is_from_me && jid.endsWith("@g.us") && h("b", { class: "text-sm" }, m.sender_display_name || m.sender_jid),
      media[m.id] ? preview(media[m.id]) : kind && button(`Show ${kind}`, async () => {
        media[m.id] = (await mine("GET", `/message/${encodeURIComponent(m.id)}/download`, { query: { phone: jid } })).results;
        draw();
      }),
      m.media_type === "call" && h("i", {}, "Call "),
      m.content && h("div", { class: "whitespace-pre-wrap" }, m.content),
      m.reactions && h("div", { title: m.reactions.map((r) => r.sender_display_name).join(", ") }, m.reactions.map((r) => r.emoji).join(" ")),
      h("footer", { class: "flex flex-wrap items-center gap-x-3 text-xs text-soft [&_button]:min-h-6 [&_button]:px-1 [&_button]:py-0 [&_button]:hover:text-ink" }, h("time", { datetime: m.timestamp }, when(m.timestamp)), m.is_from_me && m.status,
        button("Reply", () => quote(m), "btn-plain"),
        button("React", () => {
          const box = dialog("React", h("div", { class: "row" }, ["👍", "❤️", "😂", "😮", "😢", "🙏"].map((emoji) => button(emoji, async () => { await about("reaction", { emoji }); box.close(); })),
            button("Remove reaction", async () => { await about("reaction", { emoji: "" }); box.close(); })));
        }, "btn-plain"),
        button("Delete", () => {
          const act = (action) => async () => { await about(action); box.close(); await load(); };
          const box = dialog("Delete this message?", h("div", { class: "row" }, m.is_from_me && button("Delete for everyone", act("revoke"), "text-bad"), button("Delete for me", act("delete"), "text-bad")));
        }, "btn-plain")));
  };
  const draw = () => {
    head.replaceChildren(h("div", { class: "row" }, h("button", { type: "button", class: "md:hidden", onclick: leave }, "Back"), h("div", {}, h("h2", {}, info.name || jid), h("span", { class: "code-id" }, jid))),
      h("div", { class: "row" },
        info.unread_count > 0 && button("Mark read", change("read", { read: true }, "Marked as read")),
        button(info.pinned ? "Unpin" : "Pin", change("pin", { pinned: !info.pinned }, info.pinned ? "Unpinned" : "Pinned")),
        button(info.muted ? "Unmute" : "Mute", change("mute", { muted: !info.muted }, info.muted ? "Unmuted" : "Muted")),
        button(info.archived ? "Unarchive" : "Archive", change("archive", { archived: !info.archived }, info.archived ? "Unarchived" : "Archived")),
        button("Delete chat", async () => {
          if (!await ask("Delete this chat?", "It disappears here and on your phone.", "Delete chat")) return;
          await mine("POST", `${path}/delete`);
          leave();
        }, "text-bad")));
    list.replaceChildren(...[
      shown.length < total ? button("Older messages", () => load(true))
        : button("Ask the phone for older messages", async () => { await mine("POST", `${path}/history`, { body: {} }); toast("Asked. They appear here when the phone sends them."); }),
      ...[...shown].reverse().map(bubble)]);
  };
  talk.replaceChildren(head, list, h("form", { class: "grid gap-2 border-t border-line p-3", onsubmit: (e) => {
    e.preventDefault();
    if (!text.value.trim() && !file.files.length) return;
    run(send, async () => {
      const data = new FormData();
      const attached = file.files[0];
      const kind = attached ? /^(image|video|audio)\//.exec(attached.type)?.[1] || "file" : "message";
      data.append("phone", jid);
      if (attached) data.append(kind, attached);
      if (text.value.trim() && kind !== "audio") data.append(attached ? "caption" : "message", text.value);
      if (reply) data.append("reply_message_id", reply.id);
      await mine("POST", `/send/${kind}`, { form: data });
      if (kind !== "audio") text.value = "";
      file.value = "";
      quote(null);
      await load();
      list.scrollTop = list.scrollHeight;
    });
  } }, quoting, h("div", { class: "flex items-end gap-2" }, text, send), file));
  run(null, load);
  return () => load().catch(() => {}); // a refresh nobody asked for stays quiet
}

function preview(file) {
  const src = new URL(file.file_path.split("/").map(encodeURIComponent).join("/"), BASE).href;
  const kind = (file.mime_type || "").split("/")[0];
  if (kind === "image") return h("a", { href: src, target: "_blank", rel: "noopener" }, h("img", { class: "my-1 max-h-80 rounded-md", src, alt: file.filename || "Picture" }));
  if (kind === "video") return h("video", { class: "my-1 max-h-80 rounded-md", src, controls: true });
  if (kind === "audio") return h("audio", { src, controls: true });
  return h("a", { href: src, download: file.filename || "" }, `Save ${file.filename || "file"}`);
}

// ---- send ----

const upload = (kind, label, accept) => [
  field({ name: kind, label, type: "file", accept }),
  field({ name: `${kind}_url`, label: "Or its web address", type: "url", ph: "https://" }),
];
const caption = () => field({ name: "caption", label: "Caption", type: "area" });
const tick = (name, label, hint) => field({ name, label, hint, type: "check" });
const SEND = {
  message: ["Text", () => [field({ name: "message", label: "Message", type: "area", req: true })]],
  image: ["Picture", () => [upload("image", "Picture", "image/*"), caption(), tick("view_once", "View once"), tick("hd", "High quality")]],
  video: ["Video", () => [upload("video", "Video", "video/*"), caption(), tick("view_once", "View once"), tick("gif_playback", "Play like a GIF"), tick("as_note", "Round video note", "Cannot be combined with the other options.")]],
  audio: ["Audio", () => [upload("audio", "Sound file", "audio/*"), tick("ptt", "Send as a voice note")]],
  file: ["Document", () => [upload("file", "File"), caption()]],
  sticker: ["Sticker", () => upload("sticker", "Picture or short video", "image/*,video/*")],
  link: ["Link", () => [field({ name: "link", label: "Link", type: "url", req: true, ph: "https://" }), field({ name: "caption", label: "Text", type: "area", req: true })]],
  location: ["Location", () => [
    field({ name: "latitude", label: "Latitude", req: true, ph: "-6.2088" }), field({ name: "longitude", label: "Longitude", req: true, ph: "106.8456" }),
    field({ name: "name", label: "Name of the place" }), field({ name: "address", label: "Address" })]],
  contact: ["Contact card", () => [field({ name: "contact_name", label: "Name", req: true }), field({ name: "contact_phone", label: "Phone number", req: true })]],
  poll: ["Poll", () => [field({ name: "question", label: "Question", req: true }),
    field({ name: "options", label: "Answers", type: "area", req: true, hint: "One per line, at least two." }),
    field({ name: "max_answer", label: "How many answers one person may pick", type: "number", value: 1, min: 1, req: true })]],
};

function send() {
  const extra = h("div", { class: "stack" });
  const later = h("div", { class: "columns-form" });
  const people = h("datalist", { id: "people" });
  const kind = field({ name: "kind", label: "What to send", type: "select", options: Object.entries(SEND).map(([key, [label]]) => [key, label]) });
  const time = field({ name: "time", label: "When", type: "select", options: [["now", "Now"], ["later", "Later"]] });
  const pick = kind.querySelector("select"), clock = time.querySelector("select");
  const drawKind = () => extra.replaceChildren(...SEND[pick.value][1]().flat());
  const drawTime = () => later.replaceChildren(...(clock.value === "now" ? [] : [
    field({ name: "at", label: "Date and time", type: "datetime-local", req: true, hint: `Time zone: ${Intl.DateTimeFormat().resolvedOptions().timeZone}` }),
    field({ name: "recurrence", label: "Repeat", type: "select", options: [["once", "Never"], ["daily", "Every day"], ["weekly", "Every week on that day"], ["monthly", "Every month on that day"]] }),
    field({ name: "occurrence_limit", label: "Stop after this many", type: "number", min: 1, hint: "Only for repeated messages. Empty never stops." })]));
  pick.addEventListener("change", drawKind);
  clock.addEventListener("change", drawTime);
  drawKind();

  const el = form([
    field({ name: "phone", label: "To", req: true, list: "people", ph: "628123456789", hint: "A number with its country code, or a group or chat ID. Start typing to find a chat." }), people,
    kind, extra, time, later,
  ], "Send", async () => {
    const data = new FormData();
    for (const [key, val] of new FormData(el)) {
      if (["kind", "time", "at", "options", "recurrence", "occurrence_limit"].includes(key) || val === "" || (val instanceof File && !val.name)) continue;
      data.append(key, val === "on" ? "true" : val);
    }
    if (pick.value === "poll") data.append("options", JSON.stringify(lines(el.options.value)));
    if (clock.value === "later") {
      const at = new Date(el.at.value);
      data.append("scheduled_at", at.toISOString());
      data.append("timezone", Intl.DateTimeFormat().resolvedOptions().timeZone);
      data.append("recurrence", el.recurrence.value);
      if (el.recurrence.value === "weekly") data.append("weekdays", at.getDay());
      if (el.recurrence.value === "monthly") data.append("day_of_month", at.getDate());
      if (el.occurrence_limit.value && el.recurrence.value !== "once") data.append("occurrence_limit", el.occurrence_limit.value);
    }
    const reply = await mine("POST", `/send/${pick.value}`, { form: data });
    toast(reply.message);
    drawKind();
  });
  el.classList.add("panel");
  mine("GET", "/chats", { query: { limit: 100 } }).then((r) => people.append(...r.results.data.map((c) => h("option", { value: c.jid }, c.name)))).catch(() => {});
  return [page("Send", "One message to one person or group, now or later."), el];
}

// ---- groups ----

function groups() {
  const box = h("div", { class: "panel" }, empty("Loading groups"));
  const search = h("input", { type: "search", placeholder: "Search groups", "aria-label": "Search groups", onchange: () => load() });
  const load = async () => {
    try {
      const rows = (await mine("GET", "/user/my/groups", { query: { search: search.value, limit: 100 } })).results;
      const more = rows.pagination.total - rows.data.length;
      box.replaceChildren(rows.data.length ? h("div", { class: "overflow-x-auto" }, h("table", { class: "w-full" }, h("thead", {}, h("tr", {}, ["Group", "Members", ""].map((t) => h("th", { scope: "col" }, t)))),
        h("tbody", {}, rows.data.map((g) => h("tr", {}, h("td", {}, h("b", {}, g.name || "Unnamed"), h("div", { class: "code-id" }, g.jid)), h("td", { class: "tabular-nums" }, g.participant_count),
          h("td", { class: "text-right whitespace-nowrap" }, button("Open chat", () => { openChat = g.jid; location.hash = "#/chats"; }), " ", button("Manage", () => manageGroup(g, load)))))))) : empty("No groups found."),
      more > 0 ? h("p", { class: "text-sm text-soft" }, `${more} more. Search to find them.`) : "");
    } catch (err) {
      box.replaceChildren(empty(err.message, button("Try again", load)));
    }
  };
  load();
  return [page("Groups", null, search, button("Join with a link", () => {
    const d = dialog("Join a group", form([field({ name: "link", label: "Invite link", req: true, ph: "https://chat.whatsapp.com/…" })], "Join", async (el) => {
      const r = (await mine("POST", "/group/join-with-link", { body: { link: el.link.value } })).results;
      d.close();
      toast(r.pending_approval ? "Asked to join. An admin has to approve." : "Joined");
      load();
    }));
  }), button("New group", () => {
    const d = dialog("New group", form([field({ name: "title", label: "Name", req: true }), field({ name: "participants", label: "Members", type: "area", req: true, hint: "One phone number per line, with country code." })], "Create group", async (el) => {
      await mine("POST", "/group", { body: { title: el.title.value, participants: lines(el.participants.value) } });
      d.close();
      toast("Group created");
      load();
    }));
  }, "btn-main")), box];
}

async function manageGroup(g, changed) {
  const id = g.jid;
  const post = (path, body) => mine("POST", `/group${path}`, { body: { group_id: id, ...body } });
  const info = (await mine("GET", "/group/info", { query: { group_id: id } })).results;
  const members = h("div", { class: "overflow-x-auto" });
  const link = h("p", { class: "font-mono text-[.86em]", role: "status" });
  const load = async () => {
    const rows = (await mine("GET", "/group/participants", { query: { group_id: id } })).results.data;
    const act = (label, path, m, cls) => button(label, async () => {
      if (path === "/remove" && !await ask(`Remove ${m.display_name || m.phone_number || m.jid}?`, "They leave the group.", "Remove")) return;
      const failed = (await post(`/participants${path}`, { participants: [m.jid] })).results.find((r) => r.status !== "success");
      if (failed) throw new Error(failed.message);
      await load();
    }, cls);
    members.replaceChildren(h("table", { class: "w-full" }, h("tbody", {}, rows.map((m) => h("tr", {}, h("td", {}, m.display_name || m.phone_number || m.jid, h("div", { class: "code-id" }, m.phone_number ? `+${m.phone_number}` : m.lid)),
      h("td", {}, m.is_super_admin ? "Owner" : m.is_admin ? "Admin" : ""),
      h("td", { class: "text-right whitespace-nowrap" }, !m.is_super_admin && [act(m.is_admin ? "Remove as admin" : "Make admin", m.is_admin ? "/demote" : "/promote", m), " ", act("Remove", "/remove", m, "text-bad")]))))));
  };
  const box = dialog(g.name || "Group", h("div", { class: "stack" },
    form([field({ name: "name", label: "Name", req: true, value: info.name }), field({ name: "topic", label: "Description", type: "area", value: info.topic }),
      field({ name: "announce", label: "Only admins may write", type: "check", value: info.is_announce }), field({ name: "locked", label: "Only admins may change the group", type: "check", value: info.is_locked }),
      field({ name: "join_approval", label: "Admins approve new members", type: "check", value: info.is_join_approval_required })],
    "Save", async (el) => {
      if (el.elements.name.value !== info.name) await post("/name", { name: el.elements.name.value });
      if (el.topic.value !== (info.topic || "")) await post("/topic", { topic: el.topic.value });
      for (const [key, path, was] of [["announce", "/announce", info.is_announce], ["locked", "/locked", info.is_locked], ["join_approval", "/join-approval", info.is_join_approval_required]]) {
        if (el[key].checked !== !!was) await post(path, { [key]: el[key].checked });
      }
      toast("Group saved");
      box.close();
      changed();
    }), h("hr"), h("h3", {}, "Members"),
    form([field({ name: "people", label: "Add people", type: "area", req: true, hint: "One phone number per line." }), field({ name: "invite", label: "Send a private invite to people who cannot be added directly", type: "check" })], "Add", async (el) => {
      const results = (await post("/participants", { participants: lines(el.people.value), send_invite: el.invite.checked })).results;
      const failed = results.filter((r) => r.status !== "success");
      toast(failed.length ? `${failed.length} of ${results.length} could not be added directly: ${failed.map((r) => r.participant).join(", ")}` : "Added", failed.length > 0);
      el.people.value = "";
      await load();
    }), members, h("hr"), link,
    h("div", { class: "row" },
      button("Show invite link", async () => { link.textContent = (await mine("GET", "/group/invite-link", { query: { group_id: id } })).results.invite_link; }),
      button("Save members as CSV", async () => {
        const text = await mine("GET", "/group/participants/export", { query: { group_id: id } });
        const url = URL.createObjectURL(new Blob([text], { type: "text/csv" }));
        h("a", { href: url, download: "participants.csv" }).click();
        setTimeout(() => URL.revokeObjectURL(url), 1000);
      }),
      button("Leave group", async () => {
        if (!await ask("Leave this group?", "Only an admin or an invite link can bring you back.", "Leave")) return;
        await post("/leave");
        box.close();
        changed();
      }, "text-bad"))));
  box.classList.add("sm:w-[min(54rem,calc(100vw-1.5rem))]");
  run(null, load);
}

// ---- scheduled ----

function scheduled() {
  const box = h("div", { class: "panel" }, empty("Loading"));
  const status = h("select", { "aria-label": "Status", onchange: () => load() }, [["", "All"], ["active", "Waiting"], ["paused", "Paused"], ["completed", "Done"], ["failed", "Failed"], ["cancelled", "Cancelled"]].map(([val, text]) => h("option", { value: val }, text)));
  let limit = 25;
  const load = async () => {
    const r = (await mine("GET", "/send/schedules", { query: { status: status.value, limit } })).results;
    const act = (s, action, cls) => button(action[0].toUpperCase() + action.slice(1), async () => { await mine("POST", `/send/schedules/${s.id}/${action}`); await load(); }, cls);
    box.replaceChildren(r.data.length ? h("div", { class: "overflow-x-auto" }, h("table", { class: "w-full" }, h("thead", {}, h("tr", {}, ["Next", "To", "Message", "Status", ""].map((t) => h("th", { scope: "col" }, t)))),
      h("tbody", {}, r.data.map((s) => h("tr", {}, h("td", {}, when(s.next_run_at || s.last_run_at), s.recurrence !== "once" && h("div", { class: "text-sm text-soft" }, `repeats ${s.recurrence}`)),
        h("td", { class: "font-mono text-[.86em]" }, s.phone), h("td", {}, s.summary, h("div", { class: "text-sm text-soft" }, s.message_type)),
        h("td", {}, s.status, s.last_error && h("div", { class: "text-sm text-bad" }, s.last_error)),
        h("td", { class: "text-right whitespace-nowrap" }, s.status === "active" && act(s, "pause"), s.status === "paused" && act(s, "resume"), " ", ["active", "paused", "failed"].includes(s.status) && act(s, "cancel", "text-bad"))))))) : empty("Nothing scheduled. Choose Later when you send a message."),
    r.pagination.total > r.data.length && limit < 100 ? h("div", { class: "p-4 text-center" }, button("Show more", () => { limit = 100; return load(); })) : "");
  };
  listeners.schedules = () => load().catch(() => {});
  run(null, load);
  return [page("Scheduled", "Messages waiting to be sent. The server must be running at that time.", status, button("New", () => { location.hash = "#/send"; }, "btn-main")), box];
}

// ---- API ----

const RISKY = /\/(delete|logout|leave|revoke|reset|remove)$/;
const PLAIN = /^(message|caption|body|footer|question|name|title|topic|about|push_name|description|search)$/;
/** Lets lists, objects and switches be typed as JSON; everything else stays text. */
function typed(name, text) {
  if (PLAIN.test(name) || !/^(\[|\{|true$|false$|\d{1,9}$)/.test(text.trim())) return text;
  try { return JSON.parse(text); } catch { return text; }
}
const shell = (text) => `'${text.replaceAll("'", "'\\''")}'`;

async function apiPage() {
  const routes = (await api("GET", "/app/routes")).results;
  const areas = Map.groupBy ? Map.groupBy(routes, (r) => r.path.split("/")[1]) : routes.reduce((m, r) => m.set(r.path.split("/")[1], [...(m.get(r.path.split("/")[1]) || []), r]), new Map());
  const blocks = [...areas].map(([area, list]) => h("section", { class: "panel" }, h("h2", {}, area[0].toUpperCase() + area.slice(1)), list.map(operation)));
  const search = h("input", { type: "search", placeholder: "Search the API", "aria-label": "Search the API", oninput: () => {
    for (const block of blocks) {
      let any = false;
      for (const op of block.querySelectorAll("details")) {
        op.hidden = !op.dataset.text.includes(search.value.trim().toLowerCase());
        any ||= !op.hidden;
      }
      block.hidden = !any;
    }
  } });
  return [page("API", "Everything the dashboard does is also an address your own programs can call. Open one to try it on the account you are acting as.", search),
    h("div", { class: "panel stack text-sm" }, h("p", {}, "Say which account a request is for with the X-Device-Id header. With only one account you can leave it out. If the server has a password, add it as Basic authentication."), h("pre", {}, `curl ${BASE.href}chats -H ${shell(`X-Device-Id: ${current || "shop"}`)}`)),
    h("div", { class: "stack mt-4" }, blocks)];
}

function operation(r) {
  const account = /^\/(app|devices)/.test(r.path);
  const out = h("div", { class: "stack my-4 empty:hidden", role: "status" });
  const names = [...r.path.matchAll(/\{(\w+)\}/g)].map((m) => ({ name: m[1], label: m[1], req: true, value: m[1] === "device_id" ? current : "" }));
  const inputs = r.fields.split(" ").filter(Boolean).map((f) => {
    const name = f.replace(/[*@]+$/, "");
    return { name, label: name, req: f.includes("*"), type: f.endsWith("@") ? "file" : /secret/.test(name) ? "password" : "text" };
  });
  const el = h("details", { class: "border-b border-line", ontoggle: () => {
    if (!el.open || el.querySelector("form")) return;
    el.append(form([h("div", { class: "columns-form" }, [...names, ...inputs].map((f) => field({ ...f, hint: f.req ? "required" : "" })))], "Run", async (fm) => {
      let path = r.path;
      for (const n of names) path = path.replace(`{${n.name}}`, encodeURIComponent(fm.elements[n.name].value));
      if ((r.method === "DELETE" || RISKY.test(r.path)) && !await ask(`Run ${r.method} ${path}?`, `${r.summary}. This runs for real.`, "Run it")) return;
      const given = {}, files = new FormData();
      for (const f of inputs) {
        const input = fm.elements[f.name];
        if (f.type === "file") { if (input.files[0]) files.append(f.name, input.files[0]); }
        else if (input.value !== "") given[f.name] = typed(f.name, input.value);
      }
      const options = account ? {} : { device: current };
      const url = new URL(path.slice(1), BASE);
      const line = ["curl", r.method !== "GET" && `-X ${r.method}`];
      if (!account) line.push(`-H ${shell(`X-Device-Id: ${encodeURIComponent(current)}`)}`);
      const text = (val) => (typeof val === "string" ? val : JSON.stringify(val));
      if (r.method === "GET") {
        options.query = Object.fromEntries(Object.entries(given).map(([key, val]) => [key, text(val)]));
        for (const [key, val] of Object.entries(options.query)) url.searchParams.set(key, val);
      } else if ([...files].length) {
        for (const [key, val] of Object.entries(given)) { files.append(key, text(val)); line.push(`--form-string ${shell(`${key}=${text(val)}`)}`); }
        for (const [key, val] of files) if (val instanceof File) line.push(`-F ${shell(`${key}=@${val.name}`)}`);
        options.form = files;
      } else {
        options.body = given;
        const safe = Object.fromEntries(Object.entries(given).map(([key, val]) => [key, /secret/.test(key) ? "…" : val]));
        line.push("-H 'Content-Type: application/json'", `-d ${shell(JSON.stringify(safe))}`);
      }
      line.push(shell(url.href));
      const command = line.filter(Boolean).join(" ");
      let answer, bad;
      try { answer = await api(r.method, path, options); } catch (err) { answer = err.data || err.message; bad = true; }
      out.replaceChildren(h("h3", { class: bad && "text-bad" }, bad ? "It failed" : "Answer"), h("pre", { tabindex: "0" }, typeof answer === "string" ? answer : JSON.stringify(answer, null, 2)),
        h("h3", {}, "The same from a terminal"), h("pre", {}, command), h("div", {}, button("Copy command", () => copy(command))));
      if (account && !bad && r.method !== "GET") loadDevices().catch(() => {});
    }), out);
  } }, h("summary", { class: "grid cursor-pointer grid-cols-[4.2rem_minmax(0,1.4fr)_minmax(0,1fr)] items-baseline gap-2.5 px-1 py-2 hover:bg-ground max-md:grid-cols-[4.2rem_minmax(0,1fr)] max-md:[&>:last-child]:col-start-2" }, h("span", { class: `font-mono text-xs font-semibold ${{ GET: "text-good", DELETE: "text-bad" }[r.method] || "text-rust"}` }, r.method), h("code", { class: "text-sm wrap-anywhere" }, r.path), h("span", { class: "text-soft" }, r.summary)));
  el.dataset.text = `${r.method} ${r.path} ${r.summary}`.toLowerCase();
  return el;
}

// ---- MCP ----

async function mcpPage() {
  const settings = (await api("GET", "/app/settings")).results;
  const address = new URL("mcp", BASE).href;
  const config = JSON.stringify({ mcpServers: { ruwa: { type: "http", url: address, headers: { Authorization: "Basic <base64 of user:password>" } } } }, null, 2);
  const command = `claude mcp add --transport http ruwa ${address}`;
  const found = h("div", { class: "stack" });
  const test = async () => {
    const res = await fetch(address, { method: "POST", headers: { "Content-Type": "application/json", Accept: "application/json, text/event-stream" }, body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/list", params: {} }) });
    const { tools } = (await res.json()).result || {};
    if (!tools) throw new Error("The connection for assistants does not answer.");
    found.replaceChildren(...tools.map((t) => h("div", {}, h("h3", { class: "font-mono text-[.86em]" }, t.name), h("p", { class: "text-sm text-soft" }, t.description))));
  };
  if (settings.mcp_enabled) run(null, test);
  return [page("AI assistants", "MCP lets an assistant read chats and send messages through your accounts. Connect only assistants you trust: they can do everything this dashboard can.",
    button(settings.mcp_enabled ? "Switch off" : "Switch on", async () => {
      await api("PATCH", "/app/settings", { body: { mcp_enabled: !settings.mcp_enabled } });
      render();
    }, settings.mcp_enabled ? "" : "btn-main")),
  h("div", { class: "stack" },
    !settings.mcp_enabled ? h("div", { class: "panel" }, empty("MCP is switched off. Assistants cannot connect.")) : [
      h("section", { class: "panel stack" }, h("h2", {}, "Address"), h("pre", {}, address), h("div", {}, button("Copy address", () => copy(address)))),
      h("section", { class: "panel stack" }, h("h2", {}, "Connect Claude Code"), h("pre", {}, command), h("div", {}, button("Copy command", () => copy(command))),
        h("h2", {}, "Or any other assistant"), h("pre", {}, config), h("p", { class: "text-sm text-soft" }, "Leave out the headers part if this server has no password."), h("div", {}, button("Copy configuration", () => copy(config)))),
      h("section", { class: "panel stack" }, h("h2", {}, "What an assistant can use"), found)])];
}

// ---- settings ----

async function settingsPage() {
  const [now, info, metrics] = await Promise.all(["/app/settings", "/app/info", "/app/metrics"].map(async (p) => (await api("GET", p)).results));
  const check = (name, label, hint) => field({ name, label, hint, type: "check", value: now[name] });
  const list = (name, label, hint, ph) => field({ name, label, hint, ph, type: "area", value: now[name].join("\n") });
  const section = (heading, ...fields) => h("section", { class: "panel stack" }, h("h2", {}, heading), fields);
  const el = form([
    section("Automatic actions",
      field({ name: "auto_reply", label: "Automatic reply", type: "area", value: now.auto_reply, hint: "Sent to people who write to you. Empty switches it off." }),
      check("auto_mark_read", "Mark incoming messages as read"), check("auto_reject_call", "Reject calls"),
      check("auto_download_media", "Save incoming pictures and files on this server"), check("ignore_status_media", "But not those from status updates"),
      field({ name: "presence_on_connect", label: "Show as online", type: "select", value: now.presence_on_connect, hint: "While shown as online, your phone may stop notifying you.", options: [["unavailable", "No"], ["available", "Yes"], ["none", "Do not tell WhatsApp anything"]] })),
    section("Webhooks",
      h("p", { class: "text-soft" }, "Events of every account are sent to these addresses. An account can have its own under Accounts."),
      list("webhook_urls", "Addresses", "One per line.", "https://example.com/hook"), list("webhook_events", "Only these events", `One per line, empty means all. ${EVENTS}`),
      list("webhook_ignore_jids", "Never for these chats", "One ID per line. @g.us skips every group."), secretFields(now),
      check("webhook_include_outgoing", "Also send what you write yourself"), check("webhook_all_device_receipts", "Also send receipts of every device of a person"),
      check("webhook_device_merge_global", "Keep sending here when an account has its own webhook"), check("webhook_insecure_skip_verify", "Accept invalid certificates"),
      h("div", { class: "columns-form" }, field({ name: "webhook_max_attempts", label: "Attempts per event", type: "number", min: 1, max: 20, value: now.webhook_max_attempts }),
        field({ name: "webhook_timeout_seconds", label: "Seconds to wait for an answer", type: "number", min: 1, max: 120, value: now.webhook_timeout_seconds }))),
    section("Connection",
      field({ name: "proxy", label: "Proxy", value: now.proxy, ph: "socks5://user:password@host:1080", hint: "For every account without its own. Used the next time an account connects." }),
      field({ name: "timezone", label: "Time zone", value: now.timezone, hint: "For scheduled messages that do not name one, such as Asia/Jakarta." }),
      check("mcp_enabled", "Let AI assistants connect (MCP)")),
  ], "Save settings", async () => {
    const patch = secretValues(el);
    for (const [name, was] of Object.entries(now)) {
      const input = el.elements[name];
      if (!input || name.startsWith("webhook_secret") || name.startsWith("webhook_headers")) continue;
      const val = Array.isArray(was) ? lines(input.value) : typeof was === "boolean" ? input.checked : typeof was === "number" ? Number(input.value) : input.value.trim();
      if (JSON.stringify(val) !== JSON.stringify(was)) patch[name] = val;
    }
    if (!Object.keys(patch).length) return toast("Nothing changed");
    await api("PATCH", "/app/settings", { body: patch });
    toast("Settings saved");
    render();
  }, button("Go back to the startup settings", async () => {
    if (!await ask("Go back to the startup settings?", "Everything saved on this page is replaced by the settings the server was started with.", "Reset")) return;
    await api("POST", "/app/settings/reset");
    render();
  }));
  const hours = metrics.system.uptime_seconds / 3600;
  return [page("Settings", "They apply at once and to every account."), el,
    h("p", { class: "mt-4 text-sm text-soft" }, `RuWa ${info.version}, running for ${hours < 1 ? "less than an hour" : `${Math.floor(hours)} hours`}, ${metrics.devices.connected} of ${metrics.devices.total} accounts connected.`)];
}

// ---- pages ----

const VIEWS = {
  accounts: ["Accounts", accounts], chats: ["Chats", chats, true], send: ["Send", send, true], groups: ["Groups", groups, true],
  scheduled: ["Scheduled", scheduled, true], api: ["API", apiPage], mcp: ["AI assistants", mcpPage], settings: ["Settings", settingsPage],
};
let turn = 0;

async function render() {
  const name = VIEWS[location.hash.slice(2)] ? location.hash.slice(2) : "accounts";
  const [label, view, needsAccount] = VIEWS[name];
  const mineTurn = ++turn;
  listeners = {};
  document.title = `${label} · RuWa`;
  $("#nav").replaceChildren(...Object.entries(VIEWS).map(([key, [text]]) => h("a", { href: `#/${key}`, class: "rounded-md px-2.5 py-2 whitespace-nowrap text-ink no-underline hover:bg-ground aria-[current=page]:bg-ground aria-[current=page]:font-semibold aria-[current=page]:shadow-[inset_3px_0_var(--color-rust)] max-md:aria-[current=page]:shadow-[inset_0_-3px_var(--color-rust)]", "aria-current": key === name && "page" }, text)));
  $("#nav [aria-current]").scrollIntoView({ block: "nearest" });
  let content;
  try {
    content = needsAccount && !current ? [page(label), h("div", { class: "panel" }, empty("Add an account first.", button("Go to Accounts", () => { location.hash = "#/accounts"; }, "btn-main")))] : await view();
  } catch (err) {
    content = [page(label), h("div", { class: "panel" }, empty(err.message, button("Try again", render)))];
  }
  if (mineTurn === turn) $("#main").replaceChildren(...content); // a slower page must not cover a newer one
}

let pending = {};
/** Many events arrive together, so each kind refreshes at most twice a second. */
function hear(kind) {
  pending[kind] ??= setTimeout(() => {
    delete pending[kind];
    if (kind === "devices") loadDevices().catch(() => {});
    else listeners[kind]?.();
  }, 500);
}

function connect() {
  const url = new URL("ws?device_id=*", BASE);
  url.protocol = url.protocol.replace("http", "ws");
  const socket = new WebSocket(url);
  socket.onopen = () => { $("#live").textContent = "Live updates on"; hear("devices"); hear("chats"); hear("schedules"); };
  socket.onmessage = (e) => {
    const { code } = JSON.parse(e.data);
    if (/^(CHAT|HISTORY)/.test(code)) hear("chats");
    else if (/^SCHEDULES/.test(code)) hear("schedules");
    else hear("devices");
  };
  socket.onclose = () => {
    $("#live").textContent = "Live updates off, checking every 5 seconds";
    setTimeout(() => { hear("devices"); hear("chats"); hear("schedules"); connect(); }, 5000);
  };
}

addEventListener("hashchange", () => { render(); $("#main").focus(); });
$('a[href="#main"]').addEventListener("click", (e) => { e.preventDefault(); $("#main").focus(); });
$("#account").addEventListener("change", (e) => use(e.target.value, location.hash.slice(2) || "accounts"));
(async () => {
  await run(null, async () => {
    await loadDevices();
    $("#version").textContent = (await api("GET", "/app/info")).results.version;
  });
  render();
  connect();
})();
