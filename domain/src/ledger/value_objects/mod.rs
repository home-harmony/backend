//! Value objects owned by the Ledger Core context.

pub mod kinds;
pub mod ledger_fields;

pub use kinds::{CategoryKind, TransactionKind};
pub use ledger_fields::{
    CategoryIcon, CategoryName, MAX_TAGS_PER_TRANSACTION, Tag, TransactionDescription,
    validate_tags,
};
