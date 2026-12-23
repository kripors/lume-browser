//! Pure tab order/selection model (no wry/tao types).
//! TabId allocation is monotonic and order is explicit: Plan 03 session
//! rows persist both, so ids must never be reused within a run.

use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::zoom::ACTUAL_SIZE;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TabId(pub u64);

impl std::fmt::Display for TabId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TabState {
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
}

impl TabState {
    pub fn new(id: TabId) -> Self {
        Self {
            id,
            url: String::new(),
            title: "New Tab".into(),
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
}

#[derive(Debug, Default)]
pub struct TabModel {
    tabs: Vec<TabState>,
    active: Option<TabId>,
    next_id: u64,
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

    /// Opens a tab immediately right of the active tab (or at the end when
    /// none is active) and activates it.
    pub fn open(&mut self) -> TabId {
        let id = TabId(self.next_id.max(1));
        self.next_id = id.0 + 1;
        let state = TabState::new(id);
        match self.active.and_then(|a| self.index_of(a)) {
            Some(i) => self.tabs.insert(i + 1, state),
            None => self.tabs.push(state),
        }
        self.active = Some(id);
        id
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
            // The tab that slid into idx, else the new last tab.
            Some(self.tabs[idx.min(self.tabs.len() - 1)].id)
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
        self.next_id = tabs.iter().map(|t| t.id.0).max().map_or(1, |m| m + 1);
        self.tabs = tabs;
        self.active = active.filter(|id| self.index_of(*id).is_some());
    }

    pub fn move_tab(&mut self, id: TabId, new_index: usize) -> bool {
        let Some(from) = self.index_of(id) else {
            return false;
        };
        let to = new_index.min(self.tabs.len() - 1);
        let tab = self.tabs.remove(from);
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

    #[test]
    fn activate_unknown_rejected() {
        let mut m = model_with(1);
        let before = m.active_id();
        assert!(!m.activate(TabId(42)));
        assert_eq!(m.active_id(), before);
    }
}
