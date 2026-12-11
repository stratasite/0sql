# Review: calculations-redesign.md (rev 3)

Date: 2026-12-10. Reviews `docs/calculations-redesign.md` rev 3 (701 lines).
It combines three review rounds with direct checks against the code, the
goldens and a local Postgres 18.

## Verdict

**Not ready yet; close.** The calculation design itself (§3.1, §3.2, §5,
§6) is ready to implement. Nearly everything still blocking sits in §3.3:
the NULL-safe merge strategy is solved the hard way. With the change in
item 1 below, blockers 1 and 2 of the last round disappear. The golden
list (blocker 3) shrinks to an exact 65 cases that differ only in their
ON clauses.

The status line at the top of the doc ("ready for phased implementation")
should stay as it is until §3.3 is rewritten.

Marked **[verified]** means run on the local Postgres 18 container or
read in the repo; everything else is reasoning.

---

## Part 1. Clearly solvable: change the doc as stated

### 1. Replace the `UNION ALL` + `GROUP BY` merge with plain-equality NULL-safe joins (§3.3, §4, §9, §10)

`UNION ALL` is not needed. Postgres supports `FULL JOIN`. It only rejects a
full join whose condition is not a plain `=`, and `IS NOT DISTINCT FROM`
is not one. NULL-safe matching can be written as two plain equalities:

```sql
FULL OUTER JOIN A1
  ON  COALESCE(A1.dim, <c>) = COALESCE(A0.dim, <c>)
  AND (A1.dim IS NULL)      = (A0.dim IS NULL)
```

- `<c>` is any constant of the key's type (`''`, `0`, `DATE '1970-01-01'`,
  `false`). The second equality means a real value equal to `<c>` never
  matches a NULL, so there are no sentinel collisions.
- Chained merges keep today's shape:
  `ON COALESCE(A2.dim, <c>) = COALESCE(A0.dim, A1.dim, <c>) AND (A2.dim IS NULL) = (COALESCE(A0.dim, A1.dim) IS NULL)`.
- Coarser inputs (a per-month total joined onto month × category rows)
  keep today's broadcast behavior, because the join structure doesn't
  change; only the ON clause does.

**[verified]** on Postgres 18 with NULL keys on every side:

| Form | Result |
|---|---|
| `FULL JOIN ... ON a.k IS NOT DISTINCT FROM b.k` | `ERROR: FULL JOIN is only supported with merge-joinable or hash-joinable join conditions` |
| Two-equality form, 2 inputs | NULL keys match into one row; unmatched rows stay separate; plan is `Merge Full Join` |
| Two-equality form, 3 inputs chained, third input coarser (month only) | Correct rows; the coarser total broadcasts to every matching detail row, including the NULL-month row; both joins are `Merge Full Join` |
| `UNION ALL` with bare `NULL AS m` placeholders, 3 inputs | `ERROR: UNION types text and numeric cannot be matched` (the round-3 blocker 2 was real) |
| §3.3 item 2's join-back `(a = b OR (a IS NULL AND b IS NULL))` | `Nested Loop Left Join`: the slow plan the doc feared |

What this removes:
- **Blocker 1** (mixed-grain inputs break the union form): gone, since
  the join structure stays as it is today.
- **Blocker 2** (untyped NULL placeholders): gone, since no union.
- **Two merge renderers**: one form works on every dialect with a
  full join. Drop the per-dialect `IS NOT DISTINCT FROM` capability list
  (DuckDB, Snowflake, BigQuery, ...) entirely. That list was unverified,
  and BigQuery in particular requires an equality condition on
  `FULL OUTER JOIN`.
- **`MAX()` silently dropping duplicate keys (N18)**: gone, since no
  grouping merge.
- **The `GROUP BY` merge contradicting §1.3 and the §3.2 invariant**:
  gone.
- **Slow join-backs (N21)**: use the same two-equality form for the
  `LEFT`/`INNER` join-backs in §3.3 item 2 (`top_n`, `lod` merges on query
  dimensions). It stays merge- or hash-joinable. Delete the
  `OR (a IS NULL AND b IS NULL)` form.

