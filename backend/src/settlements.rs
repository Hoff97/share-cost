use std::collections::HashMap;

use serde::Serialize;
use uuid::Uuid;

use crate::models::Balance;

/// Mirrors frontend/src/settlements.ts's `Settlement` exactly (same field
/// names, snake_case per this crate's existing serde convention - see
/// `Balance`) - the two must serialize identically since Finch consumes this
/// shape directly.
#[derive(Debug, Clone, Serialize)]
pub struct Settlement {
    pub from: Uuid,
    pub from_name: String,
    pub to: Uuid,
    pub to_name: String,
    pub amount: f64,
}

/// Beyond this many unsettled people the exact search gets too expensive.
const MAX_EXACT_PEOPLE: usize = 20;

/// `cents > 0`: is owed money, `cents < 0`: owes money. `weight` is in [0, 1).
#[derive(Debug, Clone)]
struct Person {
    id: Uuid,
    name: String,
    cents: i64,
    weight: f64,
}

/// `from`/`to` are indices into the list of people being settled.
#[derive(Debug, Clone)]
struct Transfer {
    from: usize,
    to: usize,
    cents: i64,
}

/// Pseudo-random number in [0, 1) that only depends on the member, never on
/// balances or on who else is in the group. FNV-1a plus murmur3's finalizer:
/// without the latter, similar ids get evenly spaced weights, which makes
/// different plans score exactly the same.
fn member_weight(id: &Uuid) -> f64 {
    let mut hash = id
        .to_string()
        .bytes()
        .fold(0x811c_9dc5_u32, |hash, byte| (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193));
    hash = (hash ^ (hash >> 16)).wrapping_mul(0x85eb_ca6b);
    hash = (hash ^ (hash >> 13)).wrapping_mul(0xc2b2_ae35);
    hash ^= hash >> 16;
    f64::from(hash) / 4_294_967_296.0
}

/// Everybody with a non-zero balance in whole cents, in fixed (weight) order.
/// Rounds such that balances summing to zero still do so in cents: round
/// everyone down, then hand the missing cents to the largest fractions. Paying
/// whole cents doesn't change fractions, so it can't change the rounding.
fn to_people(balances: &[Balance]) -> Vec<Person> {
    const FRACTION_STEPS: i64 = 10_000; // coarse enough to hide floating point noise
    let mut people: Vec<(Person, i64)> = balances
        .iter()
        .map(|b| {
            let steps = (b.balance * 100.0 * FRACTION_STEPS as f64 + 0.5).floor() as i64;
            let person = Person {
                id: b.user_id,
                name: b.user_name.clone(),
                cents: steps.div_euclid(FRACTION_STEPS),
                weight: member_weight(&b.user_id),
            };
            (person, steps.rem_euclid(FRACTION_STEPS))
        })
        .collect();
    people.sort_by(|(a, _), (b, _)| b.weight.total_cmp(&a.weight).then(a.id.cmp(&b.id)));

    let fraction_sum: i64 = people.iter().map(|(_, fraction)| fraction).sum();
    let missing_cents = (fraction_sum + FRACTION_STEPS / 2) / FRACTION_STEPS;
    let mut by_fraction: Vec<usize> = (0..people.len()).collect();
    by_fraction.sort_by_key(|&i| std::cmp::Reverse(people[i].1)); // stable
    for &i in by_fraction.iter().take(missing_cents as usize) {
        people[i].0.cents += 1;
    }

    people.into_iter().map(|(person, _)| person).filter(|p| p.cents != 0).collect()
}

/// Settle the given members of `people` by walking debtors and creditors in
/// the order given.
fn settle_in_order(people: &[Person], group: &[usize]) -> Vec<Transfer> {
    let mut debtors = group.iter().map(|&i| (i, -people[i].cents)).filter(|&(_, cents)| cents > 0);
    let mut creditors = group.iter().map(|&i| (i, people[i].cents)).filter(|&(_, cents)| cents > 0);
    let mut transfers = Vec::new();
    let (mut debtor, mut creditor) = (debtors.next(), creditors.next());
    while let (Some((from, owes)), Some((to, owed))) = (debtor, creditor) {
        let cents = owes.min(owed);
        transfers.push(Transfer { from, to, cents });
        debtor = if owes == cents { debtors.next() } else { Some((from, owes - cents)) };
        creditor = if owed == cents { creditors.next() } else { Some((to, owed - cents)) };
    }
    transfers
}

/// A zero-sum group of people that can't be split into smaller ones.
struct Group {
    mask: usize,
    transfers: Vec<Transfer>,
    score: f64,
}

