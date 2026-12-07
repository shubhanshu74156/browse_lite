//! Property test: random event sequences against a fake platform that executes the
//! core's commands. Checks pool invariants and that core and platform agree on which
//! web views exist after every step.

use std::collections::HashSet;

use lite_browser_core::{
    BrowserCore, EngineCommand, Event, MemoryPolicy, MemoryPressureLevel, SpaceId, TabId, TabState,
};
use proptest::prelude::*;

#[derive(Debug, Clone)]
enum Op {
    Open { background: bool },
    Close(usize),
    Activate(usize),
    Pin(usize, bool),
    Media(usize, bool),
    Form(usize, bool),
    Download(usize, bool),
    Reorder(usize, usize),
    NewSpace,
    RemoveSpace(usize),
    MoveToSpace(usize, usize),
    OpenInSpace(usize),
    Report(usize, u64),
    Pressure(bool),
    Background,
    Foreground,
    Tick(i64),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => any::<bool>().prop_map(|background| Op::Open { background }),
        2 => any::<usize>().prop_map(Op::Close),
        4 => any::<usize>().prop_map(Op::Activate),
        1 => (any::<usize>(), any::<bool>()).prop_map(|(i, b)| Op::Pin(i, b)),
        1 => (any::<usize>(), any::<bool>()).prop_map(|(i, b)| Op::Media(i, b)),
        1 => (any::<usize>(), any::<bool>()).prop_map(|(i, b)| Op::Form(i, b)),
        1 => (any::<usize>(), any::<bool>()).prop_map(|(i, b)| Op::Download(i, b)),
        1 => (any::<usize>(), 0usize..12).prop_map(|(i, to)| Op::Reorder(i, to)),
        1 => Just(Op::NewSpace),
        1 => any::<usize>().prop_map(Op::RemoveSpace),
        1 => (any::<usize>(), any::<usize>()).prop_map(|(i, s)| Op::MoveToSpace(i, s)),
        1 => any::<usize>().prop_map(Op::OpenInSpace),
        1 => (any::<usize>(), 0u64..600_000).prop_map(|(i, kb)| Op::Report(i, kb)),
        1 => any::<bool>().prop_map(Op::Pressure),
        1 => Just(Op::Background),
        1 => Just(Op::Foreground),
        2 => (0i64..4_000).prop_map(Op::Tick),
    ]
}

fn policy() -> impl Strategy<Value = MemoryPolicy> {
    (
        1u32..6,
        0u32..4,
        any::<bool>(),
        prop::option::of(100_000u64..2_000_000),
        any::<bool>(),
    )
        .prop_map(
            |(max_live, max_suspended, desktop, budget, lazy)| MemoryPolicy {
                max_live,
                max_suspended,
                memory_budget_kb: budget,
                lazy_background_tabs: lazy,
                ..if desktop {
                    MemoryPolicy::desktop()
                } else {
                    MemoryPolicy::mobile()
                }
            },
        )
}

/// What the platform knows: which views exist and which are frozen.
#[derive(Default)]
struct FakeEngine {
    views: HashSet<TabId>,
    frozen: HashSet<TabId>,
    pending_acks: Vec<TabId>,
}

impl FakeEngine {
    fn exec(&mut self, cmds: &[EngineCommand]) -> Result<(), String> {
        for c in cmds {
            match c {
                EngineCommand::CreateView {
                    id, restore_state, ..
                } => {
                    if !self.views.insert(*id) {
                        return Err(format!("CreateView for existing view {id}"));
                    }
                    if let Some(s) = restore_state
                        && s != &id.0.to_le_bytes()
                    {
                        return Err(format!("{id} restored with another tab's state"));
                    }
                }
                EngineCommand::DestroyView {
                    id, capture_state, ..
                } => {
                    if !self.views.remove(id) {
                        return Err(format!("DestroyView for missing view {id}"));
                    }
                    self.frozen.remove(id);
                    if *capture_state {
                        self.pending_acks.push(*id);
                    }
                }
                EngineCommand::SuspendView { id } => {
                    if !self.views.contains(id) || !self.frozen.insert(*id) {
                        return Err(format!("bad SuspendView {id}"));
                    }
                }
                EngineCommand::ResumeView { id } => {
                    if !self.frozen.remove(id) {
                        return Err(format!("ResumeView for non-frozen {id}"));
                    }
                }
                EngineCommand::SetLowMemoryMode { id, .. } | EngineCommand::ShowView { id } => {
                    if !self.views.contains(id) {
                        return Err(format!("{c:?} for missing view"));
                    }
                }
            }
        }
        Ok(())
    }
}

