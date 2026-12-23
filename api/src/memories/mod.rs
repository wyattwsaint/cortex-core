mod handlers;
pub mod models;
/// Private to this module on purpose: the repository's fetchers take no realms,
/// so reaching them from outside would be a read that never confronted the
/// boundary. The store seam is the only way in.
mod repository;
pub mod store;

pub use handlers::router;
pub use models::*;
pub use store::{CallerRealms, MemoryStore};
