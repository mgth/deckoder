// What Firefox tells Deckoder, and the commands it runs. Never an address, a
// title, nor anything of a private window: the add-on does not even have the
// permission to read them.

"use strict";

// Tabs that « couper tous les sons » muted, to give them back their sound.
const mutedByAll = new Set();

const plays = (tab) => tab.audible || tab.mutedInfo.muted;

async function read() {
  const [tab, tabs, closed] = await Promise.all([
    focusedTab(["normal", "popup"]),
    browser.tabs.query({}),
    browser.sessions.getRecentlyClosed({ maxResults: 1 }),
  ]);
  return {
    tab,
    /// Tabs one may want to mute, or to give their sound back.
    sound: tabs.filter(plays),
    loud: tabs.filter((t) => t.audible && !t.mutedInfo.muted),
    canReopen: closed.length > 0,
  };
}

function context({ tab, sound }) {
  // Nothing outside a window it may see: the layers of the page hide.
  if (!tab) return {};
  const sharing = tab.sharingState ?? {};
  return {
    page: tab.isArticle ? "article" : "web",
    audible: tab.audible,
    muted: tab.mutedInfo.muted,
    pinned: tab.pinned,
    sound_tabs: sound.length,
    sharing: ["camera", "microphone", "screen"].filter((k) => sharing[k]),
  };
}

const onTab = ({ tab }) => tab;

const changed = deckoder({
  app: "firefox",
  read,
  context,
  commands: {
    back: {
      label: "Retour",
      icon: "back",
      enabled: onTab,
      run: ({ tab }) => browser.tabs.goBack(tab.id),
    },
    forward: {
      label: "Avancer",
      icon: "forward",
      enabled: onTab,
      run: ({ tab }) => browser.tabs.goForward(tab.id),
    },
    reload: {
      label: "Recharger",
      icon: "reload",
      enabled: onTab,
      run: ({ tab }) => browser.tabs.reload(tab.id),
    },
    // Only to open it: Firefox tells that a tab is in reader mode only to
    // add-ons that may read every address. « Retour » leaves it.
    reader: {
      label: "Mode lecture",
      icon: "reader",
      enabled: ({ tab }) => tab?.isArticle,
      run: ({ tab }) => browser.tabs.toggleReaderMode(tab.id),
    },
    mute: {
      label: ({ tab }) => (tab?.mutedInfo.muted ? "Remettre le son" : "Couper le son"),
      icon: ({ tab }) => (tab?.mutedInfo.muted ? "muted" : "sound"),
      enabled: onTab,
      checked: ({ tab }) => tab?.mutedInfo.muted,
      run: ({ tab }) => browser.tabs.update(tab.id, { muted: !tab.mutedInfo.muted }),
    },
    mute_all: {
      label: ({ loud }) => (loud.length ? "Tout couper" : "Tout remettre"),
      icon: ({ loud }) => (loud.length ? "sound_all" : "muted_all"),
      enabled: ({ sound }) => sound.length > 0,
      checked: ({ sound, loud }) => sound.length > 0 && !loud.length,
      async run({ sound, loud }) {
        if (loud.length) {
          for (const tab of loud) mutedByAll.add(tab.id);
          await Promise.all(loud.map((t) => browser.tabs.update(t.id, { muted: true })));
          return;
        }
        // Those it muted; all of them if they were muted one by one.
        const ours = sound.filter((t) => mutedByAll.has(t.id));
        mutedByAll.clear();
        await Promise.all(
          (ours.length ? ours : sound).map((t) => browser.tabs.update(t.id, { muted: false }))
        );
      },
    },
    goto_sound: {
      label: "Onglet qui joue",
      icon: "goto_sound",
      enabled: ({ tab, sound }) => sound.some((t) => t.id !== tab?.id),
      async run({ tab, sound }) {
        // The one after the current tab, so that pressing again goes round.
        const others = sound.filter((t) => t.id !== tab?.id);
        const after = others.find(
          (t) => tab && t.windowId === tab.windowId && t.index > tab.index
        );
        const next = after ?? others[0];
        await browser.tabs.update(next.id, { active: true });
        await browser.windows.update(next.windowId, { focused: true });
      },
    },
    pin: {
      label: ({ tab }) => (tab?.pinned ? "Détacher" : "Épingler"),
      icon: "pin",
      enabled: onTab,
      checked: ({ tab }) => tab?.pinned,
      run: ({ tab }) => browser.tabs.update(tab.id, { pinned: !tab.pinned }),
    },
    reopen: {
      label: "Rouvrir l'onglet",
      icon: "reopen",
      enabled: ({ tab, canReopen }) => tab && canReopen,
      run: () => browser.sessions.restore(),
    },
    new_tab: {
      label: "Nouvel onglet",
      icon: "new_tab",
      enabled: onTab,
      run: ({ tab }) => browser.tabs.create({ windowId: tab.windowId }),
    },
    duplicate: {
      label: "Dupliquer",
      icon: "duplicate",
      enabled: onTab,
      run: ({ tab }) => browser.tabs.duplicate(tab.id),
    },
    close_tab: {
      label: "Fermer l'onglet",
      icon: "close_tab",
      enabled: onTab,
      run: ({ tab }) => browser.tabs.remove(tab.id),
    },
  },
});

for (const event of [
  browser.tabs.onActivated,
  browser.tabs.onCreated,
  browser.tabs.onRemoved,
  browser.tabs.onReplaced,
  browser.tabs.onAttached,
  browser.windows.onFocusChanged,
  browser.windows.onRemoved,
  browser.sessions.onChanged,
]) {
  event.addListener(() => changed());
}
browser.tabs.onUpdated.addListener(() => changed(), {
  properties: ["audible", "mutedInfo", "pinned", "isArticle", "sharingState", "status"],
});
