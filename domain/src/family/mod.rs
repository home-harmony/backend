//! Identity & Family bounded context: the `Family` aggregate (members, invite tokens), its value
//! objects and persistence/read ports.
//!
//! Dependency rule: `family` imports only `shared_kernel`.

pub mod entity;
pub mod ports;
pub mod value_objects;

pub use entity::{
    Family, FamilyMember, FamilyMemberParams, FamilyParams, HashedInviteTokenParams, InviteToken,
    InviteTokenParams,
};
pub use ports::{
    FamilyRepository, FamilySummary, MemberAccess, MemberSummary, MembershipReader, TokenScope,
    UserFamilySummary,
};
pub use value_objects::{
    Email, FamilyName, InviteTokenHash, InviteTtl, MAX_INVITE_TTL_SECONDS, MemberDisplayName,
    Relationship,
};
