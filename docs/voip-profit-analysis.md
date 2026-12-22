# What a phone call earns

22 December 2026. USD. Tables are checked against the pricing code by `server/tests/voip_profit_doc.rs`.

## Answer

Both tiers earn 27.3% gross on every destination. After payment fees, hosting and support, a call to a
Spanish mobile keeps about **18% on Standard and 21% on Premium**. The 20% floor holds on the carrier leg
of every destination by construction, and on calls of any length because the network is charged per started
minute, as the carrier bills it. An AI cost that differs from the one configured can still break it.

## Per minute and per 10-minute call

Spanish mobile at 0.0211 unless stated. `Net` is after the assumed costs below.

| | Our cost/min | Price/min | Gross margin | 10 min | Credits | Net margin |
|---|---|---|---|---|---|---|
| Standard | 0.0338 | 0.0464 | 27.3% | 0.47 | 47 | 17.9% |
| Standard, recorded | 0.0358 | 0.0492 | 27.3% | 0.50 | 50 | 18.2% |
| Premium | 0.1006 | 0.1383 | 27.3% | 1.39 | 139 | 20.8% |
| Premium, recorded | 0.1026 | 0.1410 | 27.3% | 1.42 | 142 | 20.8% |

Price = cost x 1.10 (safety buffer) / 0.80 (20% margin) = cost x 1.375. The network part (carrier, Voice API, streaming) is charged per
started minute, the rest by the second, and the total rounded up to a credit.

## Destination sensitivity

| | Our cost/min | Price/min | Gross margin | 10 min | Credits | Net margin |
|---|---|---|---|---|---|---|
| Standard, carrier 0.0040 | 0.0167 | 0.0229 | 27.3% | 0.23 | 23 | 13.5% |
| Standard, carrier 0.0500 | 0.0627 | 0.0862 | 27.3% | 0.87 | 87 | 19.9% |
| Standard, carrier 0.1500 | 0.1627 | 0.2237 | 27.3% | 2.24 | 224 | 21.3% |
| Standard, carrier 0.3500 | 0.3627 | 0.4987 | 27.3% | 4.99 | 499 | 21.8% |
| Premium, carrier 0.0040 | 0.0835 | 0.1148 | 27.3% | 1.15 | 115 | 20.5% |
| Premium, carrier 0.0500 | 0.1295 | 0.1780 | 27.3% | 1.79 | 179 | 21.1% |
| Premium, carrier 0.1500 | 0.2295 | 0.3155 | 27.3% | 3.16 | 316 | 21.6% |
| Premium, carrier 0.3500 | 0.4295 | 0.5905 | 27.3% | 5.91 | 591 | 21.9% |

Above 1.00/min for the carrier the call is refused. Cheap destinations earn least after overheads.

## Where the inputs come from

| Cost | Value | Confidence |
|---|---|---|
| Carrier, Spanish mobile | 0.0211/min | Rate deck of 14 Sep 2026; replaced by the invoiced rate once a call is reconciled |
| Voice API + media streaming | 0.002 + 0.0035/min | Published by Telnyx; not yet seen on our invoice |
| Recording, storage | 0.002/min, 0 | Published by Telnyx |
| AI, Standard | 0.0036/min x 2 directions | Repository default; token price unconfirmed |
| AI, Premium | 0.037/min x 2 directions | **Inferred** from the quote of 22 Dec; the repository default is 0.023 |
| Transcript translation, server, bandwidth, jobs | 0.002/min | **Assumed** |
| Card fee | 1.5% + 0.27, about 2.05% of a 49 USD top-up | Published by Stripe for EEA cards; 4-5% on foreign cards |
| Support | 3% of revenue | **Assumed** |

## What is not in the margin

- **Stale rate.** Past 30 days a price carries 25% more on the carrier leg: Premium 0.1456 instead of 0.1383. It is
  extra margin for us and extra cost for the customer. A new deck, or one reconciled call to that prefix, removes it.
- **Whole-minute billing.** Seen on the first reconciled call: 60 s invoiced for 31 s, at 0.0240/min. Charged by the second,
  that call earned about 15% on Premium and lost money on Standard. Charged per started minute, the table below holds.
- **Recording on short calls.** Recording is still charged by the second. If the carrier bills it by the whole minute, a short
  recorded call costs us up to 0.002 more than modelled.
- **Failed calls** are not charged. An unanswered call normally costs nothing at the carrier; not verified on our invoice.
- **Rounding up** adds half a credit per call on average: noticeable on short calls, nothing on long ones.
- **Free credit.** 2.00 given away costs us 1.45. It takes about 51 paid Premium minutes, or 175 Standard ones, to earn it back.
- **AI cost risk.** Gross margin reaches zero if the AI costs 1.5 times the configured figure on Premium, 2.8 times on Standard.
- **VAT** is collected and passed on. Corporate tax is outside this document.

## Short calls

Spanish mobile at the invoiced 0.0240/min, carrier and streaming costed by the whole minute.

| | Seconds | Our cost | Charged | Gross margin |
|---|---|---|---|---|
| Standard | 5 | 0.0301 | 0.05 | 39.8% |
| Standard | 31 | 0.0332 | 0.05 | 33.6% |
| Standard | 61 | 0.0663 | 0.10 | 33.7% |
| Standard | 130 | 0.1041 | 0.15 | 30.6% |
| Premium | 5 | 0.0356 | 0.05 | 28.7% |
| Premium | 31 | 0.0677 | 0.10 | 32.3% |
| Premium | 61 | 0.1342 | 0.19 | 29.4% |
| Premium | 130 | 0.2488 | 0.35 | 28.9% |

## What a credit is sold for

A credit is spent as 0.01. On the 49 USD plan 1,000 credits are bought at 0.049 each, so that 10-minute Premium
call uses 139 credits the customer paid 6.81 for. A separate top-up is configured by `ORG_CREDIT_UNIT_CENTS`, whose
default is 100: **1.00 per credit**. Two consequences:

- Margins above are the floor. Plan revenue per credit is about five times higher, minus whatever else the plan includes.
- A customer who compares "$0.138 per minute" with what they paid for their credits will find they do not match. This is a
  pricing decision, not a bug, and it is open.

## To confirm

1. `GEMINI_COST_PER_MINUTE` in production, against a Google invoice.
2. `ORG_CREDIT_UNIT_CENTS` in production.
3. How Telnyx itemises Voice API, streaming and recording, and whether it bills each by the whole minute.
