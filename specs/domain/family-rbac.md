# FM — Family Workspace & RBAC Permissions

- **Prefix**: `FM`
- **Layer**: `domain`
- **Unit under test**: `domain::shared_kernel::{Role, GuestPermission, FamilyMemberCapability, FamilyActor}` and `domain::family::{Family, FamilyMember}`
- **Test seam**: `Layer 1 (Pure Domain)`
- **Format**: `T` (Case Table)
- **Test target**: `domain/tests/fm_family_rbac.rs`
- **Sprint 6**: Sprint 6 rules `FM-35..43` and the Proposed Revisions drafted 2026-12-14 from the Phase 0 decisions and **approved as written by the human on 2026-12-14**; `FM-35..43` became `Approved` with their tests in Sprint 6 B0 (`fm_35_*` … `fm_43_*`), and the revisions were applied in place.

---

## Vocabulary

| Term | Meaning / API Symbol | Concrete Representation |
| :--- | :--- | :--- |
| `Role` | `domain::shared_kernel::Role` | `Owner`, `Member`, `Child`, `Guest` |
| `Permission` / `GuestPermission` | `domain::shared_kernel::GuestPermission` | The 10 **Guest-delegatable ledger/view capability flags** (`RecordOwnTransactions`, `RecordAnyTransaction`, `ViewAllTransactions`, `ViewAllAccounts`, `ManageOwnAccounts`, `ViewLoans`, `ViewBudget`, `ViewReports`, `ViewRecurring`, `ViewGoals`). Does **not** include family membership administration (`FM-01..32` cite the historical name `Permission`). Older rules that say "all 8 flags" keep their text; they were true for the Sprint 4 set. |
| `FamilyMemberCapability` | `domain::shared_kernel::FamilyMemberCapability` | Flat `u32` bitflag enum of all atomic workspace rights: the 10 `GuestPermission` capabilities plus role-fixed `ViewFamilyWorkspace` (any active member), `ManageFamily` (`Owner` only), `ManageAnyAccount` (`Owner` only), `ManageLoans` (create/edit/delete loans and family loan kinds; `Owner`/`Member`), `ManageRecurring` (`Owner`/`Member`), `ManageBudget` (`Owner` only), `ManageGoals` (`Owner`/`Member`) and `ContributeToGoal` (`Owner`/`Member`/`Child`), evaluated via exhaustive `role_grants_capability`. `ViewGoals` is also held by `Child` by role (`FM-38`) |
| `FamilyActor` | `domain::shared_kernel::FamilyActor` | Immutable verified-caller value object `(member_id, role, capabilities)` resolving effective capabilities once at construction (Invariant 10) |
| `FamilyManagement` | `Role::can_manage_family()` / `Role::assert_family_management()` | Exclusive **Owner-only** governance over `Family` membership (updating profile, inviting members, changing roles, removing members). |
| `DomainError` | `domain::errors::DomainError` | Typed domain errors (`InsufficientRole`, `FamilyNotFound`, `FamilyDeleted`, `DuplicateOwner`, `CannotRemoveOwner`, `MemberAlreadyExists`, `MemberNotFound`, `UserNotInFamily`, `InviteTokenNotFound`, `TokenExpired`, `TokenAlreadyUsed`, `InvariantViolation`) |

---

## Rules

