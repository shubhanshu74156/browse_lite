use crate::ids::{SpaceId, TabId};

/// How much of the engine a tab is holding on to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TabState {
    /// A web view exists and is running.
    Live,
    /// A web view exists but is frozen (no JS, timers, rendering).
    Suspended,
    /// No web view; the tab is only data (URL, title, saved engine state).
    Discarded,
}

impl TabState {
    pub fn has_view(self) -> bool {
        !matches!(self, TabState::Discarded)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TabFlags {
    pub playing_media: bool,
    pub form_dirty: bool,
    /// A download started by this tab is running; its view must not be destroyed.
    pub downloading: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tab {
    pub id: TabId,
    pub space_id: SpaceId,
    pub url: String,
    pub title: String,
    pub favicon_url: Option<String>,
    pub pinned: bool,
    /// Unix seconds.
    pub created_at: i64,
    /// Unix seconds when the tab was last shown or last stopped being shown.
    pub last_active_at: i64,
    pub state: TabState,
    /// Opaque engine state blob (WKWebView interactionState, GeckoSession state, ...).
    pub saved_state: Option<Vec<u8>>,
    pub snapshot_path: Option<String>,
    pub flags: TabFlags,
    pub reported_mem_kb: Option<u64>,
    /// Whether the engine was told to minimise this view's memory use.
    pub low_memory: bool,
    /// A `DestroyView` with state capture was sent; `ViewDestroyed` not yet received.
    pub awaiting_state: bool,
}

impl Tab {
    pub(crate) fn new(id: TabId, space_id: SpaceId, url: String, now: i64) -> Self {
        Self {
            id,
            space_id,
            title: url.clone(),
            url,
            favicon_url: None,
            pinned: false,
            created_at: now,
            last_active_at: now,
            state: TabState::Discarded,
            saved_state: None,
            snapshot_path: None,
            flags: TabFlags::default(),
            reported_mem_kb: None,
            low_memory: false,
            awaiting_state: false,
        }
    }
}
