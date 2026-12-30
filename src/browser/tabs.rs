//! Pure tab order/selection model (no wry/tao types).
//! TabId allocation is monotonic and order is explicit: Plan 03 session
//! rows persist both, so ids must never be reused within a run.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::address::is_secure;
use super::zoom::ACTUAL_SIZE;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TabId(pub u64);

impl std::fmt::Display for TabId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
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

#[derive(Debug, Default)]
pub struct TabModel {
    tabs: Vec<TabState>,
    active: Option<TabId>,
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

    /// End-of-user-group insert position (before the first agent tab).
    fn end_of_user_group(&self) -> usize {
        self.tabs
            .iter()
            .position(|t| !t.owner.is_user())
            .unwrap_or(self.tabs.len())
    }

    /// Opens a USER tab and activates it. Legacy rule (01-UI-SPEC:193):
    /// immediately right of the active tab when it is a USER tab; only
    /// when the active tab is an AGENT tab, at the end of the user group.
    pub fn open(&mut self) -> TabId {
        let id = alloc_tab_id();
        let state = TabState::new(id);
        let active_is_user = self
            .active_tab()
            .map(|t| t.owner.is_user())
            .unwrap_or(false);
        if active_is_user {
            let i = self.index_of(self.active.unwrap()).unwrap();
            self.tabs.insert(i + 1, state);
        } else if self.active.is_some() {
            // Active is an agent tab: stay inside the user group.
            let pos = self.end_of_user_group();
            self.tabs.insert(pos, state);
        } else {
            self.tabs.push(state);
        }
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

    /// Tab opened by a page (`target=_blank`, `window.open`): right of its
    /// opener, with the opener's owner, so each group stays together. Not
    /// activated.
    pub fn open_linked(&mut self, opener: TabId) -> Option<TabId> {
        let at = self.index_of(opener)?;
        let id = alloc_tab_id();
        let mut state = TabState::new(id);
        state.owner = self.tabs[at].owner;
        state.external = self.tabs[at].external;
        self.tabs.insert(at + 1, state);
        Some(id)
    }

    /// D-11: an external agent's tab the user acts in becomes a user tab,
    /// at the end of the user group. False for every other tab.
    pub fn take_over(&mut self, id: TabId) -> bool {
        let Some(from) = self.index_of(id).filter(|i| self.tabs[*i].external) else {
            return false;
        };
        let mut tab = self.tabs.remove(from);
        tab.owner = TabOwner::User;
        tab.external = false;
        let to = self.end_of_user_group();
        self.tabs.insert(to, tab);
        true
    }

    /// Removes a tab. Returns the newly active tab when the closed tab was
    /// active (its right neighbour, else its left one), `None` otherwise.
    /// Ids of remaining tabs are unchanged.
    pub fn close(&mut self, id: TabId) -> Option<Option<TabId>> {
        let idx = self.index_of(id)?;
        let was_active = self.active == Some(id);
        self.tabs.remove(idx);
        if !was_active {
            return Some(None);
        }
        let next = if self.tabs.is_empty() {
            None
        } else {
            // Neighbor rule (right, else left), but never land on an
            // agent tab unbidden: prefer the nearest remaining USER tab.
            let candidate = self.tabs[idx.min(self.tabs.len() - 1)].id;
            let candidate_is_agent = !self.tabs[idx.min(self.tabs.len() - 1)].owner.is_user();
            if candidate_is_agent {
                self.tabs[idx..]
                    .iter()
                    .find(|t| t.owner.is_user())
                    .map(|t| t.id)
                    .or_else(|| {
                        self.tabs[..idx]
                            .iter()
                            .rev()
                            .find(|t| t.owner.is_user())
                            .map(|t| t.id)
                    })
            } else {
                Some(candidate)
            }
        };
        self.active = next;
        Some(next)
    }

    /// True only when the model has emptied: closing the last tab closes
    /// the window (UI-SPEC E1 empty state is unreachable).
    pub fn should_close_window(&self) -> bool {
        self.tabs.is_empty()
    }

    pub fn activate(&mut self, id: TabId) -> bool {
        if self.index_of(id).is_some() {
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
        } else {
            false
        }
    }

    /// Session restore (SHELL-05): replace contents wholesale, keeping ids
    /// monotonic (next allocation is past the largest restored id).
    pub fn restore(&mut self, tabs: Vec<TabState>, active: Option<TabId>) {
        if let Some(max) = tabs.iter().map(|t| t.id.0).max() {
            NEXT_TAB_ID.fetch_max(max + 1, Ordering::Relaxed);
        }
        self.tabs = tabs;
        self.active = active.filter(|id| self.index_of(*id).is_some());
    }

    pub fn move_tab(&mut self, id: TabId, new_index: usize) -> bool {
        let Some(from) = self.index_of(id) else {
            return false;
        };
        let tab = self.tabs.remove(from);
        // Clamp to the dragged tab's own group (users before agents).
        let (lo, hi) = if tab.owner.is_user() {
            let end = self
                .tabs
                .iter()
                .rposition(|t| t.owner.is_user())
                .map(|i| i + 1)
                .unwrap_or(0);
            (0, end)
        } else {
            let start = self
                .tabs
                .iter()
                .position(|t| !t.owner.is_user())
                .unwrap_or(self.tabs.len());
            (start, self.tabs.len())
        };
        let to = new_index.clamp(lo, hi);
        self.tabs.insert(to, tab);
        true
    }

    /// ⌘1…⌘9 mapping: 1-based, and ⌘9 means the last tab when more than
    /// nine tabs exist (Chrome convention, UI-SPEC).
    pub fn tab_for_index(&self, n: usize) -> Option<TabId> {
        if n == 9 && self.tabs.len() > 9 {
            return self.tabs.last().map(|t| t.id);
        }
        let one_based = n.checked_sub(1)?;
        self.tabs.get(one_based).map(|t| t.id)
    }

    pub fn activate_next(&mut self) -> Option<TabId> {
        let idx = self.index_of(self.active?)?;
        let next = self.tabs[(idx + 1) % self.tabs.len()].id;
        self.active = Some(next);
        Some(next)
    }

    pub fn activate_previous(&mut self) -> Option<TabId> {
        let idx = self.index_of(self.active?)?;
        let prev = self.tabs[(idx + self.tabs.len() - 1) % self.tabs.len()].id;
        self.active = Some(prev);
        Some(prev)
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
}
