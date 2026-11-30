---
title: "0093 — A setup records whether the market ranged or trended"
description: "create_setup adds a fourth server-owned feature, ctx_chop_4h: the band of the Choppiness Index (14) at the symbol's last closed 4h bar, range at 61.8 and above, trend at 38.2 and below, neutral between, and unknown where there is none. The market context gains chop_4h with the value and the band, and get_track_record groups by the feature as by any other."
sidebar:
  order: 93
---

**Status:** Accepted
**Date:** 2026-11-30
**Amends:** [ADR-0077](/chartgen/decisions/0077-a-setup-records-its-market-context/) (a fourth
feature the server writes) and
[ADR-0072](/chartgen/decisions/0072-wake-up-context-and-near-stop/) (the market context gains
`chop_4h`)
**Uses:** [ADR-0092](/chartgen/decisions/0092-choppiness-and-bollinger-width-on-server-alerts/)
(the same reading as an alert's and a tester rule's)

## Context and Problem Statement

[ADR-0077](/chartgen/decisions/0077-a-setup-records-its-market-context/) has the server write
three features on every setup, so `get_track_record` can group closed setups by the market they
were made in: the trend on 4h and on 1d, and the Fear & Greed band. An agent client that trades
on paper found that most of its losses were trend and breakout trades taken while the market
was ranging. None of the three says that. A 4h trend of `mixed` is not it: the price can sit
between two EMAs in a strong move's pullback, and can be above both in a range.

chartgen has the Choppiness Index, which measures exactly this, and since
[ADR-0092](/chartgen/decisions/0092-choppiness-and-bollinger-width-on-server-alerts/) an alert
and a tester rule can read it. What is missing is the record: a setup does not say which regime
it was made in, so the agent cannot ask how its setups did in each.

ADR-0077 foresaw the case: "A later context feature would be added to that set by a decision of
its own."

## Decision Drivers

- The drivers of ADR-0077 hold: the same words on every setup, an absence recorded as an
  absence, and `create_setup` never fails or waits long for the context.
- A value to group by: a few bands, not a number that rarely repeats.
- The reading should be one the agent can reproduce: with an alert, and over history in the
  strategy tester.
- No new field, tool or grouping.

## Considered Options

- a. **A fourth `ctx_` feature, the band of the Choppiness Index on 4h, read through the market
  context (chosen).**
- b. The index as a number in the feature. `get_track_record` groups by a feature's value, and
  54.3 and 54.4 are two groups.
- c. A band of the Bollinger width instead. Its scale differs per symbol and per volatility
  regime, so one set of thresholds for every symbol means nothing; the Choppiness Index is
  on one scale on any symbol: never below 0, and above 100 only when a gap into its window
  is wider than the window's whole range.
- d. Leave it to the agent to state. That is the inconsistency ADR-0077 removed.

## Decision Outcome

Chosen: **a**.

### The feature

| Feature | Value | Read from the context's |
|---|---|---|
| `ctx_chop_4h` | `range`, `trend` or `neutral` | `chop_4h.label` |

- **`range`** when the index is **61.8 or above**, **`trend`** when it is **38.2 or below**,
  **`neutral`** between. Those are the two lines the `choppiness` panel draws, the levels its
  users already read it by, and the ones the client proposed. The words follow the indicator's
  description ("high = sideways, low = trending") in a form short enough to group by; `neutral`
  is the word `ctx_fear_greed` already uses for its middle band. The thresholds are a
  convention, not a finding: whether they separate good setups from bad ones is what the record
  will show, and other levels can be tried in the strategy tester before anyone changes them.
- **The index** is `choppiness` at its default length, 14, on the symbol's 4h bars: the interval
  of `ctx_trend_4h`, and the one the context already reads, so it costs no request more.
- **At the last closed bar.** The trend is read with the forming bar, because its question is
  where the price is now. The index is read without it. A bar that opened minutes ago has almost
  no range and takes the place of a whole bar in the window, so the value would move through
  every bar for a reason that is not the market. And without it the value is the one a
  `choppiness` alert on 4h read at that close, and the one a tester rule reads
  (ADR-0092): a group of the record and a condition of a rule mean the same thing.
