//! The workspace model: windows of groups of tabs, the one-copy registry and Recent. Pure and
//! platform-neutral; the shell owns webviews, the config file and the session file, and drives
//! this through `Workspace`.
//!
//! The windows and their groups are built from the config ([`Workspace::from_config`]) and
//! replaced on each reload ([`Workspace::rebase`]); the session adds each window's active tab and
//! Incoming queue, and Recent ([`Workspace::restore`]). Two levels only: a group's head (any URL,
//! usually a Drive folder) and flat members (documents); a document may also sit in no group, in
//! its window's Unsorted ([`WindowWs::unsorted`]). A document is open at most once across
//! every window, detached tabs included; opening it again raises the existing tab in its own
//! window. The registry is not a separate index: it is derived by scanning the tabs, so it cannot
//! drift from them. One document list (a group's members, or an Unsorted) holds a document once,
//! whatever its store ([`crate::identity::listed`]).
//!
//! Every tab opens in a login store, resolved through config-core's session cascade: the tab's
//! own `session`, else its group's, else its window's (which already folds in the app-wide one,
//! [`WindowWs::store`]), else `default`. Each level keeps only its own setting ([`Tab::session`],
//! [`Group::session`]); the resolved store of a tab is its key's, and a group's is
//! [`Group::store`]. A tab or group moved to another level re-resolves, and so takes its new
//! place's store unless it sets its own.

use crate::identity::{doc_key, fnv1a, head_key, identity, listed, names_place, tab_id, DocKey};
use crate::nav::parse_group_url;
use config_core::session::resolve;
use serde::{Deserialize, Serialize};
use shell_core::tabs::pick_live_neighbour;
use std::collections::{BTreeMap, HashSet};
use url::Url;

/// Closed groups kept in `Workspace::recent`; the oldest is dropped past this.
pub const RECENT_CAP: usize = 20;

/// The login store a tab opens in when no level of its config sets a `session`.
pub use config_core::DEFAULT_SESSION as DEFAULT_STORE;

/// `"t-<16 hex>"`, the [`tab_id`] of the tab's key: open-once makes it unique app-wide, and it is
/// the same across reloads, reorders and moves between windows.
pub type TabId = String;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tab {
    pub id: TabId,
    pub home_url: String,
    pub title: String,
    /// The user named it ([`Workspace::rename`]): its page's title no longer replaces `title`.
    #[serde(default)]
    pub named: bool,
    /// What this tab is, scoped by the login store it opens in: the document it shows, or for a
    /// head that is not a document, its `head_key`. Open-once compares these.
    pub key: DocKey,
    /// Popped out into its own window. Still open for the one-copy rule.
    pub detached: bool,
    /// The tab's own `session`: set only when it opens in another store than its place would
    /// give it. Always `None` on a head, whose level is its group's.
    #[serde(default)]
    pub session: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group {
    pub head: Tab,
    pub members: Vec<Tab>,
    pub collapsed: bool,
    /// The store the group resolves to: its head's, and every member's that sets none of its own.
    pub store: String,
    /// The group's own `session`: set only when it differs from its window's store.
    #[serde(default)]
    pub session: Option<String>,
}

/// One window's groups, and the tab it shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowWs {
    /// The config window's title, which names it in the session.
    pub title: String,
    /// The store the window resolves to (its `session`, else the app's, else
    /// [`DEFAULT_STORE`]): what its groups and Unsorted documents open in unless they set their
    /// own.
    pub store: String,
    /// Documents in no group, listed before the groups: where a handed document lands when it
    /// names no group of the window.
    pub unsorted: Vec<Tab>,
    pub groups: Vec<Group>,
    /// The tab the window shows. Never a detached tab: activating one leaves this as it is and
    /// asks for its window instead ([`Workspace::take_raise`]).
    pub active: Option<TabId>,
    /// Links handed to this window, waiting to be placed, oldest first; none is open in the
    /// window's store ([`Workspace::unqueue_open`]). Run state: the session
    /// keeps it, and a config reload carries it over ([`Workspace::rebase`]).
    pub incoming: Vec<Incoming>,
}

/// A link handed to a window ([`Workspace::receive`]) and waiting under its Incoming.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Incoming {
    /// [`incoming_id`] of `link`. The same link has the same id, so it is queued once across
    /// windows.
    pub id: String,
    pub link: String,
    /// Why the link can't be opened, shown on its row: it is not a web link.
    pub problem: Option<String>,
}

/// `"in-<16 hex>"`: the hash [`tab_id`] takes of the [`identity`] `link` has in no store, else
/// (it is no URL) the [`fnv1a`] of its trimmed text. Keyed by the rule open-once compares by, so
/// two links to one tab are one item; store-free, so it is the same whichever window's store the
/// link was handed in, and can be re-derived from the link alone.
fn incoming_id(link: &str) -> String {
    let link = link.trim();
    match Url::parse(link) {
        Ok(u) => format!("in-{}", &tab_id(&identity("", &u))["t-".len()..]),
        Err(_) => format!("in-{:016x}", fnv1a(link.as_bytes())),
    }
}

/// What [`Workspace::receive`] did with a handed link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Handed {
    /// It was open already, in whichever window: that tab is raised.
    Raised(TabId),
    /// Not a document: it heads a new group in the window.
    Grouped(TabId),
    /// A document aimed at a group of the window: it joined it.
    Joined(TabId),
    /// A document aimed at no group of the window: it opened under the window's Unsorted.
    Unsorted(TabId),
    /// Queued under the window's Incoming, as the item with this id.
    Queued(String),
    /// Already waiting under some window's Incoming, as the item with this id.
    AlreadyQueued(String),
}

/// A config `[[window]]` as the model reads it; the shell maps its config onto these.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigWindow {
    pub title: String,
    /// The window's resolved store: its `session`, else the app's, else [`DEFAULT_STORE`].
    pub store: String,
    /// The window's `[[window.tab]]`s: its Unsorted documents.
    pub unsorted: Vec<ConfigTab>,
    pub groups: Vec<ConfigGroup>,
}

/// Where [`Workspace::move_tab`] moves a document: to the end of the group a head belongs to, or
/// of a window's Unsorted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dest<'a> {
    Group(&'a TabId),
    Unsorted(&'a str),
}

/// A config `[[window.group]]`: its name, head `url`, own `session` and members. `detached` is
/// the head's.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigGroup {
    pub name: String,
    pub url: String,
    pub session: Option<String>,
    pub collapsed: bool,
    pub detached: bool,
    pub named: bool,
    pub tabs: Vec<ConfigTab>,
}

/// A config `[[window.group.tab]]`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigTab {
    pub title: String,
    pub url: String,
    pub detached: bool,
    pub named: bool,
    pub session: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Workspace {
    pub windows: Vec<WindowWs>,
    /// Closed groups, newest first.
    pub recent: Vec<Group>,
    /// Incoming queues no window can hold, because the config has none, by the title of the
    /// window they were in (`""` for links handed while there was none). The session keeps them,
    /// and the first window there is takes them
    /// ([`Workspace::adopt_incoming`]).
    pub stray: BTreeMap<String, Vec<Incoming>>,
    /// Each window's active tab, by title, from a session restored while the config had no
    /// window. The session keeps them, and the first rebase onto windows applies them.
    pub stray_active: BTreeMap<String, TabId>,
    /// The detached tab the last operation activated, whose window the shell is to raise.
    raise: Pending<TabId>,
    /// The open tab the last link raised and that link, when it names a place in the page
    /// ([`names_place`]): the shell is to take the tab there.
    visit: Pending<(TabId, Url)>,
}

/// A request waiting for the shell, not part of the workspace's value: two workspaces differing
/// only in it are equal.
#[derive(Clone, Debug)]
struct Pending<T>(Option<T>);

impl<T> Default for Pending<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T> PartialEq for Pending<T> {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl<T> Eq for Pending<T> {}

/// What opening a URL did; either way the tab is now active in its window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Opened {
    Added(TabId),
    Raised(TabId),
}

/// A tab opening `url` in `store`, keyed and identified from them.
fn tab(url: &Url, title: &str, store: &str, detached: bool) -> Tab {
    let key = identity(store, url);
    Tab {
        id: tab_id(&key),
        home_url: url.to_string(),
        title: title.to_string(),
        named: false,
        key,
        detached,
        session: None,
    }
}

/// Re-derives `t`'s key and id from its `home_url` in `store`. A URL that no longer parses keeps
/// both.
fn rekey(t: &mut Tab, store: &str) {
    if let Ok(url) = Url::parse(&t.home_url) {
        t.key = identity(store, &url);
        t.id = tab_id(&t.key);
    }
}

/// The store a tab or group whose own `session` is `own` opens in, under a place resolving to
/// `inherited`.
fn store_under(own: Option<&str>, inherited: &str) -> String {
    resolve([own, Some(inherited)])
}

/// The own `session` a level keeps to open in `store` under a place resolving to `inherited`:
/// none when the place already gives it.
fn own_session(store: &str, inherited: &str) -> Option<String> {
    (store != inherited).then(|| store.to_string())
}

/// Seats `t` under a place resolving to `inherited`: re-keyed into the store its own session
/// names, else `inherited`.
fn reseat(t: &mut Tab, inherited: &str) {
    let store = store_under(t.session.as_deref(), inherited);
    if t.key.store != store {
        rekey(t, &store);
    }
    t.session = own_session(&store, inherited);
}

/// Seats group `g` in a window resolving to `window_store`: its store re-resolved, its head and
/// members re-keyed to match.
fn reseat_group(g: &mut Group, window_store: &str) {
    g.store = store_under(g.session.as_deref(), window_store);
    g.session = own_session(&g.store, window_store);
    reseat(&mut g.head, &g.store);
    for m in &mut g.members {
        reseat(m, &g.store);
    }
}

impl Workspace {
    /// The windows and groups the config holds, nothing active. Each tab's `home_url` is the
    /// config's own text, so a write addressing the tab by its `url` finds it. An entry whose URL
    /// does not parse, or whose identity repeats an earlier one, is left out (the config's own
    /// checks refuse both, so this only guards the model's invariant); heads are claimed before
    /// members, and members before Unsorted documents, so a head is never dropped for a duplicate
    /// member, nor a member for a duplicate Unsorted document.
    pub fn from_config(windows: &[ConfigWindow]) -> Workspace {
        let configured = |url: &str, title: &str, store: &str, detached: bool, named: bool| {
            let mut t = tab(&Url::parse(url).ok()?, title, store, detached);
            t.home_url = url.to_string();
            t.named = named;
            Some(t)
        };
        // A tab under a place resolving to `inherited`, keeping its own session only when it
        // differs, as a write would leave it.
        let leaf = |t: &ConfigTab, inherited: &str| {
            let store = store_under(t.session.as_deref(), inherited);
            let mut out = configured(&t.url, &t.title, &store, t.detached, t.named)?;
            out.session = own_session(&store, inherited);
            Some(out)
        };
        let mut seen: Vec<DocKey> = vec![];
        let mut claim = |t: &Tab| {
            let fresh = !seen.contains(&t.key);
            if fresh {
                seen.push(t.key.clone());
            }
            fresh
        };
        // Heads first, each with the config group it came from.
        let heads: Vec<Vec<(&ConfigGroup, String, Tab)>> = windows
            .iter()
            .map(|w| {
                w.groups
                    .iter()
                    .filter_map(|g| {
                        let store = store_under(g.session.as_deref(), &w.store);
                        let head = configured(&g.url, &g.name, &store, g.detached, g.named)?;
                        Some((g, store, head))
                    })
                    .filter(|(_, _, head)| claim(head))
                    .collect()
            })
            .collect();
        let groups: Vec<Vec<Group>> = heads
            .into_iter()
            .zip(windows)
            .map(|(heads, w)| {
                heads
                    .into_iter()
                    .map(|(g, store, head)| Group {
                        head,
                        members: g
                            .tabs
                            .iter()
                            .filter_map(|t| leaf(t, &store))
                            .filter(|t| claim(t))
                            .collect(),
                        collapsed: g.collapsed,
                        session: own_session(&store, &w.store),
                        store,
                    })
                    .collect()
            })
            .collect();
        let windows = windows
            .iter()
            .zip(groups)
            .map(|(w, groups)| WindowWs {
                title: w.title.trim().to_string(),
                store: w.store.clone(),
                unsorted: w
                    .unsorted
                    .iter()
                    .filter_map(|t| leaf(t, &w.store))
                    .filter(|t| claim(t))
                    .collect(),
                groups,
                active: None,
                incoming: vec![],
            })
            .collect();
        Workspace {
            windows,
            ..Default::default()
        }
    }

    /// Adopts a reloaded config's windows. Each window keeps its active tab when a window of the
    /// same title still holds it docked; when it went (a hand edit), its group's docked head takes
    /// over, else the nearest following group's docked head, else the nearest preceding one's.
    /// Recent and the Incoming queues are the session's and stay ([`Self::adopt_incoming`]). The
    /// first rebase onto windows applies `stray_active` as a session's active tabs.
    pub fn rebase(&mut self, fresh: Workspace) {
        let mut old = std::mem::replace(&mut self.windows, fresh.windows);
        if old.is_empty() && !self.windows.is_empty() {
            let held = std::mem::take(&mut self.stray_active);
            for w in &mut self.windows {
                w.active = held.get(&w.title).cloned().filter(|a| docked_in(w, a));
            }
            self.adopt_incoming(std::iter::empty());
            return;
        }
        self.adopt_incoming(
            old.iter_mut()
                .map(|o| (o.title.clone(), std::mem::take(&mut o.incoming))),
        );
        for w in &mut self.windows {
            let Some(o) = old.iter().find(|o| o.title == w.title) else {
                w.active = None;
                continue;
            };
            let Some(a) = o.active.clone() else {
                w.active = None;
                continue;
            };
            if docked_in(w, &a) {
                w.active = Some(a);
                continue;
            }
            let gi = o
                .groups
                .iter()
                .position(|g| g.head.id == a || g.members.iter().any(|m| m.id == a))
                .unwrap_or(0);
            let head = o.groups.get(gi).map(|g| g.head.id.clone());
            let docked = |g: &&Group| !g.head.detached;
            let at = gi.min(w.groups.len());
            w.active = head.filter(|h| docked_in(w, h)).or_else(|| {
                w.groups[at..]
                    .iter()
                    .find(docked)
                    .or_else(|| w.groups[..at].iter().rev().find(docked))
                    .map(|g| g.head.id.clone())
            });
        }
    }

    /// Queues `queues` (window title → items, oldest first) after what each window holds: each
    /// under the window of that title, then those whose window is gone, and the `stray` ones
    /// before them, appended to the first window's. With no window at all they wait in `stray`,
    /// so a link is never dropped. Every id is re-derived from its link, and an item whose id is
    /// queued already, or whose link is open in its window's store, is left out.
    fn adopt_incoming(&mut self, queues: impl IntoIterator<Item = (String, Vec<Incoming>)>) {
        let (homed, gone): (Vec<_>, Vec<_>) = queues
            .into_iter()
            .partition(|(title, _)| self.window_index(title).is_some());
        for (title, items) in homed {
            let wi = self.window_index(&title);
            for item in items {
                self.adopt_item(wi, &title, item);
            }
        }
        let stray = std::mem::take(&mut self.stray);
        for (title, items) in stray.into_iter().chain(gone) {
            let wi = (!self.windows.is_empty()).then_some(0);
            for item in items {
                self.adopt_item(wi, &title, item);
            }
        }
    }

