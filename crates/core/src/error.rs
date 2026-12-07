use crate::ids::{SpaceId, TabId};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CoreError {
    #[error("unknown tab {0}")]
    UnknownTab(TabId),
    #[error("unknown space {0}")]
    UnknownSpace(SpaceId),
    #[error("the last space cannot be removed")]
    LastSpace,
}
