# Keyed temporal recursions written once (F-4.6, docs/language-v2.md 7.1):
# the latch, bars held, the entry price and the high since entry. Every
# recursion steps through `prev` or `prev_row`, and every pair of rules for
# one relation is guarded by complementary literals, so the relations are
# keyed by the syntactic condition.
library state {
  data { class any }
  uses calendar, book
  rules {
    # In the latch at T when it may stay and either enters at T or was in it at its previous own row.
    rel latch[enter: rel(Entity, @T), stay: rel(Entity, @T)](A: Entity, @T)
    latch[enter, stay](A, T) :- universe(A, T), enter(A, T).
    latch[enter, stay](A, T) :- universe(A, T), not enter(A, T), stay(A, T), prev_row(A, T, T1), latch[enter, stay](A, T1).

    # Bars since the position was opened: 0 at the first held bar.
    rel bars_held(A: Entity, @T, N: Count)
    bars_held(A, T, 0) :- in_book(A, T), prev(T, T0), not in_book(A, T0).
    bars_held(A, T, N) :- in_book(A, T), prev(T, T0), bars_held(A, T0, N0), N = N0 + 1.

    # The split the book applied at T to a position it held at the previous
    # bar, new units per old (E-218): the position before T's fill over the
    # previous bar's, 1 where none was applied. It reads the book alone, so
    # the module stays free of any class's catalog. Under whole lots a split
    # that pays a fraction in cash reads the whole units it kept (off by less
    # than one unit in the position held); a reinvested dividend reads as a
    # split.
    rel held_split(A: Entity, @T, F: Scalar)
    held_split(A, T, F) :- position(A, T, Q), not fill(A, T, _, _), prev(T, T0), position(A, T0, Q0), F = Q / Q0.
    held_split(A, T, F) :- position(A, T, Q), fill(A, T, Qf, _), prev(T, T0), position(A, T0, Q0), F = (Q - Qf) / Q0.

    # The average price of the units held, in T's units (E-218): the price of
    # the fill that opened the position; then, while it is held, the price
    # carried over the split the book applied, an addition on the same side
    # averaged in at its fill price, a reduction keeping it, and a fill that
    # crosses zero opening the rest at its price. A bar of two fills holds a
    # value for each.
    rel entry_price(A: Entity, @T, P: Price<USD>)
    entry_price(A, T, P) :- fill(A, T, _, P), prev(T, T0), not in_book(A, T0).
    entry_price(A, T, P) :- in_book(A, T), not fill(A, T, _, _), prev(T, T0), in_book(A, T0), entry_price(A, T0, P0),
        held_split(A, T, F), P = P0 / F.
    entry_price(A, T, P) :- in_book(A, T), fill(A, T, Qf, Pf), prev(T, T0), in_book(A, T0), entry_price(A, T0, P0),
        held_split(A, T, F), position(A, T0, Q0), Qf / Q0 > 0, position(A, T, Q), P = (P0 / F * (Q - Qf) + Pf * Qf) / Q.
    entry_price(A, T, P) :- in_book(A, T), fill(A, T, Qf, _), prev(T, T0), in_book(A, T0), entry_price(A, T0, P0),
        held_split(A, T, F), position(A, T0, Q0), Qf / Q0 <= 0, position(A, T, Q), Q / Q0 > 0, P = P0 / F.
    entry_price(A, T, P) :- in_book(A, T), fill(A, T, Qf, P), prev(T, T0), in_book(A, T0),
        position(A, T0, Q0), Qf / Q0 <= 0, position(A, T, Q), Q / Q0 <= 0.

    # The highest close since the long position was opened, in T's units
    # (E-218): the opening fill's price first, then the high carried over the
    # split the book applied against each close, through an addition or a
    # partial sale.
    rel high_since_entry(A: Entity, @T, H: Price<USD>)
    high_since_entry(A, T, H) :- held(A, T, _), fill(A, T, Q, P), Q > 0 units, prev(T, T0), not held(A, T0, _), H = P.
    high_since_entry(A, T, H) :- held(A, T, _), prev(T, T0), held(A, T0, _), high_since_entry(A, T0, H0), held_split(A, T, F),
        close(A, T, P), H = greatest(H0 / F, P).
  }
}
