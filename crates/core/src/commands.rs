use crate::ids::TabId;

/// Instructions for the platform's engine layer. Execute them in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineCommand {
    /// Create a web view for the tab, restoring `restore_state` if given, else loading `url`.
    CreateView {
        id: TabId,
        url: String,
        restore_state: Option<Vec<u8>>,
    },
    /// Drop the tab's web view. When `capture_state` is set, first serialize its engine
    /// state (and a screenshot if `capture_snapshot`) and send `Event::ViewDestroyed`.
    DestroyView {
        id: TabId,
        capture_state: bool,
        capture_snapshot: bool,
    },
    /// Freeze the view (WebView2 `TrySuspendAsync`, GeckoSession `setActive(false)`).
    SuspendView {
        id: TabId,
    },
    ResumeView {
        id: TabId,
    },
    /// Hint the engine to trim memory (WebView2 `MemoryUsageTargetLevel::Low`). Optional.
    SetLowMemoryMode {
        id: TabId,
        on: bool,
    },
    /// Bring the tab's view on screen.
    ShowView {
        id: TabId,
    },
}

impl EngineCommand {
    pub fn tab_id(&self) -> TabId {
        match self {
            EngineCommand::CreateView { id, .. }
            | EngineCommand::DestroyView { id, .. }
            | EngineCommand::SuspendView { id }
            | EngineCommand::ResumeView { id }
            | EngineCommand::SetLowMemoryMode { id, .. }
            | EngineCommand::ShowView { id } => *id,
        }
    }
}
