//! Strongly-typed domain entity identifiers.
//!
//! # Primary Key Strategy (RFC 9562 & Aurora DSQL)
//!
//! In distributed relational databases like Aurora DSQL, selecting the appropriate
//! UUID version is critical for B-tree locality, write throughput, and security:
//!
//! - **UUID v4 (Random / Unpredictable)**: Used for security tokens (`InviteTokenId`),
//!   user identity (`UserId`), and low-frequency aggregate roots (`FamilyId`, `MemberId`,
//!   `AccountId`, `CategoryId`, `LoanKindId`, `LoanId`, `RecurringPaymentId`, `BudgetId`, `GoalId`).
//!   Prevents timing leakage and tenant enumeration.
//!
//! - **UUID v7 (Time-Ordered / Monotonic)**: Used for high-throughput append-only logs,
//!   time-series records, and keyset-paginated entities (`TransactionId`, `LoanPaymentId`,
//!   `PlanId`, `RecurringPaymentRecordId`, `GoalContributionId`, `AccountBalanceSnapshotId`,
//!   `ExchangeRateId`).
//!   Guarantees sequential B-tree writes and eliminates index fragmentation.
//!
//! # Construction
//!
//! Each identifier type owns its UUID version: the only generator it exposes is the one
//! matching that version (`new_v4()` or `now_v7()`). Wrapping an existing [`Uuid`] is explicit:
//!
//! - `try_from_uuid` / [`TryFrom<Uuid>`] — checked; rejects a UUID of the wrong version.
//! - `from_uuid_unchecked` — unchecked; for rehydrating persisted rows and trusted fixtures.
//!
//! Untrusted input is checked at the boundary: [`FromStr`] (path/query parameters, headers)
//! and `Deserialize` (request bodies, consumed events) both go through `try_from_uuid`.
//!
//! [`UserId`] is the exception: it is Cognito's `sub` claim, whose format this system does not
//! own, so it accepts any UUID version (it still generates v4 for fixtures).
//!
//! There is deliberately no `From<Uuid>` (an implicit `.into()` would bypass the version
//! contract invisibly) and no `Default` (it would silently mint a fresh identity).

use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;
use std::str::FromStr;
use uuid::Uuid;

