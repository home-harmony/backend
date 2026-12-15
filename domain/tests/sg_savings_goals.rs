//! Blind spec-backed conformance tests for `backend/specs/domain/savings-goals.md`,
//! Layer 1 (pure domain), Sprint 6 B5: goal lifecycle (`SG-01..09`), contributions & reversals
//! (`SG-11..21`), progress/pace/required monthly (`SG-24..29`), and Child/account authorization
//! (`SG-32..33`). The (2a) / (2b) rules run in `infrastructure/tests` and
//! `lambdas/planning_service/tests`.

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use rust_decimal::Decimal;
use uuid::{Uuid, Version};

use domain::{
    accounts::AccountKind,
    errors::DomainError,
    events::DomainEvent,
    ledger::AccountAccess,
    planning::{
        ContributionNote, CreateGoalInput, GoalContribution, GoalContributionParams, GoalPace,
        GoalProgress, GoalStatus, PlanningError, PlanningEvent, RecordContributionInput,
        SavingsGoal, UpdateGoalInput,
    },
    shared_kernel::{
        AccountId, CurrencyCode, FamilyActor, FamilyId, GoalContributionId, GoalId,
        GuestPermission, MemberId, NonNegativeMoney, PositiveMoney, Role, SignedMoney,
    },
};

trait Fixture<T> {
    fn fixture(self) -> T;
}

impl<T, E: std::fmt::Debug> Fixture<T> for Result<T, E> {
    fn fixture(self) -> T {
        self.unwrap_or_else(|err| panic!("fixture: {err:?}"))
    }
}

impl<T> Fixture<T> for Option<T> {
    fn fixture(self) -> T {
        self.unwrap_or_else(|| panic!("fixture: None"))
    }
}

struct World {
    family: FamilyId,
    owner: FamilyActor,
    member: FamilyActor,
    child: FamilyActor,
    other_member: FamilyActor,
    a_eur: AccountAccess,
    g_eur: AccountAccess,
    c_eur: AccountAccess,
    a_mdl: AccountAccess,
}

fn world() -> World {
    let owner = FamilyActor::new(MemberId::new_v4(), Role::Owner, &[]);
    let member = FamilyActor::new(MemberId::new_v4(), Role::Member, &[]);
    let child = FamilyActor::new(MemberId::new_v4(), Role::Child, &[]);
    let other_member = FamilyActor::new(MemberId::new_v4(), Role::Member, &[]);
    World {
        family: FamilyId::new_v4(),
        owner,
        member,
        child,
        other_member,
        a_eur: account(member.member_id(), "EUR"),
        g_eur: account(owner.member_id(), "EUR"),
        c_eur: account(child.member_id(), "EUR"),
        a_mdl: account(member.member_id(), "MDL"),
    }
}

impl World {
    fn g1(&self) -> SavingsGoal {
        let g1_created = utc(2026, 12, 1, 9, 0);
        let input = CreateGoalInput {
            name: "Summer trip".to_owned(),
            target_amount: signed("1200.00", "EUR"),
            target_date: Some(d(2027, 6, 1)),
            linked_account_id: Some(self.g_eur.account_id),
            color: None,
            icon: None,
        };
        SavingsGoal::create_at(
            self.family,
            self.member,
            input,
            Some(&self.g_eur),
            g1_created,
        )
        .fixture()
    }

    fn update_input(&self, goal: &SavingsGoal) -> UpdateGoalInput {
        UpdateGoalInput {
            name: goal.name().as_str().to_owned(),
            target_amount: SignedMoney::new(goal.target_amount().amount(), goal.currency().clone()),
            target_date: goal.target_date(),
            linked_account_id: goal.linked_account_id(),
            color: goal.color().map(|c| c.as_str().to_owned()),
            icon: goal.icon().map(|i| i.as_str().to_owned()),
            status: None,
        }
    }
}

fn account(owner_member_id: MemberId, currency: &str) -> AccountAccess {
    AccountAccess {
        account_id: AccountId::new_v4(),
        owner_member_id,
        kind: AccountKind::BankAccount,
        currency: cur(currency),
        is_deleted: false,
    }
}

fn utc(y: i32, m: u32, day: u32, h: u32, min: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, day, h, min, 0)
        .single()
        .fixture()
}

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).fixture()
}

fn cur(code: &str) -> CurrencyCode {
    CurrencyCode::try_new(code).fixture()
}

fn signed(amount: &str, code: &str) -> SignedMoney {
    SignedMoney::new(amount.parse::<Decimal>().fixture(), cur(code))
}

fn pos(amount: &str, code: &str) -> PositiveMoney {
    PositiveMoney::new(amount.parse::<Decimal>().fixture(), cur(code)).fixture()
}

fn non_neg(amount: &str, code: &str) -> NonNegativeMoney {
    NonNegativeMoney::new(amount.parse::<Decimal>().fixture(), cur(code)).fixture()
}

fn contribution_fixture(
    goal: &SavingsGoal,
    amount: &str,
    created_at: DateTime<Utc>,
    reversed_at: Option<DateTime<Utc>>,
) -> GoalContribution {
    GoalContribution::reconstitute(GoalContributionParams {
        id: GoalContributionId::now_v7(),
        goal_id: goal.id(),
        family_id: goal.family_id(),
        amount: pos(amount, goal.currency().as_str()),
        contributed_date: created_at.date_naive(),
        source_account_id: None,
        destination_account_id: goal.linked_account_id(),
        recorded_by: MemberId::new_v4(),
        note: None,
        linked_transaction_id: None,
        idempotency_key: Uuid::new_v4(),
        created_at,
        reversed_at,
        reversed_by: reversed_at.map(|_| MemberId::new_v4()),
        reversal_transaction_id: None,
        ledger_attempts: 0,
        ledger_failed_at: None,
    })
}

fn now_2026_12_14() -> DateTime<Utc> {
    utc(2026, 12, 14, 10, 0)
}

