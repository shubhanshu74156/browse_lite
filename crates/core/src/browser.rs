//! `BrowserCore`: applies events to the tab model and emits engine commands.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::commands::EngineCommand;
use crate::error::CoreError;
use crate::events::Event;
use crate::ids::{SpaceId, TabId};
use crate::policy::MemoryPolicy;
use crate::pool::{self, Limits};
use crate::space::Space;
use crate::tab::{Tab, TabState};

/// Result of handling one event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Execute these in order.
    pub commands: Vec<EngineCommand>,
    /// Set for `Event::OpenTab`.
    pub opened_tab: Option<TabId>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PoolStats {
    pub total: usize,
    pub live: usize,
    pub suspended: usize,
    pub discarded: usize,
    /// Sum of reported memory of tabs that hold a view.
    pub reported_kb: u64,
}

pub struct BrowserCore {
    policy: MemoryPolicy,
    tabs: BTreeMap<TabId, Tab>,
    /// Display order of tabs (all spaces interleaved).
    order: Vec<TabId>,
    spaces: Vec<Space>,
    active: Option<TabId>,
    foreground: bool,
    next_tab: u64,
    next_space: u64,
}

impl BrowserCore {
    pub fn new(policy: MemoryPolicy) -> Self {
        let mut core = Self {
            policy: policy.normalized(),
            tabs: BTreeMap::new(),
            order: Vec::new(),
            spaces: Vec::new(),
            active: None,
            foreground: true,
            next_tab: 1,
            next_space: 1,
        };
        core.create_space("Default");
        core
    }

    // ----- queries -----

    pub fn policy(&self) -> &MemoryPolicy {
        &self.policy
    }

    /// Tabs in display order.
    pub fn tabs(&self) -> impl Iterator<Item = &Tab> {
        self.order.iter().filter_map(|id| self.tabs.get(id))
    }

    pub fn tab(&self, id: TabId) -> Option<&Tab> {
        self.tabs.get(&id)
    }

    pub fn active_tab(&self) -> Option<TabId> {
        self.active
    }

    pub fn is_foreground(&self) -> bool {
        self.foreground
    }

    pub fn spaces(&self) -> &[Space] {
        &self.spaces
    }

    pub fn stats(&self) -> PoolStats {
        let mut s = PoolStats {
            total: self.tabs.len(),
            ..PoolStats::default()
        };
        for t in self.tabs.values() {
            match t.state {
                TabState::Live => s.live += 1,
                TabState::Suspended => s.suspended += 1,
                TabState::Discarded => s.discarded += 1,
            }
            if t.state.has_view() {
                s.reported_kb += t.reported_mem_kb.unwrap_or(0);
            }
        }
        s
    }

    // ----- mutations outside the event stream -----

    pub fn create_space(&mut self, name: impl Into<String>) -> SpaceId {
        let id = SpaceId(self.next_space);
        self.next_space += 1;
        let order = self.spaces.len() as u32;
        self.spaces.push(Space {
            id,
            name: name.into(),
            icon: None,
            order,
        });
        id
    }

    pub fn rename_space(&mut self, id: SpaceId, name: impl Into<String>) -> Result<(), CoreError> {
        let space = self
            .spaces
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or(CoreError::UnknownSpace(id))?;
        space.name = name.into();
        Ok(())
    }

    /// Removes a space and closes its tabs. The last space cannot be removed.
    pub fn remove_space(&mut self, id: SpaceId, now: i64) -> Result<Vec<EngineCommand>, CoreError> {
        self.require_space(id)?;
        if self.spaces.len() == 1 {
            return Err(CoreError::LastSpace);
        }
        let mut cmds = Vec::new();
        // Show a tab of another space first, so closing these doesn't load each in turn.
        let (doomed, kept): (Vec<TabId>, Vec<TabId>) =
            self.order.iter().partition(|t| self.tabs[t].space_id == id);
        if self.active.is_some_and(|a| doomed.contains(&a))
            && let Some(other) = kept.first()
        {
            self.activate(*other, now, &mut cmds);
        }
        for t in doomed {
            self.close(t, now, &mut cmds);
        }
        self.spaces.retain(|s| s.id != id);
        for (i, s) in self.spaces.iter_mut().enumerate() {
            s.order = i as u32;
        }
        self.enforce(now, &Limits::from_policy(&self.policy), &mut cmds);
        Ok(cmds)
    }