Typing `<c>`: fields carry `data_type`, but it is optional
(`crates/semantic/src/snapshot.rs:283`, `Option<DataType>`). Use a typed
constant when it is known. When it isn't, compare
`COALESCE(CAST(dim AS <text type>), '')` on both sides. Both sides are the
same column, so text equality matches value equality.

Rewrite §3.3 as: one join form for all dialects with `FULL JOIN`; MySQL
per item 2. Update §4's override bullet, the §9 Phase 0 row and the §10
Phase 0 step to match.

### 2. MySQL: say what it does; don't promise cross-dialect parity (§3.3, §4)

MySQL has no `FULL JOIN`, and it already merges with `LEFT`
(`dialects/mysql.yml:46,67`) **[verified]**. That behavior predates this
design: rows present only in a later input (a web-only category, or an EU
row from an `override_filters` column) are lost on MySQL today.

- §4's bullet "results are consistent across dialects" was only true
  under `UNION ALL`. Either drop the claim, or
- give MySQL a key spine:
  `SELECT dims FROM A0 UNION SELECT dims FROM A1` (UNION
  deduplicates and treats NULLs as equal), then `LEFT JOIN` each input onto
  the spine with `<=>` (MySQL's NULL-safe equality). This handles any
  number of inputs; coarser inputs join on their own keys. It touches no
  goldens, since the goldens are Postgres.

Recommendation: keep MySQL as-is for Phase 0, state the limitation, and
do the spine as its own follow-up.

### 3. `lod: fixed` entity join-back must NOT be NULL-safe (§3.3 item 2 vs §7)

The doc contradicts itself. §7 says fact rows with NULL entity keys get a
NULL tier. §3.3 item 2 lists `lod: fixed` join-backs as NULL-safe, which
would join NULL-key fact rows to the entity CTE's NULL-key group and give
them a real tier.

Fix: the entity-attribute CTE excludes NULL keys
(`WHERE <dims> IS NOT NULL`) and joins back with plain `=`. NULL-safe
equality applies to merges on query dimensions and to `top_n` join-backs
only.

### 4. Global `top_n`: NULL measures win on Postgres (§8.2)

**[verified]** Postgres sorts NULLs **first** under `ORDER BY v DESC`, so
the global form's `ORDER BY <measure> desc LIMIT n` picks items whose
measure is NULL. The bug exists today; it is not new.

The fix touches no golden: all 10 `ORDER BY ... LIMIT` lines in
`top_n_test.jsonl` order by `count(*) desc` **[verified]**, and `count`
is never NULL. So emit the `nulls_last` template only when the ranking
expression can be NULL (anything but `count`). Then the global and
partitioned forms agree on NULL measures.

Same section: the global join-back is still `INNER JOIN ... ON dim = A.dim`,
which drops a NULL-key winner after it took a slot. Use the item-1 form.
That changes the top-n base goldens, so they join the Phase 0 list.

### 5. Exact Phase 0 golden list, and one normalization rule instead of 130 entries (§9)

The doc's "~69–88" is a range. The exact number is **65 base cases** (64
`FULL OUTER JOIN` + 1 `LEFT JOIN` merging on dimension keys), plus their
`@dev` variants **[verified]** by scanning `fixtures/golden/cases/`. With
item 1, **every one of them differs from Rails only in the ON clause**,
plus the global `top_n` join-backs from item 4.

Per-case `KNOWN_DIFFERENCES` substring entries (`crates/golden/src/lib.rs:474-506`)
would mean about 130 entries. After that, those cases no longer check the
rest of their SQL against Rails. Instead, add one normalization rule to
the golden comparison. Before comparing, rewrite
`COALESCE(X, c) = COALESCE(Y, c) AND (X IS NULL) = (Y IS NULL)` back to
`X = Y`. Every other byte of those 65 cases is then still checked against
Rails.

**Approved by the user (2026-12-10).** The comparison changes; the golden
files themselves stay untouched. The rule normalizes only this exact
ON-clause shape. Any other difference in those cases still fails, or
needs its own `KNOWN_DIFFERENCES` entry.

### 6. Additive constants in linear `sum` (§5 rule 2)

Keeping `sum(2 * [A] + 1)` row-level on one table brings back the problem
the distribution rule was written to avoid: a row with NULL `a` loses its
`+ 1`, while `sum(2 * [A] - [B])` beside it is distributed with the
all-NULL guard.

