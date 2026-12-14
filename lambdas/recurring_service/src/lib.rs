//! `recurring_service` Lambda library exports (routes, state, DTOs, handlers, event consumer).

pub mod app_state;
pub mod dto;
pub mod events;
pub mod handlers;
pub mod router;

pub use app_state::AppState;
pub use router::build_router;
