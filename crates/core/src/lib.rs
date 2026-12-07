//! Engine-agnostic browser core.
//!
//! The core never touches a web view. Platforms feed it [`Event`]s and execute the
//! [`EngineCommand`]s it returns. The heart of it is the live-tab pool ([`pool`]):
//! only a few tabs hold a real web view, every other tab is a cheap data record.

pub mod browser;
pub mod commands;
mod error;
pub mod events;
pub mod ids;
pub mod policy;
pub mod pool;
pub mod space;
pub mod tab;

pub use browser::{BrowserCore, Outcome, PoolStats};
pub use commands::EngineCommand;
pub use error::CoreError;
pub use events::{Event, MemoryPressureLevel};
pub use ids::{SpaceId, TabId};
pub use policy::MemoryPolicy;
pub use space::Space;
pub use tab::{Tab, TabFlags, TabState};