struct PlanSearch {
    max_groups: Vec<u8>,
    groups_by_lowest: Vec<Vec<Group>>,
    /// mask -> (score, index of the group containing the mask's lowest member)
    plans: HashMap<usize, (f64, usize)>,
}

impl PlanSearch {
    fn best_score(&mut self, mask: usize) -> f64 {
        if mask == 0 {
            return 0.0;
        }
        if let Some(&(score, _)) = self.plans.get(&mask) {
            return score;
        }
        let lowest = mask.trailing_zeros() as usize;
        let mut best: Option<(f64, usize)> = None;
        for i in 0..self.groups_by_lowest[lowest].len() {
            let Group { mask: group_mask, score: group_score, .. } = self.groups_by_lowest[lowest][i];
            if mask & group_mask != group_mask {
                continue;
            }
            let rest = mask ^ group_mask;
            if self.max_groups[rest] + 1 != self.max_groups[mask] {
                continue;
            }
            let score = group_score + self.best_score(rest);
            if best.is_none_or(|(best_score, _)| score > best_score) {
                best = Some((score, i));
            }
        }
        let best = best.expect("a zero-sum mask always splits into zero-sum groups");
        self.plans.insert(mask, best);
        best.0
    }
}

/// Split people into as many zero-sum groups as possible (a group of k needs
/// k-1 transfers, so more groups = fewer transfers) and settle each. Among
/// equally short plans, picks the one with the highest score, see
/// `calculate_settlements`. Returns None if the balances don't sum to zero.
fn settle_exactly(people: &[Person]) -> Option<Vec<Transfer>> {
    let n = people.len();
    if people.iter().map(|p| p.cents).sum::<i64>() != 0 {
        return None;
    }
    let total = 1usize << n;

    // max_groups[mask]: how many disjoint zero-sum groups fit into mask
    let mut sums = vec![0i64; total];
    let mut max_groups = vec![0u8; total];
    let mut groups_by_lowest: Vec<Vec<Group>> = (0..n).map(|_| Vec::new()).collect();
    for mask in 1..total {
        let lowest = mask.trailing_zeros() as usize;
        sums[mask] = sums[mask & (mask - 1)] + people[lowest].cents;
        let members = (0..n).filter(|i| mask & (1 << i) != 0);
        let most = members.clone().map(|i| max_groups[mask ^ (1 << i)]).max().unwrap_or(0);
        max_groups[mask] = if sums[mask] == 0 { most + 1 } else { most };
        if sums[mask] == 0 && most == 0 {
            let transfers = settle_in_order(people, &members.collect::<Vec<_>>());
            let score = transfers
                .iter()
                .fold(0.0, |sum, t| sum + t.cents as f64 * people[t.from].weight * people[t.to].weight);
            groups_by_lowest[lowest].push(Group { mask, transfers, score });
        }
    }

    let mut search = PlanSearch { max_groups, groups_by_lowest, plans: HashMap::new() };
    let mut mask = total - 1;
    search.best_score(mask);
    let mut transfers = Vec::new();
    while mask != 0 {
        let group = &search.groups_by_lowest[mask.trailing_zeros() as usize][search.plans[&mask].1];
        transfers.extend(group.transfers.iter().cloned());
        mask ^= group.mask;
    }
    Some(transfers)
}