Fix: on a single host table, distribute a constant `c` as `c * count(*)`
under the same guard. Keep the refusal across two fact tables, where
`count(*)` has no single host.

### 7. Small wording fixes

- **§5 rule 4c, cross-fact comparison**: in
  `count(distinct case when [Store Net Paid] > [Catalog Net Paid] then [Customer ID] end)`,
  a customer with no catalog rows compares against NULL and is
  excluded. State it, and show the `coalesce([Catalog Net Paid], 0)` form.
- **§5 rule 4a**: the rewrite to `1` is stated for `count(*)` only. A
  `count(e)` measure needs `CASE WHEN e IS NOT NULL THEN 1 END`.
- **§5 rule 2**: add one sentence that `sum([A]) + sum([B])` (separate
  calls) stays NULL when one side is missing, unlike `sum([A] + [B])`.
  Users will compare the two.
- **§3.2 self-reference rule**: say that a later calc's alias now shadows a
  model field for earlier calcs. That is a behavior change from today
  (`crates/spec/src/spec.rs:458-466`, where calcs see only earlier ones).
- **§8.1 ambiguity rule**: say whether "matches a semantic field" includes
  synonyms and near-miss corrections. Recommend: exact names and synonyms
  only, never corrections.
- **§1 header**: the status line should not say "peer-reviewed, ready"
  until this review's items are applied.

---

## Part 2. Open design items: decide, then write down

None of these block Phase 0 or 1. Each needs a one-line rule.

| # | Section | Gap | Suggested rule |
|---|---|---|---|
| B2 | §5 rule 5 | Aggregate over a temporalized, `share` or `lod` alias is unspecified | Refuse in v1, like `PostAgg` aliases without `lod` |
| B4 | §5 | Measures like `sum(x)/100` or `coalesce(sum(x), 0)` refused for row pushdown | Accept the refusal; name the measure's expression in the message |
| N7 | §5 item 5 | `count(distinct)` and ratio measures under a pure dimension mask are refused, though they are a filtered measure (§4) | Lower `agg(case when <dim cond> then [M] end)` with identity `agg` to a §4 slice fork |
| B5 | §7 `fixed` case 3 | Defined for aggregating calcs only; a plain measure with entity dims outside the query dims has no rule | Refuse; point to an aggregating calc |
| B5 | §7 | A filter on a `fixed` alias is itself a query filter that `apply` pushes into the alias's own CTE | Exclude filters on the `lod` alias itself from `query_filters` |
| B6 | §4 | A calc with `filters` reading an already filtered alias; a projection-level date filter under `temporalize` | Filters intersect; projection date filters shift with the period like query date filters |
| B9 | §7 | `exclude` of an unprojected dimension; `include` when the formula reads an unprojected dimension not listed | Refuse the first (no-op); auto-add the second to `include` and report it in `inferred_lod` |
| N3 | §5 rule 4 | Default grain still switches on whether an entity dim is in the call's target | Accepted as designed (explicit, shown in `/explain`, 4d refuses ambiguous shapes); no change |

---

## Part 3. Checked and consistent

- The 31-case Phase 1 breakdown (15 + 10 + 1 + 3 + 2) matches the goldens.
- No existing calc golden hits a new refusal, so dropping the
  `SUPERSEDED` list is sound.
- The 22 `contribute` base cases in the correctness track match.
- No golden uses a `last_value` decorator.
- §2's diagnosis matches the code.

## Summary of changes for the doc author

1. Rewrite §3.3 around the two-equality NULL-safe join; delete the
   `UNION ALL` merge, the per-dialect `IS NOT DISTINCT FROM` list and the
   `OR` join-back.
2. MySQL: keep `LEFT` and state the limitation (or key spine as a
   follow-up); fix §4's parity claim.
3. `lod: fixed` entity join-back: plain `=` with NULL keys excluded.
4. Global `top_n`: `nulls_last` for nullable rank expressions only;
   NULL-safe join-back.
5. §9: exact list of 65 base cases plus top-n; replace the per-case
   `KNOWN_DIFFERENCES` plan with the approved ON-clause normalization rule.
6. §5 rule 2: distribute constants as `c * count(*)` on one table.
7. Apply the wording fixes in Part 1 item 7 and pick rules for Part 2.
