use crate::tab::Tab;

/// Tunables for how aggressively tabs give memory back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryPolicy {
    /// Max tabs with a running web view, including the active one. At least 1.
    pub max_live: u32,
    /// Max background tabs kept as frozen web views. 0 = discard straight away.
    pub max_suspended: u32,
    /// A background tab idle this long is suspended.
    pub suspend_after_secs: u64,
    /// A background tab idle this long is discarded.
    pub discard_after_secs: u64,
    /// Optional cap on the summed `reported_mem_kb` of tabs that hold a view.
    pub memory_budget_kb: Option<u64>,
    pub protect_media: bool,
    pub protect_dirty_forms: bool,
    pub protect_pinned: bool,
    /// Tabs opened in the background stay Discarded until first shown.
    pub lazy_background_tabs: bool,
    /// Eviction score bonus per reported MB, in "seconds of idleness".
    pub mem_weight_secs_per_mb: u64,
}

impl MemoryPolicy {
    pub fn mobile() -> Self {
        Self {
            max_live: 3,
            max_suspended: 0,
            suspend_after_secs: 5 * 60,
            discard_after_secs: 30 * 60,
            memory_budget_kb: None,
            protect_media: true,
            protect_dirty_forms: true,
            protect_pinned: false,
            lazy_background_tabs: true,
            mem_weight_secs_per_mb: 1,
        }
    }

    pub fn desktop() -> Self {
        Self {
            max_live: 5,
            max_suspended: 5,
            suspend_after_secs: 10 * 60,
            discard_after_secs: 60 * 60,
            memory_budget_kb: None,
            protect_media: true,
            protect_dirty_forms: true,
            protect_pinned: true,
            lazy_background_tabs: true,
            mem_weight_secs_per_mb: 1,
        }
    }

    /// Whether the tab may not be evicted under normal (non-critical) conditions.
    pub fn is_protected(&self, tab: &Tab) -> bool {
        (self.protect_media && tab.flags.playing_media)
            || (self.protect_dirty_forms && tab.flags.form_dirty)
            || (self.protect_pinned && tab.pinned)
            || tab.flags.downloading
    }

    pub(crate) fn normalized(mut self) -> Self {
        self.max_live = self.max_live.max(1);
        self
    }
}

impl Default for MemoryPolicy {
    fn default() -> Self {
        Self::mobile()
    }
}
