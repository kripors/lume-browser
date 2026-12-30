//! Pure tab order/selection model (no wry/tao types).
//! TabId allocation is monotonic and order is explicit: Plan 03 session
//! rows persist both, so ids must never be reused within a run.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::address::is_secure;
use super::zoom::ACTUAL_SIZE;

const MAX_GROUP_NAME_CHARS: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TabId(pub u64);

impl std::fmt::Display for TabId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The pinned site, not the current page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pin {
    pub url: String,
    pub title: String,
    pub favicon: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupColor {
    #[default]
    Blue,
    Green,
    Yellow,
    Orange,
    Red,
    Pink,
    Purple,
    Gray,
}

impl GroupColor {
    pub const ALL: [Self; 8] = [
        Self::Blue,
        Self::Green,
        Self::Yellow,
        Self::Orange,
        Self::Red,
        Self::Pink,
        Self::Purple,
        Self::Gray,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Blue => "blue",
            Self::Green => "green",
            Self::Yellow => "yellow",
            Self::Orange => "orange",
            Self::Red => "red",
            Self::Pink => "pink",
            Self::Purple => "purple",
            Self::Gray => "gray",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Blue => "Blue",
            Self::Green => "Green",
            Self::Yellow => "Yellow",
            Self::Orange => "Orange",
            Self::Red => "Red",
            Self::Pink => "Pink",
            Self::Purple => "Purple",
            Self::Gray => "Gray",
        }
    }

    pub fn from_wire(value: &str) -> Option<Self> {
        match value {
            "blue" => Some(Self::Blue),
            "green" => Some(Self::Green),
            "yellow" => Some(Self::Yellow),
            "orange" => Some(Self::Orange),
            "red" => Some(Self::Red),
            "pink" => Some(Self::Pink),
            "purple" => Some(Self::Purple),
            "gray" => Some(Self::Gray),
            _ => None,
        }
    }

    pub fn from_db(value: &str) -> Self {
        Self::from_wire(value).unwrap_or(Self::Gray)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct GroupId(pub u64);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabGroup {
    pub id: GroupId,
    pub name: String,
    pub color: GroupColor,
    pub collapsed: bool,
}

/// Who a tab belongs to (D-01). `Agent(session)` is the bridge session id.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TabOwner {
    #[default]
    User,
    Agent(u64),
}

impl TabOwner {
    pub fn is_user(self) -> bool {
        matches!(self, TabOwner::User)
    }
    /// Chrome wire value ("user" | "agent").
    pub fn wire(self) -> &'static str {
        match self {
            TabOwner::User => "user",
            TabOwner::Agent(_) => "agent",
        }
    }
}

/// Process-global TabId allocator (unique across windows, one process).
static NEXT_TAB_ID: AtomicU64 = AtomicU64::new(1);

pub fn alloc_tab_id() -> TabId {
    TabId(NEXT_TAB_ID.fetch_add(1, Ordering::Relaxed))
}

#[derive(Debug, Clone, PartialEq)]
pub struct TabState {
    pub owner: TabOwner,
    pub id: TabId,
    pub url: String,
    pub title: String,
    pub favicon: Option<String>,
    pub loading: bool,
    pub secure: bool,
    pub zoom: f64,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    /// Sleep state (SHELL-04): a sleeping tab has no live webview.
    pub sleeping: bool,
    /// True while a page webview exists for this tab (invariant: `live == !sleeping`).
    pub live: bool,
    /// When the tab last stopped being the active one (sleep clock).
    pub last_active_at: Instant,
    pub scroll_y: f64,
    pub favicon_bytes: Vec<u8>,
    /// Created by an external agent: user input takes it over (D-11).
    pub external: bool,
    /// Lume's own page tab, set by the host when it creates it. Never
    /// inferred from a URL a page could name.
    pub lume_page: bool,
    /// The pinned site; only user http/https non-Lume tabs may have one.
    pub pin: Option<Pin>,
    /// Tab group; a pinned tab never has one.
    pub group: Option<GroupId>,
}

impl TabState {
    pub fn new(id: TabId) -> Self {
        Self {
            id,
            url: String::new(),
            title: crate::i18n::tr("New Tab").into(),
            favicon: None,
            loading: false,
            secure: false,
            zoom: ACTUAL_SIZE,
            can_go_back: false,
            can_go_forward: false,
            sleeping: false,
            live: true,
            last_active_at: Instant::now(),
            scroll_y: 0.0,
            favicon_bytes: Vec::new(),
            owner: TabOwner::User,
            external: false,
            lume_page: false,
            pin: None,
            group: None,
        }
    }

    pub fn mark_sleeping(&mut self) {
        self.sleeping = true;
        self.live = false;
    }

    pub fn mark_awake(&mut self) {
        self.sleeping = false;
        self.live = true;
    }

    /// Take the address and history state of the page on screen. Returns
    /// true when something changed. A running load owns them until it ends.
    pub fn follow_live(&mut self, url: String, can_go_back: bool, can_go_forward: bool) -> bool {
        if self.loading
            || (self.url == url
                && self.can_go_back == can_go_back
                && self.can_go_forward == can_go_forward)
        {
            return false;
        }
        self.secure = is_secure(&url);
        self.url = url;
        self.can_go_back = can_go_back;
        self.can_go_forward = can_go_forward;
        true
    }
}

fn is_pinnable_url(url: &str) -> bool {
    url::Url::parse(url)
        .is_ok_and(|parsed| matches!(parsed.scheme(), "http" | "https") && parsed.host().is_some())
}

/// Group name rule: control characters removed, trimmed, at most 60 chars.
/// Empty is the UI's default ("Group"), so callers reject it.
fn clean_group_name(name: &str) -> Option<String> {
    let cleaned: String = name.chars().filter(|c| !c.is_control()).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    let capped: String = trimmed.chars().take(MAX_GROUP_NAME_CHARS).collect();
    let capped = capped.trim().to_string();
    (!capped.is_empty()).then_some(capped)
}

#[derive(Debug, Default)]
pub struct TabModel {
    tabs: Vec<TabState>,
    active: Option<TabId>,
    groups: Vec<TabGroup>,
    next_group_id: u64,
}

impl TabModel {
    pub fn new() -> Self {
        Self::default()
    }

    #[allow(dead_code)] // session-restore seam (Plan 03)
    pub fn len(&self) -> usize {
        self.tabs.len()
    }

    pub fn tabs(&self) -> &[TabState] {
        &self.tabs
    }

    pub fn groups(&self) -> &[TabGroup] {
        &self.groups
    }

    pub fn order(&self) -> Vec<TabId> {
        self.tabs.iter().map(|t| t.id).collect()
    }

    pub fn active_id(&self) -> Option<TabId> {
        self.active
    }

    pub fn active_tab(&self) -> Option<&TabState> {
        self.active.and_then(|id| self.get(id))
    }

    pub fn get(&self, id: TabId) -> Option<&TabState> {
        self.tabs.iter().find(|t| t.id == id)
    }

    pub fn get_mut(&mut self, id: TabId) -> Option<&mut TabState> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    pub fn index_of(&self, id: TabId) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    fn pins_len(&self) -> usize {
        self.tabs
            .iter()
            .take_while(|t| t.owner.is_user() && t.pin.is_some())
            .count()
    }

    fn end_of_user_group(&self) -> usize {
        self.tabs
            .iter()
            .position(|t| !t.owner.is_user())
            .unwrap_or(self.tabs.len())
    }

    fn alloc_group_id(&mut self) -> GroupId {
        if self.next_group_id == 0 {
            self.next_group_id = 1;
        }
        let id = GroupId(self.next_group_id);
        self.next_group_id = self.next_group_id.saturating_add(1);
        id
    }

