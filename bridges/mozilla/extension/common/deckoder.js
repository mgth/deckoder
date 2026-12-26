// Link between an add-on and deckoderd, shared by Firefox and Thunderbird.
//
// The add-on describes itself to `deckoder()`: how to read what the user is
// doing (`read`), the context to report (`context`) and the commands
// (`commands`). This file does the rest: it starts the native host, sends the
// icons, the commands and the context when they change, runs the commands that
// come back, and starts the host again if it stops.

"use strict";

const HOST = "deckoder";
// Several events in a row (a tab that opens, a folder that loads) make one update.
const SETTLE_MS = 50;
// Before starting again a host that is missing or stopped.
const RETRY_FIRST_MS = 2000;
const RETRY_MAX_MS = 60000;

/// `read()` gives the state, read anew for each update and each command.
/// `context(state)` is what the daemon gets of it.
/// `commands`: by id, `{ label, icon, enabled, checked, run }`; each of the
/// first four may be a function of the state. A command runs only while
/// `enabled` holds.
/// Returns the function to call when something may have changed.
function deckoder({ app, read, context, commands }) {
  let port = null;
  let retry = RETRY_FIRST_MS;
  let sent = {};
  let timer = null;
  let updating = false;
  let again = false;

  const of = (value, state) => (typeof value === "function" ? value(state) : value);
  const enabled = (command, state) => Boolean(of(command.enabled ?? true, state));

  function describe(state) {
    return Object.entries(commands).map(([id, c]) => {
      const out = { id, label: of(c.label, state), icon: of(c.icon, state) };
      out.enabled = enabled(c, state);
      if (c.checked !== undefined) out.checked = Boolean(of(c.checked, state));
      return out;
    });
  }

  function send(message) {
    const text = JSON.stringify(message);
    const key = message.type === "icon" ? `icon ${message.id}` : message.type;
    if (!port || sent[key] === text) return;
    sent[key] = text;
    port.postMessage(message);
  }

  /// Sends the icons not sent yet, before the commands that show them.
  async function sendIcons(list) {
    for (const { icon } of list) {
      if (!icon || sent[`icon ${icon}`]) continue;
      const svg = await (await fetch(browser.runtime.getURL(`icons/${icon}.svg`))).text();
      send({ type: "icon", id: icon, format: "svg", data: btoa(svg) });
    }
  }

  async function update() {
    timer = null;
    if (!port) return;
    if (updating) {
      again = true;
      return;
    }
    updating = true;
    try {
      const state = await read();
      const list = describe(state);
      await sendIcons(list);
      send({ type: "commands", commands: list });
      send({ type: "context", context: context(state) });
    } catch (e) {
      // A tab or a message that closed meanwhile: its own event follows.
      console.warn("Deckoder :", e);
    } finally {
      updating = false;
      if (again) {
        again = false;
        changed();
      }
    }
  }

  function changed() {
    timer ??= setTimeout(update, SETTLE_MS);
  }

  async function invoke(id, args) {
    const command = Object.hasOwn(commands, id) ? commands[id] : null;
    if (!command) {
      console.warn(`Deckoder : commande inconnue « ${id} »`);
      return;
    }
    try {
      const state = await read();
      if (enabled(command, state)) await command.run(state, args);
    } catch (e) {
      console.warn(`Deckoder : ${id} :`, e);
    }
    changed();
  }

  function connect() {
    const p = browser.runtime.connectNative(HOST);
    port = p;
    sent = {};
    p.onMessage.addListener((message) => {
      if (message.type === "ready") {
        retry = RETRY_FIRST_MS;
        console.info("Deckoder : pont démarré");
      } else if (message.type === "invoke") {
        invoke(message.command, message.args ?? {});
      }
    });
    p.onDisconnect.addListener(() => {
      port = null;
      console.warn(`Deckoder : pont arrêté, nouvel essai dans ${retry / 1000} s :`, p.error);
      setTimeout(connect, retry);
      retry = Math.min(retry * 2, RETRY_MAX_MS);
    });
    send({ type: "hello", app, version: browser.runtime.getManifest().version });
    changed();
  }

  connect();
  return changed;
}

/// The active tab of the window that has the focus; none when the focus is in
/// another application, or in a window hidden from add-ons (private browsing).
async function focusedTab(windowTypes) {
  const windows = await browser.windows.getAll({ windowTypes });
  const focused = windows.find((w) => w.focused);
  if (!focused) return null;
  const [tab] = await browser.tabs.query({ active: true, windowId: focused.id });
  return tab ?? null;
}