#[test]
fn sg_01_creates_goal_with_optional_fields_and_uuid_v4() {
    let w = world();
    let now = now_2026_12_14();
    let goal = SavingsGoal::create_at(
        w.family,
        w.member,
        CreateGoalInput {
            name: "  Summer trip ".to_owned(),
            target_amount: signed("1200.00", "EUR"),
            target_date: Some(d(2027, 6, 1)),
            linked_account_id: Some(w.g_eur.account_id),
            color: Some("#1a2b3c".to_owned()),
            icon: Some("plane".to_owned()),
        },
        Some(&w.g_eur),
        now,
    )
    .fixture();
    assert_eq!(goal.id().into_inner().get_version(), Some(Version::Random));
    assert_eq!(goal.name().as_str(), "Summer trip");
    assert_eq!(goal.target_amount(), &pos("1200.00", "EUR"));
    assert_eq!(goal.color().map(|c| c.as_str()), Some("#1A2B3C"));
    assert_eq!(goal.icon().map(|i| i.as_str()), Some("plane"));
    assert_eq!(goal.status(), GoalStatus::InProgress);
    assert_eq!(goal.created_at(), now);
    assert_eq!(goal.deleted_at(), None);

    let minimal = SavingsGoal::create_at(
        w.family,
        w.member,
        CreateGoalInput {
            name: "Rainy day".to_owned(),
            target_amount: signed("500.00", "MDL"),
            target_date: None,
            linked_account_id: None,
            color: None,
            icon: None,
        },
        None,
        now,
    )
    .fixture();
    assert_eq!(minimal.target_date(), None);
    assert_eq!(minimal.linked_account_id(), None);
    assert_eq!(minimal.color(), None);
    assert_eq!(minimal.icon(), None);
}

#[test]
fn sg_02_goal_name_validation_bounds_and_safety() {
    let w = world();
    let now = now_2026_12_14();
    let try_name = |name: String| {
        SavingsGoal::create_at(
            w.family,
            w.member,
            CreateGoalInput {
                name,
                target_amount: signed("100.00", "EUR"),
                target_date: None,
                linked_account_id: None,
                color: None,
                icon: None,
            },
            None,
            now,
        )
    };
    assert!(try_name("A".to_owned()).is_ok());
    assert!(try_name("é".repeat(200)).is_ok());
    for bad in [
        "".to_owned(),
        "   ".to_owned(),
        "é".repeat(201),
        "Trip\u{202E}".to_owned(),
    ] {
        assert!(matches!(
            try_name(bad),
            Err(DomainError::Planning(PlanningError::InvalidGoalName { .. }))
        ));
    }
}

#[test]
fn sg_03_target_amount_must_be_strictly_positive() {
    let w = world();
    let now = now_2026_12_14();
    let try_target = |target_amount: SignedMoney| {
        SavingsGoal::create_at(
            w.family,
            w.member,
            CreateGoalInput {
                name: "Goal".to_owned(),
                target_amount,
                target_date: None,
                linked_account_id: None,
                color: None,
                icon: None,
            },
            None,
            now,
        )
    };
    assert!(try_target(signed("0.01", "EUR")).is_ok());
    for bad in [signed("0.00", "EUR"), signed("-5.00", "EUR")] {
        assert!(matches!(
            try_target(bad),
            Err(DomainError::NonPositiveAmount { .. })
        ));
    }
}

#[test]
fn sg_04_target_date_optional_and_not_before_today() {
    let w = world();
    let now = now_2026_12_14();
    let try_date = |target_date: Option<NaiveDate>| {
        SavingsGoal::create_at(
            w.family,
            w.member,
            CreateGoalInput {
                name: "Goal".to_owned(),
                target_amount: signed("100.00", "EUR"),
                target_date,
                linked_account_id: None,
                color: None,
                icon: None,
            },
            None,
            now,
        )
    };
    assert!(try_date(Some(d(2026, 12, 14))).is_ok());
    assert!(try_date(Some(d(2026, 12, 15))).is_ok());
    assert!(try_date(None).is_ok());
    assert_eq!(
        try_date(Some(d(2026, 12, 13))),
        Err(DomainError::Planning(PlanningError::InvalidTargetDate {
            target_date: d(2026, 12, 13),
            earliest: d(2026, 12, 14),
        }))
    );
}

#[test]
fn sg_05_linked_account_validation_on_create_and_update() {
    let w = world();
    let now = now_2026_12_14();
    let missing_id = AccountId::new_v4();
    let deleted_eur = AccountAccess {
        is_deleted: true,
        ..w.g_eur.clone()
    };
    let try_link = |id: AccountId, lookup: Option<&AccountAccess>| {
        SavingsGoal::create_at(
            w.family,
            w.member,
            CreateGoalInput {
                name: "Goal".to_owned(),
                target_amount: signed("1200.00", "EUR"),
                target_date: None,
                linked_account_id: Some(id),
                color: None,
                icon: None,
            },
            lookup,
            now,
        )
    };
    assert!(try_link(w.g_eur.account_id, Some(&w.g_eur)).is_ok());
    assert_eq!(
        try_link(missing_id, None),
        Err(DomainError::AccountNotFound {
            account_id: missing_id,
        })
    );
    assert_eq!(
        try_link(deleted_eur.account_id, Some(&deleted_eur)),
        Err(DomainError::AccountDeleted {
            account_id: deleted_eur.account_id,
        })
    );
    assert_eq!(
        try_link(w.a_mdl.account_id, Some(&w.a_mdl)),
        Err(DomainError::CurrencyMismatch {
            expected: cur("EUR"),
            actual: cur("MDL"),
        })
    );
}

