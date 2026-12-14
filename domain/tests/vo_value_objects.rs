//! Blind conformance tests for `backend/specs/domain/value-objects.md` (`VO-01`..`VO-23`).

use chrono::{Duration, TimeZone, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

use domain::accounts::value_objects::account_fields::{
    AccountNameError, BankNameError, LastFourError,
};
use domain::accounts::{AccountName, BankName, LastFour};
use domain::debt::value_objects::loan_fields::{LenderNameError, LoanKindNameError, LoanNameError};
use domain::debt::{AnnualInterestRate, DebtError, LenderName, LoanKindName, LoanName};
use domain::errors::DomainError;
use domain::family::value_objects::email::EmailError;
use domain::family::value_objects::family_name::FamilyNameError;
use domain::family::value_objects::invite_ttl::InviteTtlError;
use domain::family::value_objects::member_display_name::MemberDisplayNameError;
use domain::family::value_objects::relationship::RelationshipError;
use domain::family::{
    Email, FamilyError, FamilyName, InviteTokenHash, InviteTtl, MAX_INVITE_TTL_SECONDS,
    MemberDisplayName, Relationship,
};
use domain::ledger::value_objects::ledger_fields::{
    CategoryIconError, CategoryNameError, TagError, TransactionDescriptionError,
};
use domain::ledger::{
    CategoryIcon, CategoryName, LedgerError, MAX_TAGS_PER_TRANSACTION, Tag, TransactionDescription,
    validate_tags,
};
use domain::shared_kernel::currency_code::CurrencyCodeError;
use domain::shared_kernel::hex_color::HexColorError;
use domain::shared_kernel::{
    CurrencyCode, HexColor, InviteTokenId, NonNegativeMoney, PositiveMoney, SignedMoney, YearMonth,
};

#[test]
fn vo_04_currency_code_enforces_three_trimmed_uppercase_ascii_letters() {
    let usd = CurrencyCode::try_new("USD").unwrap();
    assert_eq!(usd.as_str(), "USD");

    let eur = CurrencyCode::try_new("  EUR  ").unwrap();
    assert_eq!(eur.as_str(), "EUR");

    for invalid in ["usd", "US", "USDD", "", "   ", "U$D"] {
        let err = CurrencyCode::try_new(invalid).unwrap_err();
        assert!(matches!(err, CurrencyCodeError::PredicateViolated));
        assert!(matches!(
            DomainError::from(err),
            DomainError::InvalidCurrencyCode { .. }
        ));
    }
}

#[test]
fn vo_05_family_name_trims_and_enforces_1_to_200_unicode_chars() {
    let trimmed = FamilyName::try_new("  Smith Family  ").unwrap();
    assert_eq!(trimmed.as_str(), "Smith Family");

    for empty in ["", "   "] {
        let err = FamilyName::try_new(empty).unwrap_err();
        assert!(matches!(err, FamilyNameError::NotEmptyViolated));
        assert!(matches!(
            DomainError::from(err),
            DomainError::Family(FamilyError::InvalidFamilyName { .. })
        ));
    }

    let max_ascii = "a".repeat(200);
    assert_eq!(FamilyName::try_new(&max_ascii).unwrap().as_str(), max_ascii);

    let max_unicode = "é".repeat(200);
    assert_eq!(
        FamilyName::try_new(&max_unicode).unwrap().as_str(),
        max_unicode
    );

    let too_long = "a".repeat(201);
    let err = FamilyName::try_new(&too_long).unwrap_err();
    assert!(matches!(err, FamilyNameError::LenCharMaxViolated));
    assert!(matches!(
        DomainError::from(err),
        DomainError::Family(FamilyError::InvalidFamilyName { .. })
    ));
}

#[test]
fn vo_07_display_name_trims_and_enforces_1_to_100_unicode_chars() {
    let trimmed = MemberDisplayName::try_new("  Alice  ").unwrap();
    assert_eq!(trimmed.as_str(), "Alice");

    for empty in ["", "   "] {
        let err = MemberDisplayName::try_new(empty).unwrap_err();
        assert!(matches!(err, MemberDisplayNameError::NotEmptyViolated));
        assert!(matches!(
            DomainError::from(err),
            DomainError::Family(FamilyError::InvalidDisplayName { .. })
        ));
    }

    let max_chars = "a".repeat(100);
    assert_eq!(
        MemberDisplayName::try_new(&max_chars).unwrap().as_str(),
        max_chars
    );

    let over_max = "a".repeat(101);
    let err = MemberDisplayName::try_new(&over_max).unwrap_err();
    assert!(matches!(err, MemberDisplayNameError::LenCharMaxViolated));
    assert!(matches!(
        DomainError::from(err),
        DomainError::Family(FamilyError::InvalidDisplayName { .. })
    ));
}

#[test]
fn vo_08_email_trims_lowercases_and_enforces_bounded_rfc_syntax() {
    let normalized = Email::try_new("  Alice@Example.COM  ").unwrap();
    assert_eq!(normalized.as_str(), "alice@example.com");

    for empty in ["", "   "] {
        let err = Email::try_new(empty).unwrap_err();
        assert!(matches!(err, EmailError::NotEmptyViolated));
        assert!(matches!(
            DomainError::from(err),
            DomainError::Family(FamilyError::InvalidEmail { .. })
        ));
    }

    let max_254 = format!(
        "{}@{}.{}.{}.com",
        "a".repeat(64),
        "b".repeat(63),
        "c".repeat(63),
        "d".repeat(57)
    );
    assert_eq!(max_254.len(), 254);
    assert!(Email::try_new(&max_254).is_ok());

    let over_255 = format!(
        "{}@{}.{}.{}.com",
        "a".repeat(64),
        "b".repeat(63),
        "c".repeat(63),
        "d".repeat(58)
    );
    assert_eq!(over_255.len(), 255);

    for invalid in [
        "alice@localhost",
        "alice@[127.0.0.1]",
        "Alice <alice@example.com>",
        "\"quoted\"@example.com",
        "alice@example.c",
        "alice@example.123",
        over_255.as_str(),
    ] {
        let err = Email::try_new(invalid).unwrap_err();
        assert!(matches!(err, EmailError::PredicateViolated));
        assert!(matches!(
            DomainError::from(err),
            DomainError::Family(FamilyError::InvalidEmail { .. })
        ));
    }
}

#[test]
fn vo_09_relationship_trims_and_enforces_1_to_50_unicode_chars() {
    let trimmed = Relationship::try_new("  Grandma  ").unwrap();
    assert_eq!(trimmed.as_str(), "Grandma");

    for empty in ["", "   "] {
        let err = Relationship::try_new(empty).unwrap_err();
        assert!(matches!(err, RelationshipError::NotEmptyViolated));
        assert!(matches!(
            DomainError::from(err),
            DomainError::Family(FamilyError::InvalidRelationship { .. })
        ));
    }

    let max_chars = "a".repeat(50);
    assert_eq!(
        Relationship::try_new(&max_chars).unwrap().as_str(),
        max_chars
    );

    let over_max = "a".repeat(51);
    let err = Relationship::try_new(&over_max).unwrap_err();
    assert!(matches!(err, RelationshipError::LenCharMaxViolated));
    assert!(matches!(
        DomainError::from(err),
        DomainError::Family(FamilyError::InvalidRelationship { .. })
    ));
}

#[test]
fn vo_10_invite_ttl_enforces_1_to_30_days_whole_seconds() {
    assert_eq!(MAX_INVITE_TTL_SECONDS, 2_592_000);
    assert_eq!(InviteTtl::try_new(1).unwrap().into_inner(), 1);
    assert_eq!(InviteTtl::from_days(30).unwrap().into_inner(), 2_592_000);
    assert_eq!(
        InviteTtl::try_from_duration(Duration::seconds(60))
            .unwrap()
            .into_inner(),
        60
    );

    for non_positive in [0, -1] {
        let err = InviteTtl::try_new(non_positive).unwrap_err();
        assert!(matches!(err, InviteTtlError::GreaterViolated));
        assert!(matches!(
            DomainError::from(err),
            DomainError::Family(FamilyError::InvalidInviteTtl { .. })
        ));
    }

    let over_max = InviteTtl::try_new(2_592_001).unwrap_err();
    assert!(matches!(over_max, InviteTtlError::LessOrEqualViolated));
    assert!(matches!(
        InviteTtl::from_days(31),
        Err(DomainError::Family(FamilyError::InvalidInviteTtl { .. }))
    ));
    assert!(matches!(
        InviteTtl::from_hours(i64::MAX),
        Err(DomainError::Family(FamilyError::InvalidInviteTtl { .. }))
    ));
    assert!(matches!(
        InviteTtl::from_days(i64::MAX),
        Err(DomainError::Family(FamilyError::InvalidInviteTtl { .. }))
    ));
    assert!(matches!(
        InviteTtl::try_from_duration(Duration::zero()),
        Err(DomainError::Family(FamilyError::InvalidInviteTtl { .. }))
    ));
    assert!(matches!(
        InviteTtl::try_from_duration(Duration::milliseconds(1500)),
        Err(DomainError::Family(FamilyError::InvalidInviteTtl { .. }))
    ));
    assert!(matches!(
        InviteTtl::try_from_duration(Duration::seconds(2_592_001)),
        Err(DomainError::Family(FamilyError::InvalidInviteTtl { .. }))
    ));
}

#[test]
fn vo_11_display_text_vos_reject_control_and_bidi_characters() {
    let ok = "  Família da Silva  ";
    assert_eq!(
        FamilyName::try_new(ok).unwrap().as_str(),
        "Família da Silva"
    );
    assert_eq!(
        MemberDisplayName::try_new(ok).unwrap().as_str(),
        "Família da Silva"
    );
    assert_eq!(
        Relationship::try_new(ok).unwrap().as_str(),
        "Família da Silva"
    );

    for bad in [
        "Alice\0",
        "Alice\nBob",
        "Alice\x1b[31m",
        "Alice\u{202E}boB",
        "Alice\u{2066}x",
    ] {
        assert!(matches!(
            FamilyName::try_new(bad),
            Err(FamilyNameError::PredicateViolated)
        ));
        assert!(matches!(
            MemberDisplayName::try_new(bad),
            Err(MemberDisplayNameError::PredicateViolated)
        ));
        assert!(matches!(
            Relationship::try_new(bad),
            Err(RelationshipError::PredicateViolated)
        ));
    }
}

#[test]
fn vo_12_invite_token_hash_is_64_lowercase_hex_and_matches_token() {
    let token = InviteTokenId::new_v4();
    let hash = InviteTokenHash::from_token_id(token);
    assert_eq!(hash.as_str().len(), 64);
    assert!(hash.matches_token(token));
    assert!(!hash.matches_token(InviteTokenId::new_v4()));
    assert_eq!(
        hash,
        InviteTokenHash::try_new(format!("  {}  ", hash.as_str())).unwrap()
    );

    for bad in ["A".repeat(64), "a".repeat(63), "g".repeat(64)] {
        assert!(matches!(
            InviteTokenHash::try_new(&bad),
            Err(DomainError::InvariantViolation { .. })
        ));
    }
}

#[test]
fn vo_13_signed_money_supports_negative_zero_positive_with_currency_checks() {
    let usd = CurrencyCode::try_new("USD").unwrap();
    let eur = CurrencyCode::try_new("EUR").unwrap();
    let neg = SignedMoney::new(dec!(-120.50), usd.clone());
    let pos = SignedMoney::new(dec!(20.50), usd.clone());
    let zero = SignedMoney::zero(usd.clone());
    assert!(neg.is_negative() && pos.is_positive() && zero.is_zero());

    assert_eq!(
        neg.add(&pos).unwrap(),
        SignedMoney::new(dec!(-100.00), usd.clone())
    );
    assert_eq!(
        SignedMoney::new(dec!(10.00), usd.clone())
            .sub(&SignedMoney::new(dec!(25.00), usd.clone()))
            .unwrap(),
        SignedMoney::new(dec!(-15.00), usd.clone())
    );
    assert_eq!(
        neg.negate().unwrap(),
        SignedMoney::new(dec!(120.50), usd.clone())
    );
    assert!(matches!(
        SignedMoney::new(dec!(-10.00), usd).add(&SignedMoney::new(dec!(10.00), eur)),
        Err(DomainError::CurrencyMismatch { .. })
    ));
    let max_usd = SignedMoney::new(Decimal::MAX, CurrencyCode::try_new("USD").unwrap());
    let one_usd = SignedMoney::new(dec!(1), CurrencyCode::try_new("USD").unwrap());
    assert!(matches!(
        max_usd.add(&one_usd),
        Err(DomainError::ArithmeticOverflow { .. })
    ));
    assert!(matches!(
        SignedMoney::new(Decimal::MIN, CurrencyCode::try_new("USD").unwrap()).sub(&one_usd),
        Err(DomainError::ArithmeticOverflow { .. })
    ));
}

#[test]
fn vo_14_positive_money_requires_strictly_positive_amounts() {
    let usd = CurrencyCode::try_new("USD").unwrap();
    let min_pos = PositiveMoney::new(dec!(0.0001), usd.clone()).unwrap();
    assert_eq!(min_pos.amount(), dec!(0.0001));
    assert_eq!(min_pos.currency(), &usd);

    for non_pos in [dec!(0.00), dec!(-0.01)] {
        assert_eq!(
            PositiveMoney::new(non_pos, usd.clone()),
            Err(DomainError::NonPositiveAmount { amount: non_pos })
        );
    }
    let bad_json = r#"{"amount":"0.00","currency":"USD"}"#;
    assert!(serde_json::from_str::<PositiveMoney>(bad_json).is_err());
}

#[test]
fn vo_15_account_and_bank_names_enforce_bounds_and_hygiene() {
    assert_eq!(AccountName::try_new(" a ").unwrap().as_str(), "a");
    assert_eq!(
        AccountName::try_new("a".repeat(200))
            .unwrap()
            .as_str()
            .len(),
        200
    );
    assert!(matches!(
        AccountName::try_new("   "),
        Err(AccountNameError::NotEmptyViolated)
    ));
    assert!(matches!(
        AccountName::try_new("a".repeat(201)),
        Err(AccountNameError::LenCharMaxViolated)
    ));
    assert!(matches!(
        AccountName::try_new("Card\0"),
        Err(AccountNameError::PredicateViolated)
    ));

    assert_eq!(BankName::try_new(" b ").unwrap().as_str(), "b");
    assert_eq!(
        BankName::try_new("b".repeat(100)).unwrap().as_str().len(),
        100
    );
    assert!(matches!(
        BankName::try_new(""),
        Err(BankNameError::NotEmptyViolated)
    ));
    assert!(matches!(
        BankName::try_new("b".repeat(101)),
        Err(BankNameError::LenCharMaxViolated)
    ));
    assert!(matches!(
        BankName::try_new("Bank\u{202E}"),
        Err(BankNameError::PredicateViolated)
    ));
}

#[test]
fn vo_16_last_four_and_hex_color_validate_and_normalize() {
    assert_eq!(LastFour::try_new(" 0042 ").unwrap().as_str(), "0042");
    for bad in ["42", "12345", "12a4"] {
        assert!(matches!(
            LastFour::try_new(bad),
            Err(LastFourError::PredicateViolated)
        ));
    }
    assert_eq!(HexColor::try_new(" #1a2b3c ").unwrap().as_str(), "#1A2B3C");
    for bad in ["1A2B3C", "#FFF", "#12345G"] {
        assert!(matches!(
            HexColor::try_new(bad),
            Err(HexColorError::PredicateViolated)
        ));
    }
}

#[test]
fn vo_17_year_month_validates_format_and_leap_end_of_month_utc() {
    let leap = YearMonth::try_new(" 2024-02 ").unwrap();
    let expected_leap =
        Utc.with_ymd_and_hms(2024, 2, 29, 23, 59, 59).unwrap() + Duration::microseconds(999_999);
    assert_eq!(leap.end_of_month_utc(), expected_leap);

    let non_leap = YearMonth::try_new("2026-02").unwrap();
    let expected_non_leap =
        Utc.with_ymd_and_hms(2026, 2, 28, 23, 59, 59).unwrap() + Duration::microseconds(999_999);
    assert_eq!(non_leap.end_of_month_utc(), expected_non_leap);
    assert!(Utc.with_ymd_and_hms(2026, 3, 1, 0, 0, 0).unwrap() > non_leap.end_of_month_utc());

    for bad in ["2026-00", "2026-13", "26-03", "2026/03"] {
        assert!(matches!(
            YearMonth::try_new(bad),
            Err(DomainError::InvalidYearMonth { .. })
        ));
    }
}

#[test]
fn vo_18_category_tag_and_description_vos_enforce_bounds_hygiene_and_tag_cap() {
    assert_eq!(
        CategoryName::try_new("c".repeat(100))
            .unwrap()
            .as_str()
            .len(),
        100
    );
    assert!(matches!(
        CategoryName::try_new("c".repeat(101)),
        Err(CategoryNameError::LenCharMaxViolated)
    ));
    assert_eq!(
        CategoryIcon::try_new("i".repeat(50))
            .unwrap()
            .as_str()
            .len(),
        50
    );
    assert!(matches!(
        CategoryIcon::try_new("i".repeat(51)),
        Err(CategoryIconError::LenCharMaxViolated)
    ));
    assert_eq!(Tag::try_new("t".repeat(40)).unwrap().as_str().len(), 40);
    assert!(matches!(
        Tag::try_new("t".repeat(41)),
        Err(TagError::LenCharMaxViolated)
    ));
    assert_eq!(
        TransactionDescription::try_new("d".repeat(500))
            .unwrap()
            .as_str()
            .len(),
        500
    );
    assert!(matches!(
        TransactionDescription::try_new("d".repeat(501)),
        Err(TransactionDescriptionError::LenCharMaxViolated)
    ));
    assert!(matches!(
        TransactionDescription::try_new("note\0"),
        Err(TransactionDescriptionError::PredicateViolated)
    ));
    assert_eq!(MAX_TAGS_PER_TRANSACTION, 20);
    let twenty_one: Vec<String> = (1..=21).map(|i| format!("tag-{i}")).collect();
    assert_eq!(
        validate_tags(&twenty_one),
        Err(DomainError::Ledger(LedgerError::TooManyTags { max: 20 }))
    );
    let dedup = validate_tags([" food ", "food", "groceries"]).unwrap();
    assert_eq!(dedup.len(), 2);
}

#[test]
fn vo_19_loan_name_enforces_trimmed_bounds_and_hygiene() {
    assert_eq!(
        LoanName::try_new("  Mortgage  ").unwrap().as_str(),
        "Mortgage"
    );
    assert_eq!(
        LoanName::try_new("a".repeat(200)).unwrap().as_str().len(),
        200
    );
    for empty in ["", "   "] {
        let err = LoanName::try_new(empty).unwrap_err();
        assert!(matches!(err, LoanNameError::NotEmptyViolated));
        assert!(matches!(
            DomainError::from(err),
            DomainError::Debt(DebtError::InvalidLoanName { .. })
        ));
    }
    let too_long = LoanName::try_new("a".repeat(201)).unwrap_err();
    assert!(matches!(too_long, LoanNameError::LenCharMaxViolated));
    assert!(matches!(
        DomainError::from(too_long),
        DomainError::Debt(DebtError::InvalidLoanName { .. })
    ));
    let bad = LoanName::try_new("Car\u{202E}loan").unwrap_err();
    assert!(matches!(bad, LoanNameError::PredicateViolated));
    assert!(matches!(
        DomainError::from(bad),
        DomainError::Debt(DebtError::InvalidLoanName { .. })
    ));
}

#[test]
fn vo_20_lender_name_enforces_trimmed_bounds_and_hygiene() {
    assert_eq!(LenderName::try_new("  maib  ").unwrap().as_str(), "maib");
    assert_eq!(
        LenderName::try_new("b".repeat(200)).unwrap().as_str().len(),
        200
    );
    let empty = LenderName::try_new("").unwrap_err();
    assert!(matches!(empty, LenderNameError::NotEmptyViolated));
    assert!(matches!(
        DomainError::from(empty),
        DomainError::Debt(DebtError::InvalidLenderName { .. })
    ));
    let too_long = LenderName::try_new("b".repeat(201)).unwrap_err();
    assert!(matches!(too_long, LenderNameError::LenCharMaxViolated));
    assert!(matches!(
        DomainError::from(too_long),
        DomainError::Debt(DebtError::InvalidLenderName { .. })
    ));
    let bad = LenderName::try_new("Bank\nCorp").unwrap_err();
    assert!(matches!(bad, LenderNameError::PredicateViolated));
    assert!(matches!(
        DomainError::from(bad),
        DomainError::Debt(DebtError::InvalidLenderName { .. })
    ));
}

#[test]
fn vo_21_loan_kind_name_enforces_trimmed_bounds_and_hygiene() {
    assert_eq!(
        LoanKindName::try_new("Credit Prima Casa").unwrap().as_str(),
        "Credit Prima Casa"
    );
    assert_eq!(
        LoanKindName::try_new("c".repeat(200))
            .unwrap()
            .as_str()
            .len(),
        200
    );
    let empty = LoanKindName::try_new("").unwrap_err();
    assert!(matches!(empty, LoanKindNameError::NotEmptyViolated));
    assert!(matches!(
        DomainError::from(empty),
        DomainError::Debt(DebtError::InvalidLoanKindName { .. })
    ));
    let too_long = LoanKindName::try_new("c".repeat(201)).unwrap_err();
    assert!(matches!(too_long, LoanKindNameError::LenCharMaxViolated));
    assert!(matches!(
        DomainError::from(too_long),
        DomainError::Debt(DebtError::InvalidLoanKindName { .. })
    ));
    let bad = LoanKindName::try_new("Kind\0").unwrap_err();
    assert!(matches!(bad, LoanKindNameError::PredicateViolated));
    assert!(matches!(
        DomainError::from(bad),
        DomainError::Debt(DebtError::InvalidLoanKindName { .. })
    ));
}

#[test]
fn vo_22_annual_interest_rate_converts_percent_and_fraction_exactly() {
    let rate = AnnualInterestRate::from_percent_str("24.99").unwrap();
    assert_eq!(rate.as_fraction(), dec!(0.2499));
    assert_eq!(rate.to_percent_string(), "24.99");
    assert_eq!(
        AnnualInterestRate::from_percent_str(&rate.to_percent_string()),
        Ok(rate)
    );

    let zero = AnnualInterestRate::from_percent(dec!(0)).unwrap();
    assert_eq!(zero.as_fraction(), dec!(0));
    assert_eq!(zero.to_percent_string(), "0");
    assert_eq!(
        AnnualInterestRate::from_percent_str("5.00")
            .unwrap()
            .to_percent_string(),
        "5"
    );

    let max = AnnualInterestRate::from_percent(dec!(999.9999)).unwrap();
    assert_eq!(max.as_fraction(), dec!(9.999999));
    assert_eq!(AnnualInterestRate::from_fraction(dec!(9.999999)), Ok(max));

    for bad_pct in ["1000", "-0.01", "24.99991"] {
        assert!(matches!(
            AnnualInterestRate::from_percent_str(bad_pct),
            Err(DomainError::Debt(DebtError::InvalidInterestRate { .. }))
        ));
    }
    for bad_frac in [dec!(10), dec!(-0.000001)] {
        assert!(matches!(
            AnnualInterestRate::from_fraction(bad_frac),
            Err(DomainError::Debt(DebtError::InvalidInterestRate { .. }))
        ));
    }
}

#[test]
fn vo_23_generic_money_enforces_non_negative_bounds_and_sign_conversions() {
    let eur = CurrencyCode::try_new("EUR").unwrap();
    let usd = CurrencyCode::try_new("USD").unwrap();
    let zero = NonNegativeMoney::new(dec!(0.00), eur.clone()).unwrap();
    assert!(zero.is_zero());
    assert_eq!(NonNegativeMoney::zero(eur.clone()), zero);
    assert_eq!(
        NonNegativeMoney::new(dec!(-0.01), eur.clone()),
        Err(DomainError::NegativeAmount {
            amount: dec!(-0.01)
        })
    );
    assert!(
        serde_json::from_str::<NonNegativeMoney>(r#"{"amount":"-1.00","currency":"EUR"}"#).is_err()
    );

    let five = NonNegativeMoney::new(dec!(5.00), eur.clone()).unwrap();
    let ten_pos = PositiveMoney::new(dec!(10.00), usd.clone()).unwrap();
    let ten_nn = NonNegativeMoney::from(ten_pos.clone());
    assert_eq!(ten_pos, ten_nn);
    assert_eq!(SignedMoney::from(ten_nn.clone()).amount(), dec!(10.00));
    assert!(matches!(
        five.add(&ten_nn),
        Err(DomainError::CurrencyMismatch { .. })
    ));
    let max_eur = NonNegativeMoney::new(Decimal::MAX, eur.clone()).unwrap();
    assert!(matches!(
        max_eur.add(&five),
        Err(DomainError::ArithmeticOverflow { .. })
    ));
    assert!(matches!(
        zero.checked_sub(&five),
        Err(DomainError::NegativeAmount { .. })
    ));
    assert!(matches!(
        NonNegativeMoney::try_from(SignedMoney::new(dec!(-0.01), eur)),
        Err(DomainError::NegativeAmount { .. })
    ));
    assert!(matches!(
        PositiveMoney::try_from(zero),
        Err(DomainError::NonPositiveAmount { .. })
    ));
}
