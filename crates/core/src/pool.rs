//! Live-tab pool: decides which background tabs give their memory back.
//!
//! [`plan`] is a pure function over tab data, so it is easy to test exhaustively.
//! It only ever *demotes* tabs (Live → Suspended → Discarded) and never touches the
//! active tab. Promotions happen when the user activates a tab (see `browser.rs`).

use crate::events::MemoryPressureLevel;
use crate::ids::TabId;
use crate::policy::MemoryPolicy;
use crate::tab::{Tab, TabState};

/// The caps applied by one enforcement pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_live: u32,
    pub max_suspended: u32,
    /// Under critical pressure only media playback and downloads still protect a tab.
    pub media_only_protection: bool,
}

impl Limits {
    pub fn from_policy(p: &MemoryPolicy) -> Self {
        Self {
            max_live: p.max_live.max(1),
            max_suspended: p.max_suspended,
            media_only_protection: false,
        }
    }

    pub fn for_pressure(p: &MemoryPolicy, level: MemoryPressureLevel) -> Self {
        match level {
            MemoryPressureLevel::Moderate => Self {
                max_live: p.max_live.saturating_sub(1).max(1),
                max_suspended: p.max_suspended / 2,
                media_only_protection: false,
            },
            MemoryPressureLevel::Critical => Self {
                max_live: 1,
                max_suspended: 0,
                media_only_protection: true,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transition {
    pub id: TabId,
    pub from: TabState,
    pub to: TabState,
}

pub fn is_protected(tab: &Tab, policy: &MemoryPolicy, limits: &Limits) -> bool {
    if limits.media_only_protection {
        (policy.protect_media && tab.flags.playing_media) || tab.flags.downloading
    } else {
        policy.is_protected(tab)
    }
}

/// Higher = evict sooner: idle seconds plus a bonus for reported memory.
pub fn eviction_score(tab: &Tab, policy: &MemoryPolicy, now: i64) -> u64 {
    let mb = tab.reported_mem_kb.unwrap_or(0) / 1024;
    idle_secs(tab, now).saturating_add(mb.saturating_mul(policy.mem_weight_secs_per_mb))
}

fn idle_secs(tab: &Tab, now: i64) -> u64 {
    now.saturating_sub(tab.last_active_at).max(0) as u64
}

/// Computes the demotions needed so the pool respects `limits` and the policy's
/// idle timeouts and memory budget.
pub fn plan<'a, I>(
    tabs: I,
    active: Option<TabId>,
    policy: &MemoryPolicy,
    limits: &Limits,
    now: i64,
) -> Vec<Transition>
where
    I: IntoIterator<Item = &'a Tab>,
{
    struct Cand {
        id: TabId,
        from: TabState,
        to: TabState,
        protected: bool,
        score: u64,
        idle: u64,
        mem_kb: u64,
    }

    let mut active_live = false;
    let mut active_mem_kb = 0;
    let mut cands = Vec::new();
    for t in tabs {
        if Some(t.id) == active {
            active_live = t.state == TabState::Live;
            if t.state.has_view() {
                active_mem_kb = t.reported_mem_kb.unwrap_or(0);
            }
            continue;
        }
        cands.push(Cand {
            id: t.id,
            from: t.state,
            to: t.state,
            protected: is_protected(t, policy, limits),
            score: eviction_score(t, policy, now),
            idle: idle_secs(t, now),
            mem_kb: t.reported_mem_kb.unwrap_or(0),
        });
    }
    // Most evictable first; id breaks ties so the result is deterministic.
    cands.sort_by(|a, b| b.score.cmp(&a.score).then(a.id.cmp(&b.id)));

    // 1. Idle timeouts.
    for c in cands.iter_mut().filter(|c| !c.protected) {
        if c.to == TabState::Live && c.idle >= policy.suspend_after_secs {
            c.to = TabState::Suspended;
        }
        if c.to == TabState::Suspended && c.idle >= policy.discard_after_secs {
            c.to = TabState::Discarded;
        }
    }

    // 2. Cap live background views (the active tab takes one slot if it is live).
    let allowed_live = (limits.max_live as usize).saturating_sub(usize::from(active_live));
    let mut live = cands.iter().filter(|c| c.to == TabState::Live).count();
    for c in cands.iter_mut() {
        if live <= allowed_live {
            break;
        }
        if c.to == TabState::Live && !c.protected {
            c.to = TabState::Suspended;
            live -= 1;
        }
    }

    // 3. Cap suspended views.
    let mut suspended = cands.iter().filter(|c| c.to == TabState::Suspended).count();
    for c in cands.iter_mut() {
        if suspended <= limits.max_suspended as usize {
            break;
        }
        if c.to == TabState::Suspended && !c.protected {
            c.to = TabState::Discarded;
            suspended -= 1;
        }
    }

    // 4. Memory budget over everything that still holds a view.
    if let Some(budget) = policy.memory_budget_kb {
        let mut total: u64 = active_mem_kb
            + cands
                .iter()
                .filter(|c| c.to.has_view())
                .map(|c| c.mem_kb)
                .sum::<u64>();
        for c in cands.iter_mut() {
            if total <= budget {
                break;
            }
            if c.to.has_view() && !c.protected && c.mem_kb > 0 {
                c.to = TabState::Discarded;
                total -= c.mem_kb;
            }
        }
    }

    cands
        .into_iter()
        .filter(|c| c.from != c.to)
        .map(|c| Transition {
            id: c.id,
            from: c.from,
            to: c.to,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::SpaceId;

    fn tab(id: u64, state: TabState, last_active_at: i64) -> Tab {
        let mut t = Tab::new(TabId(id), SpaceId(1), format!("https://{id}.test"), 0);
        t.state = state;
        t.last_active_at = last_active_at;
        t
    }

    fn targets(ts: &[Transition]) -> Vec<(u64, TabState)> {
        ts.iter().map(|t| (t.id.0, t.to)).collect()
    }

    #[test]
    fn suspends_least_recently_used_over_live_cap() {
        let policy = MemoryPolicy {
            max_live: 2,
            max_suspended: 5,
            ..MemoryPolicy::desktop()
        };
        let tabs = [
            tab(1, TabState::Live, 10),
            tab(2, TabState::Live, 20),
            tab(3, TabState::Live, 30),
        ];
        let out = plan(
            &tabs,
            Some(TabId(3)),
            &policy,
            &Limits::from_policy(&policy),
            40,
        );
        assert_eq!(targets(&out), vec![(1, TabState::Suspended)]);
    }

    #[test]
    fn discards_when_no_suspended_slots() {
        let policy = MemoryPolicy {
            max_live: 1,
            max_suspended: 0,
            ..MemoryPolicy::mobile()
        };
        let tabs = [tab(1, TabState::Live, 10), tab(2, TabState::Live, 20)];
        let out = plan(
            &tabs,
            Some(TabId(2)),
            &policy,
            &Limits::from_policy(&policy),
            30,
        );
        assert_eq!(targets(&out), vec![(1, TabState::Discarded)]);
    }

    #[test]
    fn never_touches_active_tab() {
        let policy = MemoryPolicy {
            max_live: 1,
            max_suspended: 0,
            ..MemoryPolicy::mobile()
        };
        let tabs = [tab(1, TabState::Live, 0)];
        let out = plan(
            &tabs,
            Some(TabId(1)),
            &policy,
            &Limits::from_policy(&policy),
            1_000_000,
        );
        assert!(out.is_empty());
    }

    #[test]
    fn media_tab_survives_even_critical_pressure() {
        let policy = MemoryPolicy::mobile();
        let mut music = tab(1, TabState::Live, 0);
        music.flags.playing_media = true;
        let mut form = tab(2, TabState::Live, 0);
        form.flags.form_dirty = true;
        let tabs = [music, form, tab(3, TabState::Live, 50)];
        let limits = Limits::for_pressure(&policy, MemoryPressureLevel::Critical);
        let out = plan(&tabs, Some(TabId(3)), &policy, &limits, 60);
        assert_eq!(targets(&out), vec![(2, TabState::Discarded)]);
    }

    #[test]
    fn idle_timeouts_apply_in_order() {
        let policy = MemoryPolicy {
            max_live: 10,
            max_suspended: 10,
            ..MemoryPolicy::desktop()
        };
        let now = 10_000;
        let tabs = [
            tab(1, TabState::Live, now - 60), // fresh
            tab(2, TabState::Live, now - policy.suspend_after_secs as i64), // suspend
            tab(
                3,
                TabState::Suspended,
                now - policy.discard_after_secs as i64,
            ), // discard
            tab(4, TabState::Live, now),
        ];
        let out = plan(
            &tabs,
            Some(TabId(4)),
            &policy,
            &Limits::from_policy(&policy),
            now,
        );
        let mut got = targets(&out);
        got.sort_by_key(|t| t.0);
        assert_eq!(
            got,
            vec![(2, TabState::Suspended), (3, TabState::Discarded)]
        );
    }

    #[test]
    fn memory_heavy_tab_is_evicted_before_older_light_tab() {
        let policy = MemoryPolicy {
            max_live: 2,
            max_suspended: 0,
            ..MemoryPolicy::mobile()
        };
        let old_light = tab(1, TabState::Live, 0);
        let mut new_heavy = tab(2, TabState::Live, 50);
        new_heavy.reported_mem_kb = Some(400 * 1024); // 400 MB ≈ 400 s of idleness
        let tabs = [old_light, new_heavy, tab(3, TabState::Live, 100)];
        let out = plan(
            &tabs,
            Some(TabId(3)),
            &policy,
            &Limits::from_policy(&policy),
            100,
        );
        assert_eq!(targets(&out), vec![(2, TabState::Discarded)]);
    }

    #[test]
    fn memory_budget_discards_until_under() {
        let policy = MemoryPolicy {
            max_live: 10,
            max_suspended: 10,
            memory_budget_kb: Some(300),
            ..MemoryPolicy::desktop()
        };
        let mut a = tab(1, TabState::Live, 10);
        a.reported_mem_kb = Some(200);
        let mut b = tab(2, TabState::Suspended, 20);
        b.reported_mem_kb = Some(200);
        let mut c = tab(3, TabState::Live, 30);
        c.reported_mem_kb = Some(100);
        let out = plan(
            &[a, b, c],
            Some(TabId(3)),
            &policy,
            &Limits::from_policy(&policy),
            40,
        );
        assert_eq!(targets(&out), vec![(1, TabState::Discarded)]);
    }
}