    /// Replaces the policy and re-applies it.
    pub fn set_policy(&mut self, policy: MemoryPolicy, now: i64) -> Vec<EngineCommand> {
        self.policy = policy.normalized();
        let mut cmds = Vec::new();
        self.enforce(now, &Limits::from_policy(&self.policy), &mut cmds);
        cmds
    }

    // ----- event handling -----

    pub fn handle(&mut self, event: Event) -> Result<Outcome, CoreError> {
        self.handle_at(event, unix_now())
    }

    /// Like [`handle`](Self::handle) with an explicit clock (Unix seconds).
    pub fn handle_at(&mut self, event: Event, now: i64) -> Result<Outcome, CoreError> {
        let mut out = Outcome::default();
        let mut limits = Limits::from_policy(&self.policy);
        let cmds = &mut out.commands;

        match event {
            Event::OpenTab {
                url,
                space,
                background,
            } => {
                let space = match space {
                    Some(s) => {
                        self.require_space(s)?;
                        s
                    }
                    None => self
                        .active
                        .and_then(|a| self.tabs.get(&a))
                        .map_or(self.spaces[0].id, |t| t.space_id),
                };
                let id = TabId(self.next_tab);
                self.next_tab += 1;
                let pos = self
                    .active
                    .and_then(|a| self.order.iter().position(|x| *x == a))
                    .map_or(self.order.len(), |p| p + 1);
                self.order.insert(pos, id);
                self.tabs.insert(id, Tab::new(id, space, url, now));
                out.opened_tab = Some(id);

                // The first tab is always shown, even if asked for in the background.
                if !background || self.active.is_none() {
                    self.activate(id, now, cmds);
                } else if !self.policy.lazy_background_tabs && self.foreground {
                    let t = self.tabs.get_mut(&id).expect("just inserted");
                    bring_live(t, cmds);
                    t.low_memory = true;
                    cmds.push(EngineCommand::SetLowMemoryMode { id, on: true });
                }
            }
            Event::CloseTab { id } => {
                self.require_tab(id)?;
                self.close(id, now, cmds);
            }
            Event::ActivateTab { id } => {
                self.require_tab(id)?;
                self.activate(id, now, cmds);
            }
            Event::PinTab { id, pinned } => {
                self.tab_mut(id)?.pinned = pinned;
            }
            Event::MoveTab { id, space } => {
                self.require_space(space)?;
                self.tab_mut(id)?.space_id = space;
            }
            Event::ReorderTab { id, index } => {
                self.require_tab(id)?;
                let from = self
                    .order
                    .iter()
                    .position(|x| *x == id)
                    .expect("order mirrors tabs");
                self.order.remove(from);
                self.order.insert(index.min(self.order.len()), id);
            }
            Event::PageUpdated {
                id,
                url,
                title,
                favicon_url,
            } => {
                if let Some(t) = self.tabs.get_mut(&id) {
                    if let Some(u) = url {
                        t.url = u;
                    }
                    if let Some(ti) = title {
                        t.title = ti;
                    }
                    if favicon_url.is_some() {
                        t.favicon_url = favicon_url;
                    }
                }
            }
            Event::MediaStateChanged { id, playing } => {
                if let Some(t) = self.tabs.get_mut(&id) {
                    t.flags.playing_media = playing;
                }
            }
            Event::FormDirty { id, dirty } => {
                if let Some(t) = self.tabs.get_mut(&id) {
                    t.flags.form_dirty = dirty;
                }
            }
            Event::DownloadStateChanged { id, active } => {
                if let Some(t) = self.tabs.get_mut(&id) {
                    t.flags.downloading = active;
                }
            }
            Event::ViewDestroyed {
                id,
                saved_state,
                snapshot_path,
            } => {
                if let Some(t) = self.tabs.get_mut(&id) {
                    if t.awaiting_state {
                        t.awaiting_state = false;
                        // If the tab was re-opened before the reply arrived the state is stale.
                        if t.state == TabState::Discarded {
                            t.saved_state = saved_state;
                        }
                    }
                    if snapshot_path.is_some() {
                        t.snapshot_path = snapshot_path;
                    }
                }
            }
            Event::MemoryReport { id, kb } => {
                if let Some(t) = self.tabs.get_mut(&id) {
                    t.reported_mem_kb = Some(kb);
                }
            }
            Event::MemoryPressure { level } => {
                limits = Limits::for_pressure(&self.policy, level);
            }
            Event::AppBackgrounded => {
                self.foreground = false;
                for t in self.tabs.values_mut() {
                    let keep = self.policy.protect_media && t.flags.playing_media;
                    if t.state == TabState::Live && !keep {
                        t.state = TabState::Suspended;
                        cmds.push(EngineCommand::SuspendView { id: t.id });
                    }
                }
            }
            Event::AppForegrounded => {
                self.foreground = true;
                if let Some(id) = self.active {
                    self.activate(id, now, cmds);
                }
            }
            Event::Tick => {}
        }

        self.enforce(now, &limits, &mut out.commands);
        Ok(out)
    }

