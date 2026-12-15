//! Monthly Budget HTTP service (`budget_service`, ADR-0013, `specs/api/budget-approval.md`).

pub mod app_state;
pub mod dto;
pub mod handlers;
pub mod router;

pub use app_state::AppState;
pub use router::build_router;
