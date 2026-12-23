mod handlers;
pub mod models;
/// Crate-visible only for the ingest path's `create`; every read here requires
/// the caller's read realms.
pub(crate) mod repository;

pub use handlers::router;