fn step(
    core: &mut BrowserCore,
    engine: &mut FakeEngine,
    ev: Event,
    now: i64,
) -> Result<(), String> {
    let out = core.handle_at(ev, now).map_err(|e| e.to_string())?;
    settle(core, engine, &out.commands, now)
}

/// Runs commands on the fake engine, answers state captures and checks both sides agree.
fn settle(
    core: &mut BrowserCore,
    engine: &mut FakeEngine,
    commands: &[EngineCommand],
    now: i64,
) -> Result<(), String> {
    engine.exec(commands)?;
    // Reply to every state capture, like a real platform would (possibly a bit later).
    while let Some(id) = engine.pending_acks.pop() {
        let ev = Event::ViewDestroyed {
            id,
            saved_state: Some(id.0.to_le_bytes().to_vec()),
            snapshot_path: None,
        };
        let out = core.handle_at(ev, now).map_err(|e| e.to_string())?;
        engine.exec(&out.commands)?;
    }
    core.check_invariants()?;
    for t in core.tabs() {
        let has_view = engine.views.contains(&t.id);
        let frozen = engine.frozen.contains(&t.id);
        let expected = match t.state {
            TabState::Live => has_view && !frozen,
            TabState::Suspended => has_view && frozen,
            TabState::Discarded => !has_view,
        };
        if !expected {
            return Err(format!(
                "{} is {:?} but engine has view={has_view} frozen={frozen}",
                t.id, t.state
            ));
        }
    }
    let known: HashSet<TabId> = core.tabs().map(|t| t.id).collect();
    if let Some(leak) = engine.views.iter().find(|id| !known.contains(id)) {
        return Err(format!("engine still holds a view for closed {leak}"));
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    #[test]
    fn pool_invariants_hold(policy in policy(), ops in prop::collection::vec(op(), 1..120)) {
        let mut core = BrowserCore::new(policy);
        let mut engine = FakeEngine::default();
        let mut now = 1_000_000i64;
        for op in ops {
            now += 1;
            let ids: Vec<TabId> = core.tabs().map(|t| t.id).collect();
            let pick = |i: usize| ids[i % ids.len()];
            let spaces: Vec<SpaceId> = core.spaces().iter().map(|s| s.id).collect();
            let space = |i: usize| spaces[i % spaces.len()];
            let ev = match op {
                Op::NewSpace => { core.create_space("s"); continue }
                Op::RemoveSpace(i) => {
                    let removed = core.remove_space(space(i), now);
                    if spaces.len() == 1 {
                        prop_assert!(removed.is_err());
                        continue;
                    }
                    let cmds = removed.map_err(|e| TestCaseError::fail(e.to_string()))?;
                    if let Err(e) = settle(&mut core, &mut engine, &cmds, now) {
                        prop_assert!(false, "after removing a space: {e}");
                    }
                    continue;
                }
                Op::OpenInSpace(i) => Event::OpenTab { url: "https://t.test".into(), space: Some(space(i)), background: false },
                Op::Open { background } => Event::OpenTab { url: "https://t.test".into(), space: None, background },
                _ if ids.is_empty() => continue,
                Op::Close(i) => Event::CloseTab { id: pick(i) },
                Op::Activate(i) => Event::ActivateTab { id: pick(i) },
                Op::Pin(i, pinned) => Event::PinTab { id: pick(i), pinned },
                Op::Media(i, playing) => Event::MediaStateChanged { id: pick(i), playing },
                Op::Form(i, dirty) => Event::FormDirty { id: pick(i), dirty },
                Op::Download(i, active) => Event::DownloadStateChanged { id: pick(i), active },
                Op::Reorder(i, index) => Event::ReorderTab { id: pick(i), index },
                Op::MoveToSpace(i, s) => Event::MoveTab { id: pick(i), space: space(s) },
                Op::Report(i, kb) => Event::MemoryReport { id: pick(i), kb },
                Op::Pressure(critical) => Event::MemoryPressure {
                    level: if critical { MemoryPressureLevel::Critical } else { MemoryPressureLevel::Moderate },
                },
                Op::Background => Event::AppBackgrounded,
                Op::Foreground => Event::AppForegrounded,
                Op::Tick(secs) => { now += secs; Event::Tick }
            };
            let desc = format!("{ev:?}");
            if let Err(e) = step(&mut core, &mut engine, ev, now) {
                prop_assert!(false, "after {desc}: {e}");
            }
        }
    }
}