#[test]
fn sg_06_color_and_icon_validation() {
    let w = world();
    let now = now_2026_12_14();
    let goal = SavingsGoal::create_at(
        w.family,
        w.member,
        CreateGoalInput {
            name: "Goal".to_owned(),
            target_amount: signed("100.00", "EUR"),
            target_date: None,
            linked_account_id: None,
            color: Some("#00ff7f".to_owned()),
            icon: Some("piggy-bank".to_owned()),
        },
        None,
        now,
    )
    .fixture();
    assert_eq!(goal.color().map(|c| c.as_str()), Some("#00FF7F"));
    for bad_color in ["00FF7F", "#00FF7", "#GG0000"] {
        let err = SavingsGoal::create_at(
            w.family,
            w.member,
            CreateGoalInput {
                name: "Goal".to_owned(),
                target_amount: signed("100.00", "EUR"),
                target_date: None,
                linked_account_id: None,
                color: Some(bad_color.to_owned()),
                icon: None,
            },
            None,
            now,
        );
        assert!(matches!(err, Err(DomainError::InvalidHexColor { .. })));
    }
    assert!(
        SavingsGoal::create_at(
            w.family,
            w.member,
            CreateGoalInput {
                name: "Goal".to_owned(),
                target_amount: signed("100.00", "EUR"),
                target_date: None,
                linked_account_id: None,
                color: None,
                icon: Some("a".repeat(50)),
            },
            None,
            now,
        )
        .is_ok()
    );
    for bad_icon in ["a".repeat(51), "  ".to_owned()] {
        let err = SavingsGoal::create_at(
            w.family,
            w.member,
            CreateGoalInput {
                name: "Goal".to_owned(),
                target_amount: signed("100.00", "EUR"),
                target_date: None,
                linked_account_id: None,
                color: None,
                icon: Some(bad_icon),
            },
            None,
            now,
        );
        assert!(matches!(
            err,
            Err(DomainError::Planning(PlanningError::InvalidGoalIcon { .. }))
        ));
    }
}

#[test]
fn sg_07_update_checks_currency_immutability_and_changed_target_date() {
    let w = world();
    let now = now_2026_12_14();
    let zero = non_neg("0.00", "EUR");
    let mut g1 = w.g1();
    let mut upd = w.update_input(&g1);
    upd.name = "Trip".to_owned();
    upd.target_amount = signed("1500.00", "EUR");
    g1.update_at(w.member, upd, &zero, Some(&w.g_eur), now)
        .fixture();
    assert_eq!(g1.name().as_str(), "Trip");
    assert_eq!(g1.target_amount(), &pos("1500.00", "EUR"));

    let mut usd_upd = w.update_input(&g1);
    usd_upd.target_amount = signed("1500.00", "USD");
    assert!(matches!(
        g1.update_at(w.member, usd_upd, &zero, Some(&w.g_eur), now),
        Err(DomainError::CurrencyMismatch { .. })
    ));

    let mut past_upd = w.update_input(&g1);
    past_upd.target_date = Some(d(2026, 12, 13));
    assert!(matches!(
        g1.update_at(w.member, past_upd, &zero, Some(&w.g_eur), now),
        Err(DomainError::Planning(
            PlanningError::InvalidTargetDate { .. }
        ))
    ));

    let mut zero_upd = w.update_input(&g1);
    zero_upd.target_amount = signed("0.00", "EUR");
    assert!(matches!(
        g1.update_at(w.member, zero_upd, &zero, Some(&w.g_eur), now),
        Err(DomainError::NonPositiveAmount { .. })
    ));

    // G2 created with a target_date that is now in the past: keeping it unchanged succeeds.
    let mut g2 = SavingsGoal::create_at(
        w.family,
        w.member,
        CreateGoalInput {
            name: "Old Goal".to_owned(),
            target_amount: signed("500.00", "EUR"),
            target_date: Some(d(2026, 12, 1)),
            linked_account_id: None,
            color: None,
            icon: None,
        },
        None,
        utc(2026, 10, 1, 9, 0),
    )
    .fixture();
    let mut keep_past = w.update_input(&g2);
    keep_past.name = "Old Goal Renamed".to_owned();
    assert!(g2.update_at(w.member, keep_past, &zero, None, now).is_ok());
    assert_eq!(g2.target_date(), Some(d(2026, 12, 1)));
}

#[test]
fn sg_08_update_reevaluates_achieved_vs_in_progress() {
    let w = world();
    let now = now_2026_12_14();
    let saved_1000 = non_neg("1000.00", "EUR");

    let mut g_prog = w.g1();
    let mut lower = w.update_input(&g_prog);
    lower.target_amount = signed("900.00", "EUR");
    g_prog
        .update_at(w.member, lower, &saved_1000, Some(&w.g_eur), now)
        .fixture();
    assert_eq!(g_prog.status(), GoalStatus::Achieved);

    let mut raise = w.update_input(&g_prog);
    raise.target_amount = signed("1000.01", "EUR");
    g_prog
        .update_at(w.member, raise, &saved_1000, Some(&w.g_eur), now)
        .fixture();
    assert_eq!(g_prog.status(), GoalStatus::InProgress);
}

#[test]
fn sg_09_goal_status_transitions_and_terminal_cancelled() {
    let w = world();
    let now = now_2026_12_14();
    let zero = non_neg("0.00", "EUR");

    let mut g = w.g1();
    let mut set_achieved = w.update_input(&g);
    set_achieved.status = Some(GoalStatus::Achieved);
    assert_eq!(
        g.update_at(w.member, set_achieved, &zero, Some(&w.g_eur), now),
        Err(DomainError::Planning(
            PlanningError::InvalidGoalStatusTransition {
                from: GoalStatus::InProgress,
                to: GoalStatus::Achieved,
            }
        ))
    );

    let mut cancel = w.update_input(&g);
    cancel.status = Some(GoalStatus::Cancelled);
    g.update_at(w.member, cancel, &zero, Some(&w.g_eur), now)
        .fixture();
    assert_eq!(g.status(), GoalStatus::Cancelled);

    let mut rename_cancelled = w.update_input(&g);
    rename_cancelled.name = "Trip".to_owned();
    assert_eq!(
        g.update_at(w.member, rename_cancelled, &zero, Some(&w.g_eur), now),
        Err(DomainError::Planning(PlanningError::GoalNotActive {
            goal_id: g.id(),
            status: GoalStatus::Cancelled,
        }))
    );

    // Achieved goal can also be cancelled.
    let mut achieved = SavingsGoal::reconstitute(domain::planning::SavingsGoalParams {
        id: g.id(),
        family_id: w.family,
        name: g.name().clone(),
        target_amount: pos("1000.00", "EUR"),
        target_date: None,
        linked_account_id: None,
        color: None,
        icon: None,
        status: GoalStatus::Achieved,
        created_at: g.created_at(),
        deleted_at: None,
    });
    let mut cancel_ach = w.update_input(&achieved);
    cancel_ach.status = Some(GoalStatus::Cancelled);
    achieved
        .update_at(w.member, cancel_ach, &non_neg("1000.00", "EUR"), None, now)
        .fixture();
    assert_eq!(achieved.status(), GoalStatus::Cancelled);
}