    /// Queues `item`, re-keyed, under window `wi`, else in `stray` under `title`, unless its id
    /// is queued already or window `wi` would raise it.
    fn adopt_item(&mut self, wi: Option<usize>, title: &str, mut item: Incoming) {
        item.id = incoming_id(&item.link);
        if self.queued(&item.id) || wi.is_some_and(|wi| self.opens_in(wi, &item.link)) {
            return;
        }
        match wi {
            Some(wi) => self.windows[wi].incoming.push(item),
            None => self.stray.entry(title.to_string()).or_default().push(item),
        }
    }

    /// Applies a saved session: each window's active tab by title (when that window holds it
    /// docked; with no window at all, held in `stray_active`), its Incoming queue ([`Self::adopt_incoming`]), and Recent with every key and id
    /// re-derived from its URL and store, groups and members whose URL no longer parses or members
    /// whose identity repeats in the group dropped.
    pub fn restore(
        &mut self,
        active: BTreeMap<String, TabId>,
        mut recent: Vec<Group>,
        incoming: BTreeMap<String, Vec<Incoming>>,
    ) {
        if self.windows.is_empty() {
            self.stray_active = active.clone();
        }
        for w in &mut self.windows {
            w.active = active.get(&w.title).cloned().filter(|a| docked_in(w, a));
        }
        self.adopt_incoming(incoming);
        recent.retain(|g| Url::parse(&g.head.home_url).is_ok());
        for g in &mut recent {
            let store = g.store.clone();
            g.members.retain(|m| Url::parse(&m.home_url).is_ok());
            rekey(&mut g.head, &store);
            let mut seen = vec![g.head.key.clone()];
            for m in &mut g.members {
                rekey(m, &store_under(m.session.as_deref(), &store));
            }
            g.members.retain(|m| {
                let fresh = !seen.contains(&m.key);
                if fresh {
                    seen.push(m.key.clone());
                }
                fresh
            });
        }
        recent.truncate(RECENT_CAP);
        self.recent = recent;
    }

    /// Every open tab, in every window.
    pub fn tabs(&self) -> impl Iterator<Item = &Tab> {
        self.windows.iter().flat_map(WindowWs::tabs)
    }

    /// The open tab (head or member, detached or not) with identity `key`.
    fn open_doc(&self, key: &DocKey) -> Option<TabId> {
        self.tabs().find(|t| &t.key == key).map(|t| t.id.clone())
    }

    /// The window holding tab `id`, and the index of its group there (`None`: in Unsorted).
    fn locate(&self, id: &TabId) -> Option<(usize, Option<usize>)> {
        self.windows.iter().enumerate().find_map(|(wi, w)| {
            if w.unsorted.iter().any(|t| &t.id == id) {
                return Some((wi, None));
            }
            w.groups
                .iter()
                .position(|g| &g.head.id == id || g.members.iter().any(|m| &m.id == id))
                .map(|gi| (wi, Some(gi)))
        })
    }

    /// The tab other than `except` in window `wi`'s document list (`gi`: that group's members,
    /// `None`: the window's Unsorted) holding `key`'s document in any store: a list holds each
    /// document once ([`listed`]).
    fn listed_in(
        &self,
        wi: usize,
        gi: Option<usize>,
        key: &DocKey,
        except: Option<&TabId>,
    ) -> Option<TabId> {
        let w = &self.windows[wi];
        let list = match gi {
            Some(gi) => &w.groups[gi].members,
            None => &w.unsorted,
        };
        list.iter()
            .find(|t| Some(&t.id) != except && listed(&t.key) == listed(key))
            .map(|t| t.id.clone())
    }

    /// Whether tab `id` is in some window's Unsorted.
    pub fn is_unsorted(&self, id: &TabId) -> bool {
        matches!(self.locate(id), Some((_, None)))
    }

    /// The login store tab `id` is open in.
    pub fn store_of(&self, id: &TabId) -> Option<&str> {
        self.find(id).map(|(_, _, t)| t.key.store.as_str())
    }

    /// The store a tab placed in window `wi`, in its group `gi` (`None`: Unsorted), inherits.
    fn place_store(&self, wi: usize, gi: Option<usize>) -> &str {
        let w = &self.windows[wi];
        gi.map_or(&w.store, |gi| &w.groups[gi].store)
    }

    /// The index of the window titled `title` (compared trimmed).
    pub fn window_index(&self, title: &str) -> Option<usize> {
        self.windows
            .iter()
            .position(|w| w.title.trim() == title.trim())
    }

    /// Makes `id` the active tab of its window, expanding its group if it is a member of a
    /// collapsed one. A detached tab is not made active; its window is asked for
    /// ([`Workspace::take_raise`]).
    pub fn activate(&mut self, id: &TabId) {
        let Some((wi, gi)) = self.locate(id) else {
            return;
        };
        if self.find(id).is_some_and(|(_, _, t)| t.detached) {
            self.raise.0 = Some(id.clone());
            return;
        }
        let w = &mut self.windows[wi];
        if let Some(g) = gi.map(|gi| &mut w.groups[gi]) {
            if &g.head.id != id {
                g.collapsed = false;
            }
        }
        w.active = Some(id.clone());
    }

    /// Whether `id` is the tab its window shows.
    pub fn is_active(&self, id: &TabId) -> bool {
        self.windows.iter().any(|w| w.active.as_ref() == Some(id))
    }

    /// Leaves the window showing `id` with nothing active.
    pub fn deactivate(&mut self, id: &TabId) {
        for w in &mut self.windows {
            if w.active.as_ref() == Some(id) {
                w.active = None;
            }
        }
    }

    /// The detached tab an operation since the last call activated, if any: its window is to be
    /// raised. Cleared by the call.
    pub fn take_raise(&mut self) -> Option<TabId> {
        self.raise.0.take()
    }

    /// The tab a link raised since the last call and the link, if it names a place in the page.
    /// Cleared by the call.
    pub fn take_visit(&mut self) -> Option<(TabId, Url)> {
        self.visit.0.take()
    }

    fn raise(&mut self, id: TabId) -> Opened {
        self.activate(&id);
        Opened::Raised(id)
    }

    /// [`Self::raise`] for a tab that has the document `link` names open already.
    fn raise_for(&mut self, id: TabId, link: &Url) -> Opened {
        self.visit.0 = names_place(link).then(|| (id.clone(), link.clone()));
        self.raise(id)
    }

    /// Opens `url` as a new group head in the window's store at the end of window `window`.
    /// Raises instead when a tab with the same identity (`identity`) is open in any window.
    /// `None` when there is no such window.
    pub fn new_group(&mut self, window: &str, url: &Url) -> Option<Opened> {
        let store = self.windows[self.window_index(window)?].store.clone();
        self.new_group_in(window, url, &store)
    }

    /// [`Self::new_group`], the group setting its own `store` where it differs from the window's.
    pub(crate) fn new_group_in(&mut self, window: &str, url: &Url, store: &str) -> Option<Opened> {
        let wi = self.window_index(window)?;
        if let Some(id) = self.open_doc(&identity(store, url)) {
            return Some(self.raise_for(id, url));
        }
        let head = tab(url, url.as_str(), store, false);
        let id = head.id.clone();
        let session = own_session(store, &self.windows[wi].store);
        self.windows[wi].groups.push(Group {
            head,
            members: vec![],
            collapsed: false,
            store: store.to_string(),
            session,
        });
        self.unqueue_open();
        self.activate(&id);
        Some(Opened::Added(id))
    }

    /// Opens document `url` from tab `from`, joining `from`'s group (or, from Unsorted, its
    /// window's Unsorted) at the end. `None` when `url` is not a document or `from` is not open.
    /// An already-open document is raised wherever it is, in whichever window, as is a copy of it
    /// in another store that list holds already. It opens in `from`'s store, the login its link
    /// was followed in.
    pub fn open_from(&mut self, from: &TabId, url: &Url) -> Option<Opened> {
        let (wi, gi) = self.locate(from)?;
        let store = self.store_of(from)?.to_string();
        let key = doc_key(&store, url)?;
        if let Some(id) = self
            .open_doc(&key)
            .or_else(|| self.listed_in(wi, gi, &key, None))
        {
            return Some(self.raise_for(id, url));
        }
        let mut t = tab(url, url.as_str(), &store, false);
        t.session = own_session(&store, self.place_store(wi, gi));
        let id = t.id.clone();
        let w = &mut self.windows[wi];
        match gi {
            Some(gi) => w.groups[gi].members.push(t),
            None => w.unsorted.push(t),
        }
        self.unqueue_open();
        self.activate(&id);
        Some(Opened::Added(id))
    }

    /// Opens document `url` at the end of window `wi`'s Unsorted, or raises it where it is open
    /// or the copy of it in another store that Unsorted holds. `None` when `url` is not a
    /// document.
    fn open_unsorted(&mut self, wi: usize, url: &Url) -> Option<Opened> {
        let store = self.windows[wi].store.clone();
        let key = doc_key(&store, url)?;
        if let Some(id) = self
            .open_doc(&key)
            .or_else(|| self.listed_in(wi, None, &key, None))
        {
            return Some(self.raise_for(id, url));
        }
        let t = tab(url, url.as_str(), &store, false);
        let id = t.id.clone();
        self.windows[wi].unsorted.push(t);
        self.unqueue_open();
        self.activate(&id);
        Some(Opened::Added(id))
    }

    /// The tab to show once `id` leaves its window: shell-core's `pick_live_neighbour` over the
    /// window's sidebar rows, eligible = `live` (has a webview), visible (not a member of a
    /// collapsed group), docked, and not `id`. `None` leaves the window blank; a cold tab is never
    /// woken to fill it.
    pub fn successor(&self, id: &TabId, live: impl Fn(&TabId) -> bool) -> Option<TabId> {
        let (wi, _, _) = self.find(id)?;
        let w = &self.windows[wi];
        let rows: Vec<(&Tab, bool)> = w
            .unsorted
            .iter()
            .map(|t| (t, true))
            .chain(w.groups.iter().flat_map(|g| {
                std::iter::once((&g.head, true))
                    .chain(g.members.iter().map(move |m| (m, !g.collapsed)))
            }))
            .collect();
        let at = rows.iter().position(|(t, _)| &t.id == id)?;
        let eligible: Vec<bool> = rows
            .iter()
            .map(|(t, visible)| *visible && !t.detached && &t.id != id && live(&t.id))
            .collect();
        pick_live_neighbour(at, &eligible).map(|i| rows[i].0.id.clone())
    }

    /// Closes a tab. Closing a head closes its group. Closing its window's active tab activates
    /// its [`Self::successor`] among `live`, else none.
    pub fn close_tab(&mut self, id: &TabId, live: &HashSet<TabId>) {
        let Some((wi, gi)) = self.locate(id) else {
            return;
        };
        if gi.is_some_and(|gi| &self.windows[wi].groups[gi].head.id == id) {
            return self.close_group(id, live);
        }
        let next = self.successor(id, |t| live.contains(t));
        let w = &mut self.windows[wi];
        match gi {
            Some(gi) => w.groups[gi].members.retain(|m| &m.id != id),
            None => w.unsorted.retain(|t| &t.id != id),
        }
        if self.windows[wi].active.as_ref() == Some(id) {
            self.windows[wi].active = None;
            if let Some(n) = next {
                self.activate(&n);
            }
        }
    }

    /// Closes the group headed by `head` into the front of `recent`. If its window's active tab
    /// was in it, the head's [`Self::successor`] among `live` outside the group becomes active,
    /// else none.
    pub fn close_group(&mut self, head: &TabId, live: &HashSet<TabId>) {
        let Some((wi, Some(gi))) = self.locate(head) else {
            return;
        };
        if &self.windows[wi].groups[gi].head.id != head {
            return;
        }
        let next = {
            let g = &self.windows[wi].groups[gi];
            let inside = |t: &TabId| &g.head.id == t || g.members.iter().any(|m| &m.id == t);
            self.successor(head, |t| live.contains(t) && !inside(t))
        };
        let w = &mut self.windows[wi];
        let group = w.groups.remove(gi);
        let was_active = w
            .active
            .as_ref()
            .is_some_and(|a| a == &group.head.id || group.members.iter().any(|m| &m.id == a));
        if was_active {
            w.active = None;
            if let Some(n) = next {
                self.activate(&n);
            }
        }
        self.recent.insert(0, group);
        self.recent.truncate(RECENT_CAP);
    }

    /// Restores `recent[index]` as a group at the end of window `window` and activates its head.
    /// The entry first takes `window`'s store, unless it or a member sets its own. Members whose
    /// document is now open elsewhere are left where they are. `None` (the entry kept) when there
    /// is no such entry or window.
    ///
    /// If the head's identity is now open elsewhere, nothing is duplicated and that tab is raised
    /// and returned: when it is a head, the entry's other members join its group, but for those
    /// it holds in another store, and the entry leaves Recent; when it is a member, the entry
    /// stays in Recent.
    pub fn reopen_recent(&mut self, window: &str, index: usize) -> Option<TabId> {
        let wi = self.window_index(window)?;
        let store = self.windows[wi].store.clone();
        reseat_group(self.recent.get_mut(index)?, &store);
        let entry = &self.recent[index];
        if let Some(occupant) = self.open_doc(&entry.head.key) {
            let (wi, gi) = self.locate(&occupant)?;
            let Some(gi) = gi.filter(|&gi| self.windows[wi].groups[gi].head.id == occupant) else {
                self.raise(occupant.clone());
                return Some(occupant);
            };
            let entry = self.recent.remove(index);
            let members: Vec<Tab> = self
                .restorable(entry.members, &[entry.head.key])
                .into_iter()
                .filter(|m| self.listed_in(wi, Some(gi), &m.key, None).is_none())
                .collect();
            self.windows[wi].groups[gi].members.extend(members);
            self.unqueue_open();
            self.raise(occupant.clone());
            return Some(occupant);
        }
        let mut group = self.recent.remove(index);
        group.members = self.restorable(group.members, &[group.head.key.clone()]);
        group.head.detached = false;
        let id = group.head.id.clone();
        self.windows[wi].groups.push(group);
        self.unqueue_open();
        self.activate(&id);
        Some(id)
    }

    /// `members` minus those whose identity is open now or repeats, with `detached` cleared.
    fn restorable(&self, members: Vec<Tab>, taken: &[DocKey]) -> Vec<Tab> {
        let mut seen = taken.to_vec();
        let mut out = vec![];
        for mut m in members {
            if seen.contains(&m.key) || self.open_doc(&m.key).is_some() {
                continue;
            }
            seen.push(m.key.clone());
            m.detached = false;
            out.push(m);
        }
        out
    }

    pub fn forget_recent(&mut self, index: usize) {
        if index < self.recent.len() {
            self.recent.remove(index);
        }
    }

    /// The documents list holding `id` as a member or Unsorted document (never a head), and its
    /// index there.
    fn doc_list_mut(&mut self, id: &TabId) -> Option<(&mut Vec<Tab>, usize)> {
        let (wi, gi) = self.locate(id)?;
        let w = &mut self.windows[wi];
        let list = match gi {
            Some(gi) => &mut w.groups[gi].members,
            None => &mut w.unsorted,
        };
        let at = list.iter().position(|m| &m.id == id)?;
        Some((list, at))
    }

