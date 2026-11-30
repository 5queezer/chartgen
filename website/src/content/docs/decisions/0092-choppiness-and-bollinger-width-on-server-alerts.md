---
title: "0092 — Server alerts and tester rules on the Choppiness Index and Bollinger width"
description: "choppiness and bb_width join the built-ins a server indicator alert may watch, so an and condition and a strategy tester rule can ask whether the market is ranging or trending. Both are windows over closed bars, causal, and held to 200 per whole-number param as the other rescanning indicators are."
sidebar:
  order: 92
---

**Status:** Accepted
**Date:** 2026-11-30
**Amends:** [ADR-0067](/chartgen/decisions/0067-indicator-alerts-on-the-server/) (two more
built-ins an indicator alert may watch) and
[ADR-0083](/chartgen/decisions/0083-a-rule-based-strategy-tester/) (a rule's condition names one
of twelve built-ins, not ten)

## Context and Problem Statement

An agent client that trades on paper found that most of its losses were trend and breakout
trades taken while the market was ranging. chartgen has two indicators that show that regime:
the Choppiness Index (`choppiness`) and the width of the Bollinger Bands (`bb_width`). The agent
can read them with `get_indicators`, but only when it asks. A server alert
([ADR-0067](/chartgen/decisions/0067-indicator-alerts-on-the-server/)) watches one of ten
built-ins, and neither is among them, so the agent cannot be woken only when a level breaks
outside a range, and cannot join the regime to another condition
([ADR-0084](/chartgen/decisions/0084-conditions-joined-by-and/)). The strategy tester
([ADR-0083](/chartgen/decisions/0083-a-rule-based-strategy-tester/)) reads a rule's conditions
with the alert's code, so it cannot test "only when not ranging" either.

How do an alert and a rule ask for the regime?

## Decision Drivers

- A rule that runs in the tester can be set as a live alert, with the same reading (ADR-0083).
- A condition is read at a close from closed bars alone, and must not change when later bars
  arrive.
- What an alert costs at a close stays bounded (ADR-0067).
- No second way to say a condition.

## Considered Options

- a. **Add `choppiness` and `bb_width` to the built-ins an alert may watch (chosen).** Their
  params, lines and conditions are taken as the other ten's are.
- b. **Open the list to every built-in computed from the bars alone.** Wider than asked: each
  indicator would need its cost and its history bound looked at, and several draw shapes or
  bars, not lines.
- c. **A field of its own on an alert, such as `regime: "not_ranging"`.** One fixed threshold
  for everyone, a second way to say a condition, and nothing for the tester's `greater` and
  `less` to vary.

## Decision Outcome

Chosen: **a**, in `src/server_alerts/indicator.rs`. Nothing else changes: an `and` clause and a
tester rule read what an alert accepts.

```json
{ "symbol": "BTCUSDT", "interval": "4h", "evaluate_on": "close",
  "condition": "crossing_up", "level": 98000, "trigger": "once", "notify_agent": true,
  "and": [
    { "indicator": "choppiness", "params": { "length": 14 }, "condition": "less", "level": 61.8 }
  ] }
```

- **`choppiness`**: the Choppiness Index, `100 * log10(sum of the true range over length bars /
  (highest high - lowest low over them)) / log10(length)`, 0 or more and as a rule at most 100 (a
  gap into the window can lift it above). High is sideways, low
  is trending; the chart draws its lines at 61.8 and 38.2. Param: `length`, default 14, from 2.
  Its one line is **`CHOP`**.
- **`bb_width`**: `100 * (upper - lower) / basis` of the Bollinger Bands, in percent. Params:
  `length` (20), `mult` (2), `highest_expansion` (125) and `lowest_contraction` (125). Its lines
  are **`BBW`** (the default), **`Highest Expansion`** and **`Lowest Contraction`**: the highest
  and lowest `BBW` of that many bars. A squeeze is `BBW` near its `Lowest Contraction`; an alert
  compares a line with a fixed `level`, not two lines with each other, so that comparison is
  still the agent's.
- **Names.** The alert takes the indicator's own name, as for the other ten. The chart's aliases
  (`chop`, `bbw`, `bandwidth`) are refused, as `williams` or `stochastic` would be; only the
  futures-data indicators have aliases on an alert (ADR-0080). The line labels are the legend's,
  matched without regard to case, as before.
- **Causal.** Both are windows that end at the bar they are read at: sums, a highest and a lowest,
  a mean and a deviation over the last `length` bars, and for the two extremes over the last
  `highest_expansion` or `lowest_contraction` values of `BBW`. No value depends on a later bar. A
  test now checks that for all twelve built-ins: each line over a cut of the bars is, bit for
  bit, the start of that line over all of them.
- **History.** Neither is smoothed from its first bar, so a value is exact once its window is
  full and there is nothing to settle: `choppiness` reads from bar `length`, `BBW` from bar
  `length`, an extreme from bar `length + highest_expansion - 1` (or `lowest_contraction`). Before
  that the line has no value: an alert does not fire, an `and` condition does not hold, and the
  tester counts the close as `before_warmup`.
- **At most 200 per whole-number param**, as `stoch`, `cci`, `mfi`, `williams_r` and `roc`: both
  rescan a window at every bar, so they cost bars times length. That also keeps the longest
  history, 399 bars for an extreme of `bb_width`, inside the 999 bars an alert reads. `mult` is a
  factor, not a window, and keeps the indicator's own bounds (0.001 to 50).
- **`compare: "close"`** is accepted, as for RSI, and means as little: neither is a price.

### Cost

Per close, `choppiness` scans its window twice (highest and lowest) and `bb_width` up to four
times (the deviation, and the two extremes), over 999 bars, at most 200 each. That is the order
of `stoch` 200/200/200, which ADR-0067 measured at 0.7 ms on x86. It was not measured again
here.

### Consequences

- An agent can be woken at a break only where the market is not ranging, or when the regime
  itself changes (`choppiness` crossing down through 38.2), and a rule can be tested with and
  without the regime.
- The list is twelve names in four places that must agree: the code, the tool's schema (a test
  compares the two), the generated input types and the docs.
- A level such as 61.8 is a convention, not a finding. The tester is where to check whether it
  separates a rule's good trades from its bad ones.
- **After a rollback**, a build from before this refuses to create such an alert, but runs one
  that is stored: the list is checked only when an alert is made, and the indicator is the
  chart's, which that build has. Nothing needs to be paused.

## Validation

- `parse` accepts both with their default params stored whole (`{length: 14}`; `length`, `mult`,
  `highest_expansion`, `lowest_contraction`), names their lines, takes a line by its label in any
  case, and refuses the alias `chop`.
- Every built-in an alert may watch is causal: each line over 300, 640 and 998 bars equals the
  start of the line over 999, and has a value there.
- Each reads a value, and the one before it, on 999 bars at the largest value of each
  whole-number param that `parse` accepts (200), from the param's smallest (`choppiness` starts
  at 2); 201 is refused.
- The tool schema's `indicator` enum equals the list.
- In the tester, a rule of RSI crossing up joined by AND to `choppiness` `less` a level and the
  same rule with `greater` split the RSI rule's signals between them, and a cut of the fixture
  after a signal gives the same signals up to it. A rule with `bb_width` and a line by its label
  parses.
