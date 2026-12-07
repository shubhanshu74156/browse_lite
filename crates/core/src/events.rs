use crate::ids::{SpaceId, TabId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryPressureLevel {
    Moderate,
    Critical,
}

/// Inputs from the platform (user actions, engine notifications, OS signals).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    // --- user actions: unknown ids are errors ---
    OpenTab {
        url: String,
        space: Option<SpaceId>,
        background: bool,
    },
    CloseTab {
        id: TabId,
    },
    ActivateTab {
        id: TabId,
    },
    PinTab {
        id: TabId,
        pinned: bool,
    },
    MoveTab {
        id: TabId,
        space: SpaceId,
    },
    /// Moves the tab to position `index` in the display order (clamped to the end).
    ReorderTab {
        id: TabId,
        index: usize,
    },

    // --- engine notifications: unknown ids are ignored (they race with closes) ---
    PageUpdated {
        id: TabId,
        url: Option<String>,
        title: Option<String>,
        favicon_url: Option<String>,
    },
    MediaStateChanged {
        id: TabId,
        playing: bool,
    },
    FormDirty {
        id: TabId,
        dirty: bool,
    },
    /// A download started by the tab began (`active: true`) or ended.
    DownloadStateChanged {
        id: TabId,
        active: bool,
    },
    /// Reply to `DestroyView { capture_state: true, .. }`.
    ViewDestroyed {
        id: TabId,
        saved_state: Option<Vec<u8>>,
        snapshot_path: Option<String>,
    },
    MemoryReport {
        id: TabId,
        kb: u64,
    },

    // --- OS signals ---
    MemoryPressure {
        level: MemoryPressureLevel,
    },
    AppBackgrounded,
    AppForegrounded,
    /// Periodic timer so time-based suspension/discarding can run.
    Tick,
}
