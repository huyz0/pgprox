# formal

TLA+ models of the parts of pgprox where a wrong answer is worse than no
answer. Each directory is one model, checked by TLC through
[`scripts/check-tla.sh`](../scripts/check-tla.sh).

| Model | What it checks | Decision |
| --- | --- | --- |
| [`failover/`](failover/) | What a client is told when its upstream dies, is held, or is replayed, against what the servers actually committed | [ADR 0034](../docs/internal/product/decisions/0034-a-session-survives-its-upstream-by-saying-only-what-it-knows.md) |

A directory holds the spec, one `MC*.tla` with the finite instances, and one
`.cfg` per run. A configuration's first line says what it expects: a plain one
must pass and must name the invariants or properties it checks, a
`\* Mutant:` one must fail by violating exactly the property its first line
names after `Must violate` (the design with one rule switched off, so a pass
means the model still catches it), and a `\* Table:` one prints a decision
table that must equal the committed `.txt` the Rust tests read. CI runs all of
it, in the `formal` job.

Known limits, from review: `HonestCommit`, `Atomic` and `NoDuplicate` have no
mutant yet that trips them first, and `RoutesOnlyWhereTold` holds largely by
construction. The model has one override variable, so the override table's
chains (fixed in the Rust as a flat table) are tested in Rust, not here.

```bash
scripts/check-tla.sh                 # every model
PGPROX_TLA_QUICK=1 scripts/check-tla.sh   # skip the large instances
PGPROX_TLA_WRITE=1 scripts/check-tla.sh   # rewrite the tables after a change
```

A model checks a design, not the code. What ties the two is the table: the
model's verdicts are pure operators, printed line by line, and the crate that
implements them has a test that reads the file and checks every line.