/// Calculate the minimum number of transfers that settles all debts.
///
/// Usually many plans are equally short. Which one is picked must not depend
/// on the open amounts: otherwise recording one suggested payment reshuffles
/// who everybody else should pay. So we pick the plan maximizing
///
///   sum over transfers of: amount * weight(from) * weight(to)
///
/// with fixed member weights. As this is a plain sum over the transfers, if a
/// plan is the best one, it is still the best one with a transfer taken out
/// (a better remainder would also have made a better plan before). Within a
/// group, the best plan is matching debtors and creditors in weight order
/// (rearrangement inequality), which is what `settle_in_order` does.
///
/// Mirrors frontend/src/settlements.ts, both must return the same plan. See
/// testdata/settlement_fixtures.json for the shared parity tests.
pub fn calculate_settlements(balances: &[Balance]) -> Vec<Settlement> {
    let people = to_people(balances);
    let exact = if people.len() <= MAX_EXACT_PEOPLE { settle_exactly(&people) } else { None };
    let mut transfers =
        exact.unwrap_or_else(|| settle_in_order(&people, &(0..people.len()).collect::<Vec<_>>()));

    transfers.sort_by_key(|t| (t.from, t.to));
    transfers
        .into_iter()
        .map(|t| Settlement {
            from: people[t.from].id,
            from_name: people[t.from].name.clone(),
            to: people[t.to].id,
            to_name: people[t.to].name.clone(),
            amount: t.cents as f64 / 100.0,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn balance(user_id: Uuid, name: &str, amount: f64) -> Balance {
        Balance { user_id, user_name: name.to_string(), balance: amount }
    }

    #[test]
    fn two_person_debt_settles_in_one_transfer() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let balances = vec![balance(a, "A", -30.0), balance(b, "B", 30.0)];
        let settlements = calculate_settlements(&balances);
        assert_eq!(settlements.len(), 1);
        assert_eq!(settlements[0].from, a);
        assert_eq!(settlements[0].to, b);
        assert_eq!(settlements[0].amount, 30.0);
    }

    #[test]
    fn three_person_cycle_settles_in_two_transfers() {
        // A owes 10, B owes 20, C is owed 30 - not a cycle in the strict
        // sense (only one creditor), but exercises the multi-debtor greedy
        // path: C should receive from both A and B.
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let c = Uuid::new_v4();
        let balances = vec![balance(a, "A", -10.0), balance(b, "B", -20.0), balance(c, "C", 30.0)];
        let settlements = calculate_settlements(&balances);
        assert_eq!(settlements.len(), 2);
        let total: f64 = settlements.iter().map(|s| s.amount).sum();
        assert!((total - 30.0).abs() < 0.01);
        assert!(settlements.iter().all(|s| s.to == c));
    }

    #[test]
    fn already_settled_group_returns_nothing() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let balances = vec![balance(a, "A", 0.0), balance(b, "B", 0.0)];
        assert!(calculate_settlements(&balances).is_empty());
    }

    #[test]
    fn empty_balances_returns_nothing() {
        assert!(calculate_settlements(&[]).is_empty());
    }

    #[test]
    fn over_twenty_people_uses_greedy_fallback() {
        // 11 debtors of -10 each, 1 creditor of +110 - forces the >20 path
        // isn't hit (only 12 people), so instead verify the DP path itself
        // handles a larger-than-trivial group correctly: greedy fallback is
        // exercised directly below.
        let mut balances = Vec::new();
        for i in 0..25 {
            let amount = if i < 24 { -5.0 } else { 120.0 };
            balances.push(balance(Uuid::new_v4(), &format!("P{i}"), amount));
        }
        let settlements = calculate_settlements(&balances);
        // Greedy fallback: everyone pays the single creditor directly.
        assert_eq!(settlements.len(), 24);
        let total: f64 = settlements.iter().map(|s| s.amount).sum();
        assert!((total - 120.0).abs() < 0.01);
    }

    // Shared with frontend/src/settlements.test.ts's own test suite - both
    // load this same file and must agree on every case, proving this port
    // is a faithful match rather than just "close enough". Includes groups with
    // several equally short plans, where both must pick the same one.
    #[derive(serde::Deserialize)]
    struct Fixture {
        name: String,
        balances: Vec<Balance>,
        expected: Vec<ExpectedSettlement>,
    }

    #[derive(serde::Deserialize, PartialEq, Debug, Clone)]
    struct ExpectedSettlement {
        from: Uuid,
        from_name: String,
        to: Uuid,
        to_name: String,
        amount: f64,
    }

    fn sort_key(s: &ExpectedSettlement) -> (Uuid, Uuid, String) {
        (s.from, s.to, format!("{:.10}", s.amount))
    }

    #[test]
    fn matches_shared_fixtures() {
        let raw = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../testdata/settlement_fixtures.json"))
            .expect("shared settlement fixtures file must exist");
        let fixtures: Vec<Fixture> = serde_json::from_str(&raw).expect("fixtures must be valid JSON");
        assert!(!fixtures.is_empty(), "fixture file must not be empty");

        for fixture in fixtures {
            let actual: Vec<ExpectedSettlement> = calculate_settlements(&fixture.balances)
                .into_iter()
                .map(|s| ExpectedSettlement { from: s.from, from_name: s.from_name, to: s.to, to_name: s.to_name, amount: s.amount })
                .collect();
            let mut actual_sorted = actual.clone();
            actual_sorted.sort_by_key(sort_key);
            let mut expected_sorted = fixture.expected.clone();
            expected_sorted.sort_by_key(sort_key);
            assert_eq!(actual_sorted, expected_sorted, "fixture '{}' produced a different settlement list", fixture.name);
        }
    }
}
