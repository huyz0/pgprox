# Run 2026-12-09: the cents left in the tokenizer

`M106`. After `M102.0` the relay lexes each statement once, and the route
decision for `pgbench`'s point select was still about 2,450 instructions,
about half of them in `Lexer::next`. `M104` had judged SIMD unnecessary because
no single scan dominated, and that was still true: the profile was a flat
spread of per-token overhead. So this run collected small wins instead, each
measured, and kept only what moved the count.

## Setup

One 4-vCPU cloud container. Instruction counts are `scripts/bench.sh`'s
method: callgrind over a bench binary at N and 2N iterations, the difference
divided by N, release profile (fat LTO, one codegen unit). Line-level
attribution came from the same build with `debug = "line-tables-only"`.

`M106.0` added two families of benches to `pgprox-route`'s
`benches/hot_paths.rs`, because the route benches alone are all `pgbench`
statements with no quotes and no comments:

- `scan_*`: `classify::scan`, which the relay runs on every statement, and
  which is the tokenizer plus the classifier and the facts.
- `lex_*`: the lexer alone, `Lexer::new(sql).count()`.

The statements are `pgbench`'s point select; an ORM select and insert with
every identifier quoted and `$n` placeholders; a sqlcommenter-style tagging
comment followed by string literals; and a JSON document in a string literal,
from a driver that interpolates values instead of binding them.

The whole-proxy numbers are callgrind over the release `pgprox` binary, one
tokio worker, the mock sidecar, Postgres 16 on loopback, instrumentation
switched on around 4,000 `pgbench -S -c 1` transactions after 2,000 warm-up
ones. The "before" binary is `M102.7`, the tip of PR 10, which this work is
stacked on. Three rounds, alternating the binaries.

## Instructions per iteration

| bench | before | `M106.0` | `M106.1` | `M106.2` | change |
| --- | ---: | ---: | ---: | ---: | ---: |
| `route_point_select` | 2,441 | 2,203 | 1,762 | 1,309 | −46% |
| `route_update` | 2,521 | 2,282 | 2,224 | 1,540 | −39% |
| `route_begin` | 939 | 810 | 785 | 743 | −21% |
| `scan_point_select` | 1,994 | 1,994 | 1,597 | 1,112 | −44% |
| `scan_orm_select` | 5,016 | 5,016 | 4,763 | 3,103 | −38% |
| `scan_orm_insert` | 3,796 | 3,796 | 3,984 | 2,584 | −32% |
| `scan_commented` | 6,165 | 6,165 | 5,921 | 4,111 | −33% |
| `scan_literal_insert` | 3,805 | 3,805 | 3,884 | 2,246 | −41% |
| `lex_point_select` | 1,065 | | | 634 | −40% |
| `lex_orm_select` | 3,832 | | | 2,185 | −43% |
| `lex_orm_insert` | 3,182 | | | 1,736 | −45% |
| `lex_commented` | 4,453 | | | 2,701 | −39% |

The baseline's `route_*` figures were 2,467, 2,510 and 947, from before
`M102`; the "before" column is `M102.7` measured here.

`M106.1` alone moved two `scan_*` counts up a little, because the lexer it
sat on was still a call per token and the extra code changed what the
compiler inlined around it. `M106.2` took both well below where they started.

## Whole proxy, per `pgbench -S` transaction

| protocol | `M102.7` | `M106.2` | change |
| --- | ---: | ---: | ---: |
| extended | 30,840 to 30,950 | 29,450 to 29,470 | about −1,390 (−4.5%) |
| simple | 21,930 to 22,000 | 20,550 | about −1,390 (−6.3%) |

These are higher than `M102.6`'s 28,900 for the same binary because this run
counts instructions after a fresh warm-up of 2,000 transactions and with one
client; the comparison that matters is the two arms on the same setup.

## What each task did

**`M106.0`, the router's three first-token readers.**
`parse_route_assignment`, `begins_read_only_transaction` and
`begins_transaction` each lexed the first token for itself, and each acts
only on `SET`, `RESET`, `BEGIN` or `START`. One `Opener` now looks once and
gates all three, erring toward running them; `begins_transaction` is
answered from it outright. `statement_hint` answers from the first byte when
that byte cannot be whitespace or open a comment, before `trim_start`
decodes characters.

**`M106.1`, the classifier's keyword lists.**
`M30.2`'s filter kept three bitmasks per list and compared a word that got
through with every entry. `select` gets through the write list's filter, so
every read compared its first word thirteen times. The same three facts
(length, first byte, last byte, folded) now hash to one of 64 slots of at most
two entries, and one joint index over the three lists answers all three with
one lookup. Built at compile time from the lists, with the build failing if a
slot overfills. The comparison folds both sides with `| 0x20`, which is exact
for a lexer word against a lowercase entry.

**`M106.2`, the lexer.**
Most of what each token cost was the general case paid every time: a call,
a trivia pass with its own checks, two `&str` cuts, and `Option<Token>`
returned through memory. `Lexer::next` now reads the common tokens (a word, a
punctuation mark, a quoted identifier, a plain string, `;`, a `$n`
placeholder) after at most one space inline, and leaves the rest to the
general path, unchanged as `next_token`. Quote, block comment and line
comment ends are found eight bytes a step in a `u64`, the word table loop
takes four bytes a step, and two `eq_ignore_ascii_case` users read a byte
instead.

## Tried and not kept

- **SWAR for the word scan.** An exact eight-byte classifier for
  `[A-Za-z0-9_]` and non-ASCII is about 25 operations, and SQL words are five
  to eight bytes, so it cost more than the table: `scan_orm_select` went from
  3,180 to 3,340 and `lex_commented` from 2,831 to 3,264. The four-byte
  unrolled table won instead.
- **`std::arch` SIMD.** `pgprox-core` and `pgprox-route` carry
  `#![forbid(unsafe_code)]`, and an unaligned vector load is `unsafe`. The
  quote searches are where wider vectors would help, and the eight-byte
  `u64` version already took `scan_literal_insert`'s 300-byte JSON literal
  from 2,781 to 2,192 instructions over the byte loop; the remaining strings
  in real statements are short.
- **`#[inline]` on the old `Lexer::next` alone.** It made `scan_*` 5 to 18%
  cheaper and `route_*` up to 15% dearer, because it inlined into every
  call site. The short path is what made inlining pay everywhere.
- **The SWAR quote search inlined into the short path.** It cost the
  quote-free point select about 50 instructions in register pressure, so the
  quote scans stay out of line.

`#[inline(always)]` on `Lexer::next` was kept, against the pedantic lint and
with the lint allowed beside the reason: the bench binary inlined it into the
classifier's loop, but the release binary's fat LTO did not, and forcing it
took 170 to 280 more instructions off a whole transaction.

## What is left

In the whole proxy, `classify::scan` with the lexer inlined is about 1,400
instructions an extended transaction, and the two one-token lexes in
`Relay::on_client_scanned` and `resume::observe_statement` about 100 each.
Neither is now the largest item: per `M102.6` and `M103`, pool-key hashing,
`decoded` and the borrow and release paths all cost more. A further tokenizer
win would be to carry the first token from the classifier's pass to those two
readers, as `M102.0` carried the facts.