    /// Lifts a member or Unsorted document into a new group headed by it (same store), at the end
    /// of its window, where the config appends the new group.
    pub fn make_own_group(&mut self, member: &TabId) {
        let Some(store) = self.store_of(member).map(str::to_string) else {
            return;
        };
        let Some((wi, _)) = self.locate(member) else {
            return;
        };
        let Some((list, at)) = self.doc_list_mut(member) else {
            return;
        };
        let mut head = list.remove(at);
        head.session = None;
        let session = own_session(&store, &self.windows[wi].store);
        self.windows[wi].groups.push(Group {
            head,
            members: vec![],
            collapsed: false,
            store,
            session,
        });
        self.activate(member);
    }

    /// Moves `doc` from some window's Unsorted into the group `head` heads, and answers its id
    /// there (a group of another store re-keys it). `None` when it did not move: it is not in an
    /// Unsorted (a drag already placed it), `head` no longer heads a group, or [`Self::move_tab`]
    /// refuses (the re-keyed document is open in that store).
    pub fn sort_into(&mut self, doc: &TabId, head: &TabId, live: &HashSet<TabId>) -> Option<TabId> {
        if !self.is_unsorted(doc) {
            return None;
        }
        if !self
            .windows
            .iter()
            .any(|w| w.groups.iter().any(|g| &g.head.id == head))
        {
            return None;
        }
        self.move_tab(doc, Dest::Group(head), live);
        if self.is_unsorted(doc) {
            return None;
        }
        // A move appends: the document is its group's last member.
        self.group_of(head)?.members.last().map(|t| t.id.clone())
    }

    /// Moves a member or Unsorted document to the end of `dest`, in whichever window. A move onto
    /// another store re-keys the document to that store (and so gives it that key's id), and is
    /// refused if it is already open there; a move is refused too where `dest` holds the document
    /// in another store ([`listed`]). An active document stays active, in its new window;
    /// the window it left shows its [`Self::successor`] among `live`.
    pub fn move_tab(&mut self, member: &TabId, dest: Dest, live: &HashSet<TabId>) {
        let Some((fw, fg)) = self.locate(member) else {
            return;
        };
        let (tw, tg) = match dest {
            Dest::Group(head) => match self.locate(head) {
                Some((tw, Some(tg))) => (tw, Some(tg)),
                _ => return,
            },
            Dest::Unsorted(window) => match self.window_index(window) {
                Some(tw) => (tw, None),
                None => return,
            },
        };
        if (fw, fg) == (tw, tg) {
            return;
        }
        let inherited = self.place_store(tw, tg).to_string();
        let Some((list, at)) = self.doc_list_mut(member) else {
            return;
        };
        let mut moved = list[at].clone();
        reseat(&mut moved, &inherited);
        if &moved.id != member && self.open_doc(&moved.key).is_some() {
            return;
        }
        if self.listed_in(tw, tg, &moved.key, None).is_some() {
            return;
        }
        let was_active = self.windows[fw].active.as_ref() == Some(member);
        let neighbour = (was_active && fw != tw)
            .then(|| self.successor(member, |t| live.contains(t)))
            .flatten();
        if let Some((list, at)) = self.doc_list_mut(member) {
            list.remove(at);
        }
        let id = moved.id.clone();
        let w = &mut self.windows[tw];
        match tg {
            Some(tg) => w.groups[tg].members.push(moved),
            None => w.unsorted.push(moved),
        }
        self.unqueue_open();
        if was_active {
            if fw != tw {
                self.windows[fw].active = None;
                if let Some(n) = neighbour {
                    self.activate(&n);
                }
            }
            self.activate(&id);
        }
    }

    fn tab_mut(&mut self, id: &TabId) -> Option<&mut Tab> {
        self.windows
            .iter_mut()
            .flat_map(WindowWs::tabs_mut)
            .find(|t| &t.id == id)
    }

    pub fn set_collapsed(&mut self, head: &TabId, collapsed: bool) {
        if let Some(g) = self
            .windows
            .iter_mut()
            .flat_map(|w| w.groups.iter_mut())
            .find(|g| &g.head.id == head)
        {
            g.collapsed = collapsed;
        }
    }

    pub fn set_title(&mut self, id: &TabId, title: &str) {
        if let Some(t) = self.tab_mut(id) {
            t.title = title.to_string();
        }
    }

    /// The user's name for `id`: kept from then on, whatever its page reports.
    pub fn rename(&mut self, id: &TabId, title: &str) {
        if let Some(t) = self.tab_mut(id) {
            t.title = title.to_string();
            t.named = true;
        }
    }

    /// Clears the user's name for `id`: its page's title replaces the title again.
    pub fn unname(&mut self, id: &TabId) {
        if let Some(t) = self.tab_mut(id) {
            t.named = false;
        }
    }

    /// Detaching its window's active tab leaves that window with nothing active; the shell picks
    /// what it shows next before detaching.
    pub fn set_detached(&mut self, id: &TabId, detached: bool) {
        if let Some(t) = self.tab_mut(id) {
            t.detached = detached;
            if detached {
                self.deactivate(id);
            }
        }
    }

    /// The window index, group (`None`: in Unsorted) and tab of `id`.
    pub fn find(&self, id: &TabId) -> Option<(usize, Option<&Group>, &Tab)> {
        self.windows.iter().enumerate().find_map(|(wi, w)| {
            if let Some(t) = w.unsorted.iter().find(|t| &t.id == id) {
                return Some((wi, None, t));
            }
            w.groups.iter().find_map(|g| {
                std::iter::once(&g.head)
                    .chain(g.members.iter())
                    .find(|t| &t.id == id)
                    .map(|t| (wi, Some(g), t))
            })
        })
    }

    /// The group holding `id`; `None` also when it is in Unsorted.
    pub fn group_of(&self, id: &TabId) -> Option<&Group> {
        self.find(id).and_then(|(_, g, _)| g)
    }
}

impl Workspace {
    /// Whether an item with id `id` is queued in any window, or in `stray`.
    fn queued(&self, id: &str) -> bool {
        self.incoming_at(id).is_some() || self.stray.values().flatten().any(|i| i.id == id)
    }

    /// Whether handing `link` to window `wi` would raise a tab: it is open in the window's store.
    fn opens_in(&self, wi: usize, link: &str) -> bool {
        Url::parse(link.trim()).is_ok_and(|u| {
            self.open_doc(&identity(&self.windows[wi].store, &u))
                .is_some()
        })
    }

    /// Takes off every window's Incoming the links now open in that window's store: an open
    /// document's row has nothing left to place, however it was opened.
    fn unqueue_open(&mut self) {
        for wi in 0..self.windows.len() {
            let incoming = std::mem::take(&mut self.windows[wi].incoming);
            let kept = incoming
                .into_iter()
                .filter(|i| !self.opens_in(wi, &i.link))
                .collect();
            self.windows[wi].incoming = kept;
        }
    }

    /// The window index and queue position of the Incoming item `id`.
    fn incoming_at(&self, id: &str) -> Option<(usize, usize)> {
        self.windows.iter().enumerate().find_map(|(wi, w)| {
            w.incoming
                .iter()
                .position(|i| i.id == id)
                .map(|ii| (wi, ii))
        })
    }

    /// Queues `link` under window `wi`, unless it is queued in any window already.
    /// `wi` `None`: there is no window at all, and it waits in `stray` until one appears
    /// ([`Self::adopt_incoming`]).
    fn enqueue(&mut self, wi: Option<usize>, link: &str, problem: Option<String>) -> Handed {
        let id = incoming_id(link);
        if self.queued(&id) {
            return Handed::AlreadyQueued(id);
        }
        let item = Incoming {
            id: id.clone(),
            link: link.trim().to_string(),
            problem,
        };
        match wi {
            Some(wi) => self.windows[wi].incoming.push(item),
            None => self.stray.entry(String::new()).or_default().push(item),
        }
        Handed::Queued(id)
    }

    /// Takes a link handed to window `window`, in the store of the place it lands. A link that is
    /// not a web link is queued with its reason; one open already, in any window, is raised; a
    /// document joins the group of that window whose head is titled `group`, else opens under the
    /// window's Unsorted; anything else heads a new group in the window. A link opened leaves the queue, wherever it
    /// waited. With no window at all, the link is queued in `stray`, with its reason if it is not
    /// a web link. `None`, and nothing done, when the link is blank, or there is no such window
    /// but others.
    pub fn receive(&mut self, window: &str, group: Option<&str>, link: &str) -> Option<Handed> {
        if link.trim().is_empty() {
            return None;
        }
        if self.windows.is_empty() {
            return Some(self.enqueue(None, link, parse_group_url(link).err()));
        }
        let wi = self.window_index(window)?;
        let url = match parse_group_url(link) {
            Ok(url) => url,
            Err(problem) => return Some(self.enqueue(Some(wi), link, Some(problem))),
        };
        let store = self.windows[wi].store.clone();
        if let Some(id) = self.open_doc(&identity(&store, &url)) {
            self.raise_for(id.clone(), &url);
            self.dismiss_incoming(&incoming_id(link));
            return Some(Handed::Raised(id));
        }
        if doc_key(&store, &url).is_none() {
            let opened = self.new_group(window, &url)?;
            self.dismiss_incoming(&incoming_id(link));
            return Some(Handed::Grouped(opened_id(opened)));
        }
        let head = group.and_then(|name| {
            self.windows[wi]
                .groups
                .iter()
                .find(|g| g.head.title.trim() == name.trim())
                .map(|g| g.head.id.clone())
        });
        // The group's store may be another: the document can be open there already.
        let handed = match head.and_then(|h| self.open_from(&h, &url)) {
            Some(Opened::Added(id)) => Handed::Joined(id),
            Some(Opened::Raised(id)) => Handed::Raised(id),
            None => match self.open_unsorted(wi, &url)? {
                Opened::Added(id) => Handed::Unsorted(id),
                Opened::Raised(id) => Handed::Raised(id),
            },
        };
        self.dismiss_incoming(&incoming_id(link));
        Some(handed)
    }

    /// Queues `link` under window `window` as one that can't be opened, for `problem`, unless it
    /// is queued in any window already; with no window at all, in `stray`. `None`, and nothing
    /// done, when the link is blank, or there is no such window but others.
    pub fn reject(&mut self, window: &str, link: &str, problem: String) -> Option<Handed> {
        self.queue(window, link, Some(problem))
    }

    /// Queues `link` under window `window`, with `problem` if it can't be opened, unless it is
    /// queued in any window already; with no window at all, in `stray`. `None`, and nothing
    /// done, when the link is blank, or there is no such window but others.
    pub fn queue(&mut self, window: &str, link: &str, problem: Option<String>) -> Option<Handed> {
        if link.trim().is_empty() {
            return None;
        }
        let wi = match self.windows.is_empty() {
            true => None,
            false => Some(self.window_index(window)?),
        };
        Some(self.enqueue(wi, link, problem))
    }

    /// Opens Incoming item `id` into the group `head` belongs to ([`Self::open_from`]), and on
    /// success takes it off the queue. `None`, the item kept, when there is no such item, it is
    /// not a web link, or `open_from` opens nothing.
    pub fn add_incoming(&mut self, id: &str, head: &TabId) -> Option<Opened> {
        let (wi, ii) = self.incoming_at(id)?;
        let url = parse_group_url(&self.windows[wi].incoming[ii].link).ok()?;
        let opened = self.open_from(head, &url)?;
        self.dismiss_incoming(id);
        Some(opened)
    }

    /// Opens Incoming item `id` as a new group in its own window ([`Self::new_group`]) and takes
    /// it off the queue. `None`, the item kept, when there is no such item or it is not a web
    /// link.
    pub fn incoming_as_group(&mut self, id: &str) -> Option<Opened> {
        let (wi, ii) = self.incoming_at(id)?;
        let url = parse_group_url(&self.windows[wi].incoming[ii].link).ok()?;
        let window = self.windows[wi].title.clone();
        let opened = self.new_group(&window, &url)?;
        self.dismiss_incoming(id);
        Some(opened)
    }

    pub fn dismiss_incoming(&mut self, id: &str) {
        if let Some((wi, ii)) = self.incoming_at(id) {
            self.windows[wi].incoming.remove(ii);
        }
    }

    /// The group holding window `window`'s active tab.
    pub fn active_group(&self, window: &str) -> Option<&Group> {
        let w = &self.windows[self.window_index(window)?];
        let a = w.active.as_ref()?;
        w.groups
            .iter()
            .find(|g| &g.head.id == a || g.members.iter().any(|m| &m.id == a))
    }
}

/// The tab an open shows, whether it added it or raised it.
pub fn opened_id(o: Opened) -> TabId {
    match o {
        Opened::Added(id) | Opened::Raised(id) => id,
    }
}

/// Why Set Home to Current Page can't make the page tab is on its home.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetHomeBlock {
    /// The tab is on its home already (or has no page loaded, which is the same thing).
    AtHome,
    /// The page is not an http(s) page.
    NotWeb,
    /// The page is a document open in another tab: making it home would open it twice, or list
    /// it twice in one list ([`listed`]).
    OpenElsewhere,
}

impl Workspace {
    /// Why tab `id`, showing `current` (`None`: nothing loaded), can't make `current` its home,
    /// if it can't.
    pub fn set_home_blocked(&self, id: &TabId, current: Option<&Url>) -> Option<SetHomeBlock> {
        let (_, _, t) = self.find(id)?;
        let store = self.store_of(id)?;
        // At home when the page is its home, by `head_key`: an address the page decorated on
        // load (`?tab=…`, `#heading=…`, `/u/0/`) is still home; another view of it is not.
        let home = Url::parse(&t.home_url).map(|h| head_key(&h));
        let at_home = |c: &&Url| {
            home.as_ref()
                .map_or(c.as_str() == t.home_url, |h| *h == head_key(c))
        };
        let Some(current) = current.filter(|c| !at_home(c)) else {
            return Some(SetHomeBlock::AtHome);
        };
        if !matches!(current.scheme(), "http" | "https") {
            return Some(SetHomeBlock::NotWeb);
        }
        let key = identity(store, current);
        let (wi, gi) = self.locate(id)?;
        let head = gi.is_some_and(|gi| &self.windows[wi].groups[gi].head.id == id);
        self.open_doc(&key)
            .filter(|other| other != id)
            .or_else(|| (!head).then(|| self.listed_in(wi, gi, &key, Some(id)))?)
            .map(|_| SetHomeBlock::OpenElsewhere)
    }

    /// Makes `url` tab `id`'s home: its `home_url`, and so its key and id, change in place. It
    /// keeps its title (a title that is still the old URL becomes the new one), its place, whether
    /// it is detached, and its window's selection; a head keeps its members. Returns the tab's new
    /// id.
    pub fn set_home(&mut self, id: &TabId, url: &Url) -> Result<TabId, SetHomeBlock> {
        if let Some(block) = self
            .set_home_blocked(id, Some(url))
            .filter(|b| *b != SetHomeBlock::AtHome)
        {
            return Err(block);
        }
        let (wi, _) = self.locate(id).ok_or(SetHomeBlock::AtHome)?;
        let store = self.store_of(id).ok_or(SetHomeBlock::AtHome)?.to_string();
        let fresh = tab(url, "", &store, false);
        let t = self.tab_mut(id).expect("located");
        t.key = fresh.key;
        t.id = fresh.id.clone();
        t.home_url = fresh.home_url;
        let w = &mut self.windows[wi];
        if w.active.as_ref() == Some(id) {
            w.active = Some(fresh.id.clone());
        }
        self.unqueue_open();
        Ok(fresh.id)
    }
}

/// Whether window `w` holds `id` as a docked tab.
fn docked_in(w: &WindowWs, id: &TabId) -> bool {
    w.tabs().any(|t| &t.id == id && !t.detached)
}