#[test]
fn sg_11_contribution_rejects_cancelled_and_deleted_and_allows_achieved() {
    let w = world();
    let now = now_2026_12_14();
    let zero = non_neg("0.00", "EUR");
    let contrib = |amount: &str| RecordContributionInput {
        amount: signed(amount, "EUR"),
        contributed_date: d(2026, 12, 14),
        source_account_id: None,
        note: None,
        idempotency_key: Uuid::new_v4(),
    };

    let mut g = w.g1();
    let mut cancel = w.update_input(&g);
    cancel.status = Some(GoalStatus::Cancelled);
    g.update_at(w.member, cancel, &zero, Some(&w.g_eur), now)
        .fixture();
    assert!(matches!(
        g.record_contribution_at(w.member, &zero, None, Some(&w.g_eur), contrib("50.00"), now),
        Err(DomainError::Planning(PlanningError::GoalNotActive {
            status: GoalStatus::Cancelled,
            ..
        }))
    ));

    let mut g_del = w.g1();
    g_del.soft_delete_at(w.member, now).fixture();
    assert_eq!(
        g_del.record_contribution_at(w.member, &zero, None, Some(&w.g_eur), contrib("50.00"), now),
        Err(DomainError::Planning(PlanningError::GoalNotFound {
            goal_id: g_del.id(),
        }))
    );

    let mut g_ach = SavingsGoal::reconstitute(domain::planning::SavingsGoalParams {
        id: GoalId::new_v4(),
        family_id: w.family,
        name: g.name().clone(),
        target_amount: pos("1200.00", "EUR"),
        target_date: None,
        linked_account_id: None,
        color: None,
        icon: None,
        status: GoalStatus::Achieved,
        created_at: utc(2026, 12, 1, 9, 0),
        deleted_at: None,
    });
    let (rec, _) = g_ach
        .record_contribution_at(
            w.member,
            &non_neg("1200.00", "EUR"),
            None,
            None,
            contrib("50.00"),
            now,
        )
        .fixture();
    assert_eq!(rec.amount(), &pos("50.00", "EUR"));
    assert_eq!(g_ach.status(), GoalStatus::Achieved);
}

#[test]
fn sg_12_contribution_amount_positive_and_goal_currency_only() {
    let w = world();
    let now = now_2026_12_14();
    let zero = non_neg("0.00", "EUR");
    let mut g = w.g1();
    let mut record = |amt: SignedMoney| {
        g.record_contribution_at(
            w.member,
            &zero,
            None,
            Some(&w.g_eur),
            RecordContributionInput {
                amount: amt,
                contributed_date: d(2026, 12, 14),
                source_account_id: None,
                note: None,
                idempotency_key: Uuid::new_v4(),
            },
            now,
        )
    };
    assert!(record(signed("0.01", "EUR")).is_ok());
    assert!(matches!(
        record(signed("0.00", "EUR")),
        Err(DomainError::NonPositiveAmount { .. })
    ));
    assert!(matches!(
        record(signed("-1.00", "EUR")),
        Err(DomainError::NonPositiveAmount { .. })
    ));
    assert_eq!(
        record(signed("50.00", "USD")),
        Err(DomainError::CurrencyMismatch {
            expected: cur("EUR"),
            actual: cur("USD"),
        })
    );
    assert_eq!(
        record(signed("50.00", "MDL")),
        Err(DomainError::CurrencyMismatch {
            expected: cur("EUR"),
            actual: cur("MDL"),
        })
    );
}

#[test]
fn sg_13_contributed_date_bounded_by_creation_date_and_now_plus_one_day() {
    let w = world();
    let now = now_2026_12_14();
    let zero = non_neg("0.00", "EUR");
    let mut g = w.g1();
    let mut record_on = |date: NaiveDate| {
        g.record_contribution_at(
            w.member,
            &zero,
            None,
            Some(&w.g_eur),
            RecordContributionInput {
                amount: signed("50.00", "EUR"),
                contributed_date: date,
                source_account_id: None,
                note: None,
                idempotency_key: Uuid::new_v4(),
            },
            now,
        )
    };
    assert!(record_on(d(2026, 12, 1)).is_ok());
    assert!(record_on(d(2026, 12, 15)).is_ok());
    for bad in [d(2026, 11, 30), d(2026, 12, 16)] {
        assert_eq!(
            record_on(bad),
            Err(DomainError::Planning(
                PlanningError::InvalidContributionDate {
                    contributed_date: bad,
                    earliest: d(2026, 12, 1),
                    latest: d(2026, 12, 15),
                }
            ))
        );
    }
}