    fn group_range_in(&self, tabs: &[TabState], group: GroupId) -> Option<(usize, usize)> {
        let mut start = None;
        let mut end = 0;
        for (i, tab) in tabs.iter().enumerate() {
            if tab.group == Some(group) {
                start.get_or_insert(i);
                end = i + 1;
            }
        }
        start.map(|s| (s, end))
    }

    fn group_range(&self, group: GroupId) -> Option<(usize, usize)> {
        self.group_range_in(&self.tabs, group)
    }

    fn remove_empty_groups(&mut self) {
        let used: HashSet<GroupId> = self.tabs.iter().filter_map(|t| t.group).collect();
        self.groups.retain(|g| used.contains(&g.id));
    }

    fn remove_group_if_empty(&mut self, group: GroupId) {
        if !self.tabs.iter().any(|t| t.group == Some(group)) {
            self.groups.retain(|g| g.id != group);
        }
    }

    fn group_at(&self, group: GroupId) -> Option<&TabGroup> {
        self.groups.iter().find(|g| g.id == group)
    }

    fn is_hidden(&self, tab: &TabState) -> bool {
        tab.group
            .and_then(|g| self.group_at(g))
            .is_some_and(|g| g.collapsed)
    }

    /// Opens a USER tab and activates it. Legacy rule (01-UI-SPEC:193):
    /// immediately right of the active tab when it is a USER tab; only
    /// when the active tab is an AGENT tab, at the end of the user group.
    /// Never inside pins or a group (between two group tabs moves after it).
    pub fn open(&mut self) -> TabId {
        let id = alloc_tab_id();
        let state = TabState::new(id);
        let end_pins = self.pins_len();
        let end_user = self.end_of_user_group();
        let raw = match self.active.and_then(|a| self.index_of(a)) {
            Some(idx) if self.tabs[idx].owner.is_user() => idx + 1,
            _ => end_user,
        };
        let mut at = raw.clamp(end_pins, end_user);
        if at > 0 && at < self.tabs.len() {
            let left = &self.tabs[at - 1];
            let right = &self.tabs[at];
            if left.owner.is_user()
                && right.owner.is_user()
                && let (Some(lg), Some(rg)) = (left.group, right.group)
                && lg == rg
            {
                at = self.group_range(lg).map_or(at, |(_, end)| end);
            }
        }
        self.tabs.insert(at, state);
        self.active = Some(id);
        id
    }

    /// Agent tabs append at the end and never activate (D-06).
    pub fn open_background(&mut self, owner_session: u64) -> TabId {
        let id = alloc_tab_id();
        let mut state = TabState::new(id);
        state.owner = TabOwner::Agent(owner_session);
        self.tabs.push(state);
        id
    }

    /// Tab opened by a page (`target=_blank`, `window.open`): beside its
    /// opener, with the opener's owner. A grouped opener's link joins the
    /// group; a pinned opener's link is the first tab after the pins.
    pub fn open_linked(&mut self, opener: TabId) -> Option<TabId> {
        let at = self.index_of(opener)?;
        let id = alloc_tab_id();
        let mut state = TabState::new(id);
        state.owner = self.tabs[at].owner;
        state.external = self.tabs[at].external;
        if self.tabs[at].owner.is_user() && self.tabs[at].pin.is_some() {
            let after_pins = self.pins_len();
            self.tabs.insert(after_pins, state);
        } else {
            if self.tabs[at].owner.is_user() {
                state.group = self.tabs[at].group;
            }
            self.tabs.insert(at + 1, state);
        }
        Some(id)
    }

    /// Pin a user http/https non-Lume tab: leave its group and go to the
    /// end of the pins. Returns false when the tab cannot be pinned or is
    /// already pinned.
    pub fn pin(&mut self, id: TabId) -> bool {
        let Some(idx) = self.index_of(id) else {
            return false;
        };
        let tab = &self.tabs[idx];
        if !tab.owner.is_user() || tab.lume_page || !is_pinnable_url(&tab.url) || tab.pin.is_some()
        {
            return false;
        }
        let mut tab = self.tabs.remove(idx);
        tab.pin = Some(Pin {
            url: tab.url.clone(),
            title: tab.title.clone(),
            favicon: tab.favicon.clone(),
        });
        tab.group = None;
        self.remove_empty_groups();
        let at = self.pins_len();
        self.tabs.insert(at, tab);
        true
    }

    /// Unpin a pinned tab: it becomes the first normal user tab.
    pub fn unpin(&mut self, id: TabId) -> bool {
        let Some(idx) = self.index_of(id) else {
            return false;
        };
        if self.tabs[idx].pin.is_none() {
            return false;
        }
        let mut tab = self.tabs.remove(idx);
        tab.pin = None;
        tab.group = None;
        let at = self.pins_len();
        self.tabs.insert(at, tab);
        true
    }

    /// New group with this tab, in place. Pinned/non-user tabs cannot be
    /// grouped; an empty name returns None and changes nothing.
    pub fn group_tab(&mut self, id: TabId, name: &str, color: GroupColor) -> Option<GroupId> {
        let clean = clean_group_name(name)?;
        let idx = self.index_of(id)?;
        if !self.tabs[idx].owner.is_user() || self.tabs[idx].pin.is_some() {
            return None;
        }
        let old_group = self.tabs[idx].group;
        let orig = idx;
        let mut tab = self.tabs.remove(idx);
        let old_range = old_group.and_then(|g| self.group_range_in(&self.tabs, g));
        let group_id = self.alloc_group_id();
        self.groups.push(TabGroup {
            id: group_id,
            name: clean,
            color,
            collapsed: false,
        });
        tab.group = Some(group_id);
        tab.pin = None;
        let pins = self.pins_len();
        let end_user = self.end_of_user_group();
        let mut at = orig.clamp(pins, end_user);
        if let Some((start, end)) = old_range
            && at > start
            && at < end
        {
            at = end;
        }
        self.tabs.insert(at, tab);
        if let Some(old) = old_group {
            self.remove_group_if_empty(old);
        }
        Some(group_id)
    }

    /// Move a user unpinned tab to the end of an existing group.
    pub fn move_to_group(&mut self, id: TabId, group: GroupId) -> bool {
        let Some(idx) = self.index_of(id) else {
            return false;
        };
        if !self.tabs[idx].owner.is_user()
            || self.tabs[idx].pin.is_some()
            || self.group_at(group).is_none()
        {
            return false;
        }
        let old_group = self.tabs[idx].group;
        let orig = idx;
        let mut tab = self.tabs.remove(idx);
        let target = self.group_range(group);
        let at = if let Some((_, end)) = target {
            end
        } else {
            let pins = self.pins_len();
            let end_user = self.end_of_user_group();
            orig.clamp(pins, end_user)
        };
        tab.group = Some(group);
        tab.pin = None;
        self.tabs.insert(at, tab);
        if let Some(old) = old_group
            && old != group
        {
            self.remove_group_if_empty(old);
        }
        true
    }

    /// Take a tab out of its group: right after that group.
    pub fn ungroup_tab(&mut self, id: TabId) -> bool {
        let Some(idx) = self.index_of(id) else {
            return false;
        };
        let Some(group) = self.tabs[idx].group else {
            return false;
        };
        let orig = idx;
        let mut tab = self.tabs.remove(idx);
        tab.group = None;
        let at = if let Some((_, end)) = self.group_range_in(&self.tabs, group) {
            end
        } else {
            let pins = self.pins_len();
            let end_user = self.end_of_user_group();
            orig.clamp(pins, end_user)
        };
        self.tabs.insert(at, tab);
        self.remove_group_if_empty(group);
        true
    }

    /// Remove a group; its tabs stay as ungrouped tabs.
    pub fn dissolve_group(&mut self, group: GroupId) -> bool {
        if self.group_at(group).is_none() {
            return false;
        }
        self.groups.retain(|g| g.id != group);
        for tab in &mut self.tabs {
            if tab.group == Some(group) {
                tab.group = None;
            }
        }
        true
    }

