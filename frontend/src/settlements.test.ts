import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { describe, expect, it } from 'vitest';
import { calculateSettlements, type Settlement } from './settlements';
import type { Balance } from './api';

function sortKey(s: Settlement): string {
  return `${s.from}|${s.to}|${s.amount}`;
}

function sorted(settlements: Settlement[]): Settlement[] {
  return [...settlements].sort((a, b) => sortKey(a).localeCompare(sortKey(b)));
}

describe('calculateSettlements', () => {
  it('settles a two-person debt in one transfer', () => {
    const balances: Balance[] = [
      { user_id: 'a', user_name: 'Alice', balance: -30 },
      { user_id: 'b', user_name: 'Bob', balance: 30 },
    ];
    const settlements = calculateSettlements(balances);
    expect(settlements).toEqual([{ from: 'a', fromName: 'Alice', to: 'b', toName: 'Bob', amount: 30 }]);
  });

  it('settles a single-creditor group with one transfer per debtor', () => {
    const balances: Balance[] = [
      { user_id: 'a', user_name: 'Alice', balance: -10 },
      { user_id: 'b', user_name: 'Bob', balance: -20 },
      { user_id: 'c', user_name: 'Carol', balance: 30 },
    ];
    const settlements = calculateSettlements(balances);
    expect(settlements).toHaveLength(2);
    expect(settlements.every((s) => s.to === 'c')).toBe(true);
    expect(settlements.reduce((sum, s) => sum + s.amount, 0)).toBeCloseTo(30);
  });

  it('returns nothing for an already-settled group', () => {
    const balances: Balance[] = [
      { user_id: 'a', user_name: 'Alice', balance: 0 },
      { user_id: 'b', user_name: 'Bob', balance: 0 },
    ];
    expect(calculateSettlements(balances)).toEqual([]);
  });

  it('returns nothing for an empty group', () => {
    expect(calculateSettlements([])).toEqual([]);
  });

  it('falls back to greedy settling for more than 20 people', () => {
    const balances: Balance[] = [];
    for (let i = 0; i < 24; i++) balances.push({ user_id: `p${i}`, user_name: `P${i}`, balance: -5 });
    balances.push({ user_id: 'creditor', user_name: 'Creditor', balance: 120 });
    const settlements = calculateSettlements(balances);
    expect(settlements).toHaveLength(24);
    expect(settlements.reduce((sum, s) => sum + s.amount, 0)).toBeCloseTo(120);
  });
});

/** Balances after `amount` has been paid from one member to another - mirrors
 * how the backend books a transfer. */
function pay(balances: Balance[], from: string, to: string, amount: number): Balance[] {
  return balances.map((b) => {
    if (b.user_id === from) return { ...b, balance: b.balance + amount };
    if (b.user_id === to) return { ...b, balance: b.balance - amount };
    return b;
  });
}

function balancesOf(amounts: Record<string, number>): Balance[] {
  return Object.entries(amounts).map(([id, balance]) => ({ user_id: id, user_name: id, balance }));
}

/** Making any one suggested payment must leave every other one untouched. */
function expectStable(balances: Balance[]) {
  const before = calculateSettlements(balances);
  for (const paid of before) {
    const after = calculateSettlements(pay(balances, paid.from, paid.to, paid.amount));
    expect(after, `${JSON.stringify(balances)} after ${paid.from} -> ${paid.to}`).toEqual(before.filter((s) => s !== paid));
  }
}

// Small deterministic PRNG so failures are reproducible.
function lcg(seed: number): (max: number) => number {
  let state = seed;
  return (max) => {
    state = (Math.imul(state, 1664525) + 1013904223) >>> 0;
    return Math.floor((state / 2 ** 32) * max);
  };
}

describe('recording a suggested payment keeps the other suggestions', () => {
  it('when several plans need equally few transfers', () => {
    // Everybody owes/is owed the same, so any debtor could pay any creditor.
    expectStable(balancesOf({ A: -10, B: -10, C: 10, D: -10, E: 10, F: 10 }));
  });

  it('when the payment changes who has the largest open amount', () => {
    expectStable(balancesOf({ A: -40, B: -35, D: -50, C: 48, E: 77 }));
  });

  it('when balances are not whole cents', () => {
    expectStable(balancesOf({ A: -10 / 3, B: -10 / 3, C: 20 / 3, D: -5 / 3, E: 5 / 3 }));
  });

  it('for random groups', () => {
    const rand = lcg(1);
    for (let i = 0; i < 1000; i++) {
      const n = 3 + rand(6);
      // Few distinct amounts => many ties; thirds => fractional cents.
      const unit = [1, 1 / 3, 0.01][i % 3];
      const range = i % 2 ? 6 : 5000;
      const amounts = Array.from({ length: n - 1 }, () => (rand(2 * range + 1) - range) * unit);
      amounts.push(-amounts.reduce((a, b) => a + b, 0));
      expectStable(balancesOf(Object.fromEntries(amounts.map((a, j) => [`member-${j}`, a]))));
    }
  });

  it('also when only part of a suggested amount is paid', () => {
    const balances = balancesOf({ A: -40, B: -35, D: -50, C: 48, E: 77 });
    const before = calculateSettlements(balances);
    for (const paid of before) {
      const after = calculateSettlements(pay(balances, paid.from, paid.to, 1));
      expect(after).toEqual(before.map((s) => (s === paid ? { ...s, amount: s.amount - 1 } : s)));
    }
  });
});

// Shared with backend/src/settlements.rs's own test suite - both load this
// same file and must agree on every case, proving the Rust port is a
// faithful match rather than just "close enough". Includes groups with several
// equally short plans, where both must pick the same one.
describe('calculateSettlements matches the shared Rust fixtures', () => {
  const fixturesPath = fileURLToPath(new URL('../../testdata/settlement_fixtures.json', import.meta.url));
  const fixtures: { name: string; balances: Balance[]; expected: { from: string; from_name: string; to: string; to_name: string; amount: number }[] }[] =
    JSON.parse(readFileSync(fixturesPath, 'utf-8'));

  for (const fixture of fixtures) {
    it(fixture.name, () => {
      const actual = sorted(calculateSettlements(fixture.balances));
      const expected = sorted(
        fixture.expected.map((e) => ({ from: e.from, fromName: e.from_name, to: e.to, toName: e.to_name, amount: e.amount })),
      );
      expect(actual).toEqual(expected);
    });
  }
});
