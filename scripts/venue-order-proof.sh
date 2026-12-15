#!/usr/bin/env bash
# The venue order-lane proof (the market-impact axiom): an order fills
# against the *real* book and its consequences are preserved.
#
#   A. the fill walks the served book - a scripted base makes the walk
#      deterministic: two levels, the size-weighted average, the fully
#      consumed level leaves the book, the untouched side stays verbatim
#   B. the trader's state moves      - size and size-weighted entry, the
#      reduce-only fill's realized PnL, the measured identity exact
#   C. the impact persists           - live updates do not resurrect the
#      consumed levels while the scripted base owns the coin, and nothing is
#      pruned spuriously (the served base is what the consumption scopes to)
#   D. the /exchange door            - the compact order action fills in the
#      venue's own envelope; a priced Gtc rests (openOrders serves it, cancel
#      closes it); a non-order action answers the err envelope
#   E. the live book                 - an order against the live depth fills
#      at the touch (the scripted base handed back first)
#   F. the owned mark is never moved - with the mark owned by a crash, a fill
#      leaves it identical (I3), and the hand-back clears the consumptions
#   G. the noop action            - the venue's no-data success envelope; an
#      order without `user` refuses by name (the signature recovers no key,
#      the devnet has no keys of its own)
#   H. the freshness gate         - a stalled live plane refuses by name and
#      answers readyz 503; the hand-back restores both (the shared window;
#      this leg sleeps past it, ~31 s)
#
# Run from the repo root:
#   ./scripts/venue-order-proof.sh                 # boots its own local stack
#   SIM_INFO=http://127.0.0.1:18790 SIM_CTRL=http://127.0.0.1:18791 \
#     ./scripts/venue-order-proof.sh               # against a running sim

# The owner's order (2026-12-11): prices and markets follow reality 1:1, and
# nobody overrides them. This proof scripts books, owns a mark and stalls the
# live plane, so it refuses before it reaches the cluster; reverting the commit
# that added this brings it back.
echo "venue-order-proof: price overrides are disabled by the owner's order (2026-12-11): the mirror's prices, books and feeds follow the real markets 1:1 and nobody overrides them (revert the commit that disabled them to bring them back)" >&2
exit 1