    /// Edit an existing group. An empty cleaned name fails and changes
    /// nothing, including the other fields in the same call.
    pub fn edit_group(
        &mut self,
        group: GroupId,
        name: Option<&str>,
        color: Option<GroupColor>,
        collapsed: Option<bool>,
    ) -> bool {
        if name.is_none() && color.is_none() && collapsed.is_none() {
            return false;
        }
        let cleaned = match name {
            Some(raw) => match clean_group_name(raw) {
                Some(value) => Some(value),
                None => return false,
            },
            None => None,
        };
        let Some(target) = self.groups.iter_mut().find(|g| g.id == group) else {
            return false;
        };
        if let Some(value) = cleaned {
            target.name = value;
        }
        if let Some(value) = color {
            target.color = value;
        }
        if let Some(value) = collapsed {
            target.collapsed = value;
        }
        true
    }

    pub fn group_tabs(&self, group: GroupId) -> Vec<TabId> {
        self.tabs
            .iter()
            .filter(|t| t.group == Some(group))
            .map(|t| t.id)
            .collect()
    }

    /// Pick a colour not yet used by any group; cycles once all eight are used.
    pub fn next_group_color(&self) -> GroupColor {
        let used: HashSet<GroupColor> = self.groups.iter().map(|g| g.color).collect();
        GroupColor::ALL
            .iter()
            .copied()
            .find(|c| !used.contains(c))
            .unwrap_or_else(|| GroupColor::ALL[self.groups.len() % GroupColor::ALL.len()])
    }

    /// Open a new user tab at the end of `group`, expanding and activating it.
    pub fn open_in_group(&mut self, group: GroupId) -> Option<TabId> {
        self.group_at(group)?;
        let at = self
            .group_range(group)
            .map(|(_, end)| end)
            .unwrap_or_else(|| self.end_of_user_group());
        let id = alloc_tab_id();
        let mut state = TabState::new(id);
        state.group = Some(group);
        self.tabs.insert(at, state);
        if let Some(target) = self.groups.iter_mut().find(|g| g.id == group) {
            target.collapsed = false;
        }
        self.active = Some(id);
        Some(id)
    }

    /// Nearest visible user tab outside `group` from the active tab.
    /// Used when collapsing a group that holds the active tab.
    pub fn nearest_visible_outside_group(&self, group: GroupId) -> Option<TabId> {
        let active = self.active?;
        let idx = self.index_of(active)?;
        let len = self.tabs.len();
        let mut candidates = Vec::new();
        for d in 1..len {
            if idx + d < len {
                candidates.push(idx + d);
            }
            if let Some(left) = idx.checked_sub(d) {
                candidates.push(left);
            }
        }
        let visible_users: Vec<usize> = candidates
            .into_iter()
            .filter(|&i| {
                let t = &self.tabs[i];
                t.owner.is_user() && t.group != Some(group) && !self.is_hidden(t)
            })
            .collect();
        visible_users
            .iter()
            .copied()
            .find(|&i| !(self.tabs[i].pin.is_some() && self.tabs[i].sleeping))
            .or_else(|| visible_users.first().copied())
            .map(|i| self.tabs[i].id)
    }

    /// Next user tab to activate when unloading a pinned tab `id`.
    /// Prefers visible awake/unpinned user tabs, then hidden awake/unpinned user tabs.
    pub fn next_after_sleep_pin(&self, id: TabId) -> Option<TabId> {
        let idx = self.index_of(id)?;
        let len = self.tabs.len();
        let users: Vec<usize> = (idx + 1..len)
            .chain((0..idx).rev())
            .filter(|&i| {
                let t = &self.tabs[i];
                t.owner.is_user() && !(t.pin.is_some() && t.sleeping)
            })
            .collect();
        if users.is_empty() {
            return None;
        }
        users
            .iter()
            .copied()
            .find(|&i| !self.is_hidden(&self.tabs[i]))
            .or_else(|| users.first().copied())
            .map(|i| self.tabs[i].id)
    }

    /// D-11: an external agent's tab the user acts in becomes a normal
    /// ungrouped user tab, at the end of the user group. False for every
    /// other tab.
    pub fn take_over(&mut self, id: TabId) -> bool {
        let Some(from) = self.index_of(id).filter(|i| self.tabs[*i].external) else {
            return false;
        };
        let mut tab = self.tabs.remove(from);
        tab.owner = TabOwner::User;
        tab.external = false;
        tab.pin = None;
        tab.group = None;
        let to = self.end_of_user_group();
        self.tabs.insert(to, tab);
        true
    }

    /// Removes a tab. Returns the newly active tab when the closed tab was
    /// active, `None` otherwise. Ids of remaining tabs are unchanged.
    pub fn close(&mut self, id: TabId) -> Option<Option<TabId>> {
        let idx = self.index_of(id)?;
        let was_active = self.active == Some(id);
        self.tabs.remove(idx);
        self.remove_empty_groups();
        if !was_active {
            return Some(None);
        }
        if self.tabs.is_empty() {
            self.active = None;
            return Some(None);
        }
        let len = self.tabs.len();
        let users: Vec<usize> = (idx..len)
            .chain((0..idx.min(len)).rev())
            .filter(|&i| self.tabs[i].owner.is_user())
            .collect();
        if users.is_empty() {
            self.active = None;
            return Some(None);
        }
        let visible: Vec<usize> = users
            .iter()
            .copied()
            .filter(|&i| !self.is_hidden(&self.tabs[i]))
            .collect();
        let mut pool = if visible.is_empty() { users } else { visible };
        let any_other_user = pool
            .iter()
            .any(|&i| !(self.tabs[i].pin.is_some() && self.tabs[i].sleeping));
        if any_other_user {
            pool.retain(|&i| !(self.tabs[i].pin.is_some() && self.tabs[i].sleeping));
        }
        let next = pool.first().map(|&i| self.tabs[i].id);
        self.active = next;
        Some(next)
    }

    /// True only when the model has emptied: closing the last tab closes
    /// the window (UI-SPEC E1 empty state is unreachable).
    pub fn should_close_window(&self) -> bool {
        self.tabs.is_empty()
    }

    pub fn activate(&mut self, id: TabId) -> bool {
        let Some(idx) = self.index_of(id) else {
            return false;
        };
        if let Some(group) = self.tabs[idx].group
            && let Some(target) = self.groups.iter_mut().find(|g| g.id == group)
        {
            target.collapsed = false;
        }
        let now = Instant::now();
        // Sleep clock (D-05): starts when a tab stops being active.
        if let Some(prev) = self.active.filter(|p| *p != id)
            && let Some(tab) = self.get_mut(prev)
        {
            tab.last_active_at = now;
        }
        if let Some(tab) = self.get_mut(id) {
            tab.last_active_at = now;
        }
        self.active = Some(id);
        true
    }