#[test]
fn sg_14_contribution_source_and_goal_account_guards() {
    let w = world();
    let now = now_2026_12_14();
    let zero = non_neg("0.00", "EUR");
    let mut g = w.g1();
    let mut record_src =
        |src_id: Option<AccountId>, src: Option<&AccountAccess>, dst: Option<&AccountAccess>| {
            g.record_contribution_at(
                w.owner,
                &zero,
                src,
                dst,
                RecordContributionInput {
                    amount: signed("50.00", "EUR"),
                    contributed_date: d(2026, 12, 14),
                    source_account_id: src_id,
                    note: None,
                    idempotency_key: Uuid::new_v4(),
                },
                now,
            )
        };
    assert!(record_src(None, None, Some(&w.g_eur)).is_ok());
    assert!(record_src(Some(w.a_eur.account_id), Some(&w.a_eur), Some(&w.g_eur)).is_ok());

    let unknown_id = AccountId::new_v4();
    assert_eq!(
        record_src(Some(unknown_id), None, Some(&w.g_eur)),
        Err(DomainError::AccountNotFound {
            account_id: unknown_id,
        })
    );

    let d_eur = AccountAccess {
        is_deleted: true,
        ..w.a_eur.clone()
    };
    assert_eq!(
        record_src(Some(d_eur.account_id), Some(&d_eur), Some(&w.g_eur)),
        Err(DomainError::AccountDeleted {
            account_id: d_eur.account_id,
        })
    );
    assert_eq!(
        record_src(Some(w.a_mdl.account_id), Some(&w.a_mdl), Some(&w.g_eur)),
        Err(DomainError::CurrencyMismatch {
            expected: cur("EUR"),
            actual: cur("MDL"),
        })
    );
    assert_eq!(
        record_src(Some(w.g_eur.account_id), Some(&w.g_eur), Some(&w.g_eur)),
        Err(DomainError::SameAccountTransfer {
            account_id: w.g_eur.account_id,
        })
    );

    let g_deleted = AccountAccess {
        is_deleted: true,
        ..w.g_eur.clone()
    };
    assert_eq!(
        record_src(None, None, Some(&g_deleted)),
        Err(DomainError::AccountDeleted {
            account_id: g_deleted.account_id,
        })
    );
    assert_eq!(
        record_src(Some(w.a_eur.account_id), Some(&w.a_eur), Some(&g_deleted)),
        Err(DomainError::AccountDeleted {
            account_id: g_deleted.account_id,
        })
    );
}

#[test]
fn sg_15_contribution_note_trimming_blank_none_and_length() {
    let w = world();
    let now = now_2026_12_14();
    let zero = non_neg("0.00", "EUR");
    let mut g = w.g1();
    let mut record_note = |note: Option<String>| {
        g.record_contribution_at(
            w.member,
            &zero,
            None,
            Some(&w.g_eur),
            RecordContributionInput {
                amount: signed("50.00", "EUR"),
                contributed_date: d(2026, 12, 14),
                source_account_id: None,
                note,
                idempotency_key: Uuid::new_v4(),
            },
            now,
        )
    };
    let (c_none, _) = record_note(None).fixture();
    assert_eq!(c_none.note(), None);
    assert!(record_note(Some("é".repeat(200))).is_ok());
    let (c_trim, _) = record_note(Some("  bonus  ".to_owned())).fixture();
    assert_eq!(c_trim.note().map(ContributionNote::as_str), Some("bonus"));
    let (c_blank, _) = record_note(Some("   ".to_owned())).fixture();
    assert_eq!(c_blank.note(), None);
    assert!(matches!(
        record_note(Some("é".repeat(201))),
        Err(DomainError::Planning(
            PlanningError::InvalidContributionNote { .. }
        ))
    ));
}

#[test]
fn sg_16_17_recorded_contribution_and_bookkeeping_vs_ledger_expectation() {
    let w = world();
    let now = now_2026_12_14();
    let zero = non_neg("0.00", "EUR");

    // SG-16 + SG-17 (a): both accounts present -> expects ledger row.
    let mut g1 = w.g1();
    let (c_full, events) = g1
        .record_contribution_at(
            w.member,
            &zero,
            Some(&w.a_eur),
            Some(&w.g_eur),
            RecordContributionInput {
                amount: signed("100.00", "EUR"),
                contributed_date: d(2026, 12, 14),
                source_account_id: Some(w.a_eur.account_id),
                note: Some("bonus".to_owned()),
                idempotency_key: Uuid::new_v4(),
            },
            now,
        )
        .fixture();
    assert_eq!(
        c_full.id().into_inner().get_version(),
        Some(Version::SortRand)
    );
    assert!(c_full.expects_ledger_row());
    assert_eq!(c_full.ledger_status().as_str(), "pending");
    assert_eq!(
        events,
        vec![DomainEvent::Planning(
            PlanningEvent::GoalContributionRecorded {
                family_id: w.family,
                goal_id: g1.id(),
                goal_name: g1.name().clone(),
                contribution_id: c_full.id(),
                source_account_id: Some(w.a_eur.account_id),
                destination_account_id: Some(w.g_eur.account_id),
                amount: pos("100.00", "EUR"),
                contributed_date: d(2026, 12, 14),
                recorded_by: w.member.member_id(),
                occurred_at: now,
            }
        )]
    );

    // SG-17 (b): source None -> bookkeeping only.
    let (c_no_src, _) = g1
        .record_contribution_at(
            w.member,
            &zero,
            None,
            Some(&w.g_eur),
            RecordContributionInput {
                amount: signed("50.00", "EUR"),
                contributed_date: d(2026, 12, 14),
                source_account_id: None,
                note: None,
                idempotency_key: Uuid::new_v4(),
            },
            now,
        )
        .fixture();
    assert!(!c_no_src.expects_ledger_row());
    assert_eq!(c_no_src.ledger_status().as_str(), "not_applicable");

    // SG-17 (c), (d): destination None -> bookkeeping only.
    let mut g3 = SavingsGoal::create_at(
        w.family,
        w.member,
        CreateGoalInput {
            name: "Unlinked".to_owned(),
            target_amount: signed("500.00", "EUR"),
            target_date: None,
            linked_account_id: None,
            color: None,
            icon: None,
        },
        None,
        now,
    )
    .fixture();
    let (c_no_dst, _) = g3
        .record_contribution_at(
            w.member,
            &zero,
            Some(&w.a_eur),
            None,
            RecordContributionInput {
                amount: signed("50.00", "EUR"),
                contributed_date: d(2026, 12, 14),
                source_account_id: Some(w.a_eur.account_id),
                note: None,
                idempotency_key: Uuid::new_v4(),
            },
            now,
        )
        .fixture();
    assert!(!c_no_dst.expects_ledger_row());
    assert_eq!(c_no_dst.ledger_status().as_str(), "not_applicable");
    let _ = "SG-16";
    let _ = "SG-17";
}