/// Why a string could not be parsed into an identifier.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdParseError {
    /// The string is not a well-formed UUID.
    #[error("invalid UUID: {0}")]
    Malformed(#[from] uuid::Error),
    /// The string is a UUID, but of the wrong version for the identifier type.
    #[error(transparent)]
    WrongVersion(#[from] IdVersionError),
}

/// A [`Uuid`] whose version does not match the identifier type it was offered to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{id_type} requires a UUID v{expected}, got version {actual}")]
pub struct IdVersionError {
    /// The identifier type that rejected the UUID (e.g. `"TransactionId"`).
    pub id_type: &'static str,
    /// The UUID version the identifier type requires.
    pub expected: usize,
    /// The version found in the offered UUID, or `0` when it has none: the nil UUID, or any
    /// UUID outside the RFC 9562 variant (where the version nibble carries no meaning).
    pub actual: usize,
}

/// The UUID version as RFC 9562 defines it: only meaningful for the RFC variant (`10xx`).
///
/// Mirrors PostgreSQL's `uuid_extract_version` and the `*_id_uuid_v4` / `*_id_uuid_v7` CHECK
/// constraints on every primary key, so the application never accepts an id the database rejects.
fn rfc9562_version(uuid: &Uuid) -> usize {
    if uuid.get_variant() == uuid::Variant::RFC4122 {
        uuid.get_version_num()
    } else {
        0
    }
}

/// Defines a UUID-backed identifier newtype.
///
/// `V4` / `V7` selects the version: it decides the generator (`new_v4` / `now_v7`,
/// named after the [`Uuid`] constructor it delegates to) and the version `try_from_uuid` accepts.
/// `External` is for identifiers issued by another system: it generates v4 (for fixtures) but
/// accepts any version.
macro_rules! define_id {
    ($name:ident, V4, $doc:expr) => {
        define_id!(
            @impl $name, 4, true, new_v4,
            "Generates a new random UUID v4 identifier.", $doc
        );
    };
    ($name:ident, V7, $doc:expr) => {
        define_id!(
            @impl $name, 7, true, now_v7,
            "Generates a new time-ordered UUID v7 identifier (RFC 9562).", $doc
        );
    };
    ($name:ident, External, $doc:expr) => {
        define_id!(
            @impl $name, 4, false, new_v4,
            "Generates a new random UUID v4 identifier (fixtures; real values are issued externally).",
            $doc
        );
    };
    (
        @impl $name:ident, $version:literal, $enforced:literal, $generator:ident,
        $generator_doc:expr, $doc:expr
    ) => {
        #[doc = $doc]
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
        #[serde(transparent)]
        pub struct $name(Uuid);

        impl $name {
            /// The UUID version every generated identifier of this type carries.
            pub const VERSION: usize = $version;

            /// Whether wrapping an existing UUID requires it to be [`Self::VERSION`].
            pub const ENFORCES_VERSION: bool = $enforced;

            #[doc = $generator_doc]
            #[inline]
            pub fn $generator() -> Self {
                Self(Uuid::$generator())
            }

            /// Wraps an existing [`Uuid`], rejecting one that is not an RFC 9562 UUID of
            /// [`Self::VERSION`] (unless [`Self::ENFORCES_VERSION`] is `false`).
            pub fn try_from_uuid(uuid: Uuid) -> Result<Self, IdVersionError> {
                let actual = rfc9562_version(&uuid);
                if Self::ENFORCES_VERSION && actual != Self::VERSION {
                    return Err(IdVersionError {
                        id_type: stringify!($name),
                        expected: Self::VERSION,
                        actual,
                    });
                }
                Ok(Self(uuid))
            }

            /// Wraps an existing [`Uuid`] without checking its version.
            ///
            /// For rehydrating persisted rows and trusted fixtures only; prefer
            /// [`Self::try_from_uuid`] for anything that crossed a trust boundary.
            #[inline]
            pub const fn from_uuid_unchecked(uuid: Uuid) -> Self {
                Self(uuid)
            }

            /// Returns the inner [`uuid::Uuid`].
            #[inline]
            pub const fn into_inner(self) -> Uuid {
                self.0
            }

            /// Returns a reference to the inner [`uuid::Uuid`].
            #[inline]
            pub const fn as_uuid(&self) -> &Uuid {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }

        /// Parses a UUID string and checks its version (via `try_from_uuid`).
        impl FromStr for $name {
            type Err = IdParseError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Ok(Self::try_from_uuid(Uuid::parse_str(s)?)?)
            }
        }

        /// Deserializes a UUID string and checks its version (via `try_from_uuid`).
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let uuid = Uuid::deserialize(deserializer)?;
                Self::try_from_uuid(uuid).map_err(serde::de::Error::custom)
            }
        }

        impl TryFrom<Uuid> for $name {
            type Error = IdVersionError;

            #[inline]
            fn try_from(uuid: Uuid) -> Result<Self, Self::Error> {
                Self::try_from_uuid(uuid)
            }
        }

        impl From<$name> for Uuid {
            #[inline]
            fn from(id: $name) -> Self {
                id.0
            }
        }

        impl AsRef<Uuid> for $name {
            #[inline]
            fn as_ref(&self) -> &Uuid {
                &self.0
            }
        }
    };
}

// ─── UUID v4 Identifiers (Random / Entropy-Driven) ───────────────────────────

define_id!(
    FamilyId,
    V4,
    "Unique identifier for a Family aggregate root (UUID v4)."
);

define_id!(
    MemberId,
    V4,
    "Unique identifier for a FamilyMember entity (UUID v4)."
);

define_id!(
    UserId,
    External,
    "Unique identifier for a Cognito user account (JWT `sub`; any UUID version is accepted)."
);

define_id!(
    InviteId,
    V4,
    "Primary key identifier for a persisted family invite record (UUID v4)."
);

define_id!(
    InviteTokenId,
    V4,
    "Bearer security token for prospective family members (UUID v4, zero timing leakage)."
);

