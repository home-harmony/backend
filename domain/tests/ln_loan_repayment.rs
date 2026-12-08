//! Blind spec-backed conformance tests for `backend/specs/domain/loan-repayment.md` (`LN-03`..`LN-05`).

use chrono::{DateTime, Duration, NaiveDate, Utc};
use rust_decimal_macros::dec;

use domain::{
    debt::{
        AnnualInterestRate, Loan, LoanKind, LoanKindName, LoanKindParams, LoanName,
        RegisterLoanParams,
    },
    errors::DomainError,
    events::DomainEvent,
    shared_kernel::{
        CurrencyCode, FamilyActor, FamilyId, GuestPermission, LoanKindId, MemberId,
        NonNegativeMoney, PositiveMoney, Role,
    },
};

#[test]
fn ln_03_system_loan_kind_rejects_rename_and_soft_delete() {
    let mut kind = system_kind().unwrap();
    let owner = actor(Role::Owner);
    let new_name = LoanKindName::try_new("Renamed").unwrap();

    assert_eq!(
        kind.rename_at(owner, new_name, base_time()),
        Err(DomainError::CannotModifySystemLoanKind {
            loan_kind_id: kind.id(),
        })
    );
    assert_eq!(
        kind.soft_delete_at(owner, base_time()),
        Err(DomainError::CannotModifySystemLoanKind {
            loan_kind_id: kind.id(),
        })
    );
    assert_eq!(kind.name().as_str(), "Mortgage");
    assert!(!kind.is_deleted());
}

#[test]
fn ln_04_create_custom_loan_kind_generates_code_and_emits_event() {
    let family_id = FamilyId::new_v4();
    let name = LoanKindName::try_new("Credit Prima Casa").unwrap();
    let now = base_time();
    let (kind, events) =
        LoanKind::create_custom_at(family_id, actor(Role::Member), name.clone(), now).unwrap();

    assert_eq!(kind.family_id(), Some(family_id));
    assert!(!kind.is_system());
    assert!(!kind.is_deleted());
    assert!(kind.code().starts_with("custom_") && kind.code().len() == 19);
    assert!(
        kind.code()[7..]
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    );
    assert!(matches!(
        events.as_slice(),
        [DomainEvent::LoanKindCreated { family_id: f, loan_kind_id, code, name: n, occurred_at }]
            if *f == family_id && *loan_kind_id == kind.id() && code == kind.code() && n == &name && *occurred_at == now
    ));
    assert_eq!(
        LoanKind::create_custom_at(family_id, actor(Role::Guest), name, now),
        Err(DomainError::InsufficientRole { role: Role::Guest })
    );
}

#[test]
fn ln_05_soft_deleted_loan_kind_preserves_loan_ref_and_blocks_new_loans_or_renames() {
    let family_id = FamilyId::new_v4();
    let owner = actor(Role::Owner);
    let now = base_time();
    let (mut kind, _) = LoanKind::create_custom_at(
        family_id,
        owner,
        LoanKindName::try_new("Prima Casa").unwrap(),
        now,
    )
    .unwrap();
    let (loan, _) =
        Loan::register_at(sample_loan_params(family_id, owner).unwrap(), &kind, now).unwrap();

    let events = kind
        .soft_delete_at(owner, now + Duration::minutes(1))
        .unwrap();
    assert!(events.is_empty());
    assert_eq!(kind.deleted_at(), Some(now + Duration::minutes(1)));
    assert_eq!(loan.loan_kind_id(), kind.id());
    assert_eq!(
        Loan::register_at(sample_loan_params(family_id, owner).unwrap(), &kind, now),
        Err(DomainError::LoanKindDeleted {
            loan_kind_id: kind.id(),
        })
    );
    assert_eq!(
        kind.rename_at(owner, LoanKindName::try_new("Renamed").unwrap(), now),
        Err(DomainError::LoanKindDeleted {
            loan_kind_id: kind.id(),
        })
    );
}

fn actor(role: Role) -> FamilyActor {
    let perms = if role == Role::Guest {
        &[GuestPermission::ViewLoans][..]
    } else {
        &[]
    };
    FamilyActor::new(MemberId::new_v4(), role, perms)
}

fn base_time() -> DateTime<Utc> {
    DateTime::UNIX_EPOCH + Duration::days(20_000)
}

fn system_kind() -> Result<LoanKind, DomainError> {
    Ok(LoanKind::reconstitute(LoanKindParams {
        id: LoanKindId::new_v4(),
        family_id: None,
        code: "mortgage".to_owned(),
        name: LoanKindName::try_new("Mortgage")?,
        is_system: true,
        sort_order: 1,
        deleted_at: None,
    }))
}

fn sample_loan_params(
    family_id: FamilyId,
    actor: FamilyActor,
) -> Result<RegisterLoanParams, DomainError> {
    let eur = CurrencyCode::try_new("EUR")?;
    let date = NaiveDate::from_ymd_opt(2026, 12, 15).ok_or(DomainError::Internal {
        message: "invalid test date".to_owned(),
    })?;
    Ok(RegisterLoanParams {
        family_id,
        actor,
        name: LoanName::try_new("Apartment")?,
        lender: None,
        principal: PositiveMoney::new(dec!(10000.00), eur.clone())?,
        current_balance: NonNegativeMoney::new(dec!(9000.00), eur.clone())?,
        annual_interest_rate: AnnualInterestRate::from_percent_str("7.99")?,
        monthly_payment: PositiveMoney::new(dec!(300.00), eur)?,
        next_payment_date: date,
        opened_at: date,
        expected_payoff_date: None,
    })
}