| ID | Status | Origin | Given State / Role & Custom Permissions | Action / Input | Expected Result / Next State |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `FM-01` | `Approved` | `doc:documentation/domain/bounded-contexts.md` | `Role::Owner`, `custom = []` | `has_permission(&custom, any Permission)` | `true` for each of the 8 ledger/view flags |
| `FM-02` | `Approved` | `doc:documentation/domain/bounded-contexts.md` | `Role::Member`, `custom = []` | `has_permission(&custom, any Permission)` | `true` for each of the 8 ledger/view flags (`ManageFamily` stays denied) |
| `FM-03` | `Approved` | `doc:documentation/domain/bounded-contexts.md` | `Role::Child`, `custom = [ViewLoans]` | `has_permission(&custom, Permission::ViewLoans)` | `false` (`custom` ignored for fixed roles) |
| `FM-04` | `Approved` | `doc:documentation/domain/bounded-contexts.md` | `Role::Child`, `custom = []` | `has_permission(&custom, Permission::RecordOwnTransactions)` | `true` |
| `FM-05` | `Approved` | `doc:documentation/domain/bounded-contexts.md` | `Role::Guest`, `custom = [ViewLoans]` | `has_permission(&custom, Permission::ViewLoans)` | `true` |
| `FM-06` | `Approved` | `doc:documentation/domain/bounded-contexts.md` | `Role::Child`, `custom = [ViewLoans]` | `assert_debt_access(&custom)` | `Err(DomainError::InsufficientRole { role: Role::Child })` |
| `FM-07` | `Approved` | `human` | `Role::Guest`, `custom = [ViewLoans]` | `assert_debt_access(&custom)` | `Ok(())` |
| `FM-08` | `Approved` | `human` | `Role::Owner`, `custom = []` | `assert_family_management()` | `Ok(())` |
| `FM-09` | `Approved` | `human` | `Role::Guest`, `custom = []` (missing `ViewLoans`) | `assert_debt_access(&custom)` | `Err(DomainError::InsufficientRole { role: Role::Guest })` |
| `FM-10` | `Approved` | `doc:documentation/domain/bounded-contexts.md` | `Role::Guest`, `custom = [ViewLoans]` | `has_permission(&custom, Permission::ViewBudget)` | `false` (absent flag denied) |
| `FM-11` | `Approved` | `human` | `Role::Owner`, `custom = []` | `assert_debt_access(&custom)` | `Ok(())` |
| `FM-12` | `Approved` | `human` | `Role::Member`, `custom = []` | `assert_debt_access(&custom)` | `Ok(())` |
| `FM-13` | `Approved` | `human` | `Role::Member`, `Role::Child`, or `Role::Guest` (even with all 8 flags) | `assert_family_management()` | `Err(DomainError::InsufficientRole { role })` |
| `FM-14` | `Approved` | `doc:documentation/domain/bounded-contexts.md` | `Role::Child`, `custom = []` | `has_permission(&custom, Permission::ManageOwnAccounts)` | `true` |
| `FM-15` | `Approved` | `human` | Active `Family` with unused unexpired invite token and `user_id` already active | `accept_invite_at(token, user_id, name, now)` | `Err(DomainError::MemberAlreadyExists { user_id })`; token remains `is_used() == false` |
| `FM-16` | `Approved` | `human` | Active `Family` with soft-deleted `FamilyMember` for `user_id` and valid invite | `accept_invite_at(token, user_id, new_name, now)` | Reactivates existing member preserving `id()`, clears `deleted_at`, updates role/permissions/relationship, emits `MemberJoined` |
| `FM-17` | `Approved` | `human` | Soft-deleted `Family` (`is_deleted() == true`) | `create_invite_at` / `accept_invite_at` / `change_member_role_at` / `remove_member_at` | `Err(DomainError::FamilyDeleted)` |
| `FM-18` | `Approved` | `human` | Unused invite token where `now >= invite.expires_at()` | `accept_invite_at(token, user_id, name, now)` | `Err(DomainError::TokenExpired)` |
| `FM-19` | `Approved` | `human` | Token ID absent from `family.invite_tokens()` | `accept_invite_at(token, user_id, name, now)` | `Err(DomainError::InviteTokenNotFound)` |
| `FM-20` | `Approved` | `human` | Owner targets active member with `Role::Guest` and `[ViewBudget, ViewBudget]` | `change_member_role_at(..., Role::Guest, perms, now)` | Deduplicates permissions to `[ViewBudget]`, updates role/permissions, emits `MemberRoleChanged` carrying updated `permissions` |
| `FM-21` | `Approved` | `human` | Owner targets active member with identical `(role, permissions)` | `change_member_role_at(..., same_role, same_perms, now)` | `Ok(vec![])` (no-op emits zero events) |
| `FM-22` | `Approved` | `human` | Owner attempts to demote self or promote another member to `Role::Owner` | `change_member_role_at(...)` / `remove_member_at(...)` | `Err(DomainError::CannotRemoveOwner)` on Owner demote/remove; `Err(DomainError::DuplicateOwner)` on promotion |
| `FM-23` | `Approved` | `human` | Active `Family` with invite token where `is_used() == true` | `accept_invite_at(token, user_id, name, now)` | `Err(DomainError::TokenAlreadyUsed)` |
| `FM-24` | `Approved` | `human` | Active `Family` where `requester_user_id` is absent or soft-deleted | `create_invite_at` / `change_member_role_at` / `remove_member_at` / `update_profile` | `Err(DomainError::UserNotInFamily { user_id })` |
| `FM-25` | `Approved` | `human` | Active `Family` where `target_member_id` is absent or soft-deleted | `change_member_role_at` / `remove_member_at` | `Err(DomainError::MemberNotFound { member_id })` |
| `FM-26` | `Approved` | `human` | Active `Family` with `Owner` caller | `create_invite_at(..., Role::Owner, ...)` or `create_invite_at(..., Role::Member \| Child, non_empty_perms, ...)` | `Err(DomainError::DuplicateOwner)` for `Role::Owner`; `Err(DomainError::InvariantViolation { .. })` for custom permissions on non-`Guest` |
| `FM-27` | `Approved` | `human` | Active vs. soft-deleted `Family` with `Owner` or non-`Owner` caller | `update_profile(requester_user_id, new_name, new_home_currency)` | Updates `name` and `home_currency` for active `Owner`; `Err(DomainError::InsufficientRole { role })` for non-`Owner`; `Err(DomainError::FamilyDeleted)` if deleted |
| `FM-28` | `Approved` | `human` | Active `Family` with unused unexpired invite token under two concurrent acceptance attempts | Two concurrent `POST /families/{id}/members` (or repository `update`) calls with the same `token` | Exactly one caller joins (`201` / `Ok`) and marks `used = true`; the second receives `409 TOKEN_ALREADY_USED` (`TokenAlreadyUsed`) |
| `FM-29` | `Approved` | `human` | Active `Family` with concurrent profile update and member removal (`remove_member`) | Concurrent `PUT /families/{id}` and `DELETE /families/{id}/members/{mid}` | Both serialize cleanly without resurrecting the soft-deleted member (`deleted_at` remains set) or reverting the profile update |
| `FM-30` | `Approved` | `human` | Active `Family`, valid `Owner`, non-Owner role, bounded `InviteTtl` | `create_invite_at(...)` | Populates `invite.id(): InviteId` and `invite.token_hash(): &InviteTokenHash` (SHA-256 of `invite.token()`); emits `DomainEvent::MemberInvited` carrying `invite_id` and `invite_token_hash` (never raw `InviteTokenId`) |
| `FM-31` | `Approved` | `human` | Active `Family` with `InviteToken` reconstituted from hashed DB row (`id`, `token_hash`, `used: false`, unexpired) | `accept_invite_at(presented_token, user_id, name, now)` | Verifies `InviteTokenHash::from_token_id(presented_token) == *invite.token_hash()`, marks invite used, adds/reactivates member, emits `MemberJoined` |
| `FM-32` | `Approved` | `human` | Sprint 3 Ubiquitous Language rename (`Role::Other` -> `Role::Guest`, wire `"guest"`) | `Role::try_from`, serde serialize/deserialize, `action_policy`, `Family::create_invite_at`, `Family::change_member_role_at` | `"guest"` round-trips to `Role::Guest` (`"other"` rejected); custom `Permission` flags apply strictly to `Role::Guest` (`FM-05`, `FM-07`, `FM-09`, `FM-10`, `FM-13`, `FM-20` updated simultaneously in `Slice B0`) |
| `FM-33` | `Approved` | `doc:documentation/roadmap/sprint-4/sprint_4_plan.md` | `Role::Owner` and `Role::Member` with `custom = []`; `Role::Child` with `custom = []`; `Role::Guest` with `custom` = all 8 flags | `can(&custom, FamilyMemberCapability::ManageLoans)` / `FamilyActor::require(..)` | Owner, Member → `true` / `Ok(())`; Child, Guest → `false` / `Err(DomainError::InsufficientRole { role })` (`ManageLoans` is not a grantable `GuestPermission`) |
| `FM-34` | `Approved` | `doc:documentation/roadmap/sprint-4/sprint_4_plan.md` | Any `Role` and any `custom` permission list (Property) | `can(&custom, FamilyMemberCapability::ManageLoans)` vs. `can_access_debt_features(&custom)` | `ManageLoans` implies debt read access; `Guest([ViewLoans])` is the case with read access but no `ManageLoans` (reads `/loans*`, `/loan-kinds`, computes plans; cannot write) |
| `FM-35` | `Approved` | `doc:documentation/roadmap/sprint-6/sprint_6_plan.md` | (a) `Role::Owner`, `custom = []`; (b) `Role::Member`, `custom = []`; (c) `Role::Child`, `custom = [ViewRecurring]`; (d) `Role::Guest`, `custom = []`; (e) `Role::Guest`, `custom = [ViewRecurring]` (`S6-P0-12`) | `can(&custom, FamilyMemberCapability::ViewRecurring)` / `FamilyActor::new(member_id, role, &custom).require(FamilyMemberCapability::ViewRecurring)` | (a), (b), (e) → `true` / `Ok(())`; (c), (d) → `false` / `Err(DomainError::InsufficientRole { role })` (`custom` ignored for `Child`) |
| `FM-36` | `Approved` | `doc:documentation/roadmap/sprint-6/sprint_6_plan.md` | (a) `Role::Owner`, `custom = []`; (b) `Role::Member`, `custom = []`; (c) `Role::Child`, `custom = []`; (d) `Role::Guest` with `custom` = all 10 `GuestPermission` flags (`S6-P0-12`) | `can(&custom, FamilyMemberCapability::ManageRecurring)` / `FamilyActor::require(FamilyMemberCapability::ManageRecurring)` | (a), (b) → `true` / `Ok(())`; (c), (d) → `false` / `Err(DomainError::InsufficientRole { role })` (`ManageRecurring` covers create, edit, delete, record and reverse payments and is not a grantable `GuestPermission`) |
| `FM-37` | `Approved` | `doc:documentation/roadmap/sprint-6/sprint_6_plan.md` | (a) `Role::Owner`, `custom = []`; (b) `Role::Member`, `custom = []`; (c) `Role::Child`, `custom = []`; (d) `Role::Guest` with `custom` = all 10 `GuestPermission` flags (`S6-P0-12`, ADR-0013) | `can(&custom, FamilyMemberCapability::ManageBudget)` / `FamilyActor::require(FamilyMemberCapability::ManageBudget)` | (a) → `true` / `Ok(())`; (b), (c), (d) → `false` / `Err(DomainError::InsufficientRole { role })` (`ManageBudget` = create draft, edit envelopes, approve; `Owner` only, not a grantable `GuestPermission`) |
| `FM-38` | `Approved` | `doc:documentation/roadmap/sprint-6/sprint_6_plan.md` | (a) `Role::Owner`, `custom = []`; (b) `Role::Member`, `custom = []`; (c) `Role::Child`, `custom = []`; (d) `Role::Guest`, `custom = []`; (e) `Role::Guest`, `custom = [ViewGoals]` (`S6-P0-12`) | `can(&custom, FamilyMemberCapability::ViewGoals)` / `FamilyActor::require(FamilyMemberCapability::ViewGoals)` | (a), (b), (c), (e) → `true` / `Ok(())`; (d) → `false` / `Err(DomainError::InsufficientRole { role: Role::Guest })` |
| `FM-39` | `Approved` | `doc:documentation/roadmap/sprint-6/sprint_6_plan.md` | (a) `Role::Owner`, `custom = []`; (b) `Role::Member`, `custom = []`; (c) `Role::Child`, `custom = []`; (d) `Role::Guest` with `custom` = all 10 `GuestPermission` flags (`S6-P0-12`) | `can(&custom, FamilyMemberCapability::ManageGoals)` / `FamilyActor::require(FamilyMemberCapability::ManageGoals)` | (a), (b) → `true` / `Ok(())`; (c), (d) → `false` / `Err(DomainError::InsufficientRole { role })` (`ManageGoals` = create, edit, delete goals; not a grantable `GuestPermission`) |
| `FM-40` | `Approved` | `doc:documentation/roadmap/sprint-6/sprint_6_plan.md` | (a) `Role::Owner`, `custom = []`; (b) `Role::Member`, `custom = []`; (c) `Role::Child`, `custom = []`; (d) `Role::Guest` with `custom` = all 10 `GuestPermission` flags (`S6-P0-12`) | `can(&custom, FamilyMemberCapability::ContributeToGoal)` / `FamilyActor::require(FamilyMemberCapability::ContributeToGoal)` | (a), (b), (c) → `true` / `Ok(())`; (d) → `false` / `Err(DomainError::InsufficientRole { role: Role::Guest })` (`ContributeToGoal` = record and reverse contributions; not a grantable `GuestPermission`). The capability carries no account check: a `Child`'s restriction to own source accounts comes from the ledger recording rights on the source account (`Child` holds `RecordOwnTransactions` only) and is specified in `SG` |
| `FM-41` | `Approved` | `doc:documentation/roadmap/sprint-6/sprint_6_plan.md` | Sprint 6 `GuestPermission` set (`S6-P0-12`) | `GuestPermission::all()`; serde serialize/deserialize of `GuestPermission::ViewRecurring` and `GuestPermission::ViewGoals` | `all()` returns exactly 10 flags: the 8 existing ones plus `ViewRecurring` and `ViewGoals`; `ViewRecurring` ↔ `"view_recurring"` and `ViewGoals` ↔ `"view_goals"` round-trip; `ViewRecurring.into_capability() == FamilyMemberCapability::ViewRecurring` and `ViewGoals.into_capability() == FamilyMemberCapability::ViewGoals` |
| `FM-42` | `Approved` | `doc:documentation/roadmap/sprint-6/sprint_6_plan.md` | Role-locked Sprint 6 capabilities (`S6-P0-12`) | Deserialize each of the JSON strings `"manage_recurring"`, `"manage_budget"`, `"manage_goals"`, `"contribute_to_goal"` as `GuestPermission` | Each fails with a serde error (unknown variant), so `ManageRecurring`, `ManageBudget`, `ManageGoals` and `ContributeToGoal` cannot be granted to a `Guest` through invites or role changes |
| `FM-43` | `Approved` | `doc:documentation/roadmap/sprint-6/sprint_6_plan.md` | (a) `Role::Owner`, `custom = []`; (b) `Role::Member`, `custom = []`; (c) `Role::Child`, `custom = []`; (d) `Role::Guest`, `custom = [ViewBudget]`; (e) `Role::Guest`, `custom = [ViewRecurring, ViewGoals]` (`S6-P0-12`: existing `ViewBudget` unchanged, new flags independent) | `can(&custom, cap)` for `cap` ∈ {`ViewBudget`, `ViewRecurring`, `ViewGoals`} | `ViewBudget`: (a), (b), (d) → `true`; (c), (e) → `false`. (d) → `ViewRecurring == false`, `ViewGoals == false`. (e) → `ViewRecurring == true`, `ViewGoals == true` |
---