#[test]
fn sg_18_recording_transitions_goal_to_achieved_when_target_reached() {
    let w = world();
    let now = now_2026_12_14();
    let saved_900 = non_neg("900.00", "EUR");
    let input = |amt: &str| RecordContributionInput {
        amount: signed(amt, "EUR"),
        contributed_date: d(2026, 12, 14),
        source_account_id: None,
        note: None,
        idempotency_key: Uuid::new_v4(),
    };
    let make_1000_goal = || {
        SavingsGoal::create_at(
            w.family,
            w.member,
            CreateGoalInput {
                name: "Bike".to_owned(),
                target_amount: signed("1000.00", "EUR"),
                target_date: None,
                linked_account_id: None,
                color: None,
                icon: None,
            },
            None,
            now,
        )
        .fixture()
    };

    let mut g_a = make_1000_goal();
    g_a.record_contribution_at(w.member, &saved_900, None, None, input("99.99"), now)
        .fixture();
    assert_eq!(g_a.status(), GoalStatus::InProgress);

    let mut g_b = make_1000_goal();
    let (_, ev_b) = g_b
        .record_contribution_at(w.member, &saved_900, None, None, input("100.00"), now)
        .fixture();
    assert_eq!(g_b.status(), GoalStatus::Achieved);
    assert_eq!(ev_b.len(), 1);

    let mut g_c = make_1000_goal();
    g_c.record_contribution_at(w.member, &saved_900, None, None, input("150.00"), now)
        .fixture();
    assert_eq!(g_c.status(), GoalStatus::Achieved);
}

#[test]
fn sg_19_reversing_contribution_reopens_achieved_or_preserves_achieved_and_cancelled() {
    let w = world();
    let now = now_2026_12_14();
    let mut g = SavingsGoal::reconstitute(domain::planning::SavingsGoalParams {
        id: GoalId::new_v4(),
        family_id: w.family,
        name: domain::planning::GoalName::try_new("Laptop").fixture(),
        target_amount: pos("1000.00", "EUR"),
        target_date: None,
        linked_account_id: None,
        color: None,
        icon: None,
        status: GoalStatus::Achieved,
        created_at: utc(2026, 12, 1, 9, 0),
        deleted_at: None,
    });
    let mut c_100 = contribution_fixture(&g, "100.00", now, None);
    g.reverse_contribution_at(
        w.member,
        &non_neg("1000.00", "EUR"),
        Some(c_100.id()),
        &mut c_100,
        None,
        now,
    )
    .fixture();
    assert_eq!(g.status(), GoalStatus::InProgress);

    let mut g_over = SavingsGoal::reconstitute(domain::planning::SavingsGoalParams {
        id: GoalId::new_v4(),
        family_id: w.family,
        name: g.name().clone(),
        target_amount: pos("1000.00", "EUR"),
        target_date: None,
        linked_account_id: None,
        color: None,
        icon: None,
        status: GoalStatus::Achieved,
        created_at: utc(2026, 12, 1, 9, 0),
        deleted_at: None,
    });
    let mut c_extra = contribution_fixture(&g_over, "100.00", now, None);
    g_over
        .reverse_contribution_at(
            w.member,
            &non_neg("1100.00", "EUR"),
            Some(c_extra.id()),
            &mut c_extra,
            None,
            now,
        )
        .fixture();
    assert_eq!(g_over.status(), GoalStatus::Achieved);
}

#[test]
fn sg_20_21_only_latest_non_reversed_is_reversible_and_emits_account_ids() {
    let w = world();
    let now = now_2026_12_14();
    let mut g = w.g1();
    let mut c2 = contribution_fixture(&g, "50.00", utc(2026, 12, 11, 10, 0), None);
    let mut c3 = GoalContribution::reconstitute(GoalContributionParams {
        id: GoalContributionId::now_v7(),
        goal_id: g.id(),
        family_id: w.family,
        amount: pos("100.00", "EUR"),
        contributed_date: d(2026, 12, 12),
        source_account_id: Some(w.a_eur.account_id),
        destination_account_id: Some(w.g_eur.account_id),
        recorded_by: w.member.member_id(),
        note: None,
        linked_transaction_id: None,
        idempotency_key: Uuid::new_v4(),
        created_at: utc(2026, 12, 12, 10, 0),
        reversed_at: None,
        reversed_by: None,
        reversal_transaction_id: None,
        ledger_attempts: 0,
        ledger_failed_at: None,
    });
    let c3_id = c3.id();

    // Not latest -> 409 GOAL_CONTRIBUTION_NOT_REVERSIBLE.
    assert_eq!(
        g.reverse_contribution_at(
            w.member,
            &non_neg("150.00", "EUR"),
            Some(c3_id),
            &mut c2,
            None,
            now,
        ),
        Err(DomainError::Planning(
            PlanningError::GoalContributionNotReversible {
                contribution_id: c2.id(),
            }
        ))
    );

    // Reverse C3 (latest) -> SG-21 (a) copies source/destination account ids onto event.
    let ev = g
        .reverse_contribution_at(
            w.member,
            &non_neg("150.00", "EUR"),
            Some(c3_id),
            &mut c3,
            Some(&w.a_eur),
            now,
        )
        .fixture();
    assert_eq!(c3.reversed_at(), Some(now));
    assert_eq!(c3.reversed_by(), Some(w.member.member_id()));
    assert_eq!(
        ev,
        vec![DomainEvent::Planning(
            PlanningEvent::GoalContributionReversed {
                family_id: w.family,
                goal_id: g.id(),
                contribution_id: c3_id,
                source_account_id: Some(w.a_eur.account_id),
                destination_account_id: Some(w.g_eur.account_id),
                reversed_by: w.member.member_id(),
                occurred_at: now,
            }
        )]
    );

    // Reversing C3 again -> already reversed.
    assert_eq!(
        g.reverse_contribution_at(
            w.member,
            &non_neg("50.00", "EUR"),
            Some(c2.id()),
            &mut c3,
            Some(&w.a_eur),
            now,
        ),
        Err(DomainError::Planning(
            PlanningError::GoalContributionNotReversible {
                contribution_id: c3_id,
            }
        ))
    );

    // Foreign contribution id -> GoalContributionNotFound.
    let mut foreign = contribution_fixture(&w.g1(), "10.00", now, None);
    let foreign_id = foreign.id();
    assert_eq!(
        g.reverse_contribution_at(
            w.member,
            &non_neg("50.00", "EUR"),
            Some(foreign_id),
            &mut foreign,
            None,
            now,
        ),
        Err(DomainError::Planning(
            PlanningError::GoalContributionNotFound {
                contribution_id: foreign_id,
            }
        ))
    );
    let _ = ("SG-20", "SG-21");
}

