//! The equity model's corporate actions and delistings (data-bundle doc,
//! section 4): a split multiplies the position at its ex-date, a dividend's
//! receivable is recorded at the ex-date and paid at the pay date, and a
//! delisted name leaves the book at its last price, less the haircut for its
//! reason, at the first bar it has left the market at.

use super::*;

/// A corporate action dated between two bars (`SimExecutor::actions_between`).
pub(super) enum Dated {
    Split(f64),
    Dividend { amount: f64, pay: i64 },
}

impl SimExecutor {
    /// Corporate actions at the bar (data-bundle doc, section 4), once, before
    /// the bar's fills and its mark: the splits and dividends dated since
    /// those the book carries (`dated_actions`), then the dividends due and
    /// the options' adjustments. Whether the book changed.
    pub(super) fn corporate_actions(&mut self, k: &mut Kernel, t: i64, result: &mut RunResult) -> bool {
        if self.actions_done.is_some_and(|done| done >= t) {
            return false;
        }
        let mut book_changed = self.dated_actions(k, t, t, result);
        let due: Vec<Receivable> = self.book.receivables.iter().filter(|r| r.pay <= t).cloned().collect();
        for r in due {
            let paid = EventKind::Action {
                action: Action::Dividend { amount: r.amount, shares: r.shares },
                position: None,
                receivable: Some(r.id),
                price: None,
            };
            self.record(result, RunEvent::new(t, Some(r.instrument), paid).cash(r.cash));
            book_changed = true;
        }
        // The options the book holds on an underlying going ex (K-5.5.5).
        if k.has_options && !self.cfg.actions_in_prices {
            book_changed |= self.option_adjustments(k, t, result);
        }
        book_changed
    }

    /// The splits and dividends dated after the last the book carries and
    /// up to `upto`, in date order, recorded at bar `t`: a split multiplies
    /// the position and adjusts the orders in flight on its instrument
    /// (`split_orders`), a dividend going ex records a receivable for the
    /// shares held then, or buys shares with it at `t`'s price. Every
    /// action dated between two bars applies, at the later: a coarse
    /// decision calendar read only the actions dated on its labels, and
    /// dropped the rest for good (ERRATA E-215). Whether the book changed.
    pub(super) fn dated_actions(&mut self, k: &mut Kernel, upto: i64, t: i64, result: &mut RunResult) -> bool {
        let after = self.actions_done;
        if after.is_some_and(|done| done >= upto) {
            return false;
        }
        self.actions_done = Some(upto);
        let mut book_changed = false;
        for (_, sym, action) in self.actions_between(k, after, upto) {
            match action {
                Dated::Split(factor) => {
                    if factor <= 0.0 || factor == 1.0 {
                        continue;
                    }
                    self.split_orders(sym, factor);
                    let Some(pos) = self.book.positions.get(&sym).copied() else { continue };
                    let exact = pos * factor;
                    let kept = if self.cfg.lot == Lot::Whole { exact.trunc() } else { exact };
                    let m = k.multiplier(sym);
                    let fraction_cash = k.price_at(sym, t).map(|p| (exact - kept) * p * m).unwrap_or(0.0);
                    let split = EventKind::Action {
                        action: Action::Split { factor },
                        position: Some(kept),
                        receivable: None,
                        price: None,
                    };
                    self.record(result, RunEvent::new(t, Some(sym), split).cash(fraction_cash));
                    if let Some(lp) = k.last_price.get_mut(&sym) {
                        *lp /= factor;
                    }
                    book_changed = true;
                }
                // A dividend going ex: a receivable for the shares held
                // now, or shares bought with it at `t`'s close.
                Dated::Dividend { amount, pay } => {
                    let Some(shares) = self.book.positions.get(&sym).copied() else { continue };
                    if !self.cfg.reinvest_dividends {
                        let receivable = shares * amount;
                        self.record(result, RunEvent::new(t, Some(sym), EventKind::DividendDeclared { amount, shares, pay, receivable }));
                        continue;
                    }
                    let Some(p) = k.price_at(sym, t).filter(|p| *p > 0.0) else { continue };
                    let added = shares * amount / p;
                    let reinvested = EventKind::Action {
                        action: Action::Reinvest { amount, shares, added },
                        position: Some(shares + added),
                        receivable: None,
                        price: Some(p),
                    };
                    self.record(result, RunEvent::new(t, Some(sym), reinvested));
                    book_changed = true;
                }
            }
        }
        book_changed
    }

