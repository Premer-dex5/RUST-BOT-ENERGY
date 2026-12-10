//! Customer policy for quoted opportunities. Keep these functions pure and
//! bounded: dispatch calls them synchronously before claiming a target.
use crate::router::optimizer::Candidate;
use std::cmp::Ordering;

/// Return false to skip a quoted candidate and consider the next one.
#[inline]
pub fn admits(_candidate: &Candidate) -> bool {
    true
}

/// Rank a batch by highest quoted net, then lowest input, then pool addresses.
/// A custom comparator must define a consistent total order.
#[inline]
pub fn compare(a: &Candidate, b: &Candidate) -> Ordering {
    b.economics
        .net_lamports
        .cmp(&a.economics.net_lamports)
        .then_with(|| a.quote.amount_in.cmp(&b.quote.amount_in))
        .then_with(|| {
            a.route
                .legs()
                .iter()
                .map(|leg| leg.pool)
                .cmp(b.route.legs().iter().map(|leg| leg.pool))
        })
}