    fn activate(&mut self, id: TabId, now: i64, cmds: &mut Vec<EngineCommand>) {
        if let Some(prev) = self.active.filter(|p| *p != id)
            && let Some(p) = self.tabs.get_mut(&prev)
        {
            p.last_active_at = now;
            if p.state == TabState::Live && !p.low_memory {
                p.low_memory = true;
                cmds.push(EngineCommand::SetLowMemoryMode { id: prev, on: true });
            }
        }
        self.active = Some(id);
        let t = self.tabs.get_mut(&id).expect("caller checked id");
        t.last_active_at = now;
        if self.foreground {
            bring_live(t, cmds);
            if t.low_memory {
                t.low_memory = false;
                cmds.push(EngineCommand::SetLowMemoryMode { id, on: false });
            }
            cmds.push(EngineCommand::ShowView { id });
        }
    }

    fn close(&mut self, id: TabId, now: i64, cmds: &mut Vec<EngineCommand>) {
        let tab = self.tabs.remove(&id).expect("caller checked id");
        if tab.state.has_view() {
            cmds.push(EngineCommand::DestroyView {
                id,
                capture_state: false,
                capture_snapshot: false,
            });
        }
        let pos = self
            .order
            .iter()
            .position(|x| *x == id)
            .expect("order mirrors tabs");
        self.order.remove(pos);
        if self.active == Some(id) {
            self.active = None;
            if let Some(next) = self.neighbor(pos, tab.space_id) {
                self.activate(next, now, cmds);
            }
        }
    }

    /// Tab to show after closing the one at `pos`: prefer the same space, next then previous.
    fn neighbor(&self, pos: usize, space: SpaceId) -> Option<TabId> {
        let same_space = |id: &&TabId| self.tabs.get(*id).is_some_and(|t| t.space_id == space);
        self.order[pos..]
            .iter()
            .find(same_space)
            .or_else(|| self.order[..pos].iter().rev().find(same_space))
            .or_else(|| self.order.get(pos).or_else(|| self.order.last()))
            .copied()
    }

    fn enforce(&mut self, now: i64, limits: &Limits, cmds: &mut Vec<EngineCommand>) {
        let transitions = pool::plan(self.tabs.values(), self.active, &self.policy, limits, now);
        for tr in transitions {
            let t = self
                .tabs
                .get_mut(&tr.id)
                .expect("planned from existing tabs");
            match tr.to {
                TabState::Suspended => cmds.push(EngineCommand::SuspendView { id: tr.id }),
                TabState::Discarded => {
                    cmds.push(EngineCommand::DestroyView {
                        id: tr.id,
                        capture_state: true,
                        capture_snapshot: true,
                    });
                    t.awaiting_state = true;
                    t.saved_state = None;
                    t.low_memory = false;
                }
                TabState::Live => unreachable!("the pool only demotes"),
            }
            t.state = tr.to;
        }
    }

    fn require_tab(&self, id: TabId) -> Result<(), CoreError> {
        self.tabs
            .contains_key(&id)
            .then_some(())
            .ok_or(CoreError::UnknownTab(id))
    }

    fn tab_mut(&mut self, id: TabId) -> Result<&mut Tab, CoreError> {
        self.tabs.get_mut(&id).ok_or(CoreError::UnknownTab(id))
    }

    fn require_space(&self, id: SpaceId) -> Result<(), CoreError> {
        self.spaces
            .iter()
            .any(|s| s.id == id)
            .then_some(())
            .ok_or(CoreError::UnknownSpace(id))
    }