    /// Session restore (SHELL-05): replace contents wholesale, keeping ids
    /// monotonic (next allocation is past the largest restored id).
    pub fn restore(&mut self, tabs: Vec<TabState>, active: Option<TabId>, groups: Vec<TabGroup>) {
        if let Some(max) = tabs.iter().map(|t| t.id.0).max() {
            NEXT_TAB_ID.fetch_max(max + 1, Ordering::Relaxed);
        }
        let mut seen_tabs = HashSet::new();
        let mut clean_tabs: Vec<TabState> = Vec::new();
        for mut tab in tabs {
            if !seen_tabs.insert(tab.id) {
                continue;
            }
            if !tab.owner.is_user() {
                tab.pin = None;
                tab.group = None;
            } else if let Some(pin) = &tab.pin {
                if !tab.lume_page && is_pinnable_url(&pin.url) {
                    tab.group = None;
                    tab.url = pin.url.clone();
                    if !pin.title.is_empty() {
                        tab.title = pin.title.clone();
                    }
                    if let Some(favicon) = &pin.favicon {
                        tab.favicon = Some(favicon.clone());
                    }
                } else {
                    tab.pin = None;
                    tab.group = None;
                }
            }
            clean_tabs.push(tab);
        }
        let mut seen_groups = HashSet::new();
        let mut clean_groups: Vec<TabGroup> = Vec::new();
        for mut group in groups {
            if !seen_groups.insert(group.id) {
                continue;
            }
            group.name = clean_group_name(&group.name).unwrap_or_else(|| "Group".into());
            clean_groups.push(group);
        }
        let group_ids: HashSet<GroupId> = clean_groups.iter().map(|g| g.id).collect();
        for tab in &mut clean_tabs {
            if let Some(group) = tab.group
                && (!tab.owner.is_user() || tab.pin.is_some() || !group_ids.contains(&group))
            {
                tab.group = None;
            }
        }
        let used: HashSet<GroupId> = clean_tabs.iter().filter_map(|t| t.group).collect();
        clean_groups.retain(|g| used.contains(&g.id));
        let next_group = clean_groups
            .iter()
            .map(|g| g.id.0)
            .max()
            .unwrap_or(0)
            .saturating_add(1)
            .max(1);

        let mut pinned = Vec::new();
        let mut normal = Vec::new();
        let mut agents = Vec::new();
        for tab in clean_tabs {
            if !tab.owner.is_user() {
                agents.push(tab);
            } else if tab.pin.is_some() {
                pinned.push(tab);
            } else {
                normal.push(tab);
            }
        }
        // Tie scattered group members together at the first member's slot.
        let mut ordered_normal = Vec::with_capacity(normal.len());
        let mut consumed = vec![false; normal.len()];
        for i in 0..normal.len() {
            if consumed[i] {
                continue;
            }
            if let Some(group) = normal[i].group {
                for j in 0..normal.len() {
                    if !consumed[j] && normal[j].group == Some(group) {
                        consumed[j] = true;
                        ordered_normal.push(normal[j].clone());
                    }
                }
            } else {
                consumed[i] = true;
                ordered_normal.push(normal[i].clone());
            }
        }
        self.tabs = pinned;
        self.tabs.extend(ordered_normal);
        self.tabs.extend(agents);
        self.groups = clean_groups;
        self.next_group_id = next_group;
        self.active = active.filter(|id| self.index_of(*id).is_some());
        self.remove_empty_groups();
    }

    pub fn move_tab(&mut self, id: TabId, new_index: usize) -> bool {
        let Some(from) = self.index_of(id) else {
            return false;
        };
        if !self.tabs[from].owner.is_user() {
            let tab = self.tabs.remove(from);
            let lo = self
                .tabs
                .iter()
                .position(|t| !t.owner.is_user())
                .unwrap_or(self.tabs.len());
            let to = new_index.clamp(lo, self.tabs.len());
            self.tabs.insert(to, tab);
            return true;
        }
        if self.tabs[from].pin.is_some() {
            let mut tab = self.tabs.remove(from);
            tab.group = None;
            let pins = self.pins_len();
            let to = new_index.clamp(0, pins);
            self.tabs.insert(to, tab);
            return true;
        }
        let old_group = self.tabs[from].group;
        let mut tab = self.tabs.remove(from);
        let pins = self.pins_len();
        let end_user = self.end_of_user_group();
        let to = new_index.clamp(pins, end_user);
        let old_range = old_group.and_then(|g| self.group_range_in(&self.tabs, g));
        // The only tab of a group carries the group along: a drag must not
        // throw away its name and colour.
        let stays =
            old_group.is_some() && old_range.is_none_or(|(start, end)| to >= start && to <= end);
        let mut join = None;
        if to > 0 && to < self.tabs.len() {
            let left = &self.tabs[to - 1];
            let right = &self.tabs[to];
            if left.owner.is_user()
                && right.owner.is_user()
                && let (Some(lg), Some(rg)) = (left.group, right.group)
                && lg == rg
            {
                join = Some(lg);
            }
        }
        if let Some(group) = join {
            tab.group = Some(group);
        } else if !stays {
            tab.group = None;
        }
        let new_group = tab.group;
        self.tabs.insert(to, tab);
        if let Some(old) = old_group
            && new_group != Some(old)
        {
            self.remove_group_if_empty(old);
        }
        true
    }

    /// ⌘1…⌘9 mapping: 1-based over visible tabs (collapsed groups skipped,
    /// pinned tabs counted); ⌘9 means the last visible tab when more than
    /// nine visible tabs exist.
    pub fn tab_for_index(&self, n: usize) -> Option<TabId> {
        let visible: Vec<TabId> = self
            .tabs
            .iter()
            .filter(|t| !self.is_hidden(t))
            .map(|t| t.id)
            .collect();
        if n == 9 && visible.len() > 9 {
            return visible.last().copied();
        }
        let one_based = n.checked_sub(1)?;
        visible.get(one_based).copied()
    }

    pub fn activate_next(&mut self) -> Option<TabId> {
        let idx = self.index_of(self.active?)?;
        let len = self.tabs.len();
        for step in 1..=len {
            let at = (idx + step) % len;
            let tab = &self.tabs[at];
            if !self.is_hidden(tab) {
                let id = tab.id;
                self.active = Some(id);
                return Some(id);
            }
        }
        None
    }

