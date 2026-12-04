//! Shared kernel — types every bounded context may depend on (and that depend on no context).
//!
//! Typed identifiers, money and currency, calendar months, colours, the RBAC vocabulary
//! (`Role`, `Permission`, `DomainAction`, ADR-0011) and the cross-context ports
//! (`EventPublisher`, `Updated`). Dependency rule: `shared_kernel` imports no other context.

pub mod authz;
pub mod currency_code;
pub mod hex_color;
pub mod ids;
pub mod money;
pub mod ports;
pub mod positive_money;
pub mod signed_money;
pub mod text;
pub mod year_month;

pub use authz::{DomainAction, Permission, Role};
pub use currency_code::CurrencyCode;
pub use hex_color::HexColor;
pub use ids::*;
pub use money::Money;
pub use ports::{EventPublisher, Updated};
pub use positive_money::PositiveMoney;
pub use signed_money::SignedMoney;
pub use year_month::YearMonth;