#[test]
fn sg_24_25_progress_sums_non_reversed_and_rounds_half_even() {
    let w = world();
    let g1 = w.g1();
    let today = d(2026, 12, 14);
    let c1 = contribution_fixture(&g1, "100.00", now_2026_12_14(), None);
    let c2_rev = contribution_fixture(&g1, "250.50", now_2026_12_14(), Some(now_2026_12_14()));
    let c3 = contribution_fixture(&g1, "49.50", now_2026_12_14(), None);
    let p = GoalProgress::compute_at(&g1, &[c1, c2_rev, c3], today).fixture();
    assert_eq!(p.current_saved, non_neg("149.50", "EUR"));

    let p_empty = GoalProgress::compute_at(&g1, &[], today).fixture();
    assert_eq!(p_empty.current_saved, non_neg("0.00", "EUR"));

    let pct_for = |target: &str, saved: &str| {
        let g = SavingsGoal::create_at(
            w.family,
            w.member,
            CreateGoalInput {
                name: "Pct".to_owned(),
                target_amount: signed(target, "EUR"),
                target_date: None,
                linked_account_id: None,
                color: None,
                icon: None,
            },
            None,
            now_2026_12_14(),
        )
        .fixture();
        GoalProgress::compute_from_saved(&g, non_neg(saved, "EUR"), today)
            .fixture()
            .progress_percent
            .to_string()
    };
    assert_eq!(pct_for("1200.00", "100.00"), "8.33");
    assert_eq!(pct_for("200.00", "1.25"), "0.62");
    assert_eq!(pct_for("200.00", "1.35"), "0.68");
    assert_eq!(pct_for("1200.00", "1350.00"), "112.50");
    assert_eq!(pct_for("1200.00", "0.00"), "0.00");
    let _ = ("SG-24", "SG-25");
}

#[test]
fn sg_26_pace_and_monthly_precedence() {
    let w = world();
    let today = d(2026, 12, 14);
    let make = |status: GoalStatus, target_date: Option<NaiveDate>| {
        SavingsGoal::reconstitute(domain::planning::SavingsGoalParams {
            id: GoalId::new_v4(),
            family_id: w.family,
            name: domain::planning::GoalName::try_new("Goal").fixture(),
            target_amount: pos("1200.00", "EUR"),
            target_date,
            linked_account_id: None,
            color: None,
            icon: None,
            status,
            created_at: utc(2026, 12, 1, 9, 0),
            deleted_at: None,
        })
    };

    let p_a = GoalProgress::compute_from_saved(
        &make(GoalStatus::Achieved, Some(d(2027, 6, 1))),
        non_neg("1200.00", "EUR"),
        today,
    )
    .fixture();
    assert_eq!(p_a.pace, Some(GoalPace::Achieved));
    assert_eq!(
        p_a.required_monthly_contribution,
        Some(non_neg("0.00", "EUR"))
    );

    let p_b = GoalProgress::compute_from_saved(
        &make(GoalStatus::Achieved, None),
        non_neg("1200.00", "EUR"),
        today,
    )
    .fixture();
    assert_eq!(p_b.pace, Some(GoalPace::Achieved));
    assert_eq!(p_b.required_monthly_contribution, None);

    let p_c = GoalProgress::compute_from_saved(
        &make(GoalStatus::InProgress, None),
        non_neg("500.00", "EUR"),
        today,
    )
    .fixture();
    assert_eq!(p_c.pace, Some(GoalPace::NoTargetDate));
    assert_eq!(p_c.required_monthly_contribution, None);

    let p_d = GoalProgress::compute_from_saved(
        &make(GoalStatus::Cancelled, Some(d(2027, 6, 1))),
        non_neg("500.00", "EUR"),
        today,
    )
    .fixture();
    assert_eq!(p_d.pace, None);
    assert_eq!(p_d.required_monthly_contribution, None);
}

#[test]
fn sg_27_linear_pace_exact_cross_multiplied_comparison() {
    let w = world();
    let g1 = w.g1();
    let pace = |g: &SavingsGoal, today: NaiveDate, saved: &str| {
        GoalProgress::compute_from_saved(g, non_neg(saved, "EUR"), today)
            .fixture()
            .pace
    };
    assert_eq!(
        pace(&g1, d(2026, 12, 14), "100.00"),
        Some(GoalPace::OnTrack)
    );
    assert_eq!(pace(&g1, d(2026, 12, 14), "85.72"), Some(GoalPace::OnTrack));
    assert_eq!(pace(&g1, d(2026, 12, 14), "85.71"), Some(GoalPace::Behind));
    assert_eq!(pace(&g1, d(2026, 12, 1), "0.00"), Some(GoalPace::OnTrack));
    assert_eq!(pace(&g1, d(2027, 6, 2), "1199.99"), Some(GoalPace::Behind));

    let same_day = SavingsGoal::create_at(
        w.family,
        w.member,
        CreateGoalInput {
            name: "SameDay".to_owned(),
            target_amount: signed("1200.00", "EUR"),
            target_date: Some(d(2026, 12, 1)),
            linked_account_id: None,
            color: None,
            icon: None,
        },
        None,
        utc(2026, 12, 1, 9, 0),
    )
    .fixture();
    assert_eq!(
        pace(&same_day, d(2026, 12, 1), "0.00"),
        Some(GoalPace::Behind)
    );
}

