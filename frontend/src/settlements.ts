import type { Balance } from './api';

export interface Settlement {
  from: string;
  fromName: string;
  to: string;
  toName: string;
  amount: number;
}

// cents > 0: is owed money, cents < 0: owes money. `weight` is in [0, 1).
type Person = { id: string; name: string; cents: number; weight: number };

type Transfer = { from: Person; to: Person; cents: number };

// Beyond this many unsettled people the exact search gets too expensive.
const MAX_EXACT_PEOPLE = 20;

/** Pseudo-random number in [0, 1) that only depends on the member, never on
 * balances or on who else is in the group. FNV-1a plus murmur3's finalizer:
 * without the latter, similar ids get evenly spaced weights, which makes
 * different plans score exactly the same. */
function memberWeight(id: string): number {
  let hash = 0x811c9dc5;
  for (let i = 0; i < id.length; i++) {
    hash = Math.imul(hash ^ id.charCodeAt(i), 0x01000193) >>> 0;
  }
  hash = Math.imul(hash ^ (hash >>> 16), 0x85ebca6b);
  hash = Math.imul(hash ^ (hash >>> 13), 0xc2b2ae35);
  return ((hash ^ (hash >>> 16)) >>> 0) / 2 ** 32;
}

/** Everybody with a non-zero balance in whole cents, in fixed (weight) order.
 * Rounds such that balances summing to zero still do so in cents: round
 * everyone down, then hand the missing cents to the largest fractions. Paying
 * whole cents doesn't change fractions, so it can't change the rounding. */
function toPeople(balances: Balance[]): Person[] {
  const FRACTION_STEPS = 10_000; // coarse enough to hide floating point noise
  const people = balances.map((b) => {
    const steps = Math.floor(b.balance * 100 * FRACTION_STEPS + 0.5);
    const cents = Math.floor(steps / FRACTION_STEPS);
    return { id: b.user_id, name: b.user_name, cents, weight: memberWeight(b.user_id), fraction: steps - cents * FRACTION_STEPS };
  });
  people.sort((a, b) => b.weight - a.weight || (a.id < b.id ? -1 : 1));

  const fractionSum = people.reduce((sum, p) => sum + p.fraction, 0);
  const missingCents = Math.floor(fractionSum / FRACTION_STEPS + 0.5);
  const byFraction = [...people].sort((a, b) => b.fraction - a.fraction); // stable
  for (const p of byFraction.slice(0, missingCents)) p.cents += 1;

  return people.filter((p) => p.cents !== 0);
}

/** Settle a group by walking debtors and creditors in the order given. */
function settleInOrder(group: Person[]): Transfer[] {
  const debtors = group.filter((p) => p.cents < 0);
  const creditors = group.filter((p) => p.cents > 0);
  const transfers: Transfer[] = [];
  let di = 0, ci = 0;
  let owes = debtors.length ? -debtors[0].cents : 0;
  let owed = creditors.length ? creditors[0].cents : 0;
  while (di < debtors.length && ci < creditors.length) {
    const cents = Math.min(owes, owed);
    transfers.push({ from: debtors[di], to: creditors[ci], cents });
    owes -= cents;
    owed -= cents;
    if (owes === 0 && ++di < debtors.length) owes = -debtors[di].cents;
    if (owed === 0 && ++ci < creditors.length) owed = creditors[ci].cents;
  }
  return transfers;
}

/** Split people into as many zero-sum groups as possible (a group of k needs
 * k-1 transfers, so more groups = fewer transfers) and settle each. Among
 * equally short plans, picks the one with the highest score, see below.
 * Returns null if the balances don't sum to zero. */
function settleExactly(people: Person[]): Transfer[] | null {
  const n = people.length;
  const total = 1 << n;

  // maxGroups[mask]: how many disjoint zero-sum groups fit into mask
  const sums = new Float64Array(total);
  const maxGroups = new Uint8Array(total);
  // Zero-sum groups that can't be split further, by their lowest member
  const groupsByLowest: { mask: number; transfers: Transfer[]; score: number }[][] = people.map(() => []);
  for (let mask = 1; mask < total; mask++) {
    const lowest = 31 - Math.clz32(mask & -mask);
    sums[mask] = sums[mask & (mask - 1)] + people[lowest].cents;
    let most = 0;
    for (let i = 0; i < n; i++) {
      if (mask & (1 << i)) most = Math.max(most, maxGroups[mask ^ (1 << i)]);
    }
    maxGroups[mask] = sums[mask] === 0 ? most + 1 : most;
    if (sums[mask] === 0 && most === 0) {
      const transfers = settleInOrder(people.filter((_, i) => mask & (1 << i)));
      const score = transfers.reduce((sum, t) => sum + t.cents * t.from.weight * t.to.weight, 0);
      groupsByLowest[lowest].push({ mask, transfers, score });
    }
  }
  if (sums[total - 1] !== 0) return null;

  type Plan = { score: number; transfers: Transfer[]; rest: Plan | null };
  const plans = new Map<number, Plan | null>([[0, null]]);
  const bestPlan = (mask: number): Plan | null => {
    const known = plans.get(mask);
    if (known !== undefined) return known;
    let best: Plan | null = null;
    for (const group of groupsByLowest[31 - Math.clz32(mask & -mask)]) {
      if ((mask & group.mask) !== group.mask) continue;
      const restMask = mask ^ group.mask;
      if (maxGroups[restMask] !== maxGroups[mask] - 1) continue;
      const rest = bestPlan(restMask);
      const score = group.score + (rest?.score ?? 0);
      if (best === null || score > best.score) best = { score, transfers: group.transfers, rest };
    }
    plans.set(mask, best);
    return best;
  };

  const transfers: Transfer[] = [];
  for (let plan = bestPlan(total - 1); plan; plan = plan.rest) transfers.push(...plan.transfers);
  return transfers;
}

/**
 * Calculate the minimum number of transfers that settles all debts.
 *
 * Usually many plans are equally short. Which one is picked must not depend on
 * the open amounts: otherwise recording one suggested payment reshuffles who
 * everybody else should pay. So we pick the plan maximizing
 *
 *   sum over transfers of: amount * weight(from) * weight(to)
 *
 * with fixed member weights. As this is a plain sum over the transfers, if a
 * plan is the best one, it is still the best one with a transfer taken out
 * (a better remainder would also have made a better plan before). Within a
 * group, the best plan is matching debtors and creditors in weight order
 * (rearrangement inequality), which is what settleInOrder does.
 *
 * Mirrored by backend/src/settlements.rs, both must return the same plan.
 */
export function calculateSettlements(balances: Balance[]): Settlement[] {
  const people = toPeople(balances);
  const transfers = (people.length <= MAX_EXACT_PEOPLE ? settleExactly(people) : null) ?? settleInOrder(people);

  const position = new Map(people.map((p, i) => [p, i]));
  transfers.sort((a, b) => position.get(a.from)! - position.get(b.from)! || position.get(a.to)! - position.get(b.to)!);
  return transfers.map((t) => ({
    from: t.from.id, fromName: t.from.name,
    to: t.to.id, toName: t.to.name,
    amount: t.cents / 100,
  }));
}
