//! Idempotent post-migration database seeding.
//!
//! Aurora DSQL DDL migrations (`backend/migrations/*.sql`) strictly disallow DML
//! statements (`INSERT`, `UPDATE`, `DELETE`). Therefore, global system defaults
//! (`family_id IS NULL`) for `ledger_categories` and `debt_loan_kinds` are inserted here
//! inside a `retry_on_occ` transaction from `migrate_runner` (and PG16 test setups).

use std::collections::BTreeSet;

use anyhow::{Context, Result, ensure};
use aurora_dsql_sqlx_connector::{OCCRetryConfig, retry_on_occ};
use sqlx::PgPool;
use uuid::Uuid;

use domain::debt::LoanKindName;
use domain::ledger::{CategoryIcon, CategoryKind, CategoryName};
use domain::shared_kernel::{HexColor, LoanKindId};

/// Compile-time definition of a read-only global system category (`family_id IS NULL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemCategorySeed {
    pub id: Uuid,
    pub name: &'static str,
    pub kind: CategoryKind,
    pub icon: &'static str,
    pub color: &'static str,
}

/// Curated system default categories shared across all family workspaces.
pub const SYSTEM_CATEGORIES: &[SystemCategorySeed] = &[
    SystemCategorySeed {
        id: Uuid::from_u128(0x9b1deb4d_3b7d_4bad_9bdd_2b0d7b3dcb01),
        name: "Salary",
        kind: CategoryKind::Income,
        icon: "briefcase",
        color: "#15803D",
    },
    SystemCategorySeed {
        id: Uuid::from_u128(0x9b1deb4d_3b7d_4bad_9bdd_2b0d7b3dcb02),
        name: "Bonus & Gifts",
        kind: CategoryKind::Income,
        icon: "gift",
        color: "#16A34A",
    },
    SystemCategorySeed {
        id: Uuid::from_u128(0x9b1deb4d_3b7d_4bad_9bdd_2b0d7b3dcb03),
        name: "Interest & Dividends",
        kind: CategoryKind::Income,
        icon: "trending-up",
        color: "#0D9488",
    },
    SystemCategorySeed {
        id: Uuid::from_u128(0x9b1deb4d_3b7d_4bad_9bdd_2b0d7b3dcb04),
        name: "Other Income",
        kind: CategoryKind::Income,
        icon: "plus-circle",
        color: "#059669",
    },
    SystemCategorySeed {
        id: Uuid::from_u128(0x9b1deb4d_3b7d_4bad_9bdd_2b0d7b3dcb05),
        name: "Groceries",
        kind: CategoryKind::Expense,
        icon: "shopping-cart",
        color: "#EA580C",
    },
    SystemCategorySeed {
        id: Uuid::from_u128(0x9b1deb4d_3b7d_4bad_9bdd_2b0d7b3dcb06),
        name: "Housing & Rent",
        kind: CategoryKind::Expense,
        icon: "home",
        color: "#2563EB",
    },
    SystemCategorySeed {
        id: Uuid::from_u128(0x9b1deb4d_3b7d_4bad_9bdd_2b0d7b3dcb07),
        name: "Utilities",
        kind: CategoryKind::Expense,
        icon: "zap",
        color: "#CA8A04",
    },
    SystemCategorySeed {
        id: Uuid::from_u128(0x9b1deb4d_3b7d_4bad_9bdd_2b0d7b3dcb08),
        name: "Dining Out",
        kind: CategoryKind::Expense,
        icon: "utensils",
        color: "#E11D48",
    },
    SystemCategorySeed {
        id: Uuid::from_u128(0x9b1deb4d_3b7d_4bad_9bdd_2b0d7b3dcb09),
        name: "Transportation",
        kind: CategoryKind::Expense,
        icon: "car",
        color: "#4F46E5",
    },
    SystemCategorySeed {
        id: Uuid::from_u128(0x9b1deb4d_3b7d_4bad_9bdd_2b0d7b3dcb0a),
        name: "Healthcare",
        kind: CategoryKind::Expense,
        icon: "heart-pulse",
        color: "#DC2626",
    },
    SystemCategorySeed {
        id: Uuid::from_u128(0x9b1deb4d_3b7d_4bad_9bdd_2b0d7b3dcb0b),
        name: "Education",
        kind: CategoryKind::Expense,
        icon: "graduation-cap",
        color: "#7C3AED",
    },
    SystemCategorySeed {
        id: Uuid::from_u128(0x9b1deb4d_3b7d_4bad_9bdd_2b0d7b3dcb0c),
        name: "Entertainment",
        kind: CategoryKind::Expense,
        icon: "film",
        color: "#9333EA",
    },
    SystemCategorySeed {
        id: Uuid::from_u128(0x9b1deb4d_3b7d_4bad_9bdd_2b0d7b3dcb0d),
        name: "Shopping",
        kind: CategoryKind::Expense,
        icon: "shopping-bag",
        color: "#DB2777",
    },
    SystemCategorySeed {
        id: Uuid::from_u128(0x9b1deb4d_3b7d_4bad_9bdd_2b0d7b3dcb0e),
        name: "Subscriptions",
        kind: CategoryKind::Expense,
        icon: "repeat",
        color: "#0284C7",
    },
    SystemCategorySeed {
        id: Uuid::from_u128(0x9b1deb4d_3b7d_4bad_9bdd_2b0d7b3dcb0f),
        name: "Account Transfer",
        kind: CategoryKind::Transfer,
        icon: "arrow-left-right",
        color: "#475569",
    },
    SystemCategorySeed {
        id: Uuid::from_u128(0x9b1deb4d_3b7d_4bad_9bdd_2b0d7b3dcb10),
        name: "ATM Cash Withdrawal",
        kind: CategoryKind::Transfer,
        icon: "banknote",
        color: "#0F766E",
    },
];