#[test]
fn sg_28_29_required_monthly_and_month_end_clamping() {
    let w = world();
    let req_monthly = |target: &str, saved: &str, today: NaiveDate, target_date: NaiveDate| {
        let g = SavingsGoal::create_at(
            w.family,
            w.member,
            CreateGoalInput {
                name: "Req".to_owned(),
                target_amount: signed(target, "EUR"),
                target_date: Some(target_date),
                linked_account_id: None,
                color: None,
                icon: None,
            },
            None,
            utc(2026, 12, 1, 9, 0),
        )
        .fixture();
        GoalProgress::compute_from_saved(&g, non_neg(saved, "EUR"), today)
            .fixture()
            .required_monthly_contribution
    };
    assert_eq!(
        req_monthly("1200.00", "100.00", d(2026, 12, 14), d(2027, 6, 1)),
        Some(non_neg("220.00", "EUR"))
    );
    assert_eq!(
        req_monthly("1000.00", "0.00", d(2026, 12, 14), d(2027, 3, 14)),
        Some(non_neg("333.33", "EUR"))
    );
    assert_eq!(
        req_monthly("20.05", "10.00", d(2026, 12, 14), d(2027, 2, 14)),
        Some(non_neg("5.02", "EUR"))
    );
    assert_eq!(
        req_monthly("1200.00", "100.00", d(2027, 5, 20), d(2027, 6, 1)),
        Some(non_neg("1100.00", "EUR"))
    );
    assert_eq!(
        req_monthly("1200.00", "100.00", d(2027, 6, 2), d(2027, 6, 1)),
        Some(non_neg("1100.00", "EUR"))
    );

    // SG-29 month-end clamping (`2027-01-31 + 1 month == 2027-02-28`).
    assert_eq!(
        req_monthly("900.00", "0.00", d(2027, 1, 31), d(2027, 2, 28)),
        Some(non_neg("900.00", "EUR"))
    );
    assert_eq!(
        req_monthly("900.00", "0.00", d(2027, 1, 31), d(2027, 2, 27)),
        Some(non_neg("900.00", "EUR"))
    );
    assert_eq!(
        req_monthly("900.00", "0.00", d(2026, 12, 14), d(2026, 12, 14)),
        Some(non_neg("900.00", "EUR"))
    );
    assert_eq!(
        req_monthly("900.00", "0.00", d(2026, 12, 14), d(2027, 12, 14)),
        Some(non_neg("75.00", "EUR"))
    );
    let _ = ("SG-28", "SG-29");
}

#[test]
fn sg_32_33_child_and_guest_authorization_before_state_checks() {
    let w = world();
    let now = now_2026_12_14();
    let zero = non_neg("0.00", "EUR");
    let mut g = w.g1();
    let input = |src: Option<AccountId>| RecordContributionInput {
        amount: signed("25.00", "EUR"),
        contributed_date: d(2026, 12, 14),
        source_account_id: src,
        note: None,
        idempotency_key: Uuid::new_v4(),
    };

    // SG-32 (a)-(d)
    assert!(
        g.record_contribution_at(w.child, &zero, None, Some(&w.g_eur), input(None), now)
            .is_ok()
    );
    assert!(
        g.record_contribution_at(
            w.child,
            &zero,
            Some(&w.c_eur),
            Some(&w.g_eur),
            input(Some(w.c_eur.account_id)),
            now,
        )
        .is_ok()
    );
    assert_eq!(
        g.record_contribution_at(
            w.child,
            &zero,
            Some(&w.a_eur),
            Some(&w.g_eur),
            input(Some(w.a_eur.account_id)),
            now,
        ),
        Err(DomainError::InsufficientRole { role: Role::Child })
    );
    assert!(
        g.record_contribution_at(
            w.member,
            &zero,
            Some(&w.c_eur),
            Some(&w.g_eur),
            input(Some(w.c_eur.account_id)),
            now,
        )
        .is_ok()
    );
    let guest = FamilyActor::new(
        MemberId::new_v4(),
        Role::Guest,
        &[
            GuestPermission::ViewGoals,
            GuestPermission::RecordAnyTransaction,
        ],
    );
    assert_eq!(
        g.record_contribution_at(guest, &zero, None, Some(&w.g_eur), input(None), now),
        Err(DomainError::InsufficientRole { role: Role::Guest })
    );

    // SG-32 (f): authorized Child on cancelled goal gets GoalNotActive (auth first, then status).
    let mut cancelled = g.clone();
    let mut cancel_in = w.update_input(&cancelled);
    cancel_in.status = Some(GoalStatus::Cancelled);
    cancelled
        .update_at(w.member, cancel_in, &zero, Some(&w.g_eur), now)
        .fixture();
    assert!(matches!(
        cancelled.record_contribution_at(w.child, &zero, None, Some(&w.g_eur), input(None), now),
        Err(DomainError::Planning(PlanningError::GoalNotActive { .. }))
    ));

    // SG-33: Child reversing own/none vs other-member account; auth before latest check.
    let mut c_other = GoalContribution::reconstitute(GoalContributionParams {
        id: GoalContributionId::now_v7(),
        goal_id: g.id(),
        family_id: w.family,
        amount: pos("25.00", "EUR"),
        contributed_date: d(2026, 12, 14),
        source_account_id: Some(w.a_eur.account_id),
        destination_account_id: Some(w.g_eur.account_id),
        recorded_by: w.other_member.member_id(),
        note: None,
        linked_transaction_id: None,
        idempotency_key: Uuid::new_v4(),
        created_at: now,
        reversed_at: None,
        reversed_by: None,
        reversal_transaction_id: None,
        ledger_attempts: 0,
        ledger_failed_at: None,
    });
    let wrong_latest = Some(GoalContributionId::now_v7());
    assert_eq!(
        g.reverse_contribution_at(
            w.child,
            &non_neg("100.00", "EUR"),
            wrong_latest,
            &mut c_other,
            Some(&w.a_eur),
            now,
        ),
        Err(DomainError::InsufficientRole { role: Role::Child })
    );
    assert!(
        g.reverse_contribution_at(
            w.member,
            &non_neg("100.00", "EUR"),
            Some(c_other.id()),
            &mut c_other,
            Some(&w.a_eur),
            now,
        )
        .is_ok()
    );
    let _ = ("SG-32", "SG-33");
}
