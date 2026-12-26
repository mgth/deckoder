// What Thunderbird tells Deckoder, and the commands it runs. The messages the
// API gives come with their subject and correspondents: none of that is kept
// nor sent, only counts and marks (read, junk, starred).

"use strict";

// What the context calls each kind of tab.
const VIEWS = {
  mail: "mail",
  messageDisplay: "message",
  messageCompose: "compose",
  calendar: "calendar",
  calendarEvent: "event",
  calendarTask: "task",
  tasks: "tasks",
  addressBook: "contacts",
  chat: "chat",
};
const WINDOWS = ["normal", "popup", "messageCompose", "messageDisplay"];
// Thunderbird's five first tags, whatever the user renamed them.
const TAGS = [1, 2, 3, 4, 5];

/// The first page (100 at most) of the messages the tab's commands act on.
async function firstPage(tab) {
  if (tab?.type === "mail") return browser.mailTabs.getSelectedMessages(tab.id);
  if (tab?.type === "messageDisplay") return { messages: await browser.messageDisplay.getDisplayedMessages(tab.id) };
  return { messages: [] };
}

/// All of them.
async function allMessages(tab) {
  let page = await firstPage(tab);
  const all = [...page.messages];
  while (page.id) {
    page = await browser.messages.continueList(page.id);
    all.push(...page.messages);
  }
  return all;
}

async function unreadCount() {
  const inboxes = await browser.folders.query({
    specialUse: ["inbox"],
    isUnified: false,
    isVirtual: false,
  });
  const infos = await Promise.all(inboxes.map((f) => browser.folders.getFolderInfo(f)));
  return infos.reduce((n, info) => n + (info.unreadMessageCount ?? 0), 0);
}

async function read() {
  const [tab, unread] = await Promise.all([focusedTab(WINDOWS), unreadCount()]);
  const page = await firstPage(tab);
  if (page.id) browser.messages.abortList(page.id);
  const folder =
    tab?.type === "mail" ? (await browser.mailTabs.get(tab.id)).displayedFolder : undefined;
  // A message opened from a file is not in a folder: it can only be answered.
  const stored = page.messages.filter((m) => !m.external);
  const every = (test) => stored.length > 0 && stored.every(test);
  return {
    tab,
    unread,
    folder: folder?.specialUse?.[0],
    messages: page.messages,
    stored,
    read: every((m) => m.read),
    junk: every((m) => m.junk),
    flagged: every((m) => m.flagged),
    tagged: (n) => every((m) => m.tags.includes(`$label${n}`)),
  };
}

function context(state) {
  const { tab, unread, messages, folder } = state;
  if (!tab) return { unread };
  return {
    view: VIEWS[tab.type] ?? "other",
    unread,
    selected: messages.length,
    folder: folder ?? null,
    read: state.read,
    junk: state.junk,
    flagged: state.flagged,
  };
}

const one = ({ messages }) => messages.length === 1;
const some = ({ stored }) => stored.length > 0;

/// Changes every message of the selection; `change` gives the new properties.
async function change(tab, properties) {
  for (const message of await allMessages(tab)) {
    if (!message.external) await browser.messages.update(message.id, properties(message));
  }
}

async function openSpace(name) {
  const [space] = await browser.spaces.query({ isBuiltIn: true, name });
  await browser.spaces.open(space.id);
}

const reply = (label, icon, type) => ({
  label,
  icon,
  enabled: one,
  run: ({ messages }) => browser.compose.beginReply(messages[0].id, type),
});

/// A mark that the whole selection has or not.
const mark = (name, icon, on, off) => ({
  label: (state) => (state[name] ? off : on),
  icon: (state) => (state[name] ? `${icon}_on` : icon),
  enabled: some,
  checked: (state) => state[name],
  run: (state) => change(state.tab, () => ({ [name]: !state[name] })),
});

const tag = (n) => ({
  label: `Étiquette ${n}`,
  icon: `tag${n}`,
  enabled: some,
  checked: (state) => state.tagged(n),
  run: (state) =>
    change(state.tab, ({ tags }) => {
      const others = tags.filter((t) => t !== `$label${n}`);
      return { tags: state.tagged(n) ? others : [...others, `$label${n}`] };
    }),
});

const space = (label, icon, name) => ({ label, icon, run: () => openSpace(name) });

const changed = deckoder({
  app: "thunderbird",
  read,
  context,
  commands: {
    reply: reply("Répondre", "reply", "replyToSender"),
    reply_all: reply("Répondre à tous", "reply_all", "replyToAll"),
    reply_list: reply("Répondre à la liste", "reply_list", "replyToList"),
    forward: {
      label: "Transférer",
      icon: "forward",
      enabled: one,
      run: ({ messages }) => browser.compose.beginForward(messages[0].id),
    },
    archive: {
      label: "Archiver",
      icon: "archive",
      enabled: (state) => some(state) && state.folder !== "archives",
      async run({ tab }) {
        const messages = (await allMessages(tab)).filter((m) => !m.external);
        await browser.messages.archive(messages.map((m) => m.id));
      },
    },
    read: mark("read", "read", "Marquer lu", "Non lu"),
    junk: mark("junk", "junk", "Indésirable", "Acceptable"),
    flag: mark("flagged", "flag", "Suivre", "Ne plus suivre"),
    ...Object.fromEntries(TAGS.map((n) => [`tag${n}`, tag(n)])),
    write: { label: "Écrire", icon: "write", run: () => browser.compose.beginNew() },
    mail: space("Courrier", "mail", "mail"),
    calendar: space("Agenda", "calendar", "calendar"),
    tasks: space("Tâches", "tasks", "tasks"),
    contacts: space("Contacts", "contacts", "addressbook"),
  },
});

for (const event of [
  browser.tabs.onActivated,
  browser.tabs.onCreated,
  browser.tabs.onRemoved,
  browser.windows.onFocusChanged,
  browser.windows.onRemoved,
  browser.mailTabs.onDisplayedFolderChanged,
  browser.mailTabs.onSelectedMessagesChanged,
  browser.messageDisplay.onMessagesDisplayed,
  browser.messages.onUpdated,
  browser.messages.onMoved,
  browser.messages.onDeleted,
  browser.folders.onFolderInfoChanged,
]) {
  event.addListener(() => changed());
}