    pub fn activate_previous(&mut self) -> Option<TabId> {
        let idx = self.index_of(self.active?)?;
        let len = self.tabs.len();
        for step in 1..=len {
            let at = (idx + len - (step % len)) % len;
            let tab = &self.tabs[at];
            if !self.is_hidden(tab) {
                let id = tab.id;
                self.active = Some(id);
                return Some(id);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model_with(n: usize) -> TabModel {
        let mut m = TabModel::new();
        for _ in 0..n {
            m.open();
        }
        m
    }

    fn nav(tab: &mut TabState, url: &str) {
        tab.url = url.into();
        tab.title = url.into();
    }

    #[test]
    fn dragging_the_only_tab_of_a_group_keeps_the_group() {
        let mut m = model_with(3);
        let ids = m.order();
        let g = m.group_tab(ids[0], "Work", GroupColor::Red).unwrap();
        assert!(m.move_tab(ids[0], 2));
        assert_eq!(m.order()[2], ids[0]);
        assert_eq!(m.get(ids[0]).unwrap().group, Some(g));
        assert_eq!(m.groups()[0].name, "Work");
    }

    fn http_tab(m: &mut TabModel, url: &str) -> TabId {
        let id = m.open();
        nav(m.get_mut(id).unwrap(), url);
        id
    }

    fn check_rules(m: &TabModel) {
        // All pinned user tabs first, then other user tabs, then agents.
        let mut seen_normal = false;
        let mut seen_agent = false;
        for t in m.tabs() {
            if !t.owner.is_user() {
                seen_agent = true;
                assert!(t.pin.is_none(), "agent tab pinned");
                assert!(t.group.is_none(), "agent tab grouped");
            } else if t.pin.is_some() {
                assert!(!seen_normal, "pinned after normal");
                assert!(!seen_agent, "pinned after agent");
                assert!(t.group.is_none(), "pinned tab grouped");
                assert!(!t.lume_page, "lume page pinned");
                assert!(is_pinnable_url(&t.url), "non-http pinned: {}", t.url);
            } else {
                seen_normal = true;
                assert!(!seen_agent, "user normal after agent");
            }
        }
        let mut group_positions: std::collections::HashMap<GroupId, Vec<usize>> =
            std::collections::HashMap::new();
        for (i, t) in m.tabs().iter().enumerate() {
            if let Some(g) = t.group {
                assert!(t.owner.is_user() && t.pin.is_none());
                assert!(m.groups().iter().any(|x| x.id == g), "unknown group ref");
                group_positions.entry(g).or_default().push(i);
            }
        }
        for (g, pos) in &group_positions {
            assert!(
                pos.windows(2).all(|w| w[1] == w[0] + 1),
                "scattered group {g:?}: {pos:?}"
            );
        }
        for g in m.groups() {
            assert!(
                group_positions.contains_key(&g.id),
                "empty group {:?}",
                g.id
            );
        }
        let mut ids = std::collections::HashSet::new();
        for t in m.tabs() {
            assert!(ids.insert(t.id), "duplicate tab id {:?}", t.id);
        }
        let mut gids = std::collections::HashSet::new();
        for g in m.groups() {
            assert!(gids.insert(g.id), "duplicate group id {:?}", g.id);
        }
        if let Some(active) = m.active_id() {
            assert!(m.get(active).is_some(), "active tab missing");
        }
    }

    #[test]
    fn open_inserts_right_of_active_and_activates() {
        let mut m = model_with(3);
        let (a, b, c) = (m.tabs()[0].id, m.tabs()[1].id, m.tabs()[2].id);
        m.activate(a);
        let d = m.open();
        assert_eq!(m.order(), vec![a, d, b, c]);
        assert_eq!(m.active_id(), Some(d));
    }

    #[test]
    fn follow_live_updates_once_and_never_during_a_load() {
        let mut t = TabState::new(TabId(1));
        let video = || "https://site.test/watch".to_string();
        t.loading = true;
        assert!(!t.follow_live(video(), true, false));
        assert_eq!((t.url.as_str(), t.can_go_back), ("", false));
        t.loading = false;
        assert!(t.follow_live(video(), true, false));
        assert_eq!(
            (t.url.as_str(), t.can_go_back, t.secure),
            (video().as_str(), true, true)
        );
        assert!(!t.follow_live(video(), true, false), "no repeat events");
    }

    #[test]
    fn ids_are_monotonic_and_never_reused() {
        let mut m = model_with(2);
        let gone = m.tabs()[0].id;
        m.close(gone);
        let fresh = m.open();
        assert!(fresh.0 > gone.0);
        assert!(!m.order().contains(&gone));
    }

    #[test]
    fn cmd9_resolves_to_last_tab_with_12_tabs() {
        let m = model_with(12);
        assert_eq!(m.tab_for_index(9), Some(m.tabs()[11].id));
        assert_eq!(m.tab_for_index(1), Some(m.tabs()[0].id));
        assert_eq!(m.tab_for_index(8), Some(m.tabs()[7].id));
    }

    #[test]
    fn tab_for_index_within_range_and_out_of_range() {
        let m = model_with(3);
        assert_eq!(m.tab_for_index(3), Some(m.tabs()[2].id));
        // With <=9 tabs, ⌘9 is just index 9: absent here.
        assert_eq!(m.tab_for_index(9), None);
        assert_eq!(m.tab_for_index(0), None);
    }

    #[test]
    fn close_last_predicate_only_when_emptied() {
        let mut m = model_with(2);
        let first = m.tabs()[0].id;
        m.close(first);
        assert!(!m.should_close_window());
        let last = m.tabs()[0].id;
        m.close(last);
        assert!(m.should_close_window());
        assert_eq!(m.active_id(), None);
    }

    #[test]
    fn closing_active_activates_right_then_left_neighbour() {
        let mut m = model_with(3);
        let (a, b, c) = (m.tabs()[0].id, m.tabs()[1].id, m.tabs()[2].id);
        m.activate(b);
        assert_eq!(m.close(b), Some(Some(c)));
        assert_eq!(m.active_id(), Some(c));
        assert_eq!(m.close(c), Some(Some(a)));
        assert_eq!(m.active_id(), Some(a));
    }

    #[test]
    fn closing_inactive_keeps_active_and_unknown_close_is_none() {
        let mut m = model_with(3);
        let active = m.active_id().unwrap();
        let other = m.tabs()[0].id;
        assert_eq!(m.close(other), Some(None));
        assert_eq!(m.active_id(), Some(active));
        assert_eq!(m.close(TabId(999)), None);
    }

    #[test]
    fn move_tab_reorders_and_clamps() {
        let mut m = model_with(3);
        let (a, b, c) = (m.tabs()[0].id, m.tabs()[1].id, m.tabs()[2].id);
        assert!(m.move_tab(a, 2));
        assert_eq!(m.order(), vec![b, c, a]);
        assert!(m.move_tab(a, 99));
        assert_eq!(m.order(), vec![b, c, a]);
        assert!(!m.move_tab(TabId(999), 0));
    }

    #[test]
    fn next_previous_wrap_around() {
        let mut m = model_with(3);
        let first = m.tabs()[0].id;
        let last = m.tabs()[2].id;
        m.activate(last);
        assert_eq!(m.activate_next(), Some(first));
        assert_eq!(m.activate_previous(), Some(last));
    }

    fn model_with_agents() -> (TabModel, Vec<TabId>, Vec<TabId>) {
        let mut m = TabModel::new();
        let u1 = m.open();
        let u2 = m.open();
        let a1 = m.open_background(7);
        let a2 = m.open_background(7);
        (m, vec![u1, u2], vec![a1, a2])
    }

    #[test]
    fn open_user_while_agent_active_inserts_end_of_user_group() {
        let (mut m, users, agents) = model_with_agents();
        m.activate(agents[0]);
        let fresh = m.open();
        assert_eq!(
            m.order(),
            vec![users[0], users[1], fresh, agents[0], agents[1]]
        );
        assert_eq!(m.get(fresh).unwrap().owner, TabOwner::User);
    }

    #[test]
    fn open_user_while_user_active_right_of_active_with_agents_present() {
        let (mut m, users, agents) = model_with_agents();
        m.activate(users[0]);
        let fresh = m.open();
        assert_eq!(
            m.order(),
            vec![users[0], fresh, users[1], agents[0], agents[1]]
        );
    }

    #[test]
    fn open_background_appends_without_activating() {
        let (mut m, users, agents) = model_with_agents();
        let before = m.active_id();
        let a3 = m.open_background(9);
        assert_eq!(m.active_id(), before);
        assert_eq!(m.order().last(), Some(&a3));
        assert_eq!(m.get(a3).unwrap().owner, TabOwner::Agent(9));
        let _ = (users, agents);
    }

    #[test]
    fn open_linked_sits_beside_its_opener_and_keeps_the_owner() {
        let (mut m, users, agents) = model_with_agents();
        m.get_mut(agents[0]).unwrap().external = true;
        let before = m.active_id();
        let mine = m.open_linked(users[0]).unwrap();
        let theirs = m.open_linked(agents[0]).unwrap();
        assert_eq!(
            m.order(),
            vec![users[0], mine, users[1], agents[0], theirs, agents[1]]
        );
        assert_eq!(m.get(mine).unwrap().owner, TabOwner::User);
        assert_eq!(
            m.get(theirs).unwrap().owner,
            m.get(agents[0]).unwrap().owner
        );
        assert!(m.get(theirs).unwrap().external);
        assert_eq!(m.active_id(), before);
        assert_eq!(m.open_linked(TabId(u64::MAX)), None);
    }

    #[test]
    fn close_active_user_prefers_user_over_agent_neighbour() {
        let (mut m, users, agents) = model_with_agents();
        m.activate(users[1]); // right neighbour is an agent tab
        assert_eq!(m.close(users[1]), Some(Some(users[0])));
        assert_eq!(m.get(m.active_id().unwrap()).unwrap().owner, TabOwner::User);
        let _ = agents;
    }

    #[test]
    fn take_over_moves_only_external_tabs_to_the_user_group() {
        let (mut m, users, agents) = model_with_agents();
        m.get_mut(agents[1]).unwrap().external = true;
        m.activate(agents[1]);
        assert!(!m.take_over(users[0]));
        assert!(!m.take_over(agents[0]), "launched agents keep their tab");
        assert!(m.take_over(agents[1]));
        assert_eq!(m.order(), vec![users[0], users[1], agents[1], agents[0]]);
        assert_eq!(m.get(agents[1]).unwrap().owner, TabOwner::User);
        assert_eq!(m.active_id(), Some(agents[1]));
        assert!(!m.take_over(agents[1]), "already the user's");
    }

    #[test]
    fn move_tab_clamps_to_own_group() {
        let (mut m, users, agents) = model_with_agents();
        assert!(m.move_tab(agents[0], 0));
        assert_eq!(m.order(), vec![users[0], users[1], agents[0], agents[1]]);
        assert!(m.move_tab(users[1], 99));
        assert_eq!(m.order(), vec![users[0], users[1], agents[0], agents[1]]);
        // user tab dragged right stays before agents
        assert!(m.move_tab(users[0], 1));
        assert_eq!(m.order(), vec![users[1], users[0], agents[0], agents[1]]);
    }

    #[test]
    fn global_ids_unique_across_models() {
        let (mut a, _, _) = model_with_agents();
        let (mut b, _, _) = model_with_agents();
        let x = a.open();
        let y = b.open();
        assert_ne!(x, y);
    }

    #[test]
    fn activate_unknown_rejected() {
        let mut m = model_with(1);
        let before = m.active_id();
        assert!(!m.activate(TabId(42)));
        assert_eq!(m.active_id(), before);
    }

    #[test]
    fn pins_only_user_http_non_lume_and_order_with_groups() {
        let mut m = TabModel::new();
        let a = http_tab(&mut m, "https://a.example/");
        let b = http_tab(&mut m, "https://b.example/");
        let blank = m.open();
        assert!(!m.pin(blank), "blank tab cannot be pinned");
        let mut lume = TabState::new(TabId(900));
        nav(&mut lume, "https://lume.example/");
        lume.lume_page = true;
        let mut m2 = TabModel::new();
        m2.restore(vec![lume], Some(TabId(900)), vec![]);
        assert!(!m2.pin(TabId(900)), "lume page cannot be pinned");

        let group = m.group_tab(b, "G", GroupColor::Red).unwrap();
        assert!(m.pin(a));
        assert!(m.pin(b));
        assert_eq!(m.order(), vec![a, b, blank]);
        assert!(m.get(a).unwrap().group.is_none());
        assert!(m.get(b).unwrap().group.is_none());
        assert!(m.groups().is_empty());
        assert_eq!(group, GroupId(1));
        assert!(!m.pin(a), "already pinned");
        let agent = m.open_background(1);
        assert!(!m.pin(agent));
        assert!(!m.group_tab(a, "X", GroupColor::Blue).is_some());
        assert!(m.unpin(a));
        assert_eq!(m.order(), vec![b, a, blank, agent]);
        assert!(m.get(a).unwrap().pin.is_none());
        assert!(!m.unpin(a));
        check_rules(&m);
    }

    #[test]
    fn groups_operations_and_in_place_rules() {
        let mut m = TabModel::new();
        let a = http_tab(&mut m, "https://a.example/");
        let b = http_tab(&mut m, "https://b.example/");
        let c = http_tab(&mut m, "https://c.example/");
        let d = http_tab(&mut m, "https://d.example/");
        assert!(m.group_tab(a, "  G\n1  ", GroupColor::Red).is_some());
        let g = m.groups()[0].clone();
        assert_eq!(g.name, "G1");
        assert_eq!(g.color, GroupColor::Red);
        assert!(!g.collapsed);
        assert_eq!(m.group_tabs(g.id), vec![a]);
        assert!(!m.edit_group(g.id, Some("   "), Some(GroupColor::Blue), None));
        assert_eq!(m.groups()[0].color, GroupColor::Red);
        assert!(m.edit_group(g.id, Some("Renamed"), Some(GroupColor::Blue), Some(true)));
        assert_eq!(m.groups()[0].name, "Renamed");
        assert_eq!(m.groups()[0].color, GroupColor::Blue);
        assert!(m.groups()[0].collapsed);
        assert!(!m.edit_group(GroupId(999), Some("x"), None, None));
        assert!(!m.edit_group(g.id, None, None, None));
        let mut m2 = TabModel::new();
        let a2 = http_tab(&mut m2, "https://a.example/");
        let b2 = http_tab(&mut m2, "https://b.example/");
        let c2 = http_tab(&mut m2, "https://c.example/");
        let d2 = http_tab(&mut m2, "https://d.example/");
        let g2 = m2.group_tab(a2, "G", GroupColor::Blue).unwrap();
        assert!(m2.move_to_group(b2, g2));
        assert_eq!(m2.group_tabs(g2), vec![a2, b2]);
        assert!(m2.move_to_group(c2, g2));
        assert_eq!(m2.group_tabs(g2), vec![a2, b2, c2]);
        assert!(m2.ungroup_tab(b2));
        assert_eq!(m2.order(), vec![a2, c2, b2, d2]);
        assert_eq!(m2.group_tabs(g2), vec![a2, c2]);
        assert!(!m2.ungroup_tab(b2));
        assert!(m2.dissolve_group(g2));
        assert!(m2.groups().is_empty());
        assert!(m2.tabs().iter().all(|t| t.group.is_none()));
        let mut m3 = TabModel::new();
        let x = http_tab(&mut m3, "https://x.example/");
        let y = http_tab(&mut m3, "https://y.example/");
        let z = http_tab(&mut m3, "https://z.example/");
        let gx = m3.group_tab(y, "Mid", GroupColor::Green).unwrap();
        assert_eq!(m3.order(), vec![x, y, z]);
        assert_eq!(m3.group_tabs(gx), vec![y]);
        let mut m4 = TabModel::new();
        let p = http_tab(&mut m4, "https://p.example/");
        let q = http_tab(&mut m4, "https://q.example/");
        let r = http_tab(&mut m4, "https://r.example/");
        let g4 = m4.group_tab(p, "First", GroupColor::Blue).unwrap();
        assert!(m4.move_to_group(q, g4));
        assert!(m4.move_to_group(r, g4));
        // Group tab in place on middle does not split the old group.
        let new_g = m4.group_tab(q, "New", GroupColor::Red).unwrap();
        assert_ne!(new_g, g4);
        assert_eq!(m4.group_tabs(g4), vec![p, r]);
        assert_eq!(m4.group_tabs(new_g), vec![q]);
        check_rules(&m4);
        let _ = (a, b, c, d);
        check_rules(&m3);
    }

    #[test]
    fn open_linked_from_group_and_pinned() {
        let mut m = TabModel::new();
        let a = http_tab(&mut m, "https://a.example/");
        let b = http_tab(&mut m, "https://b.example/");
        let c = http_tab(&mut m, "https://c.example/");
        let g = m.group_tab(a, "G", GroupColor::Blue).unwrap();
        assert!(m.move_to_group(b, g));
        let linked = m.open_linked(a).unwrap();
        assert_eq!(m.get(linked).unwrap().group, Some(g));
        assert_eq!(m.order(), vec![a, linked, b, c]);
        let linked2 = m.open_linked(b).unwrap();
        assert_eq!(m.get(linked2).unwrap().group, Some(g));
        assert_eq!(m.order(), vec![a, linked, b, linked2, c]);
        let p = http_tab(&mut m, "https://p.example/");
        assert!(m.pin(p));
        let from_pin = m.open_linked(p).unwrap();
        assert_eq!(m.order()[0], p);
        assert_eq!(m.order()[1], from_pin, "first after the pins");
        assert!(m.get(from_pin).unwrap().pin.is_none());
        assert!(m.get(from_pin).unwrap().group.is_none());
        check_rules(&m);
    }

    #[test]
    fn open_never_inside_pins_or_group() {
        let mut m = TabModel::new();
        let a = http_tab(&mut m, "https://a.example/");
        let b = http_tab(&mut m, "https://b.example/");
        let c = http_tab(&mut m, "https://c.example/");
        let g = m.group_tab(a, "G", GroupColor::Green).unwrap();
        assert!(m.move_to_group(b, g)); // [a, b] group, c normal
        assert!(m.pin(c)); // [c] pinned, [a,b] group
        m.activate(c);
        let n = m.open();
        assert_eq!(m.order(), vec![c, n, a, b]);
        assert!(m.get(n).unwrap().pin.is_none());
        let inside = m.open();
        // active n normal; n+1 is a (group G first) -> inserting before group is okay? Wait n index1, insert index2 before a -> not inside group
        assert!(m.get(inside).unwrap().group.is_none());
        check_rules(&m);
        m.activate(a);
        let inside_group = m.open();
        // Right after a (which is before b): between a and b -> put after group
        assert_eq!(m.get(inside_group).unwrap().group, None);
        check_rules(&m);
    }

    #[test]
    fn move_tab_clamps_to_pins_and_groups_join_or_leave() {
        let mut m = TabModel::new();
        let p = http_tab(&mut m, "https://p.example/");
        let a = http_tab(&mut m, "https://a.example/");
        let b = http_tab(&mut m, "https://b.example/");
        let c = http_tab(&mut m, "https://c.example/");
        assert!(m.pin(p));
        assert!(m.pin(a));
        let inner = http_tab(&mut m, "https://x.example/");
        let no1 = http_tab(&mut m, "https://n1.example/");
        let no2 = http_tab(&mut m, "https://n2.example/");
        let _ = (b, c, inner);
        // Pinned tabs reorder among themselves only.
        assert!(m.move_tab(a, 99));
        let order = m.order();
        assert_eq!(&order[..2], &[p, a]);
        assert!(m.move_tab(a, 0));
        assert_eq!(&m.order()[..2], &[a, p]);
        // Move non-pinned to 0 clamps after pins.
        let before_normals = m.order();
        let moved = before_normals.last().copied().unwrap();
        assert!(m.move_tab(moved, 0));
        let order = m.order();
        assert!(order[..2].contains(&a) && order[..2].contains(&p));
        assert!(m.get(moved).unwrap().pin.is_none());
        let _ = (no1, no2);

        // Grouping / join / leave.
        let mut m = TabModel::new();
        let a = http_tab(&mut m, "https://a.example/");
        let b = http_tab(&mut m, "https://b.example/");
        let c = http_tab(&mut m, "https://c.example/");
        let d = http_tab(&mut m, "https://d.example/");
        let e = http_tab(&mut m, "https://e.example/");
        let g = m.group_tab(b, "G", GroupColor::Blue).unwrap();
        assert!(m.move_to_group(c, g)); // [a, b, c], d, e
        assert!(m.move_tab(d, 2)); // insert between b,c -> join G
        assert_eq!(m.get(d).unwrap().group, Some(g));
        assert_eq!(m.group_tabs(g).len(), 3);
        check_rules(&m);
        // Move b out of group range -> leaves.
        let c_pos = m.index_of(c).unwrap();
        assert!(m.move_tab(b, c_pos + 4));
        assert!(m.get(b).unwrap().group.is_none());
        check_rules(&m);
        let _ = (a, e);
    }

    #[test]
    fn close_skips_sleeping_pinned_and_collapsed_groups_when_other_choice() {
        let mut m = TabModel::new();
        let p = http_tab(&mut m, "https://p.example/");
        assert!(m.pin(p));
        m.get_mut(p).unwrap().mark_sleeping();
        let a = http_tab(&mut m, "https://a.example/");
        let b = http_tab(&mut m, "https://b.example/");
        m.activate(a);
        assert_eq!(m.close(a), Some(Some(b)), "skips sleeping pinned");
        m.activate(b);
        assert_eq!(m.close(b), Some(Some(p)), "no other user, allows pinned");
        // Only pinned sleeping stays active if no other user tab.
        let mut m = TabModel::new();
        let p = http_tab(&mut m, "https://p.example/");
        assert!(m.pin(p));
        m.get_mut(p).unwrap().mark_sleeping();
        let x = http_tab(&mut m, "https://x.example/");
        m.activate(x);
        assert_eq!(m.close(x), Some(Some(p)));

        let mut m = TabModel::new();
        let a = http_tab(&mut m, "https://a.example/");
        let b = http_tab(&mut m, "https://b.example/");
        let c = http_tab(&mut m, "https://c.example/");
        let g = m.group_tab(b, "G", GroupColor::Green).unwrap();
        assert!(m.move_to_group(c, g));
        assert!(m.edit_group(g, None, None, Some(true)));
        m.activate(a);
        assert_eq!(m.close(a), Some(Some(b)), "only hidden group tabs remain");
        let mut m = TabModel::new();
        let b = http_tab(&mut m, "https://b.example/");
        let c = http_tab(&mut m, "https://c.example/");
        let g = m.group_tab(b, "G", GroupColor::Green).unwrap();
        assert!(m.move_to_group(c, g));
        assert!(m.edit_group(g, None, None, Some(true)));
        assert!(m.activate(b), "activating expands group");
        assert!(!m.groups()[0].collapsed);
        let mut m = TabModel::new();
        let a = http_tab(&mut m, "https://a.example/");
        let b = http_tab(&mut m, "https://b.example/");
        let c = http_tab(&mut m, "https://c.example/");
        let d = http_tab(&mut m, "https://d.example/");
        let g = m.group_tab(b, "G", GroupColor::Green).unwrap();
        assert!(m.move_to_group(c, g));
        assert!(m.edit_group(g, None, None, Some(true)));
        m.activate(d);
        assert_eq!(m.close(d), Some(Some(a)), "skips hidden group");
    }

    #[test]
    fn next_previous_and_shortcuts_skip_collapsed_groups() {
        let mut m = TabModel::new();
        let p = http_tab(&mut m, "https://p.example/");
        assert!(m.pin(p));
        let a = http_tab(&mut m, "https://a.example/");
        let b = http_tab(&mut m, "https://b.example/");
        let c = http_tab(&mut m, "https://c.example/");
        let g = m.group_tab(a, "G", GroupColor::Blue).unwrap();
        assert!(m.move_to_group(b, g));
        assert!(m.edit_group(g, None, None, Some(true)));
        // Visible: p, c (pinned counted; a,b hidden).
        assert_eq!(m.tab_for_index(1), Some(p));
        assert_eq!(m.tab_for_index(2), Some(c));
        assert_eq!(m.tab_for_index(3), None);
        m.activate(p);
        assert_eq!(m.activate_next(), Some(c));
        assert_eq!(m.activate_next(), Some(p));
        assert_eq!(m.activate_previous(), Some(c));
        check_rules(&m);
    }

    #[test]
    fn restore_repairs_rules_and_duplicates() {
        let mut a = TabState::new(TabId(1));
        nav(&mut a, "https://a.example/");
        let mut b = TabState::new(TabId(2));
        nav(&mut b, "https://b.example/");
        let mut c = TabState::new(TabId(3));
        nav(&mut c, "https://c.example/");
        let mut bad_pin = TabState::new(TabId(4));
        nav(&mut bad_pin, "file:///tmp/x");
        bad_pin.pin = Some(Pin {
            url: "file:///tmp/x".into(),
            title: "bad".into(),
            favicon: None,
        });
        let mut pinned_after = TabState::new(TabId(5));
        nav(&mut pinned_after, "https://p.example/");
        pinned_after.pin = Some(Pin {
            url: "https://p.example/".into(),
            title: "P".into(),
            favicon: None,
        });
        let mut unknown_group = TabState::new(TabId(6));
        nav(&mut unknown_group, "https://u.example/");
        unknown_group.group = Some(GroupId(99));
        let mut scattered1 = TabState::new(TabId(7));
        nav(&mut scattered1, "https://s1.example/");
        scattered1.group = Some(GroupId(1));
        let mut scattered2 = TabState::new(TabId(8));
        nav(&mut scattered2, "https://s2.example/");
        scattered2.group = Some(GroupId(1));
        let mut between = TabState::new(TabId(9));
        nav(&mut between, "https://z.example/");
        let mut agent = TabState::new(TabId(10));
        agent.owner = TabOwner::Agent(1);
        agent.pin = Some(Pin {
            url: "https://a.example/".into(),
            title: "x".into(),
            favicon: None,
        });
        agent.group = Some(GroupId(1));
        let dup = a.clone();
        let groups = vec![
            TabGroup {
                id: GroupId(1),
                name: "One".into(),
                color: GroupColor::Blue,
                collapsed: false,
            },
            TabGroup {
                id: GroupId(1),
                name: "Dup".into(),
                color: GroupColor::Red,
                collapsed: false,
            },
            TabGroup {
                id: GroupId(2),
                name: "Empty".into(),
                color: GroupColor::Green,
                collapsed: false,
            },
        ];
        let mut m = TabModel::new();
        m.restore(
            vec![
                a,
                scattered1,
                unknown_group,
                between,
                scattered2,
                pinned_after,
                bad_pin,
                b,
                c,
                agent,
                dup,
            ],
            Some(TabId(7)),
            groups,
        );
        check_rules(&m);
        assert_eq!(m.tabs()[0].id, TabId(5));
        assert!(m.get(TabId(4)).unwrap().pin.is_none());
        assert!(m.get(TabId(6)).unwrap().group.is_none());
        assert_eq!(m.group_tabs(GroupId(1)), vec![TabId(7), TabId(8)]);
        assert_eq!(m.groups().len(), 1);
        assert_eq!(m.groups()[0].name, "One");
        assert!(m.get(TabId(10)).unwrap().pin.is_none());
        assert_eq!(m.active_id(), Some(TabId(7)));
        // Duplicate group names/colors limited one; dup tab id skipped.
        assert_eq!(m.tabs().iter().filter(|t| t.id == TabId(1)).count(), 1);
    }

    #[test]
    fn property_random_operations_keep_rules() {
        fn next(state: &mut u64) -> u64 {
            *state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *state >> 33
        }
        let mut seed = 0x1234_5678_9abc_def0_u64;
        let mut m = TabModel::new();
        for _ in 0..3000 {
            let ids: Vec<TabId> = m.tabs().iter().map(|t| t.id).collect();
            let pick = |seed: &mut u64| -> Option<TabId> {
                if ids.is_empty() {
                    None
                } else {
                    Some(ids[(next(seed) as usize) % ids.len()])
                }
            };
            let groups = m.groups().to_vec();
            let gpick = |seed: &mut u64| -> Option<GroupId> {
                if groups.is_empty() {
                    None
                } else {
                    Some(groups[(next(seed) as usize) % groups.len()].id)
                }
            };
            match next(&mut seed) % 18 {
                0 => {
                    m.open();
                }
                1 => {
                    m.open_background(next(&mut seed) % 3);
                }
                2 => {
                    if let Some(id) = pick(&mut seed) {
                        m.open_linked(id);
                    }
                }
                3 => {
                    if let Some(id) = pick(&mut seed) {
                        m.pin(id);
                    }
                }
                4 => {
                    if let Some(id) = pick(&mut seed) {
                        m.unpin(id);
                    }
                }
                5 => {
                    if let Some(id) = pick(&mut seed) {
                        let name = if next(&mut seed).is_multiple_of(5) {
                            "  "
                        } else {
                            "Group"
                        };
                        let color = match next(&mut seed) % 8 {
                            0 => GroupColor::Blue,
                            1 => GroupColor::Green,
                            2 => GroupColor::Yellow,
                            3 => GroupColor::Orange,
                            4 => GroupColor::Red,
                            5 => GroupColor::Pink,
                            6 => GroupColor::Purple,
                            _ => GroupColor::Gray,
                        };
                        m.group_tab(id, name, color);
                    }
                }
                6 => {
                    if let (Some(id), Some(g)) = (pick(&mut seed), gpick(&mut seed)) {
                        m.move_to_group(id, g);
                    }
                }
                7 => {
                    if let Some(id) = pick(&mut seed) {
                        m.ungroup_tab(id);
                    }
                }
                8 => {
                    if let Some(g) = gpick(&mut seed) {
                        m.dissolve_group(g);
                    }
                }
                9 => {
                    if let Some(g) = gpick(&mut seed) {
                        m.edit_group(
                            g,
                            Some("E"),
                            Some(GroupColor::Orange),
                            Some(next(&mut seed).is_multiple_of(2)),
                        );
                    }
                }
                10 => {
                    if let Some(id) = pick(&mut seed) {
                        m.move_tab(id, (next(&mut seed) % 30) as usize);
                    }
                }
                11 => {
                    if let Some(id) = pick(&mut seed) {
                        m.close(id);
                    }
                }
                12 => {
                    if let Some(id) = pick(&mut seed) {
                        m.take_over(id);
                    }
                }
                13 => {
                    if let Some(id) = pick(&mut seed) {
                        m.activate(id);
                    }
                }
                14 => {
                    m.activate_next();
                }
                15 => {
                    m.activate_previous();
                }
                16 => {
                    if let Some(id) = pick(&mut seed)
                        && let Some(t) = m.get_mut(id)
                    {
                        t.mark_sleeping();
                    }
                }
                17 => {
                    if let Some(id) = pick(&mut seed) {
                        let _ = m.open(); // keep active valid
                        let _ = id;
                    }
                }
                _ => {}
            }
            check_rules(&m);
        }
    }
    #[test]
    fn close_active_pinned_skips_other_sleeping_pinned_when_normal_exists() {
        let mut m = TabModel::new();
        let p1 = http_tab(&mut m, "https://p1.example/");
        let p2 = http_tab(&mut m, "https://p2.example/");
        let a = http_tab(&mut m, "https://a.example/");
        assert!(m.pin(p1));
        assert!(m.pin(p2));
        m.get_mut(p1).unwrap().mark_sleeping();
        m.get_mut(p2).unwrap().mark_sleeping();
        m.activate(p1);
        assert_eq!(m.order(), vec![p1, p2, a]);
        assert_eq!(m.close(p1), Some(Some(a)));
        assert_eq!(m.active_id(), Some(a));
        check_rules(&m);
    }

    #[test]
    fn close_pinned_really_removes() {
        let mut m = TabModel::new();
        let p = http_tab(&mut m, "https://p.example/");
        let x = http_tab(&mut m, "https://x.example/");
        assert!(m.pin(p));
        m.activate(p);
        assert_eq!(m.close(p), Some(Some(x)));
        assert!(m.get(p).is_none());
        assert_eq!(m.order(), vec![x]);
        check_rules(&m);
    }

    #[test]
    fn group_colour_serde_is_snake_case_with_blue_default() {
        assert_eq!(GroupColor::default(), GroupColor::Blue);
        let _ = GroupColor::Gray;
        assert_eq!(
            serde_json::to_string(&GroupColor::Blue).unwrap(),
            "\"blue\""
        );
        assert_eq!(
            serde_json::from_str::<GroupColor>("\"purple\"").unwrap(),
            GroupColor::Purple
        );
    }
}
