//! Domain entities — aggregate roots and their child entities.
//!
//! Each aggregate root enforces its own invariants via methods.
//! No entity depends on infrastructure (database, HTTP).

pub mod family;
pub mod payment_account;

pub use family::{
    Family, FamilyMember, FamilyMemberParams, FamilyParams, HashedInviteTokenParams, InviteToken,
    InviteTokenParams,
};
pub use payment_account::{
    PaymentAccount, PaymentAccountParams, RegisterAccountParams, UpdateAccountParams,
};