- **Which bar is closed** is decided by the clock: the newest bar is left out until 4 hours
  after it opened. On Binance that is exact. A stock's last bar of a session is shorter than 4
  hours and is left out a little longer than needed; the value is then that of the close before,
  which is still a closed bar's.
- **The band is of the rounded value.** The context gives the value to one decimal, and the
  band is read from that number, so a context never shows 61.8 beside `neutral`. An
  alert or a tester rule compares the unrounded value, so within 0.05 of a line the two can
  differ: at 61.76 the band is `range`, and a rule's `greater` than 61.8 does not hold.

### The context

`get_market_context` and a wake-up's `context` gain
`"chop_4h": { "value": 63.4, "label": "range" }`, shaped as `fear_greed` is, and `line` gains
`chop 4h 63.4 range` after the trend. The number is in the context for an agent that is woken
and wants to see how far into a band the market is; only the band goes on the setup. It is
there for every symbol the context has, stocks included: it needs only bars.

### When there is none

`ctx_chop_4h` is `unknown` in each case ADR-0077 lists for all the features: a replay server, a
symbol with no context (not trading, or a read that failed), and a read that took longer than 10
seconds. And on its own when the symbol has fewer than 14 closed 4h bars, as on a new listing.
`create_setup` succeeds in each case; the feature is read from the same context, by the same
call that waits at most 10 seconds for it.

**A replay server writes `unknown`.** The index could be computed there: the fixtures hold the
bars, and the answer would be the same on every run. But so could both trends, and ADR-0077
wrote `unknown` for them, because a replay server has no market context at all:
`get_market_context` is refused there. One `ctx_` feature that is filled on a replay beside
three that are not would make "made on a replay" mean two things in one record. Computing the
context from fixtures is a decision for all four at once. Until then, the strategy tester is how
to ask the question over history: a rule with a `choppiness` condition on 4h.

### What stays as ADR-0077 decided

The `ctx_` prefix is the server's, and the server's features do not count against the 16 an
agent may state: a setup with all 16 now holds 20. The set stays bounded: four fixed names, each
value at most 13 characters. They are fixed once the setup is made and kept in the first entry
of its log. `get_track_record` groups by `feature: "ctx_chop_4h"` with no change to the tool.

A setup made before this decision does not hold the feature, so it is in the `null` group, apart
from `unknown`, as ADR-0077 has it for the first three.

### Consequences

- Good: every new setup can be grouped by whether the market ranged, in the same three words,
  with no effort from the agent, and the reading matches what an alert or a rule reads.
- Good: no request more, no new field, tool or grouping.
- Neutral: the context and `line` grow by one part. A receiver that shows `line` in a template
  sees it longer; one that parses the JSON sees a field it did not know.
- Neutral: the feature is up to one closed 4h bar behind the price, by design, and up to a
  minute older still through the context's cache.
- Bad: the thresholds are fixed for every symbol and interval. A different length, interval or
  level needs a new decision, or the agent's own feature beside this one.
- **After a rollback**, a build from before this leaves setups made with the feature as they
  are (it is one more entry in `features`, which it stores and groups as any other) and writes
  three on the setups it makes.

## Validation

- The bands are `trend` up to 38.2, `neutral` from 38.3 to 61.7 and `range` from 61.8.
- The index is read from closed bars: a forming bar that would turn a range into a trend
  changes nothing until its 4 hours have passed, a steady rise reads `trend`, a zigzag `range`,
  and 13 bars read nothing.
- A setup's features take `ctx_chop_4h` from a full context, and `unknown` from a partial one
  and from none.
- On a live test server a new setup holds one of the three bands, equal to the context's
  `chop_4h.label` for the symbol, and a revision leaves it as it was.
- A setup on a replay server holds `unknown` for all four, and the pinned replay answers the web
  types are tested against show it.
- A setup with the 16 features an agent may state holds those and the server's four.
- `get_track_record` with `group_by: feature` and `feature: ctx_chop_4h` groups closed setups
  under the bands, and the groups add up to the closed total.
- `line` names the part after the trend.