define_id!(
    AccountId,
    V4,
    "Unique identifier for a payment instrument or bank account (UUID v4)."
);

define_id!(
    CategoryId,
    V4,
    "Unique identifier for a transaction category (UUID v4)."
);

define_id!(
    LoanKindId,
    V4,
    "Unique identifier for a system or family-defined loan kind (UUID v4)."
);

define_id!(
    LoanId,
    V4,
    "Unique identifier for a registered loan or credit line (UUID v4)."
);

define_id!(
    RecurringPaymentId,
    V4,
    "Unique identifier for a recurring payment configuration (UUID v4)."
);

define_id!(
    BudgetId,
    V4,
    "Unique identifier for a monthly budget aggregate root (UUID v4)."
);

define_id!(
    BudgetEnvelopeId,
    V4,
    "Unique identifier for a budget envelope (UUID v4)."
);

define_id!(
    GoalId,
    V4,
    "Unique identifier for a savings goal (UUID v4)."
);

// ─── UUID v7 Identifiers (Time-Ordered / Monotonic) ──────────────────────────

define_id!(
    TransactionId,
    V7,
    "Unique time-sortable identifier for a financial transaction (UUID v7)."
);

define_id!(
    LoanPaymentId,
    V7,
    "Unique time-sortable identifier for an append-only loan payment record (UUID v7)."
);

define_id!(
    PlanId,
    V7,
    "Unique time-sortable identifier for a versioned debt repayment plan (UUID v7)."
);

define_id!(
    RecurringPaymentRecordId,
    V7,
    "Unique time-sortable identifier for a recurring payment execution log (UUID v7)."
);

define_id!(
    GoalContributionId,
    V7,
    "Unique time-sortable identifier for an append-only savings goal contribution (UUID v7)."
);

define_id!(
    AccountBalanceSnapshotId,
    V7,
    "Unique time-sortable identifier for a periodic account balance snapshot (UUID v7)."
);

define_id!(
    ExchangeRateId,
    V7,
    "Unique time-sortable identifier for an exchange rate record (UUID v7)."
);

/// Alias matching `bounded-contexts.md` naming for [`AccountBalanceSnapshotId`].
pub type SnapshotId = AccountBalanceSnapshotId;