impl WindowWs {
    /// The window's tabs in sidebar order: Unsorted, then each group's head and members.
    pub fn tabs(&self) -> impl Iterator<Item = &Tab> {
        self.unsorted.iter().chain(
            self.groups
                .iter()
                .flat_map(|g| std::iter::once(&g.head).chain(g.members.iter())),
        )
    }

    fn tabs_mut(&mut self) -> impl Iterator<Item = &mut Tab> {
        self.unsorted.iter_mut().chain(
            self.groups
                .iter_mut()
                .flat_map(|g| std::iter::once(&mut g.head).chain(g.members.iter_mut())),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: &str = "W";

    fn doc(n: u32) -> Url {
        Url::parse(&format!(
            "https://docs.google.com/document/d/1AbCdEfGhIjKlMnOpQrSt{n:02}/edit"
        ))
        .unwrap()
    }

    fn folder(n: u32) -> Url {
        Url::parse(&format!("https://drive.google.com/drive/folders/fold{n}")).unwrap()
    }

    fn id(o: Opened) -> TabId {
        match o {
            Opened::Added(i) | Opened::Raised(i) => i,
        }
    }

    fn window(title: &str) -> ConfigWindow {
        ConfigWindow {
            unsorted: vec![],
            store: DEFAULT_STORE.into(),
            title: title.into(),
            groups: vec![],
        }
    }

    /// One empty window, `W`.
    fn ws() -> Workspace {
        Workspace::from_config(&[window(W)])
    }

    fn head_of(w: &mut Workspace, n: u32) -> TabId {
        id(w.new_group(W, &folder(n)).unwrap())
    }

    fn member_ids(w: &Workspace, head: &TabId) -> Vec<TabId> {
        w.group_of(head)
            .unwrap()
            .members
            .iter()
            .map(|t| t.id.clone())
            .collect()
    }

    fn active(w: &Workspace) -> Option<TabId> {
        w.windows[0].active.clone()
    }

    fn groups(w: &Workspace) -> &[Group] {
        &w.windows[0].groups
    }

    fn cgroup(name: &str, url: &Url, store: &str, tabs: &[(&str, &Url)]) -> ConfigGroup {
        ConfigGroup {
            name: name.into(),
            url: url.to_string(),
            session: (store != DEFAULT_STORE).then(|| store.into()),
            collapsed: false,
            detached: false,
            named: false,
            tabs: tabs
                .iter()
                .map(|(t, u)| ConfigTab {
                    title: (*t).into(),
                    url: u.to_string(),
                    detached: false,
                    named: false,
                    session: None,
                })
                .collect(),
        }
    }

    /// Window A: group "One" (folder 1; docs 1, 2). Window B: group "Two" (folder 2; doc 3).
    fn two_windows() -> Vec<ConfigWindow> {
        vec![
            ConfigWindow {
                unsorted: vec![],
                store: DEFAULT_STORE.into(),
                title: "A".into(),
                groups: vec![cgroup(
                    "One",
                    &folder(1),
                    "default",
                    &[("Budget", &doc(1)), ("Minutes", &doc(2))],
                )],
            },
            ConfigWindow {
                unsorted: vec![],
                store: DEFAULT_STORE.into(),
                title: "B".into(),
                groups: vec![cgroup("Two", &folder(2), "default", &[("Roster", &doc(3))])],
            },
        ]
    }

    #[test]
    fn from_config_never_drops_a_head_for_a_duplicate_member() {
        // Window A lists doc 3 as a member; window B, later, heads a group with it.
        let mut cfg = two_windows();
        cfg[0].groups[0].tabs.push(ConfigTab {
            title: "Dup".into(),
            url: doc(3).to_string(),
            detached: false,
            named: false,
            session: None,
        });
        cfg[1].groups.push(cgroup("Three", &doc(4), "default", &[]));
        cfg[1].groups[1].url = doc(3).to_string();
        cfg[1].groups[0].tabs.clear();
        let w = Workspace::from_config(&cfg);
        assert_eq!(w.windows[1].groups[1].head.title, "Three");
        assert_eq!(w.windows[0].groups[0].members.len(), 2);
    }

    #[test]
    fn from_config_keeps_the_configs_url_text_and_head_detached() {
        let mut cfg = two_windows();
        cfg[0].groups[0].url = "https://example.com".into();
        cfg[0].groups[0].detached = true;
        let w = Workspace::from_config(&cfg);
        let head = &w.windows[0].groups[0].head;
        assert_eq!(head.home_url, "https://example.com");
        assert!(head.detached);
    }

    #[test]
    fn rebase_falls_back_to_a_neighbour_when_the_active_tab_goes() {
        let mut w = Workspace::from_config(&two_windows());
        let minutes = w.windows[0].groups[0].members[1].id.clone();
        let one = w.windows[0].groups[0].head.id.clone();
        w.activate(&minutes);
        // A hand edit removes Minutes: its group's head takes over.
        let mut cfg = two_windows();
        cfg[0].groups[0].tabs.pop();
        w.rebase(Workspace::from_config(&cfg));
        assert_eq!(w.windows[0].active, Some(one));
        // A hand edit removes the whole group: the next group's head takes over.
        cfg[0]
            .groups
            .push(cgroup("Later", &folder(7), "default", &[]));
        w.rebase(Workspace::from_config(&cfg));
        cfg[0].groups.remove(0);
        w.rebase(Workspace::from_config(&cfg));
        assert_eq!(
            w.windows[0].active,
            Some(tab_id(&identity("default", &folder(7))))
        );
    }

    #[test]
    fn from_config_builds_windows_groups_and_titles() {
        let w = Workspace::from_config(&two_windows());
        assert_eq!(w.windows.len(), 2);
        assert_eq!(w.windows[0].title, "A");
        let g = &w.windows[0].groups[0];
        assert_eq!(g.head.title, "One");
        assert_eq!(g.head.home_url, folder(1).to_string());
        assert_eq!(g.store, "default");
        let titles: Vec<_> = g.members.iter().map(|m| m.title.as_str()).collect();
        assert_eq!(titles, ["Budget", "Minutes"]);
        assert_eq!(g.members[0].id, tab_id(&identity("default", &doc(1))));
        assert!(w.windows.iter().all(|w| w.active.is_none()));
    }

    #[test]
    fn ids_are_stable_across_reloads_and_reorders() {
        let first = Workspace::from_config(&two_windows());
        let mut reordered = two_windows();
        reordered.reverse();
        reordered[1].groups[0].tabs.reverse();
        // The Roster moves from window B to window A.
        let roster = reordered[0].groups[0].tabs.remove(0);
        reordered[1].groups[0].tabs.push(roster);
        let second = Workspace::from_config(&reordered);
        let ids = |w: &Workspace| {
            let mut v: Vec<TabId> = w.tabs().map(|t| t.id.clone()).collect();
            v.sort();
            v
        };
        assert_eq!(ids(&first), ids(&second));
        assert_eq!(ids(&first).len(), 5);
        assert_eq!(
            Workspace::from_config(&two_windows()),
            first,
            "a reload of the same config is the same workspace"
        );
    }

    #[test]
    fn opening_a_doc_open_in_another_window_raises_it_there() {
        let mut w = Workspace::from_config(&two_windows());
        let one = w.windows[0].groups[0].head.id.clone();
        let roster = w.windows[1].groups[0].members[0].id.clone();
        w.activate(&one);
        assert_eq!(
            w.open_from(&one, &doc(3)),
            Some(Opened::Raised(roster.clone()))
        );
        assert_eq!(w.windows[1].active, Some(roster));
        assert_eq!(w.windows[0].active, Some(one.clone()));
        assert_eq!(member_ids(&w, &one).len(), 2);
        // A new group on a document open in another window raises it there too.
        let budget = w.windows[0].groups[0].members[0].id.clone();
        assert_eq!(
            w.new_group("B", &doc(1)),
            Some(Opened::Raised(budget.clone()))
        );
        assert_eq!(w.windows[0].active, Some(budget));
        assert_eq!(w.windows[1].groups.len(), 1);
    }

    #[test]
    fn rebase_keeps_active_when_the_tab_survives() {
        let mut w = Workspace::from_config(&two_windows());
        let minutes = w.windows[0].groups[0].members[1].id.clone();
        let roster = w.windows[1].groups[0].members[0].id.clone();
        w.activate(&minutes);
        w.activate(&roster);
        w.close_group(&w.windows[1].groups[0].head.id.clone(), &Default::default());
        assert_eq!(w.recent.len(), 1);
        // The reload drops the Roster from B and renames Minutes.
        let mut cfg = two_windows();
        cfg[0].groups[0].tabs[1].title = "Minutes 2026".into();
        cfg[1].groups[0].tabs.clear();
        w.rebase(Workspace::from_config(&cfg));
        assert_eq!(w.windows[0].active, Some(minutes.clone()));
        assert_eq!(w.find(&minutes).unwrap().2.title, "Minutes 2026");
        assert_eq!(w.windows[1].active, None);
        assert_eq!(
            w.recent.len(),
            1,
            "Recent is the session's, not the config's"
        );
        // A tab that went away hands over to its group's head.
        let mut cfg = two_windows();
        cfg[0].groups[0].tabs.clear();
        w.rebase(Workspace::from_config(&cfg));
        assert_eq!(
            w.windows[0].active,
            Some(w.windows[0].groups[0].head.id.clone())
        );
    }

    #[test]
    fn restore_applies_active_by_window_title_and_rekeys_recent() {
        let mut w = Workspace::from_config(&two_windows());
        let budget = w.windows[0].groups[0].members[0].id.clone();
        let mut recent = Workspace::from_config(&[ConfigWindow {
            unsorted: vec![],
            store: DEFAULT_STORE.into(),
            title: "X".into(),
            groups: vec![cgroup("Old", &folder(9), "default", &[("D", &doc(9))])],
        }])
        .windows[0]
            .groups
            .clone();
        recent[0].head.key.id = "bogus".into();
        recent[0].head.id = "t-bogus".into();
        let active = BTreeMap::from([
            ("A".to_string(), budget.clone()),
            ("B".to_string(), budget.clone()), // not in B: ignored
            ("Gone".to_string(), budget.clone()),
        ]);
        w.restore(active, recent, BTreeMap::new());
        assert_eq!(w.windows[0].active, Some(budget));
        assert_eq!(w.windows[1].active, None);
        assert_eq!(w.recent[0].head.key, identity("default", &folder(9)));
        assert_eq!(w.recent[0].head.id, tab_id(&w.recent[0].head.key));
    }

    #[test]
    fn opening_a_doc_adds_it_under_the_group() {
        let mut w = ws();
        let h = head_of(&mut w, 1);
        let d = w.open_from(&h, &doc(1)).unwrap();
        assert!(matches!(d, Opened::Added(_)));
        assert_eq!(member_ids(&w, &h), vec![id(d.clone())]);
        assert_eq!(active(&w), Some(id(d)));
    }

    #[test]
    fn reopening_an_open_doc_raises_it_even_from_another_group() {
        let mut w = ws();
        let h1 = head_of(&mut w, 1);
        let h2 = head_of(&mut w, 2);
        let d = id(w.open_from(&h1, &doc(1)).unwrap());
        w.activate(&h2);
        assert_eq!(w.open_from(&h2, &doc(1)), Some(Opened::Raised(d.clone())));
        assert_eq!(active(&w), Some(d));
        assert!(member_ids(&w, &h2).is_empty());
    }

    #[test]
    fn a_detached_doc_still_counts_as_open() {
        let mut w = ws();
        let h = head_of(&mut w, 1);
        let d = id(w.open_from(&h, &doc(1)).unwrap());
        w.set_detached(&d, true);
        assert_eq!(w.open_from(&h, &doc(1)), Some(Opened::Raised(d)));
        assert_eq!(member_ids(&w, &h).len(), 1);
    }

    #[test]
    fn open_from_a_member_joins_the_same_group_flat() {
        let mut w = ws();
        let h = head_of(&mut w, 1);
        let a = id(w.open_from(&h, &doc(1)).unwrap());
        let b = id(w.open_from(&a, &doc(2)).unwrap());
        assert_eq!(member_ids(&w, &h), vec![a, b]);
        assert_eq!(groups(&w).len(), 1);
    }

    #[test]
    fn non_document_url_is_not_a_member() {
        let mut w = ws();
        let h = head_of(&mut w, 1);
        assert_eq!(w.open_from(&h, &folder(2)), None);
        assert!(member_ids(&w, &h).is_empty());
    }

    #[test]
    fn new_group_on_an_open_head_raises_it() {
        let mut w = ws();
        let h1 = head_of(&mut w, 1);
        let _h2 = head_of(&mut w, 2);
        assert_eq!(w.new_group(W, &folder(1)), Some(Opened::Raised(h1.clone())));
        assert_eq!(groups(&w).len(), 2);
        assert_eq!(active(&w), Some(h1.clone()));
        // an open member's doc raises the member
        let d = id(w.open_from(&h1, &doc(1)).unwrap());
        assert_eq!(w.new_group(W, &doc(1)), Some(Opened::Raised(d)));
        assert_eq!(groups(&w).len(), 2);
        // a window that does not exist takes nothing
        assert_eq!(w.new_group("nowhere", &folder(5)), None);
    }

    #[test]
    fn a_document_head_occupies_its_doc_key() {
        let mut w = ws();
        let h1 = id(w.new_group(W, &doc(1)).unwrap());
        let h2 = head_of(&mut w, 2);
        assert_eq!(w.open_from(&h2, &doc(1)), Some(Opened::Raised(h1)));
    }

    #[test]
    fn closing_the_head_closes_the_group_to_recent() {
        let mut w = ws();
        let h = head_of(&mut w, 1);
        let d = id(w.open_from(&h, &doc(1)).unwrap());
        w.close_tab(&h, &Default::default());
        assert!(groups(&w).is_empty());
        assert_eq!(w.recent.len(), 1);
        assert_eq!(w.recent[0].head.id, h);
        assert_eq!(w.recent[0].members[0].id, d);
        assert_eq!(active(&w), None);
    }

    #[test]
    fn recent_is_capped_at_20_newest_first() {
        let mut w = ws();
        let mut heads = vec![];
        for n in 0..25 {
            heads.push(head_of(&mut w, n));
        }
        for h in &heads {
            w.close_group(h, &Default::default());
        }
        assert_eq!(w.recent.len(), RECENT_CAP);
        assert_eq!(w.recent[0].head.id, heads[24]);
        assert_eq!(w.recent[19].head.id, heads[5]);
    }

    #[test]
    fn reopen_recent_skips_members_open_elsewhere() {
        let mut w = ws();
        let h1 = head_of(&mut w, 1);
        w.open_from(&h1, &doc(1)).unwrap();
        let keep = id(w.open_from(&h1, &doc(2)).unwrap());
        w.close_group(&h1, &Default::default());
        let h2 = head_of(&mut w, 2);
        let elsewhere = id(w.open_from(&h2, &doc(1)).unwrap());
        let back = w.reopen_recent(W, 0).unwrap();
        assert_eq!(back, h1);
        assert!(w.recent.is_empty());
        assert_eq!(member_ids(&w, &h1), vec![keep]);
        assert_eq!(member_ids(&w, &h2), vec![elsewhere]);
        assert_eq!(active(&w), Some(h1));
    }

    #[test]
    fn reopen_recent_of_a_head_open_elsewhere_raises_it() {
        let mut w = ws();
        let h1 = head_of(&mut w, 1);
        w.close_group(&h1, &Default::default());
        let h2 = head_of(&mut w, 1);
        assert_eq!(w.reopen_recent(W, 0), Some(h2.clone()));
        assert_eq!(groups(&w).len(), 1);
        assert_eq!(active(&w), Some(h2));
        assert!(w.recent.is_empty());
    }

    #[test]
    fn reopen_recent_into_another_window() {
        let mut w = Workspace::from_config(&[window("A"), window("B")]);
        let h = id(w.new_group("A", &folder(1)).unwrap());
        w.close_group(&h, &Default::default());
        assert_eq!(w.reopen_recent("nowhere", 0), None);
        assert_eq!(w.recent.len(), 1);
        assert_eq!(w.reopen_recent("B", 0), Some(h.clone()));
        assert_eq!(w.windows[1].groups[0].head.id, h);
        assert_eq!(w.windows[1].active, Some(h));
    }

    #[test]
    fn forget_recent_drops_the_entry() {
        let mut w = ws();
        let h = head_of(&mut w, 1);
        w.close_group(&h, &Default::default());
        w.forget_recent(0);
        w.forget_recent(9);
        assert!(w.recent.is_empty());
    }

    #[test]
    fn make_own_group_lifts_a_member_to_a_head() {
        let mut w = ws();
        let h = id(w.new_group_in(W, &folder(1), "work").unwrap());
        let d = id(w.open_from(&h, &doc(1)).unwrap());
        head_of(&mut w, 2);
        w.make_own_group(&d);
        assert_eq!(groups(&w).len(), 3);
        assert!(member_ids(&w, &h).is_empty());
        // At the end of the window, where the config appends it.
        assert_eq!(groups(&w)[2].head.id, d);
        assert_eq!(groups(&w)[2].store, "work");
        assert_eq!(w.open_from(&h, &doc(1)), Some(Opened::Raised(d)));
    }

    #[test]
    fn move_to_group_moves_a_member() {
        let mut w = ws();
        let h1 = head_of(&mut w, 1);
        let h2 = head_of(&mut w, 2);
        let d = id(w.open_from(&h1, &doc(1)).unwrap());
        w.move_tab(&d, Dest::Group(&h2), &Default::default());
        assert!(member_ids(&w, &h1).is_empty());
        assert_eq!(member_ids(&w, &h2), vec![d.clone()]);
        assert_eq!(w.open_from(&h1, &doc(1)), Some(Opened::Raised(d)));
    }

    #[test]
    fn moving_the_active_member_to_another_window_follows_it_there() {
        let mut w = Workspace::from_config(&two_windows());
        let budget = w.windows[0].groups[0].members[0].id.clone();
        let one = w.windows[0].groups[0].head.id.clone();
        let two = w.windows[1].groups[0].head.id.clone();
        w.activate(&budget);
        w.move_tab(&budget, Dest::Group(&two), &live(&[&one, &budget]));
        assert_eq!(member_ids(&w, &two).last(), Some(&budget));
        assert_eq!(w.windows[1].active, Some(budget));
        // The window it left shows the tab the member's close would have picked.
        assert_eq!(w.windows[0].active, Some(one));
    }

    fn live(ids: &[&TabId]) -> HashSet<TabId> {
        ids.iter().map(|id| (*id).clone()).collect()
    }

    /// Window `W` with a folder head and one document in Unsorted.
    fn with_unsorted() -> (Workspace, TabId, TabId) {
        let mut w = ws();
        let h = head_of(&mut w, 1);
        let Some(Handed::Unsorted(d)) = w.receive(W, None, doc(1).as_str()) else {
            panic!()
        };
        (w, h, d)
    }

    #[test]
    fn an_unsorted_document_moves_into_a_group_and_back() {
        let (mut w, h, d) = with_unsorted();
        w.move_tab(&d, Dest::Group(&h), &Default::default());
        assert!(w.windows[0].unsorted.is_empty());
        assert_eq!(member_ids(&w, &h), vec![d.clone()]);
        assert_eq!(
            active(&w),
            Some(d.clone()),
            "the active document stays active"
        );
        w.move_tab(&d, Dest::Unsorted(W), &Default::default());
        assert!(member_ids(&w, &h).is_empty());
        assert_eq!(w.windows[0].unsorted[0].id, d);
        assert_eq!(w.group_of(&d), None);
        // Onto where it already is: nothing.
        let before = w.clone();
        w.move_tab(&d, Dest::Unsorted(W), &Default::default());
        assert_eq!(w, before);
    }

    #[test]
    fn moving_into_unsorted_rekeys_to_the_default_store() {
        let mut w = ws();
        let work = id(w.new_group_in(W, &folder(2), "work").unwrap());
        let d = id(w.open_from(&work, &doc(1)).unwrap());
        w.move_tab(&d, Dest::Unsorted(W), &Default::default());
        let moved = &w.windows[0].unsorted[0];
        assert_eq!(moved.key, identity(DEFAULT_STORE, &doc(1)));
        assert_ne!(moved.id, d);
        // Refused while the document is open in the default store already.
        let e = id(w.open_from(&work, &doc(2)).unwrap());
        let Some(Handed::Unsorted(_)) = w.receive(W, None, doc(2).as_str()) else {
            panic!()
        };
        w.move_tab(&e, Dest::Unsorted(W), &Default::default());
        assert_eq!(member_ids(&w, &work), vec![e]);
    }

    #[test]
    fn an_unsorted_document_can_head_its_own_group() {
        let (mut w, _, d) = with_unsorted();
        w.make_own_group(&d);
        assert!(w.windows[0].unsorted.is_empty());
        let g = w.windows[0].groups.last().unwrap();
        assert_eq!((g.head.id.clone(), g.store.as_str()), (d, DEFAULT_STORE));
    }

    #[test]
    fn closing_an_unsorted_document_activates_its_neighbour() {
        let (mut w, h, d) = with_unsorted();
        w.close_tab(&d, &live(&[&h, &d]));
        assert!(w.windows[0].unsorted.is_empty());
        assert_eq!(active(&w), Some(h));
        assert!(
            w.recent.is_empty(),
            "a document is not a group: nothing for Recent"
        );
    }

    #[test]
    fn a_document_opened_from_unsorted_joins_unsorted() {
        let (mut w, _, d) = with_unsorted();
        let e = id(w.open_from(&d, &doc(2)).unwrap());
        assert_eq!(unsorted_ids(&w, W), vec![d, e]);
    }

    /// Window `W`: Unsorted holding doc 3 in the work store, and group "One" (folder 1) holding
    /// Budget (doc 1) in the default store and Draft (doc 2) in the work store. Answers the ids of
    /// One's head, Budget, Draft and the Unsorted doc 3.
    fn mixed_sessions() -> (Workspace, TabId, TabId, TabId, TabId) {
        let mut one = cgroup("One", &folder(1), DEFAULT_STORE, &[("Budget", &doc(1))]);
        one.tabs.push(ctab("Draft", &doc(2), Some("work")));
        let w = Workspace::from_config(&[ConfigWindow {
            unsorted: vec![ctab("Loose", &doc(3), Some("work"))],
            groups: vec![one],
            ..window(W)
        }]);
        let g = &w.windows[0].groups[0];
        let (h, budget, draft) = (
            g.head.id.clone(),
            g.members[0].id.clone(),
            g.members[1].id.clone(),
        );
        let loose = w.windows[0].unsorted[0].id.clone();
        (w, h, budget, draft, loose)
    }

    /// A document list holds a document once, whatever store each copy opens in: following a
    /// link to it from a tab in another store raises the copy already there.
    #[test]
    fn a_list_holds_a_document_once_whatever_its_store() {
        let (mut w, h, budget, draft, loose) = mixed_sessions();
        assert_eq!(
            w.open_from(&draft, &doc(1)),
            Some(Opened::Raised(budget.clone()))
        );
        assert_eq!(member_ids(&w, &h), vec![budget.clone(), draft.clone()]);
        // Handed to the window (default store), doc 3 raises the work copy in Unsorted.
        assert_eq!(
            w.receive(W, None, doc(3).as_str()),
            Some(Handed::Raised(loose.clone()))
        );
        assert_eq!(unsorted_ids(&w, W), vec![loose]);
        // Draft can't make Budget its home: One would list it twice.
        assert_eq!(
            w.set_home_blocked(&draft, Some(&doc(1))),
            Some(SetHomeBlock::OpenElsewhere)
        );
    }

    /// A move into a list that holds the document already, in another store, is refused.
    #[test]
    fn a_move_never_lists_a_document_twice() {
        // Unsorted holds doc 1 in the work store; One holds it in the default store.
        let mut w = Workspace::from_config(&[ConfigWindow {
            unsorted: vec![ctab("Loose", &doc(1), Some("work"))],
            groups: vec![cgroup(
                "One",
                &folder(1),
                DEFAULT_STORE,
                &[("Budget", &doc(1))],
            )],
            ..window(W)
        }]);
        let h = w.windows[0].groups[0].head.id.clone();
        let loose = w.windows[0].unsorted[0].id.clone();
        let before = w.clone();
        assert_eq!(w.sort_into(&loose, &h, &Default::default()), None);
        w.move_tab(&loose, Dest::Group(&h), &Default::default());
        assert_eq!(w, before);
    }

    /// Reopening a group into the open copy of its head leaves out a member that group already
    /// lists in another store.
    #[test]
    fn reopen_recent_never_lists_a_document_twice() {
        let mut w = ws();
        let h = head_of(&mut w, 1);
        w.open_from(&h, &doc(2)).unwrap();
        w.close_group(&h, &Default::default());
        let (fresh, h, budget, draft, _) = mixed_sessions();
        w.rebase(fresh);
        assert_eq!(w.reopen_recent(W, 0), Some(h.clone()));
        assert_eq!(member_ids(&w, &h), vec![budget, draft]);
    }

    #[test]
    fn from_config_reads_unsorted_and_never_drops_a_member_for_it() {
        let w = Workspace::from_config(&[ConfigWindow {
            title: W.into(),
            store: DEFAULT_STORE.into(),
            unsorted: vec![
                ConfigTab {
                    title: "Loose".into(),
                    url: doc(1).to_string(),
                    detached: false,
                    named: false,
                    session: None,
                },
                ConfigTab {
                    title: "Twice".into(),
                    url: doc(2).to_string(),
                    detached: false,
                    named: false,
                    session: None,
                },
            ],
            groups: vec![ConfigGroup {
                name: "G".into(),
                url: folder(1).to_string(),
                session: None,
                tabs: vec![ConfigTab {
                    title: "Member".into(),
                    url: doc(2).to_string(),
                    detached: false,
                    named: false,
                    session: None,
                }],
                ..Default::default()
            }],
        }]);
        let titles: Vec<&str> = w.windows[0].tabs().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, ["Loose", "G", "Member"]);
    }

    #[test]
    fn activating_a_member_of_a_collapsed_group_expands_it() {
        let mut w = ws();
        let h = head_of(&mut w, 1);
        let d = id(w.open_from(&h, &doc(1)).unwrap());
        w.set_collapsed(&h, true);
        w.activate(&d);
        assert!(!w.group_of(&h).unwrap().collapsed);
        w.set_collapsed(&h, true);
        w.open_from(&h, &doc(1));
        assert!(!w.group_of(&h).unwrap().collapsed);
    }

    #[test]
    fn closing_the_active_tab_activates_its_neighbour() {
        let mut w = ws();
        let h = head_of(&mut w, 1);
        let a = id(w.open_from(&h, &doc(1)).unwrap());
        let b = id(w.open_from(&h, &doc(2)).unwrap());
        let c = id(w.open_from(&h, &doc(3)).unwrap());
        let all = live(&[&h, &a, &b, &c]);
        w.activate(&b);
        w.close_tab(&b, &all);
        assert_eq!(active(&w), Some(a.clone())); // leans up
        w.activate(&c);
        w.close_tab(&c, &all);
        assert_eq!(active(&w), Some(a.clone()));
        w.close_tab(&a, &all);
        assert_eq!(active(&w), Some(h)); // the head is above the first member
    }

    #[test]
    fn closing_the_active_tab_never_wakes_a_cold_one() {
        let mut w = ws();
        let h1 = head_of(&mut w, 1);
        let a = id(w.open_from(&h1, &doc(1)).unwrap());
        let h2 = head_of(&mut w, 2);
        let b = id(w.open_from(&h2, &doc(2)).unwrap());
        // b active; a and h2 cold, h1 live: the nearest live tab above, past the cold ones.
        w.close_tab(&b, &live(&[&h1, &b]));
        assert_eq!(active(&w), Some(h1.clone()));
        // Closing the last live group: the cold one left is not loaded to fill the hole.
        w.close_group(&h1, &live(&[&h1, &a]));
        assert_eq!(active(&w), None);
    }

    #[test]
    fn closing_an_inactive_tab_keeps_the_active_one() {
        let mut w = ws();
        let h = head_of(&mut w, 1);
        let a = id(w.open_from(&h, &doc(1)).unwrap());
        w.activate(&h);
        w.close_tab(&a, &Default::default());
        assert_eq!(active(&w), Some(h));
    }

    #[test]
    fn closing_in_one_window_leaves_the_others_active() {
        let mut w = Workspace::from_config(&two_windows());
        let roster = w.windows[1].groups[0].members[0].id.clone();
        let one = w.windows[0].groups[0].head.id.clone();
        w.activate(&roster);
        w.activate(&one);
        w.close_group(&one, &Default::default());
        assert_eq!(w.windows[0].active, None);
        assert_eq!(w.windows[1].active, Some(roster));
    }

    #[test]
    fn titles_and_serialization_round_trip() {
        let mut w = ws();
        let h = head_of(&mut w, 1);
        w.set_title(&h, "Projects");
        let g = w.group_of(&h).unwrap().clone();
        let s = serde_json::to_string(&g).unwrap();
        let back: Group = serde_json::from_str(&s).unwrap();
        assert_eq!(back.head.title, "Projects");
        assert_eq!(back.store, "default");
        let n = head_of(&mut w, 2);
        assert_ne!(n, h);
    }

    #[test]
    fn identity_is_scoped_by_store_not_by_role() {
        let mut w = ws();
        let h1 = id(w.new_group(W, &doc(1)).unwrap());
        let work = id(w.new_group_in(W, &folder(2), "work").unwrap());
        // same doc, other store: a second tab is allowed
        let m = id(w.open_from(&work, &doc(1)).unwrap());
        assert_ne!(m, h1);
        w.make_own_group(&m);
        assert_eq!(groups(&w).len(), 3);
        // same doc, same store: raised, whether the tab is a head or a member
        assert_eq!(w.new_group_in(W, &doc(1), "work"), Some(Opened::Raised(m)));
        assert_eq!(w.new_group(W, &doc(1)), Some(Opened::Raised(h1.clone())));
        assert_eq!(
            w.new_group_in(W, &folder(2), "work"),
            Some(Opened::Raised(work))
        );
        // the same folder in another store is its own head
        assert!(matches!(w.new_group(W, &folder(2)), Some(Opened::Added(_))));
    }

    #[test]
    fn reopen_recent_with_head_open_elsewhere_merges_members_into_it() {
        let mut w = ws();
        let h1 = head_of(&mut w, 1);
        w.open_from(&h1, &doc(1)).unwrap();
        w.open_from(&h1, &doc(2)).unwrap();
        w.close_group(&h1, &Default::default());
        let h2 = head_of(&mut w, 1);
        let shared = id(w.open_from(&h2, &doc(1)).unwrap());
        assert_eq!(w.reopen_recent(W, 0), Some(h2.clone()));
        assert!(w.recent.is_empty());
        let members = member_ids(&w, &h2);
        assert_eq!(members.len(), 2);
        assert_eq!(members[0], shared);
        assert_eq!(active(&w), Some(h2));
    }

    #[test]
    fn reopen_recent_with_head_open_as_a_member_leaves_the_entry() {
        let mut w = ws();
        let h1 = id(w.new_group(W, &doc(5)).unwrap());
        let kept = id(w.open_from(&h1, &doc(1)).unwrap());
        w.close_group(&h1, &Default::default());
        let h2 = head_of(&mut w, 2);
        let m = id(w.open_from(&h2, &doc(5)).unwrap());
        assert_eq!(w.reopen_recent(W, 0), Some(m.clone()));
        assert_eq!(w.recent.len(), 1);
        assert_eq!(w.recent[0].members[0].id, kept);
        assert_eq!(groups(&w).len(), 1);
        assert_eq!(active(&w), Some(m));
    }

    #[test]
    fn closing_the_active_member_of_a_collapsed_group_lands_on_a_visible_tab() {
        let mut w = ws();
        let h = head_of(&mut w, 1);
        let a = id(w.open_from(&h, &doc(1)).unwrap());
        let b = id(w.open_from(&h, &doc(2)).unwrap());
        w.set_collapsed(&h, true);
        w.close_tab(&b, &live(&[&h, &a, &b]));
        assert_eq!(active(&w), Some(h.clone()));
        assert!(w.group_of(&h).unwrap().collapsed);
    }

    #[test]
    fn moving_the_active_member_into_a_collapsed_group_expands_it() {
        let mut w = ws();
        let h1 = head_of(&mut w, 1);
        let h2 = head_of(&mut w, 2);
        let d = id(w.open_from(&h1, &doc(1)).unwrap());
        w.set_collapsed(&h2, true);
        w.move_tab(&d, Dest::Group(&h2), &Default::default());
        assert_eq!(active(&w), Some(d));
        assert!(!w.group_of(&h2).unwrap().collapsed);
    }

    #[test]
    fn moving_onto_its_own_group_is_a_no_op() {
        let mut w = ws();
        let h = head_of(&mut w, 1);
        let a = id(w.open_from(&h, &doc(1)).unwrap());
        let b = id(w.open_from(&h, &doc(2)).unwrap());
        w.move_tab(&a, Dest::Group(&h), &Default::default());
        w.move_tab(&a, Dest::Group(&b), &Default::default());
        assert_eq!(member_ids(&w, &h), vec![a, b]);
    }

    #[test]
    fn make_own_group_of_a_head_is_a_no_op() {
        let mut w = ws();
        let h = head_of(&mut w, 1);
        w.open_from(&h, &doc(1)).unwrap();
        let before = w.clone();
        w.make_own_group(&h);
        assert_eq!(w, before);
    }

    #[test]
    fn moving_across_stores_rekeys_or_refuses_on_collision() {
        let mut w = ws();
        let h1 = head_of(&mut w, 1);
        let work = id(w.new_group_in(W, &folder(2), "work").unwrap());
        let d = id(w.open_from(&h1, &doc(1)).unwrap());
        w.move_tab(&d, Dest::Group(&work), &Default::default());
        // Re-keyed into the work store, the tab's id is that key's.
        let moved = tab_id(&identity("work", &doc(1)));
        assert_eq!(w.find(&moved).unwrap().2.key.store, "work");
        assert_eq!(member_ids(&w, &work), vec![moved.clone()]);
        assert_eq!(active(&w), Some(moved.clone()));
        // doc 2 is open in both stores: moving the default copy into work collides
        let e = id(w.open_from(&h1, &doc(2)).unwrap());
        let e2 = id(w.open_from(&work, &doc(2)).unwrap());
        w.move_tab(&e, Dest::Group(&work), &Default::default());
        assert_eq!(member_ids(&w, &h1), vec![e]);
        assert_eq!(member_ids(&w, &work), vec![moved, e2]);
    }

    #[test]
    fn closing_the_active_group_activates_the_neighbouring_head() {
        let mut w = ws();
        let h1 = head_of(&mut w, 1);
        let h2 = head_of(&mut w, 2);
        let h3 = head_of(&mut w, 3);
        let all = live(&[&h1, &h2, &h3]);
        w.activate(&h2);
        w.close_group(&h2, &all);
        assert_eq!(active(&w), Some(h1.clone())); // leans up
        w.close_group(&h1, &all);
        assert_eq!(active(&w), Some(h3)); // nothing above: the nearest below
    }

    #[test]
    fn the_same_document_gets_the_same_id() {
        let mut w = ws();
        let a = head_of(&mut w, 1);
        w.close_group(&a, &Default::default());
        w.forget_recent(0);
        let b = head_of(&mut w, 2);
        // Closed and opened again, in the same or another workspace: the same id.
        assert_eq!(head_of(&mut w, 1), a);
        assert_eq!(head_of(&mut ws(), 1), a);
        assert_ne!(a, b);
    }

    #[test]
    fn restore_rederives_recent_keys_and_ids_and_drops_bad_members() {
        let mut w = ws();
        let h1 = head_of(&mut w, 1);
        w.open_from(&h1, &doc(1)).unwrap();
        w.open_from(&h1, &doc(2)).unwrap();
        w.close_group(&h1, &Default::default());
        let mut recent = w.recent.clone();
        recent[0].head.key.id = "bogus".into();
        recent[0].members[1].home_url = "not a url".into();
        // a member repeating the first one
        let dup = recent[0].members[0].clone();
        recent[0].members.push(dup);
        let mut fresh = ws();
        fresh.restore(BTreeMap::new(), recent, BTreeMap::new());
        let g = &fresh.recent[0];
        assert_eq!(g.head.key, identity("default", &folder(1)));
        assert_eq!(g.head.id, h1);
        assert_eq!(g.members.len(), 1);
    }

    #[test]
    fn restore_drops_a_recent_group_whose_head_url_no_longer_parses() {
        let mut w = ws();
        let h1 = head_of(&mut w, 1);
        let h2 = head_of(&mut w, 2);
        w.close_group(&h1, &Default::default());
        w.close_group(&h2, &Default::default());
        let mut recent = w.recent.clone();
        recent[0].head.home_url = "also not".into();
        let kept = recent[1].head.id.clone();
        let mut fresh = ws();
        fresh.restore(BTreeMap::new(), recent, BTreeMap::new());
        assert_eq!(fresh.recent.len(), 1);
        assert_eq!(fresh.recent[0].head.id, kept);
    }

    // `active` is never a detached tab.

    /// Group 1: head h1, members a, b. Group 2: head h2. `active` is b.
    fn two_groups() -> (Workspace, TabId, TabId, TabId, TabId) {
        let mut w = ws();
        let h1 = head_of(&mut w, 1);
        let a = id(w.open_from(&h1, &doc(1)).unwrap());
        let b = id(w.open_from(&h1, &doc(2)).unwrap());
        let h2 = head_of(&mut w, 2);
        w.activate(&b);
        (w, h1, a, b, h2)
    }

    #[test]
    fn activating_a_detached_tab_keeps_active_and_asks_for_its_window() {
        let (mut w, h1, a, b, _) = two_groups();
        w.set_detached(&a, true);
        w.set_collapsed(&h1, true);
        w.activate(&a);
        assert_eq!(active(&w), Some(b));
        // Nor does it expand the group the docked tab would have been shown in.
        assert!(groups(&w)[0].collapsed);
        assert_eq!(w.take_raise(), Some(a));
        assert_eq!(w.take_raise(), None);
    }

    #[test]
    fn raising_a_detached_doc_asks_for_its_window() {
        let (mut w, h1, a, b, _) = two_groups();
        w.set_detached(&a, true);
        assert_eq!(w.open_from(&h1, &doc(1)), Some(Opened::Raised(a.clone())));
        assert_eq!(active(&w), Some(b));
        assert_eq!(w.take_raise(), Some(a));
    }

    #[test]
    fn detaching_the_active_tab_clears_active() {
        let (mut w, _, _, b, _) = two_groups();
        w.set_detached(&b, true);
        assert_eq!(active(&w), None);
    }

    #[test]
    fn making_a_detached_member_its_own_group_keeps_active() {
        let (mut w, _, a, b, _) = two_groups();
        w.set_detached(&a, true);
        w.make_own_group(&a);
        assert_eq!(groups(&w)[2].head.id, a);
        assert_eq!(active(&w), Some(b));
        assert_eq!(w.take_raise(), Some(a));
    }

    #[test]
    fn moving_a_detached_member_keeps_active() {
        let (mut w, _, a, b, h2) = two_groups();
        w.set_detached(&a, true);
        w.move_tab(&a, Dest::Group(&h2), &Default::default());
        assert_eq!(member_ids(&w, &h2), vec![a]);
        assert_eq!(active(&w), Some(b));
        assert_eq!(w.take_raise(), None);
    }

    #[test]
    fn closing_a_tab_skips_a_detached_neighbour() {
        let (mut w, h1, a, b, h2) = two_groups();
        let all = live(&[&h1, &a, &b, &h2]);
        w.set_detached(&a, true);
        w.close_tab(&b, &all);
        assert_eq!(active(&w), Some(h1.clone()));
        // Every live neighbour detached: nothing is active.
        let (mut w, h1, a, b, _) = two_groups();
        w.set_detached(&h1, true);
        w.set_detached(&a, true);
        w.close_tab(&b, &live(&[&h1, &a, &b]));
        assert_eq!(active(&w), None);
    }

    #[test]
    fn closing_a_group_skips_a_group_whose_head_is_detached() {
        let (mut w, h1, a, b, h2) = two_groups();
        let h3 = head_of(&mut w, 3);
        w.activate(&b);
        w.set_detached(&h2, true);
        w.close_group(&h1, &live(&[&h1, &a, &b, &h2, &h3]));
        assert_eq!(active(&w), Some(h3.clone()));
        // Only detached heads remain: nothing is active.
        w.set_detached(&h3, true);
        assert_eq!(active(&w), None);
        let (mut w, h1, a, b, h2) = two_groups();
        w.set_detached(&h2, true);
        w.close_group(&h1, &live(&[&h1, &a, &b, &h2]));
        assert_eq!(active(&w), None);
    }

    #[test]
    fn loading_clears_an_active_detached_tab() {
        let (mut w, _, _, b, _) = two_groups();
        w.tab_mut(&b).unwrap().detached = true;
        let mut fresh = w.clone();
        fresh.windows[0].active = None;
        fresh.restore(
            BTreeMap::from([(W.to_string(), b)]),
            vec![],
            BTreeMap::new(),
        );
        assert_eq!(fresh.windows[0].active, None);
    }

    #[test]
    fn deactivate_clears_only_its_own_window() {
        let mut w = Workspace::from_config(&two_windows());
        let one = w.windows[0].groups[0].head.id.clone();
        let two = w.windows[1].groups[0].head.id.clone();
        w.activate(&one);
        w.activate(&two);
        assert!(w.is_active(&one) && w.is_active(&two));
        w.deactivate(&one);
        assert_eq!(w.windows[0].active, None);
        assert_eq!(w.windows[1].active, Some(two));
    }

    #[test]
    fn set_home_keeps_the_title_and_named() {
        let mut w = ws();
        let h = head_of(&mut w, 1);
        w.rename(&h, "Newsletters");
        let new = w.set_home(&h, &folder(8)).unwrap();
        let t = w.find(&new).unwrap().2;
        assert_eq!((t.title.as_str(), t.named), ("Newsletters", true));
    }

    #[test]
    fn set_home_counts_a_page_google_decorated_as_home() {
        let w = Workspace::from_config(&two_windows());
        let budget = w.windows[0].groups[0].members[0].id.clone();
        let loaded = Url::parse(&format!("{}?tab=t.0#heading=h.x", doc(1))).unwrap();
        assert_eq!(
            w.set_home_blocked(&budget, Some(&loaded)),
            Some(SetHomeBlock::AtHome)
        );
    }

    #[test]
    fn set_home_rekeys_the_tab_in_place() {
        let mut w = Workspace::from_config(&two_windows());
        let one = w.windows[0].groups[0].head.id.clone();
        let budget = w.windows[0].groups[0].members[0].id.clone();
        w.activate(&one);
        let sub = folder(8);
        // A head: re-keyed where it is, still active, its members kept.
        let new = w.set_home(&one, &sub).unwrap();
        assert_eq!(new, tab_id(&identity("default", &sub)));
        let g = &w.windows[0].groups[0];
        assert_eq!(
            (g.head.id.clone(), g.head.home_url.clone()),
            (new.clone(), sub.to_string())
        );
        assert_eq!(g.head.title, "One", "the name is left alone");
        assert_eq!(g.members.len(), 2);
        assert_eq!(w.windows[0].active, Some(new));
        // A detached member stays detached, in its place.
        w.set_detached(&budget, true);
        let d9 = doc(9);
        let moved = w.set_home(&budget, &d9).unwrap();
        let m = &w.windows[0].groups[0].members[0];
        assert_eq!((m.id.clone(), m.detached), (moved, true));
        assert!(w.find(&budget).is_none());
    }

    #[test]
    fn set_home_blocks_at_home_off_the_web_and_on_a_doc_open_elsewhere() {
        let mut w = Workspace::from_config(&two_windows());
        let budget = w.windows[0].groups[0].members[0].id.clone();
        let at = |s: &str| Url::parse(s).unwrap();
        assert_eq!(
            w.set_home_blocked(&budget, None),
            Some(SetHomeBlock::AtHome)
        );
        assert_eq!(
            w.set_home_blocked(&budget, Some(&doc(1))),
            Some(SetHomeBlock::AtHome)
        );
        assert_eq!(
            w.set_home_blocked(&budget, Some(&at("about:blank"))),
            Some(SetHomeBlock::NotWeb)
        );
        // Doc 3 is the Roster, open in window B.
        assert_eq!(
            w.set_home_blocked(&budget, Some(&doc(3))),
            Some(SetHomeBlock::OpenElsewhere)
        );
        assert_eq!(
            w.set_home(&budget, &doc(3)),
            Err(SetHomeBlock::OpenElsewhere)
        );
        assert_eq!(w.set_home_blocked(&budget, Some(&doc(7))), None);
        // The same document at another address is still this tab: allowed.
        let view = Url::parse(&doc(1).as_str().replace("/edit", "/view")).unwrap();
        assert_eq!(w.set_home_blocked(&budget, Some(&view)), None);
    }

    // Incoming: links handed to a window.

    /// Windows `W` and `V`; `W` has a folder head h1 titled "Fleet".
    fn fleet() -> (Workspace, TabId) {
        let mut w = Workspace::from_config(&[window(W), window("V")]);
        let h1 = head_of(&mut w, 1);
        w.set_title(&h1, "Fleet");
        (w, h1)
    }

    fn queue<'a>(w: &'a Workspace, title: &str) -> Vec<&'a str> {
        let wi = w.window_index(title).unwrap();
        w.windows[wi]
            .incoming
            .iter()
            .map(|i| i.link.as_str())
            .collect()
    }

    fn queued(h: Option<Handed>) -> String {
        match h {
            Some(Handed::Queued(id)) => id,
            other => panic!("not queued: {other:?}"),
        }
    }

    fn unsorted_ids(w: &Workspace, title: &str) -> Vec<TabId> {
        let wi = w.window_index(title).unwrap();
        w.windows[wi]
            .unsorted
            .iter()
            .map(|t| t.id.clone())
            .collect()
    }

    #[test]
    fn receive_opens_a_document_under_unsorted() {
        let (mut w, h1) = fleet();
        let Some(Handed::Unsorted(d)) = w.receive(W, None, doc(1).as_str()) else {
            panic!()
        };
        assert_eq!(unsorted_ids(&w, W), vec![d.clone()]);
        assert_eq!(active(&w), Some(d.clone()));
        assert_eq!(w.store_of(&d), Some(DEFAULT_STORE));
        assert!(member_ids(&w, &h1).is_empty());
        assert!(queue(&w, W).is_empty());
        // Handed again, it is raised where it is.
        let again = format!("{}?usp=x", doc(1));
        assert_eq!(w.receive("V", None, &again), Some(Handed::Raised(d)));
        assert!(unsorted_ids(&w, "V").is_empty());
        assert_eq!(w.receive("nowhere", None, doc(2).as_str()), None);
    }

    fn homes(w: &Workspace, head: &TabId) -> Vec<String> {
        w.group_of(head)
            .unwrap()
            .members
            .iter()
            .map(|t| t.home_url.clone())
            .collect()
    }

    #[test]
    fn sort_into_moves_an_unsorted_document() {
        let (mut w, h1) = fleet();
        let Some(Handed::Unsorted(d)) = w.receive(W, None, doc(1).as_str()) else {
            panic!()
        };
        assert_eq!(w.sort_into(&d, &h1, &HashSet::new()), Some(d.clone()));
        assert_eq!(homes(&w, &h1), [doc(1).to_string()]);
        assert!(unsorted_ids(&w, W).is_empty());
    }

    /// Into a group of another store, in another window: the id it has there.
    #[test]
    fn sort_into_another_store_answers_the_new_id() {
        let (mut w, _) = fleet();
        let h = id(w.new_group_in("V", &folder(2), "work").unwrap());
        let Some(Handed::Unsorted(d)) = w.receive(W, None, doc(1).as_str()) else {
            panic!()
        };
        let moved = w.sort_into(&d, &h, &HashSet::new()).unwrap();
        assert_ne!(moved, d);
        assert_eq!(member_ids(&w, &h), [moved]);
        assert!(unsorted_ids(&w, W).is_empty());
    }

    #[test]
    fn sort_into_leaves_a_dragged_document() {
        let (mut w, h1) = fleet();
        let h2 = head_of(&mut w, 2);
        let Some(Handed::Unsorted(d)) = w.receive(W, None, doc(1).as_str()) else {
            panic!()
        };
        w.move_tab(&d, Dest::Group(&h2), &HashSet::new());
        let before = homes(&w, &h2);
        assert_eq!(before.len(), 1);
        assert_eq!(w.sort_into(&d, &h1, &HashSet::new()), None);
        assert_eq!(homes(&w, &h2), before);
        assert!(homes(&w, &h1).is_empty());
    }

    #[test]
    fn sort_into_onto_a_member_does_nothing() {
        let (mut w, h1) = fleet();
        let m = id(w.open_from(&h1, &doc(2)).unwrap());
        let Some(Handed::Unsorted(d)) = w.receive(W, None, doc(1).as_str()) else {
            panic!()
        };
        assert_eq!(w.sort_into(&d, &m, &HashSet::new()), None);
        assert_eq!(unsorted_ids(&w, W), vec![d]);
        assert_eq!(homes(&w, &h1), [doc(2).to_string()]);
    }

    #[test]
    fn sort_into_with_a_closed_head_does_nothing() {
        let (mut w, h1) = fleet();
        let Some(Handed::Unsorted(d)) = w.receive(W, None, doc(1).as_str()) else {
            panic!()
        };
        w.close_group(&h1, &HashSet::new());
        assert_eq!(w.sort_into(&d, &h1, &HashSet::new()), None);
        assert_eq!(unsorted_ids(&w, W), vec![d]);
    }

    #[test]
    fn queue_holds_each_document_once() {
        let (mut w, _) = fleet();
        let a = queued(w.queue(W, doc(1).as_str(), None));
        assert!(a.starts_with("in-") && a.len() == 19, "{a}");
        let b = queued(w.queue(W, doc(2).as_str(), None));
        assert_ne!(a, b);
        let again = format!("{}?usp=x", doc(1));
        assert_eq!(
            w.queue(W, &again, None),
            Some(Handed::AlreadyQueued(a.clone()))
        );
        // In another window: still the same document.
        assert_eq!(w.queue("V", &again, None), Some(Handed::AlreadyQueued(a)));
        assert_eq!(queue(&w, W), [doc(1).as_str(), doc(2).as_str()]);
        assert!(queue(&w, "V").is_empty());
    }

    /// A share link and the document it names are one item, as they are one tab: opening the
    /// document clears the share link's row.
    #[test]
    fn receive_clears_a_share_link_waiting_for_its_document() {
        let mut w = Workspace::from_config(&[]);
        let share = "https://drive.google.com/open?id=1AbCdEfGhIjKlMnOpQrSt01";
        queued(w.receive(W, None, share));
        w.rebase(Workspace::from_config(&[window(W), window("V")]));
        assert_eq!(queue(&w, W), [share]);
        let Some(Handed::Unsorted(_)) = w.receive("V", None, doc(1).as_str()) else {
            panic!()
        };
        assert!(queue(&w, W).is_empty());
    }

    /// A link that waited while no window was open leaves the queue once it opens as a group.
    #[test]
    fn receive_dismisses_a_queued_link_it_opens_as_a_group() {
        let mut w = Workspace::from_config(&[]);
        queued(w.receive(W, None, "https://example.com/a"));
        w.rebase(Workspace::from_config(&[window(W)]));
        assert_eq!(queue(&w, W), ["https://example.com/a"]);
        let Some(Handed::Grouped(_)) = w.receive(W, None, "https://example.com/a/") else {
            panic!()
        };
        assert!(queue(&w, W).is_empty());
    }

    /// Aimed at a group on another store, a document already open there is raised, not joined.
    #[test]
    fn receive_into_a_group_holding_it_in_its_store_raises_it() {
        let (mut w, _) = fleet();
        let work = id(w.new_group_in(W, &folder(2), "work").unwrap());
        w.set_title(&work, "Work");
        let m = id(w.open_from(&work, &doc(1)).unwrap());
        assert_eq!(
            w.receive(W, Some("Work"), doc(1).as_str()),
            Some(Handed::Raised(m))
        );
    }

    #[test]
    fn receive_opens_a_folder_as_a_group_in_that_window() {
        let (mut w, _) = fleet();
        let Some(Handed::Grouped(g)) = w.receive("V", None, folder(2).as_str()) else {
            panic!()
        };
        assert_eq!(w.windows[1].groups[0].head.id, g);
        assert_eq!(w.windows[1].active, Some(g));
        assert!(queue(&w, "V").is_empty());
    }

    /// Two links to two tabs of one spreadsheet: one open document, taken to the second's tab,
    /// by whichever way the link arrives.
    #[test]
    fn a_link_to_another_place_in_an_open_document_takes_its_tab_there() {
        let sheet = |gid: u32| {
            Url::parse(&format!(
                "https://docs.google.com/spreadsheets/d/1AbCdEfGhIjKlMnOpQrStUv/edit#gid={gid}"
            ))
            .unwrap()
        };
        let (mut w, h) = fleet();
        let m = id(w.open_from(&h, &sheet(23)).unwrap());
        assert_eq!(w.take_visit(), None, "a new tab opens at its link");
        let want = Some((m.clone(), sheet(77)));
        assert_eq!(
            w.receive("V", None, sheet(77).as_str()),
            Some(Handed::Raised(m.clone()))
        );
        assert_eq!(w.take_visit(), want);
        assert_eq!(w.take_visit(), None);
        assert_eq!(w.open_from(&h, &sheet(77)), Some(Opened::Raised(m.clone())));
        assert_eq!(w.take_visit(), want);
        assert_eq!(w.new_group(W, &sheet(77)), Some(Opened::Raised(m.clone())));
        assert_eq!(w.take_visit(), want);
        // A link to the document as a whole leaves the tab where the user has it.
        let mut whole = sheet(0);
        whole.set_fragment(None);
        assert_eq!(w.open_from(&h, &whole), Some(Opened::Raised(m)));
        assert_eq!(w.take_visit(), None);
    }

    #[test]
    fn receive_raises_a_document_open_in_another_window() {
        let (mut w, h1) = fleet();
        queued(w.queue(W, doc(1).as_str(), None));
        let m = id(w.open_from(&h1, &doc(1)).unwrap());
        w.activate(&h1);
        assert_eq!(
            w.receive("V", None, doc(1).as_str()),
            Some(Handed::Raised(m.clone()))
        );
        assert_eq!(active(&w), Some(m));
        assert!(queue(&w, "V").is_empty());
        assert!(queue(&w, W).is_empty(), "its row went with the raise");
        // An open folder is raised too.
        assert_eq!(
            w.receive("V", None, folder(1).as_str()),
            Some(Handed::Raised(h1))
        );
        assert!(w.windows[1].groups.is_empty());
    }

    #[test]
    fn receive_into_a_named_group_joins_it() {
        let (mut w, h1) = fleet();
        queued(w.queue("V", doc(1).as_str(), None));
        let again = format!("{}?usp=x", doc(1));
        let Some(Handed::Joined(m)) = w.receive(W, Some("Fleet"), &again) else {
            panic!()
        };
        assert_eq!(member_ids(&w, &h1), vec![m.clone()]);
        assert_eq!(active(&w), Some(m));
        assert!(queue(&w, W).is_empty());
        assert!(queue(&w, "V").is_empty(), "its row went with the join");
    }

    #[test]
    fn receive_matches_a_group_name_trimmed_on_both_sides() {
        let (mut w, h1) = fleet();
        w.set_title(&h1, " Fleet ");
        let Some(Handed::Joined(m)) = w.receive(W, Some("Fleet "), doc(1).as_str()) else {
            panic!()
        };
        assert_eq!(member_ids(&w, &h1), vec![m]);
    }

    #[test]
    fn receive_ignores_a_blank_link() {
        let (mut w, _) = fleet();
        assert_eq!(w.receive(W, None, ""), None);
        assert_eq!(w.receive(W, Some("Fleet"), "  \n"), None);
        assert!(queue(&w, W).is_empty());
    }

    #[test]
    fn receive_into_a_missing_group_opens_under_unsorted() {
        let (mut w, h1) = fleet();
        let Some(Handed::Unsorted(a)) = w.receive(W, Some("Gone"), doc(1).as_str()) else {
            panic!()
        };
        // A group of that name in another window is not this window's.
        let Some(Handed::Unsorted(b)) = w.receive("V", Some("Fleet"), doc(2).as_str()) else {
            panic!()
        };
        assert!(member_ids(&w, &h1).is_empty());
        assert_eq!(unsorted_ids(&w, W), vec![a]);
        assert_eq!(unsorted_ids(&w, "V"), vec![b]);
    }

    #[test]
    fn receive_queues_a_rejected_link_with_its_reason() {
        let (mut w, _) = fleet();
        let id = queued(w.receive(W, None, "mailto:x"));
        let item = &w.windows[0].incoming[0];
        assert_eq!(item.id, id);
        assert_eq!(item.link, "mailto:x");
        assert_eq!(item.problem.as_deref(), Some("Not a web link: mailto:x"));
        assert_eq!(
            w.receive("V", None, " mailto:x "),
            Some(Handed::AlreadyQueued(id))
        );
    }

    #[test]
    fn reject_queues_a_link_with_the_reason_given() {
        let (mut w, _) = fleet();
        let link = "flotilla://open?window=W";
        let id = queued(w.reject(W, link, format!("No link in {link}")));
        let item = &w.windows[0].incoming[0];
        assert_eq!((item.id.as_str(), item.link.as_str()), (id.as_str(), link));
        assert_eq!(
            item.problem.as_deref(),
            Some("No link in flotilla://open?window=W")
        );
        assert_eq!(
            w.reject("V", link, "again".into()),
            Some(Handed::AlreadyQueued(id))
        );
        assert_eq!(w.reject("nowhere", link, "x".into()), None);
        assert_eq!(w.reject(W, " ", "x".into()), None);
    }

    #[test]
    fn add_incoming_joins_the_group_and_clears_the_row() {
        let (mut w, h1) = fleet();
        let a = queued(w.queue(W, doc(1).as_str(), None));
        let b = queued(w.queue(W, doc(2).as_str(), None));
        let Some(Opened::Added(m)) = w.add_incoming(&a, &h1) else {
            panic!()
        };
        assert_eq!(member_ids(&w, &h1), vec![m.clone()]);
        assert_eq!(active(&w), Some(m));
        assert_eq!(queue(&w, W), [doc(2).as_str()]);
        assert_eq!(w.windows[0].incoming[0].id, b);
        assert_eq!(w.add_incoming(&a, &h1), None);
    }

    #[test]
    fn add_incoming_to_a_closed_group_keeps_it() {
        let (mut w, h1) = fleet();
        let a = queued(w.queue(W, doc(1).as_str(), None));
        w.close_group(&h1, &Default::default());
        assert_eq!(w.add_incoming(&a, &h1), None);
        assert_eq!(queue(&w, W), [doc(1).as_str()]);
        // A rejected link joins nothing either.
        let (mut w, h1) = fleet();
        let r = queued(w.receive(W, None, "mailto:x"));
        assert_eq!(w.add_incoming(&r, &h1), None);
        assert_eq!(queue(&w, W), ["mailto:x"]);
    }

    #[test]
    fn incoming_as_group_heads_a_group_in_its_window() {
        let (mut w, _) = fleet();
        // It opens in its window's store, and the group sets none of its own.
        w.windows[1].store = "work".into();
        let a = queued(w.queue("V", doc(1).as_str(), None));
        let Some(Opened::Added(h)) = w.incoming_as_group(&a) else {
            panic!()
        };
        let g = &w.windows[1].groups[0];
        assert_eq!((g.head.id.clone(), g.store.as_str()), (h.clone(), "work"));
        assert_eq!(g.session, None);
        assert_eq!(w.windows[1].active, Some(h));
        assert!(queue(&w, "V").is_empty());
        // A rejected item heads nothing and stays.
        let r = queued(w.receive("V", None, "mailto:x"));
        assert_eq!(w.incoming_as_group(&r), None);
        assert_eq!(queue(&w, "V"), ["mailto:x"]);
    }

    #[test]
    fn dismiss_removes_only_that_item() {
        let (mut w, _) = fleet();
        let a = queued(w.queue(W, doc(1).as_str(), None));
        queued(w.queue(W, doc(2).as_str(), None));
        queued(w.queue("V", doc(3).as_str(), None));
        w.dismiss_incoming(&a);
        w.dismiss_incoming("in-nothing");
        assert_eq!(queue(&w, W), [doc(2).as_str()]);
        assert_eq!(queue(&w, "V"), [doc(3).as_str()]);
        // Dismissed, it can be queued again.
        queued(w.queue(W, doc(1).as_str(), None));
    }

    #[test]
    fn active_group_is_the_group_of_the_windows_active_tab() {
        let (mut w, h1) = fleet();
        assert_eq!(w.active_group("V"), None);
        let m = id(w.open_from(&h1, &doc(1)).unwrap());
        w.activate(&m);
        assert_eq!(w.active_group(W).map(|g| g.head.id.clone()), Some(h1));
        assert_eq!(w.active_group("nowhere"), None);
    }

    #[test]
    fn rebase_keeps_the_queue() {
        let mut w = Workspace::from_config(&two_windows());
        queued(w.queue("A", doc(7).as_str(), None));
        queued(w.queue("B", doc(8).as_str(), None));
        let mut cfg = two_windows();
        cfg.reverse();
        w.rebase(Workspace::from_config(&cfg));
        assert_eq!(queue(&w, "A"), [doc(7).as_str()]);
        assert_eq!(queue(&w, "B"), [doc(8).as_str()]);
    }

    #[test]
    fn a_link_handed_with_no_window_waits_for_the_first() {
        let mut w = Workspace::from_config(&[]);
        let a = queued(w.queue("anything", doc(1).as_str(), None));
        queued(w.receive("", None, folder(2).as_str()));
        let r = queued(w.reject("", "flotilla://open", "No link in flotilla://open".into()));
        assert_eq!(
            w.receive("", None, doc(1).as_str()),
            Some(Handed::AlreadyQueued(a))
        );
        assert_eq!(w.receive("", None, " "), None);
        assert_eq!(w.stray[""].len(), 3);
        w.rebase(Workspace::from_config(&[window(W)]));
        assert!(w.stray.is_empty());
        assert_eq!(
            queue(&w, W),
            [doc(1).as_str(), folder(2).as_str(), "flotilla://open"]
        );
        let rejected = &w.windows[0].incoming[2];
        assert_eq!(rejected.id, r);
        assert_eq!(
            rejected.problem.as_deref(),
            Some("No link in flotilla://open")
        );
    }

    #[test]
    fn a_removed_windows_queue_moves_to_the_first() {
        let mut w = Workspace::from_config(&two_windows());
        queued(w.queue("A", doc(7).as_str(), None));
        queued(w.queue("B", doc(8).as_str(), None));
        let cfg = vec![window("C"), two_windows().remove(0)];
        w.rebase(Workspace::from_config(&cfg));
        assert_eq!(queue(&w, "C"), [doc(8).as_str()]);
        assert_eq!(queue(&w, "A"), [doc(7).as_str()]);
        // On restore too: a saved queue for a window that is gone is appended to the first's,
        // even when its title sorts first, and every id is re-derived from its link.
        let mut fresh = Workspace::from_config(&two_windows());
        let saved = |link: &Url| Incoming {
            id: "in-bogus".into(),
            link: link.to_string(),
            problem: None,
        };
        fresh.restore(
            BTreeMap::new(),
            vec![],
            BTreeMap::from([
                ("0 Gone".to_string(), vec![saved(&doc(9))]),
                ("A".to_string(), vec![saved(&doc(7))]),
                ("B".to_string(), vec![saved(&doc(8))]),
            ]),
        );
        assert_eq!(queue(&fresh, "A"), [doc(7).as_str(), doc(9).as_str()]);
        assert_eq!(queue(&fresh, "B"), [doc(8).as_str()]);
        assert!(fresh
            .windows
            .iter()
            .flat_map(|w| &w.incoming)
            .all(|i| i.id == incoming_id(&i.link)));
    }

    #[test]
    fn a_config_with_no_windows_keeps_the_queue_for_the_next_window() {
        let mut w = Workspace::from_config(&two_windows());
        queued(w.queue("A", doc(7).as_str(), None));
        queued(w.queue("B", doc(8).as_str(), None));
        w.rebase(Workspace::from_config(&[]));
        assert!(w.windows.is_empty());
        let held = crate::session::Session::of(&w).incoming;
        assert_eq!(held.len(), 2, "a save in between keeps them: {held:?}");
        // Restored onto a config that still has none, they are still held.
        let mut none = Workspace::from_config(&[]);
        none.restore(BTreeMap::new(), vec![], held.clone());
        assert_eq!(none.stray, held);
        w.rebase(Workspace::from_config(&[window("C")]));
        assert_eq!(queue(&w, "C"), [doc(7).as_str(), doc(8).as_str()]);
        assert!(w.stray.is_empty());
    }

    /// A session restored while the config names no window (it failed to parse at launch) keeps
    /// each window's active tab, in saves too, until the config's windows come back.
    #[test]
    fn a_session_restored_with_no_windows_keeps_their_active_tabs() {
        let mut saved = Workspace::from_config(&two_windows());
        let a = saved.windows[0].groups[0].members[1].id.clone();
        let b = saved.windows[1].groups[0].members[0].id.clone();
        saved.activate(&a);
        saved.activate(&b);
        let s = crate::session::Session::of(&saved);
        assert_eq!(s.active.len(), 2);
        let mut w = Workspace::from_config(&[]);
        w.restore(s.active.clone(), s.recent, s.incoming);
        assert_eq!(crate::session::Session::of(&w).active, s.active);
        w.rebase(Workspace::from_config(&two_windows()));
        assert_eq!(w.windows[0].active, Some(a));
        assert_eq!(w.windows[1].active, Some(b));
        assert!(w.stray_active.is_empty());
    }

    fn ctab(title: &str, url: &Url, session: Option<&str>) -> ConfigTab {
        ConfigTab {
            title: title.into(),
            url: url.to_string(),
            session: session.map(str::to_string),
            ..Default::default()
        }
    }

    /// Window "Admin" in store `admin`: group "Club" (folder 1) setting none, with doc 1 setting
    /// none and doc 2 setting `me`; group "Mine" (folder 2) setting `me`, with doc 3; loose doc 4.
    /// Window "Me" in the default store: group "Club" (folder 1 again) with doc 1 again.
    fn cascade() -> Workspace {
        let mut mine = cgroup("Mine", &folder(2), "me", &[("C", &doc(3))]);
        mine.session = Some("me".into());
        Workspace::from_config(&[
            ConfigWindow {
                title: "Admin".into(),
                store: "admin".into(),
                unsorted: vec![ctab("D", &doc(4), None)],
                groups: vec![
                    ConfigGroup {
                        tabs: vec![ctab("A", &doc(1), None), ctab("B", &doc(2), Some("me"))],
                        ..cgroup("Club", &folder(1), DEFAULT_STORE, &[])
                    },
                    mine,
                ],
            },
            ConfigWindow {
                title: "Me".into(),
                store: DEFAULT_STORE.into(),
                unsorted: vec![],
                groups: vec![cgroup("Club", &folder(1), DEFAULT_STORE, &[("A", &doc(1))])],
            },
        ])
    }

    fn store_of_url(w: &Workspace, window: usize, url: &Url) -> Vec<String> {
        w.windows[window]
            .tabs()
            .filter(|t| t.home_url == url.as_str())
            .map(|t| t.key.store.clone())
            .collect()
    }

    #[test]
    fn each_level_sets_the_store_and_the_most_specific_wins() {
        let w = cascade();
        assert_eq!(store_of_url(&w, 0, &folder(1)), ["admin"]);
        assert_eq!(store_of_url(&w, 0, &doc(1)), ["admin"]);
        assert_eq!(store_of_url(&w, 0, &doc(2)), ["me"]);
        assert_eq!(store_of_url(&w, 0, &folder(2)), ["me"]);
        assert_eq!(store_of_url(&w, 0, &doc(3)), ["me"]);
        assert_eq!(store_of_url(&w, 0, &doc(4)), ["admin"]);
        // The same folder and document open once per store: both windows hold them.
        assert_eq!(store_of_url(&w, 1, &folder(1)), ["default"]);
        assert_eq!(store_of_url(&w, 1, &doc(1)), ["default"]);
        // Each level keeps only what differs from the level above it.
        let club = &w.windows[0].groups[0];
        assert_eq!(
            (club.session.as_deref(), club.store.as_str()),
            (None, "admin")
        );
        assert_eq!(club.members[1].session.as_deref(), Some("me"));
        assert_eq!(club.members[0].session, None);
        assert_eq!(w.windows[0].groups[1].members[0].session, None);
    }

    #[test]
    fn a_new_group_or_handed_document_opens_in_its_window_store() {
        let mut w = cascade();
        let h = id(w.new_group("Admin", &folder(9)).unwrap());
        assert_eq!(w.store_of(&h), Some("admin"));
        assert_eq!(w.group_of(&h).unwrap().session, None);
        let Some(Handed::Unsorted(d)) = w.receive("Admin", None, doc(9).as_str()) else {
            panic!()
        };
        assert_eq!(w.store_of(&d), Some("admin"));
        let Some(Handed::Joined(j)) = w.receive("Admin", Some("Mine"), doc(8).as_str()) else {
            panic!()
        };
        assert_eq!(w.store_of(&j), Some("me"));
    }

    #[test]
    fn a_document_opened_from_a_tab_takes_its_login() {
        let mut w = cascade();
        let b = w.windows[0].groups[0].members[1].id.clone();
        let o = id(w.open_from(&b, &doc(7)).unwrap());
        let (_, _, t) = w.find(&o).unwrap();
        assert_eq!(
            (t.key.store.as_str(), t.session.as_deref()),
            ("me", Some("me"))
        );
    }

    #[test]
    fn a_move_takes_its_new_place_store_unless_the_tab_sets_its_own() {
        let mut w = cascade();
        let me_club = w.windows[1].groups[0].head.id.clone();
        let mine = w.windows[0].groups[1].head.id.clone();
        // Doc 4 sets nothing: into the default-store window it becomes that store's.
        let d4 = w.windows[0].unsorted[0].id.clone();
        w.move_tab(&d4, Dest::Group(&me_club), &HashSet::new());
        assert_eq!(store_of_url(&w, 1, &doc(4)), ["default"]);
        // Doc 2 sets `me`: it keeps it wherever it goes, and drops the setting once its place
        // gives it.
        let d2 = w.windows[0].groups[0].members[1].id.clone();
        w.move_tab(&d2, Dest::Group(&me_club), &HashSet::new());
        assert_eq!(store_of_url(&w, 1, &doc(2)), ["me"]);
        let d2 = w.windows[1].groups[0].members.last().unwrap().id.clone();
        w.move_tab(&d2, Dest::Group(&mine), &HashSet::new());
        let t = w.windows[0].groups[1].members.last().unwrap();
        assert_eq!((t.key.store.as_str(), t.session.as_deref()), ("me", None));
        // Doc 1 is open in both stores already: moving the admin copy into "Me" is refused.
        let d1 = w.windows[0].groups[0].members[0].id.clone();
        w.move_tab(&d1, Dest::Group(&me_club), &HashSet::new());
        assert_eq!(store_of_url(&w, 0, &doc(1)), ["admin"]);
    }

    #[test]
    fn a_reopened_group_takes_its_new_window_store_unless_it_sets_its_own() {
        let mut w = cascade();
        let club = w.windows[0].groups[0].head.id.clone();
        let mine = w.windows[0].groups[1].head.id.clone();
        w.close_group(&club, &HashSet::new());
        w.close_group(&mine, &HashSet::new());
        // Recent: Mine, then Club. Club into "Me" would be folder 1 in default, open there.
        let raised = w.reopen_recent("Me", 1).unwrap();
        assert_eq!(raised, w.windows[1].groups[0].head.id);
        let h = w.reopen_recent("Me", 0).unwrap();
        let g = w.group_of(&h).unwrap();
        assert_eq!((g.store.as_str(), g.session.as_deref()), ("me", Some("me")));
    }

    #[test]
    fn a_member_made_its_own_group_keeps_its_login() {
        let mut w = cascade();
        let b = w.windows[0].groups[0].members[1].id.clone();
        w.make_own_group(&b);
        let g = w.group_of(&b).unwrap();
        assert_eq!((g.store.as_str(), g.session.as_deref()), ("me", Some("me")));
        assert_eq!(g.head.session, None);
    }

    fn cfg() -> Vec<ConfigWindow> {
        vec![window(W)]
    }

    fn links(w: &Workspace) -> Vec<&str> {
        w.windows[0]
            .incoming
            .iter()
            .map(|i| i.link.as_str())
            .collect()
    }

    #[test]
    fn a_link_handed_while_the_config_was_broken_is_not_queued_beside_its_open_tab() {
        let mut w = Workspace::from_config(&cfg());
        let Some(Opened::Added(h)) = w.new_group(W, &folder(1)) else {
            panic!("no group");
        };
        w.open_from(&h, &doc(1)).unwrap();
        let config = cfg_of(&w);
        w.rebase(Workspace::from_config(&[]));
        let other = doc(2).to_string();
        w.receive("W", None, doc(1).as_str()).unwrap();
        w.receive("W", None, &other).unwrap();
        w.rebase(Workspace::from_config(&config));
        assert_eq!(links(&w), [other.as_str()]);
    }

    #[test]
    fn a_hand_edit_removing_the_active_member_activates_its_own_groups_head() {
        let mut w = ws();
        let h1 = head_of(&mut w, 1);
        let h2 = head_of(&mut w, 2);
        let m = id(w.open_from(&h2, &doc(1)).unwrap());
        assert_eq!(active(&w), Some(m.clone()));
        let mut cfg = cfg_of(&w);
        cfg[0].groups[1].tabs.clear();
        w.rebase(Workspace::from_config(&cfg));
        assert_eq!(active(&w), Some(h2));
        assert_ne!(active(&w), Some(h1));
    }

    #[test]
    fn active_queries_name_the_shown_tab_and_its_group() {
        let mut w = ws();
        let h1 = head_of(&mut w, 1);
        let h2 = head_of(&mut w, 2);
        assert!(w.is_active(&h2) && !w.is_active(&h1));
        assert_eq!(w.active_group(W).map(|g| g.head.id.clone()), Some(h2));
        w.activate(&h1);
        assert_eq!(w.active_group(W).map(|g| g.head.id.clone()), Some(h1));
    }

    #[test]
    fn unname_lets_the_page_title_lead_again() {
        let mut w = ws();
        let h = head_of(&mut w, 1);
        w.rename(&h, "Mine");
        w.unname(&h);
        assert!(!w.find(&h).unwrap().2.named);
    }

    #[test]
    fn forgetting_a_recent_entry_past_the_end_does_nothing() {
        let mut w = ws();
        let h = head_of(&mut w, 1);
        w.close_group(&h, &HashSet::new());
        w.forget_recent(1);
        assert_eq!(w.recent.len(), 1);
        w.forget_recent(0);
        assert!(w.recent.is_empty());
    }

    #[test]
    fn opening_a_queued_link_by_any_route_takes_its_row() {
        let mut w = Workspace::from_config(&cfg());
        let Some(Opened::Added(h)) = w.new_group(W, &folder(1)) else {
            panic!("no group");
        };
        w.queue("W", doc(1).as_str(), None).unwrap();
        w.queue("W", doc(2).as_str(), None).unwrap();
        w.open_from(&h, &doc(1)).unwrap();
        assert_eq!(links(&w), [doc(2).as_str()]);
        // The row's own action still takes its row, and only it.
        let id = w.windows[0].incoming[0].id.clone();
        w.queue("W", doc(3).as_str(), None).unwrap();
        w.add_incoming(&id, &h).unwrap();
        assert_eq!(links(&w), [doc(3).as_str()]);
    }

    /// The config `w`'s windows write.
    fn cfg_of(w: &Workspace) -> Vec<ConfigWindow> {
        let tab = |t: &Tab| ConfigTab {
            title: t.title.clone(),
            url: t.home_url.clone(),
            ..Default::default()
        };
        w.windows
            .iter()
            .map(|win| ConfigWindow {
                title: win.title.clone(),
                store: win.store.clone(),
                unsorted: win.unsorted.iter().map(tab).collect(),
                groups: win
                    .groups
                    .iter()
                    .map(|g| ConfigGroup {
                        name: g.head.title.clone(),
                        url: g.head.home_url.clone(),
                        tabs: g.members.iter().map(tab).collect(),
                        ..Default::default()
                    })
                    .collect(),
            })
            .collect()
    }
}