    /// The splits (by their date) and the dividends (by their ex-date)
    /// dated after `after` and up to `upto`, in date order, a split before
    /// a dividend of its date; none where the price carries the actions.
    pub(super) fn actions_between(&self, k: &Kernel, after: Option<i64>, upto: i64) -> Vec<(i64, Sym, Dated)> {
        let mut out: Vec<(i64, Sym, Dated)> = Vec::new();
        if self.cfg.actions_in_prices {
            return out;
        }
        let from = after.map_or(std::ops::Bound::Unbounded, std::ops::Bound::Excluded);
        if let Some(id) = k.split_rel {
            let entity_pos = k.rels[id].entity_positions.first().copied().unwrap_or(0);
            for (&at, tus) in k.store(id).by_time.range((from, std::ops::Bound::Included(upto))) {
                for tu in tus {
                    if let (Some(sym), Some(factor)) = (tu[entity_pos].as_equity(), tu.iter().rev().find_map(|v| v.as_f64())) {
                        out.push((at, sym, Dated::Split(factor)));
                    }
                }
            }
        }
        if let Some(id) = k.dividend_rel {
            let info = &k.rels[id];
            let entity_pos = info.entity_positions.first().copied().unwrap_or(0);
            let sig = &k.prog.relations[&info.name];
            let times: Vec<usize> = sig.args.iter().enumerate().filter(|(i, a)| a.ty == Ty::Timestamp && *i != info.key_pos).map(|(i, _)| i).collect();
            let amount_col = sig.args.iter().position(|a| a.mode == Mode::Out && matches!(&a.ty, Ty::Quantity(d) if d.c2 == 2 && d.s2 == -2));
            if let (Some(&ex_col), Some(&pay_col), Some(amount_col)) = (times.first(), times.get(1), amount_col) {
                for tus in k.store(id).by_time.range(..=upto).map(|(_, v)| v) {
                    for tu in tus {
                        if let (Some(sym), Some(ex), Some(pay), Some(amount)) = (tu[entity_pos].as_equity(), tu[ex_col].as_time(), tu[pay_col].as_time(), tu[amount_col].as_f64()) {
                            if after.is_none_or(|a| ex > a) && ex <= upto {
                                out.push((ex, sym, Dated::Dividend { amount, pay: pay.max(ex) }));
                            }
                        }
                    }
                }
            }
        }
        // Stable: the store's order within a date and a kind.
        out.sort_by_key(|(at, _, a)| (*at, matches!(a, Dated::Dividend { .. })));
        out
    }

    /// The orders in flight on `sym` at its split of `factor` (ERRATA
    /// E-216): the decisions of the last bar not yet filled, the working
    /// orders and the open targets. A price level divides by the factor
    /// and a quantity of shares (a delta, a held quantity) multiplies by
    /// it; a weight is unchanged. A resting stop kept its level and fired
    /// on the split, a buy limit filled at a price its adjusted level never
    /// reached, and a sale of the whole position sold a part of it.
    pub(super) fn split_orders(&mut self, sym: Sym, factor: f64) {
        let adjust = |d: &mut Decision| {
            if d.equity != sym || d.ctor == Ctor::Combo {
                return;
            }
            if matches!(d.ctor, Ctor::Trade | Ctor::HoldQuantity) {
                d.amount *= factor;
            }
            if let OrderKind::Limit(level) | OrderKind::Stop(level) = &mut d.order.kind {
                *level /= factor;
            }
        };
        for w in self.working.values_mut() {
            adjust(&mut w.d);
        }
        for (d, ..) in self.open_targets.values_mut() {
            adjust(d);
        }
        for (d, ..) in self.pending.values_mut().flatten() {
            adjust(d);
        }
    }

    /// Whether `sym` is delisted by the step's bar, the last of `bars`: a
    /// delisting row seen at an earlier bar, or one dated since the bar
    /// before it.
    pub(super) fn delisted_by(&self, k: &Kernel, sym: Sym, bars: &[i64]) -> bool {
        if self.delisted.contains_key(&sym) {
            return true;
        }
        let (Some(id), Some((&tn, before))) = (k.delisted_rel, bars.split_last()) else { return false };
        let entity_pos = k.rels[id].entity_positions.first().copied().unwrap_or(0);
        let from = before.last().map_or(std::ops::Bound::Unbounded, |p| std::ops::Bound::Excluded(*p));
        k.store(id)
            .by_time
            .range((from, std::ops::Bound::Included(tn)))
            .any(|(_, tus)| tus.iter().any(|tu| tu[entity_pos].as_equity() == Some(sym)))
    }