/// Alias matching `bounded-contexts.md` naming for [`GoalContributionId`].
pub type ContributionId = GoalContributionId;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v4_ids_generate_valid_uuid_v4() {
        let family_id = FamilyId::new_v4();
        assert_eq!(family_id.as_uuid().get_version_num(), 4);

        let member_id = MemberId::new_v4();
        assert_eq!(member_id.as_uuid().get_version_num(), 4);

        let invite_id = InviteTokenId::new_v4();
        assert_eq!(invite_id.as_uuid().get_version_num(), 4);
    }

    #[test]
    fn v7_ids_generate_valid_uuid_v7() {
        let tx_id = TransactionId::now_v7();
        assert_eq!(tx_id.as_uuid().get_version_num(), 7);

        let payment_id = LoanPaymentId::now_v7();
        assert_eq!(payment_id.as_uuid().get_version_num(), 7);
    }

    #[test]
    fn version_constant_matches_strategy() {
        assert_eq!(FamilyId::VERSION, 4);
        assert_eq!(InviteTokenId::VERSION, 4);
        assert_eq!(TransactionId::VERSION, 7);
        assert_eq!(SnapshotId::VERSION, 7);
    }

    #[test]
    fn try_from_uuid_accepts_matching_version() {
        let v4 = Uuid::new_v4();
        assert_eq!(
            FamilyId::try_from_uuid(v4).map(FamilyId::into_inner),
            Ok(v4)
        );

        let v7 = Uuid::now_v7();
        assert_eq!(TransactionId::try_from(v7).map(Uuid::from), Ok(v7));
    }

    #[test]
    fn try_from_uuid_rejects_cross_version_and_nil() {
        assert_eq!(
            TransactionId::try_from_uuid(Uuid::new_v4()),
            Err(IdVersionError {
                id_type: "TransactionId",
                expected: 7,
                actual: 4,
            })
        );
        assert_eq!(
            AccountId::try_from_uuid(Uuid::now_v7()),
            Err(IdVersionError {
                id_type: "AccountId",
                expected: 4,
                actual: 7,
            })
        );
        assert_eq!(
            InviteTokenId::try_from_uuid(Uuid::nil()),
            Err(IdVersionError {
                id_type: "InviteTokenId",
                expected: 4,
                actual: 0,
            })
        );
    }

    #[test]
    fn try_from_uuid_requires_rfc9562_variant() {
        // Version nibble 4, but NCS variant (0xxx): the nibble is not a version there.
        let ncs = Uuid::from_u128(0x0000_0000_0000_4000_0000_0000_0000_0001);
        assert_eq!(
            FamilyId::try_from_uuid(ncs),
            Err(IdVersionError {
                id_type: "FamilyId",
                expected: 4,
                actual: 0,
            })
        );
        // Same nibble with the RFC 9562 variant (10xx) is accepted.
        let rfc = Uuid::from_u128(0x0000_0000_0000_4000_8000_0000_0000_0001);
        assert!(FamilyId::try_from_uuid(rfc).is_ok());
    }

    #[test]
    fn version_error_message_names_type_and_versions() {
        let err = TransactionId::try_from_uuid(Uuid::new_v4()).unwrap_err();
        assert_eq!(
            err.to_string(),
            "TransactionId requires a UUID v7, got version 4"
        );
    }

    #[test]
    fn from_uuid_unchecked_preserves_any_uuid() {
        let raw = Uuid::new_v4();
        assert_eq!(TransactionId::from_uuid_unchecked(raw).into_inner(), raw);
    }

    #[test]
    fn from_str_rejects_malformed_and_wrong_version() {
        assert!(matches!(
            "not-a-uuid".parse::<FamilyId>(),
            Err(IdParseError::Malformed(_))
        ));
        assert_eq!(
            Uuid::new_v4().to_string().parse::<TransactionId>(),
            Err(IdParseError::WrongVersion(IdVersionError {
                id_type: "TransactionId",
                expected: 7,
                actual: 4,
            }))
        );
        let v7 = Uuid::now_v7();
        assert_eq!(
            v7.to_string().parse::<TransactionId>().map(Uuid::from),
            Ok(v7)
        );
    }

    #[test]
    fn deserialize_rejects_wrong_version() {
        let v4_json = format!("\"{}\"", Uuid::new_v4());
        let err = serde_json::from_str::<TransactionId>(&v4_json).unwrap_err();
        assert!(
            err.to_string()
                .contains("TransactionId requires a UUID v7, got version 4"),
            "{err}"
        );

        let v7_json = format!("\"{}\"", Uuid::now_v7());
        assert!(serde_json::from_str::<AccountId>(&v7_json).is_err());
        assert!(serde_json::from_str::<TransactionId>(&v7_json).is_ok());
    }

    #[test]
    fn external_user_id_accepts_any_version() {
        assert_eq!(UserId::new_v4().as_uuid().get_version_num(), 4);

        let v7 = Uuid::now_v7();
        assert_eq!(UserId::try_from_uuid(v7).map(UserId::into_inner), Ok(v7));
        assert!(v7.to_string().parse::<UserId>().is_ok());
        assert!(serde_json::from_str::<UserId>(&format!("\"{v7}\"")).is_ok());
    }

    #[test]
    fn id_string_parsing_and_display() {
        let raw = Uuid::new_v4();
        let family_id = FamilyId::from_uuid_unchecked(raw);

        assert_eq!(family_id.to_string(), raw.to_string());
        assert_eq!(FamilyId::from_str(&raw.to_string()).unwrap(), family_id);
    }

    #[test]
    fn id_serde_transparent() {
        let raw = Uuid::new_v4();
        let family_id = FamilyId::from_uuid_unchecked(raw);

        let json = serde_json::to_string(&family_id).unwrap();
        assert_eq!(json, format!("\"{}\"", raw));

        let deserialized: FamilyId = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized, family_id);
    }
}