    /// Checks the pool's guarantees. Cheap; meant for tests, the simulator and debug builds.
    pub fn check_invariants(&self) -> Result<(), String> {
        if self.order.len() != self.tabs.len()
            || self.order.iter().any(|id| !self.tabs.contains_key(id))
        {
            return Err("display order out of sync with tab map".into());
        }
        for t in self.tabs.values() {
            if !self.spaces.iter().any(|s| s.id == t.space_id) {
                return Err(format!("{} is in unknown {}", t.id, t.space_id));
            }
        }
        let active = match self.active {
            Some(a) => Some(
                self.tabs
                    .get(&a)
                    .ok_or(format!("active {a} does not exist"))?,
            ),
            None if !self.tabs.is_empty() && self.foreground => {
                return Err("tabs exist but none is active".into());
            }
            None => None,
        };
        if self.foreground
            && let Some(a) = active
            && a.state != TabState::Live
        {
            return Err(format!("active {} is {:?}, expected Live", a.id, a.state));
        }

        let limits = Limits::from_policy(&self.policy);
        let bg = || self.tabs.values().filter(|t| Some(t.id) != self.active);
        let protected = |t: &&Tab| pool::is_protected(t, &self.policy, &limits);
        let count = |s: TabState| bg().filter(|t| t.state == s).count();
        let count_protected = |s: TabState| bg().filter(|t| t.state == s).filter(protected).count();

        let active_live = active.is_some_and(|a| a.state == TabState::Live);
        let allowed_live = (limits.max_live as usize).saturating_sub(usize::from(active_live));
        let live = count(TabState::Live);
        if live > allowed_live.max(count_protected(TabState::Live)) {
            return Err(format!(
                "{live} live background tabs, allowed {allowed_live}"
            ));
        }
        let suspended = count(TabState::Suspended);
        if suspended > (limits.max_suspended as usize).max(count_protected(TabState::Suspended)) {
            return Err(format!(
                "{suspended} suspended tabs, allowed {}",
                limits.max_suspended
            ));
        }
        Ok(())
    }
}