/// Compile-time definition of a read-only global system loan kind (`family_id IS NULL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemLoanKindSeed {
    pub id: Uuid,
    pub code: &'static str,
    pub name: &'static str,
    pub sort_order: i16,
}

/// Curated system default loan kinds shared across all family workspaces (`ADR-0007`).
pub const SYSTEM_LOAN_KINDS: &[SystemLoanKindSeed] = &[
    SystemLoanKindSeed {
        id: Uuid::from_u128(0x2a7f3c10_8e4b_4d2a_9f1e_5c8a6b4d0101),
        code: "mortgage",
        name: "Mortgage",
        sort_order: 1,
    },
    SystemLoanKindSeed {
        id: Uuid::from_u128(0x2a7f3c10_8e4b_4d2a_9f1e_5c8a6b4d0102),
        code: "car_loan",
        name: "Car Loan",
        sort_order: 2,
    },
    SystemLoanKindSeed {
        id: Uuid::from_u128(0x2a7f3c10_8e4b_4d2a_9f1e_5c8a6b4d0103),
        code: "personal_loan",
        name: "Personal Loan",
        sort_order: 3,
    },
    SystemLoanKindSeed {
        id: Uuid::from_u128(0x2a7f3c10_8e4b_4d2a_9f1e_5c8a6b4d0104),
        code: "credit_card",
        name: "Credit Card",
        sort_order: 4,
    },
    SystemLoanKindSeed {
        id: Uuid::from_u128(0x2a7f3c10_8e4b_4d2a_9f1e_5c8a6b4d0105),
        code: "student_loan",
        name: "Student Loan",
        sort_order: 5,
    },
    SystemLoanKindSeed {
        id: Uuid::from_u128(0x2a7f3c10_8e4b_4d2a_9f1e_5c8a6b4d0106),
        code: "medical_debt",
        name: "Medical Debt",
        sort_order: 6,
    },
    SystemLoanKindSeed {
        id: Uuid::from_u128(0x2a7f3c10_8e4b_4d2a_9f1e_5c8a6b4d0107),
        code: "payday_loan",
        name: "Payday Loan",
        sort_order: 7,
    },
    SystemLoanKindSeed {
        id: Uuid::from_u128(0x2a7f3c10_8e4b_4d2a_9f1e_5c8a6b4d0108),
        code: "heloc",
        name: "Home Equity Line of Credit (HELOC)",
        sort_order: 8,
    },
    SystemLoanKindSeed {
        id: Uuid::from_u128(0x2a7f3c10_8e4b_4d2a_9f1e_5c8a6b4d0109),
        code: "business_loan",
        name: "Business Loan",
        sort_order: 9,
    },
    SystemLoanKindSeed {
        id: Uuid::from_u128(0x2a7f3c10_8e4b_4d2a_9f1e_5c8a6b4d010a),
        code: "family_loan",
        name: "Family Loan",
        sort_order: 10,
    },
    SystemLoanKindSeed {
        id: Uuid::from_u128(0x2a7f3c10_8e4b_4d2a_9f1e_5c8a6b4d010b),
        code: "other",
        name: "Other",
        sort_order: 11,
    },
];

