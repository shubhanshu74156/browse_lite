use crate::ids::SpaceId;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Space {
    pub id: SpaceId,
    pub name: String,
    pub icon: Option<String>,
    pub order: u32,
}