fn bring_live(t: &mut Tab, cmds: &mut Vec<EngineCommand>) {
    match t.state {
        TabState::Live => {}
        TabState::Suspended => cmds.push(EngineCommand::ResumeView { id: t.id }),
        TabState::Discarded => cmds.push(EngineCommand::CreateView {
            id: t.id,
            url: t.url.clone(),
            restore_state: t.saved_state.take(),
        }),
    }
    t.state = TabState::Live;
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::MemoryPressureLevel;
    use EngineCommand::*;

    fn open(core: &mut BrowserCore, url: &str, now: i64) -> (TabId, Vec<EngineCommand>) {
        let out = core
            .handle_at(
                Event::OpenTab {
                    url: url.into(),
                    space: None,
                    background: false,
                },
                now,
            )
            .unwrap();
        (out.opened_tab.unwrap(), out.commands)
    }

    fn ack(core: &mut BrowserCore, id: TabId, now: i64) {
        core.handle_at(
            Event::ViewDestroyed {
                id,
                saved_state: Some(vec![id.0 as u8]),
                snapshot_path: None,
            },
            now,
        )
        .unwrap();
    }

    #[test]
    fn opening_beyond_cap_discards_oldest_on_mobile() {
        let mut core = BrowserCore::new(MemoryPolicy::mobile()); // max_live 3, max_suspended 0
        let ids: Vec<_> = (0..3)
            .map(|i| open(&mut core, "https://a.test", i).0)
            .collect();
        let (_, cmds) = open(&mut core, "https://b.test", 10);
        assert!(cmds.contains(&DestroyView {
            id: ids[0],
            capture_state: true,
            capture_snapshot: true
        }));
        assert_eq!(
            core.stats(),
            PoolStats {
                total: 4,
                live: 3,
                suspended: 0,
                discarded: 1,
                reported_kb: 0
            }
        );
        core.check_invariants().unwrap();
    }

    #[test]
    fn desktop_suspends_before_discarding() {
        let policy = MemoryPolicy {
            max_live: 2,
            max_suspended: 1,
            ..MemoryPolicy::desktop()
        };
        let mut core = BrowserCore::new(policy);
        let a = open(&mut core, "https://a.test", 0).0;
        let b = open(&mut core, "https://b.test", 1).0;
        let (_, cmds) = open(&mut core, "https://c.test", 2);
        assert!(cmds.contains(&SuspendView { id: a }));
        let (_, cmds) = open(&mut core, "https://d.test", 3);
        assert!(cmds.contains(&SuspendView { id: b }));
        assert!(cmds.contains(&DestroyView {
            id: a,
            capture_state: true,
            capture_snapshot: true
        }));
        core.check_invariants().unwrap();
    }

    #[test]
    fn reactivating_discarded_tab_restores_saved_state() {
        let mut core = BrowserCore::new(MemoryPolicy {
            max_live: 1,
            ..MemoryPolicy::mobile()
        });
        let a = open(&mut core, "https://a.test", 0).0;
        open(&mut core, "https://b.test", 1);
        ack(&mut core, a, 2);
        let out = core.handle_at(Event::ActivateTab { id: a }, 3).unwrap();
        assert!(out.commands.contains(&CreateView {
            id: a,
            url: "https://a.test".into(),
            restore_state: Some(vec![a.0 as u8])
        }));
        assert!(out.commands.contains(&ShowView { id: a }));
        core.check_invariants().unwrap();
    }

    #[test]
    fn background_tabs_are_lazy() {
        let mut core = BrowserCore::new(MemoryPolicy::mobile());
        open(&mut core, "https://a.test", 0);
        let out = core
            .handle_at(
                Event::OpenTab {
                    url: "https://b.test".into(),
                    space: None,
                    background: true,
                },
                1,
            )
            .unwrap();
        assert!(out.commands.is_empty());
        assert_eq!(
            core.tab(out.opened_tab.unwrap()).unwrap().state,
            TabState::Discarded
        );
    }

    #[test]
    fn closing_active_tab_activates_neighbor() {
        let mut core = BrowserCore::new(MemoryPolicy::desktop());
        let a = open(&mut core, "https://a.test", 0).0;
        let b = open(&mut core, "https://b.test", 1).0;
        let out = core.handle_at(Event::CloseTab { id: b }, 2).unwrap();
        assert_eq!(
            out.commands[0],
            DestroyView {
                id: b,
                capture_state: false,
                capture_snapshot: false
            }
        );
        assert!(out.commands.contains(&ShowView { id: a }));
        assert_eq!(core.active_tab(), Some(a));
        core.check_invariants().unwrap();
    }

    #[test]
    fn critical_pressure_keeps_only_active_and_media() {
        let mut core = BrowserCore::new(MemoryPolicy::desktop());
        let music = open(&mut core, "https://music.test", 0).0;
        core.handle_at(
            Event::MediaStateChanged {
                id: music,
                playing: true,
            },
            0,
        )
        .unwrap();
        for i in 1..5 {
            open(&mut core, "https://x.test", i);
        }
        core.handle_at(
            Event::MemoryPressure {
                level: MemoryPressureLevel::Critical,
            },
            10,
        )
        .unwrap();
        let s = core.stats();
        assert_eq!((s.live, s.suspended), (2, 0));
        assert_eq!(core.tab(music).unwrap().state, TabState::Live);
        core.check_invariants().unwrap();
    }

    #[test]
    fn downloading_tab_survives_critical_pressure_and_caps() {
        let mut core = BrowserCore::new(MemoryPolicy::mobile());
        let dl = open(&mut core, "https://files.test", 0).0;
        let active = |active| Event::DownloadStateChanged { id: dl, active };
        core.handle_at(active(true), 0).unwrap();
        for i in 1..6 {
            open(&mut core, "https://x.test", i);
        }
        let critical = Event::MemoryPressure {
            level: MemoryPressureLevel::Critical,
        };
        core.handle_at(critical.clone(), 10).unwrap();
        assert_eq!(core.tab(dl).unwrap().state, TabState::Live);
        core.check_invariants().unwrap();

        // Once the download ends the tab is an ordinary background tab again.
        core.handle_at(active(false), 11).unwrap();
        core.handle_at(critical, 12).unwrap();
        assert_eq!(core.tab(dl).unwrap().state, TabState::Discarded);
        core.check_invariants().unwrap();
    }

    #[test]
    fn reorder_moves_tab_in_display_order() {
        let mut core = BrowserCore::new(MemoryPolicy::desktop());
        let ids: Vec<TabId> = (0..4)
            .map(|i| {
                core.handle_at(
                    Event::OpenTab {
                        url: format!("https://{i}.test"),
                        space: None,
                        background: true,
                    },
                    i,
                )
                .unwrap()
                .opened_tab
                .unwrap()
            })
            .collect();
        let order = |core: &BrowserCore| core.tabs().map(|t| t.id).collect::<Vec<_>>();
        // Background tabs open right after the active (first) tab.
        assert_eq!(order(&core), vec![ids[0], ids[3], ids[2], ids[1]]);
        core.handle(Event::ReorderTab {
            id: ids[0],
            index: 99,
        })
        .unwrap();
        assert_eq!(order(&core), vec![ids[3], ids[2], ids[1], ids[0]]);
        core.handle(Event::ReorderTab {
            id: ids[1],
            index: 0,
        })
        .unwrap();
        assert_eq!(order(&core), vec![ids[1], ids[3], ids[2], ids[0]]);
        assert_eq!(
            core.handle(Event::ReorderTab {
                id: TabId(99),
                index: 0
            }),
            Err(CoreError::UnknownTab(TabId(99)))
        );
        core.check_invariants().unwrap();
    }

    #[test]
    fn tick_suspends_idle_tabs() {
        let policy = MemoryPolicy::desktop();
        let mut core = BrowserCore::new(policy.clone());
        let a = open(&mut core, "https://a.test", 0).0;
        open(&mut core, "https://b.test", 0);
        let out = core
            .handle_at(Event::Tick, policy.suspend_after_secs as i64)
            .unwrap();
        assert_eq!(out.commands, vec![SuspendView { id: a }]);
    }

    #[test]
    fn background_and_foreground_round_trip() {
        let mut core = BrowserCore::new(MemoryPolicy::mobile());
        let a = open(&mut core, "https://a.test", 0).0;
        let b = open(&mut core, "https://b.test", 1).0;
        let out = core.handle_at(Event::AppBackgrounded, 2).unwrap();
        assert!(out.commands.contains(&SuspendView { id: b }));
        // mobile keeps no suspended background tabs
        assert!(out.commands.contains(&DestroyView {
            id: a,
            capture_state: true,
            capture_snapshot: true
        }));
        let out = core.handle_at(Event::AppForegrounded, 3).unwrap();
        assert_eq!(out.commands, vec![ResumeView { id: b }, ShowView { id: b }]);
        core.check_invariants().unwrap();
    }

    #[test]
    fn unknown_ids_error_for_user_actions_only() {
        let mut core = BrowserCore::new(MemoryPolicy::mobile());
        assert_eq!(
            core.handle_at(Event::ActivateTab { id: TabId(99) }, 0),
            Err(CoreError::UnknownTab(TabId(99)))
        );
        assert!(
            core.handle_at(
                Event::MemoryReport {
                    id: TabId(99),
                    kb: 1
                },
                0
            )
            .is_ok()
        );
    }

    #[test]
    fn removing_a_space_closes_its_tabs_and_shows_another_space() {
        let mut core = BrowserCore::new(MemoryPolicy::desktop());
        let home = open(&mut core, "https://a.test", 0).0;
        let work = core.create_space("Work");
        let w1 = core
            .handle_at(
                Event::OpenTab {
                    url: "https://w.test".into(),
                    space: Some(work),
                    background: false,
                },
                1,
            )
            .unwrap()
            .opened_tab
            .unwrap();
        assert_eq!(core.active_tab(), Some(w1));
        core.rename_space(work, "Job").unwrap();
        assert_eq!(core.spaces()[1].name, "Job");

        let cmds = core.remove_space(work, 2).unwrap();
        assert!(cmds.contains(&ShowView { id: home }));
        assert!(
            !cmds
                .iter()
                .any(|c| matches!(c, CreateView { id, .. } if *id == w1))
        );
        assert!(core.tab(w1).is_none());
        assert_eq!(core.active_tab(), Some(home));
        assert_eq!(core.spaces().len(), 1);
        assert_eq!(
            core.remove_space(core.spaces()[0].id, 3),
            Err(CoreError::LastSpace)
        );
        core.check_invariants().unwrap();
    }
}