    /// Delistings at the bar, after its fills: a delisted name is
    /// force-closed at its last trade less the haircut for the reason. A
    /// delisting is remembered from the first bar whose bucket holds its
    /// row and applied while the name is held, so a name bought after it
    /// leaves too. On a calendar coarser than the base the bar whose bucket
    /// holds the name's last print is its last bar, where it trades like any
    /// other, and the delisting applies at the first bar without a price for
    /// it, at the last one (E-161; the book drops a name with no row in the
    /// week at no cost, engine_weighted.py). On the base calendar a bar is
    /// its own bucket and the delisting applies at the bar of its date.
    pub(super) fn delistings(&mut self, k: &mut Kernel, t: i64, result: &mut RunResult) -> bool {
        let fill_rel = k.rel_id("fill");
        let mut book_changed = false;
        if let Some(id) = k.delisted_rel {
            let entity_pos = k.rels[id].entity_positions.first().copied().unwrap_or(0);
            // The rows since the previous bar (`open_actions` pushed this one).
            let from = match self.bars.len().checked_sub(2).map(|i| self.bars[i]) {
                Some(prev) => std::ops::Bound::Excluded(prev),
                None => std::ops::Bound::Unbounded,
            };
            for tus in k.store(id).by_time.range((from, std::ops::Bound::Included(t))).map(|(_, v)| v) {
                for tu in tus {
                    let Some(sym) = tu[entity_pos].as_equity() else { continue };
                    if self.delisted.contains_key(&sym) {
                        continue;
                    }
                    let reason = tu
                        .iter()
                        .find_map(|v| if let Value::Label(l) = v { Some(k.labels.name(*l).to_string()) } else { None })
                        .unwrap_or_default();
                    let seen = self.delisted.len();
                    self.delisted.insert(sym, (seen, reason));
                }
            }
            let coarse = k.prog.decision_cal != Cal::Base;
            let mut gone: Vec<(usize, Sym, String)> = self
                .book
                .positions
                .keys()
                .filter_map(|s| self.delisted.get(s).map(|(seen, reason)| (*seen, *s, reason.clone())))
                .collect();
            gone.sort_unstable_by_key(|g| g.0);
            for (_, sym, reason) in gone {
                if coarse && k.bar_price(sym, t).is_some() {
                    continue;
                }
                let Some(pos) = self.book.positions.get(&sym).copied() else { continue };
                let haircut = if self.cfg.delist_at_last_price {
                    0.0
                } else {
                    self.cfg.delisting_haircut(&reason).clamp(0.0, 1.0)
                };
                if haircut == 0.0 && !self.cfg.delist_at_last_price && matches!(reason.as_str(), "bankruptcy" | "regulatory") {
                    self.zero_haircut_involuntary += 1;
                }
                let last = k.price_at(sym, t).unwrap_or(0.0);
                let price = last * (1.0 - haircut);
                let qty = -pos;
                let m = k.multiplier(sym);
                let commission = if self.cfg.delist_at_last_price { 0.0 } else { self.commission(k, sym, qty, price) };
                let proceeds = if self.settled_daily(k, sym) {
                    -self.traded_cash(k, sym, qty, price) - commission
                } else {
                    -qty * price * m - commission
                };
                result.costs.commissions += commission;
                result.costs.turnover += qty.abs() * price * m;
                k.stores[fill_rel].insert(t, smallvec::smallvec![Value::Equity(sym), Value::Time(t), Value::Num(qty), Value::Num(price)]);
                // The forced close takes the position to zero; the action
                // carries the proceeds.
                let fill = FillRecord {
                    t,
                    equity: sym,
                    quantity: qty,
                    price,
                    at_last_price: true,
                    commission,
                    fee: 0.0,
                    slippage: 0.0,
                    impact: 0.0,
                    participation: 0.0,
                    partial: false,
                    forced: true,
                    spread: 0.0,
                    reference: None,
                    broker: None,
                };
                self.record(result, RunEvent::new(t, Some(sym), EventKind::Fill { fill, remainder: None }));
                let delisted = EventKind::Action {
                    action: Action::Delisting { reason, haircut },
                    position: None,
                    receivable: None,
                    price: Some(price),
                };
                self.record(result, RunEvent::new(t, Some(sym), delisted).cash(proceeds));
                book_changed = true;
            }
        }
        book_changed
    }
}