/// Idempotently inserts all global system default categories (`family_id IS NULL`).
pub async fn seed_system_categories(pool: &PgPool) -> Result<u64> {
    let occ = OCCRetryConfig::default();
    retry_on_occ(&occ, || async {
        let mut tx = pool.begin().await?;
        let mut inserted = 0u64;
        for cat in SYSTEM_CATEGORIES {
            let res = sqlx::query(
                "INSERT INTO ledger_categories (id, family_id, name, kind, icon, color) \
                 VALUES ($1, NULL, $2, $3, $4, $5) ON CONFLICT (id) DO NOTHING",
            )
            .bind(cat.id)
            .bind(cat.name)
            .bind(cat.kind.as_str())
            .bind(cat.icon)
            .bind(cat.color)
            .execute(&mut *tx)
            .await?;
            inserted += res.rows_affected();
        }
        tx.commit().await?;
        Ok::<u64, sqlx::Error>(inserted)
    })
    .await
    .context("Failed to seed system default ledger_categories")
}

/// Validates static invariants of [`SYSTEM_CATEGORIES`] (unique v4 UUIDs and valid domain VOs).
pub fn validate_system_catalog() -> Result<()> {
    let mut ids = BTreeSet::new();
    for cat in SYSTEM_CATEGORIES {
        ensure!(
            cat.id.get_version_num() == 4,
            "System category {} must use UUID v4",
            cat.name
        );
        ensure!(
            ids.insert(cat.id),
            "Duplicate system category UUID: {}",
            cat.id
        );
        CategoryName::try_new(cat.name)?;
        CategoryIcon::try_new(cat.icon)?;
        HexColor::try_new(cat.color)?;
    }
    Ok(())
}

/// Idempotently inserts all global system default loan kinds (`family_id IS NULL`).
pub async fn seed_system_loan_kinds(pool: &PgPool) -> Result<u64> {
    let occ = OCCRetryConfig::default();
    retry_on_occ(&occ, || async {
        let mut tx = pool.begin().await?;
        let mut inserted = 0u64;
        for kind in SYSTEM_LOAN_KINDS {
            let res = sqlx::query(
                "INSERT INTO debt_loan_kinds (id, family_id, code, name, is_system, sort_order) \
                 VALUES ($1, NULL, $2, $3, true, $4) ON CONFLICT (id) DO NOTHING",
            )
            .bind(kind.id)
            .bind(kind.code)
            .bind(kind.name)
            .bind(kind.sort_order)
            .execute(&mut *tx)
            .await?;
            inserted += res.rows_affected();
        }
        tx.commit().await?;
        Ok::<u64, sqlx::Error>(inserted)
    })
    .await
    .context("Failed to seed system default debt_loan_kinds")
}

/// Validates static invariants of [`SYSTEM_LOAN_KINDS`] (unique RFC 9562 v4 UUIDs, codes, names).
pub fn validate_system_loan_kind_catalog() -> Result<()> {
    let mut ids = BTreeSet::new();
    let mut codes = BTreeSet::new();
    for kind in SYSTEM_LOAN_KINDS {
        LoanKindId::try_from_uuid(kind.id)
            .with_context(|| format!("System loan kind {} must be RFC 9562 UUID v4", kind.code))?;
        ensure!(
            ids.insert(kind.id),
            "Duplicate system loan kind UUID: {}",
            kind.id
        );
        ensure!(
            codes.insert(kind.code),
            "Duplicate system loan kind code: {}",
            kind.code
        );
        LoanKindName::try_new(kind.name)?;
    }
    Ok(())
}

// ─── Tests ────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_category_catalog_has_valid_unique_v4_entries() {
        validate_system_catalog().unwrap();
        assert_eq!(SYSTEM_CATEGORIES.len(), 16);
        assert!(
            SYSTEM_CATEGORIES
                .iter()
                .any(|c| c.kind == CategoryKind::Income)
        );
        assert!(
            SYSTEM_CATEGORIES
                .iter()
                .any(|c| c.kind == CategoryKind::Expense)
        );
        assert!(
            SYSTEM_CATEGORIES
                .iter()
                .any(|c| c.kind == CategoryKind::Transfer)
        );
    }

    #[test]
    fn system_loan_kind_catalog_has_11_valid_unique_rfc9562_v4_entries() {
        validate_system_loan_kind_catalog().unwrap();
        assert_eq!(SYSTEM_LOAN_KINDS.len(), 11);
        assert!(SYSTEM_LOAN_KINDS.iter().any(|k| k.code == "credit_card"));
        assert!(SYSTEM_LOAN_KINDS.iter().any(|k| k.code == "mortgage"));
        assert!(SYSTEM_LOAN_KINDS.iter().any(|k| k.code == "other"));
    }
}