## Open Questions

*None open.*

---

## Decisions

**Decided by the human** (2026-12-14, as recommended; moved here from Open Questions when `FM-35..43` turned `Approved` in Sprint 6 B0):

- **Sprint 6 Q3 (`FM-42`)**: an invite or role change carrying a role-locked name (`"manage_budget"`) is answered with `400` (JSON body rejected by serde), as unknown flags are today; no `422`.

**Resolved or moved** (2026-12-14, review by the lead):

- **Sprint 6 Q1 (who sees linked insurance on the loan page)**: merged into `loan-repayment.md` Sprint 6 Q7 (one open question kept there).
- **Sprint 6 Q2 (may a Child reverse another member's contribution)**: answered in `savings-goals.md` by `SG-33` and its Q8: a `Child` may reverse what they could have recorded (own source account or none), regardless of who recorded it; no `FM` change.

---

## Proposed Revisions

*None pending.* Sprint 6 revisions 1–2 (approved by the human 2026-12-14) were applied in place to the Vocabulary in B0:

1. **Vocabulary `Permission` / `GuestPermission` (Sprint 6, applied in B0)**: "The 8 Guest-delegatable ledger/view capability flags (…)" → "The 10 Guest-delegatable ledger/view capability flags (`RecordOwnTransactions`, `RecordAnyTransaction`, `ViewAllTransactions`, `ViewAllAccounts`, `ManageOwnAccounts`, `ViewLoans`, `ViewBudget`, `ViewReports`, `ViewRecurring`, `ViewGoals`)". Older rules that say "all 8 flags" keep their text; they were true for the Sprint 4 set.
2. **Vocabulary `FamilyMemberCapability` (Sprint 6, applied in B0)**: add the role-fixed `ManageRecurring` (`Owner`/`Member`), `ManageBudget` (`Owner` only), `ManageGoals` (`Owner`/`Member`) and `ContributeToGoal` (`Owner`/`Member`/`Child`), and the Guest-delegatable `ViewRecurring` and `ViewGoals` (`FM-35..43`).

---

## Findings

| # | Location | Code Says | Doc / Spec Says | Impact |
| :--- | :--- | :--- | :--- | :--- |
| 1 | `backend/domain/src/value_objects/role.rs` | Unified all checks in exhaustive 4-column `const fn action_policy` matrix; `assert_debt_access(&custom)` checks `Permission::ViewLoans` for `Role::Other` | `FM-07` / `FM-09` (`Origin: human`, Option B): `Role::Other` requires explicit `Permission` flags on debt, report, and account checks | Resolved on 2026-11-20 |
| 2 | `backend/domain/src/entities/family.rs` | Added `FamilyDeleted`, `MemberAlreadyExists`, `InviteTokenNotFound`, soft-deleted reactivation (`2.1-A`), `change_member_role` permissions + no-op (`2.2-A`), and `*_at` deterministic clock methods (`2.3A-1`) | Aligned in `FM-15`–`FM-22` (`Status: Approved`) | Covered by `domain/tests/fm_family_rbac.rs` |
| 3 | `backend/specs/domain/ledger-immutability.md` | — | `LD-21` (`Approved`, 2026-12-02): a `RecordOwnTransactions` caller may amend or delete only transactions they recorded **and** whose touched accounts they all own (Phase 1 review `R3`) | Cross-reference only; no `FM` rule changes |
