# One reviewer or a panel?

The measurement of step 1 in
[`docs/plans/specialist-reviewers.md`](../../docs/plans/specialist-reviewers.md).
It decides whether the panel gets built. Delete this directory once the result
is recorded in the plan. It needs Python 3.11 or later and nothing else.

## What is compared

Each reviewer gets the same diff, the changed files in full and the
implementer's report, without tools. The prompts come from
`contract/seeds.json`.

| Arm | Calls per diff | What it is |
|---|---|---|
| `single` | 1 | today's Code Review prompt with the `review` role |
| `panel` | 3 | the correctness, security and simplicity reviewers, merged as in D5 |
| `panel, second security model` | 3 | the panel, with security on `[models.second]` |
| `single x3` | 3 | three repeats of `single`, merged the same way |

`single x3` costs nothing extra, because it reuses the repeats. It separates two
explanations for a gain: focused prompts, or simply asking three times.

Two differences from the real stage apply to every arm: a note that there are
no tools, and the JSON report of D4, which today's prompt does not ask for.

## The cases

`cases/` has 24 small changes: Rust and Python for server code, and three web UI
changes in TypeScript, like `web/`. The TypeScript and Rust are only text for the
reviewers and are never run. 20 cases hold 35 planted defects (17 correctness, 11
security, 7 simplicity) and 4 are clean. A defect names its line, and the words
a finding must use to count as having found it. `proof` runs the changed code to
show that a defect is real, or that a clean case works; only some Python cases
have one.

## Running it

From this directory:

```sh
python3 review_panel.py check                 # cases and proofs
python3 -m unittest                           # the script, against a fake model
python3 review_panel.py show 02-sales-report security

cp run.example.toml run.toml                  # models, prices, spending limit
python3 review_panel.py estimate              # calls and cost, no request
python3 review_panel.py run results/first     # paid; run it again to resume
python3 review_panel.py judge results/first
python3 review_panel.py report results/first
```

Start with one case (`run --case 02-sales-report results/trial`) to see the real
tokens per reply. `max_cost_usd` covers everything recorded in the results
directory. Each request reserves its highest possible cost first, from the
prices in `run.toml`, so those must be right.

## Judging

Matching by line and words is only a first guess. `judge` writes every distinct
finding to `judge.jsonl` without its arm. Set `verdict` on each row whose `auto`
is `unsure` or `other`, and spot-check the rest:

- the id of the planted defect it describes (several: separated by commas),
- `valid` for a real defect that was not planted,
- `false` for anything else.

Without a verdict, such a finding counts as a false alarm.

## Decision rule

Proposed; settle it before the first full run. Build the panel only if all hold:

1. `panel` finds at least 10 points more planted defects than `single`, and the
   95% interval stays above zero.
2. `panel` also finds more than `single x3`. If not, the gain comes from asking
   more often, and a second plain review is the simpler feature.
3. Critical or major false alarms rise by at most 0.5 per diff.
4. It costs at most three times `single`.

## Limits

- The author of the cases also knew the focus lines, and the defects are
  textbook ones in small files. Real changes are larger and messier.
- 20 cases with defects show large differences only. An interval that crosses
  zero means "not shown", not "no difference".
- Without tools this measures the prompts. Step 3 of the plan checks real runs.
