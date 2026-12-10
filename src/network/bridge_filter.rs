use std::collections::HashMap;

use ruint::aliases::U512;

use crate::{
    dex::{self, DexKind},
    router::graph::{Leg, Route, USDC, USDT, WSOL},
    state::{Bank, Pubkey},
};

const BASIS_POINTS: u64 = 10_000;
const MIN_CHANGE_BPS: u64 = 2;
const Q64: u128 = 1 << 64;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum BridgeLane {
    Provisional,
    Settled,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct BridgeKey {
    lane: BridgeLane,
    directions: [(Pubkey, Pubkey); 3],
    bridge: Pubkey,
}

#[derive(Clone, Copy)]
struct SpotRatio {
    numerator: U512,
    denominator: U512,
}

impl SpotRatio {
    fn from_factors<const N: usize>(
        (numerator, denominator): ([u128; N], [u128; N]),
    ) -> Option<Self> {
        let product = |factors: [u128; N]| {
            factors
                .into_iter()
                .try_fold(U512::from(1), |value, factor| {
                    if factor == 0 {
                        return None;
                    }
                    value.checked_mul(U512::from(factor))
                })
        };
        Some(Self {
            numerator: product(numerator)?,
            denominator: product(denominator)?,
        })
    }

    fn from_fixed_price<const N: usize>(
        price: [u128; N],
        scale: [u128; N],
        direct: bool,
        net: u128,
        fee_scale: u128,
    ) -> Option<Self> {
        let (numerator, denominator) = if direct {
            (price, scale)
        } else {
            (scale, price)
        };
        let raw = Self::from_factors((numerator, denominator))?;
        if net == 0 || fee_scale == 0 {
            return None;
        }
        Some(Self {
            numerator: raw.numerator.checked_mul(U512::from(net))?,
            denominator: raw.denominator.checked_mul(U512::from(fee_scale))?,
        })
    }

    fn within_threshold(self, previous: Self) -> Option<bool> {
        let current = self.numerator.checked_mul(previous.denominator)?;
        let previous = previous.numerator.checked_mul(self.denominator)?;
        let difference = current.max(previous) - current.min(previous);
        Some(
            difference.checked_mul(U512::from(BASIS_POINTS))?
                < previous.checked_mul(U512::from(MIN_CHANGE_BPS))?,
        )
    }
}

fn is_bridge(leg: &Leg) -> bool {
    let stable = |mint| matches!(mint, USDC | USDT);
    (leg.mint_in == WSOL && stable(leg.mint_out)) || (leg.mint_out == WSOL && stable(leg.mint_in))
}

fn spot_ratio(bank: &Bank, leg: &Leg) -> Option<SpotRatio> {
    let account = bank.get(&leg.pool)?;
    if account.executable || DexKind::from_program(account.owner).ok()? != leg.dex {
        return None;
    }
    let terms = |(sqrt, direct, net, denominator)| {
        SpotRatio::from_fixed_price([sqrt, sqrt], [Q64, Q64], direct, net, denominator)
    };
    match leg.dex {
        DexKind::PumpSwap => {
            SpotRatio::from_factors(dex::pumpswap::spot_factors(bank, leg.pool, WSOL).ok()?)
        }
        DexKind::RaydiumAmmV4 | DexKind::RaydiumCpmm => {
            SpotRatio::from_factors(dex::raydium_cpmm::spot_factors(bank, leg.pool, WSOL).ok()?)
        }
        DexKind::OrcaWhirlpool => {
            terms(dex::orca_whirlpool::spot_terms(bank, leg.pool, WSOL).ok()?)
        }
        DexKind::RaydiumClmm => terms(dex::raydium_clmm::spot_terms(bank, leg.pool, WSOL).ok()?),
        DexKind::MeteoraDlmm => {
            let (price, direct, net, denom) =
                dex::meteora_dlmm::spot_terms(bank, leg.pool, WSOL).ok()?;
            SpotRatio::from_fixed_price([price], [Q64], direct, net, denom)
        }
    }
}

#[derive(Clone, Copy)]
struct Observation {
    key: BridgeKey,
    price: Option<SpotRatio>,
}

pub(crate) struct BridgeDecision {
    admitted: bool,
    observations: [Option<Observation>; 3],
}

impl BridgeDecision {
    pub(crate) fn admitted(&self) -> bool {
        self.admitted
    }
}

/// One reference per bridge, directed triangle, and evaluation lane.
/// A skipped frame never advances its reference.
#[derive(Default)]
pub(crate) struct BridgeFilter {
    previous: HashMap<BridgeKey, SpotRatio>,
}

impl BridgeFilter {
    pub(crate) fn classify(
        &self,
        bank: &Bank,
        route: &Route,
        exclusive_trigger_pool: Option<Pubkey>,
        lane: BridgeLane,
    ) -> BridgeDecision {
        let Route::Three(legs) = route else {
            return BridgeDecision {
                admitted: true,
                observations: [None; 3],
            };
        };
        let directions = legs.map(|leg| (leg.pool, leg.mint_in));
        let observations = legs.map(|leg| {
            is_bridge(&leg).then(|| Observation {
                key: BridgeKey {
                    lane,
                    directions,
                    bridge: leg.pool,
                },
                price: spot_ratio(bank, &leg),
            })
        });
        let admitted = !observations.iter().flatten().any(|observation| {
            Some(observation.key.bridge) == exclusive_trigger_pool
                && observation
                    .price
                    .zip(self.previous.get(&observation.key))
                    .and_then(|(current, previous)| current.within_threshold(*previous))
                    == Some(true)
        });
        BridgeDecision {
            admitted,
            observations,
        }
    }

    pub(crate) fn record(&mut self, decision: BridgeDecision) {
        if decision.admitted {
            for observation in decision.observations.into_iter().flatten() {
                if let Some(price) = observation.price {
                    self.previous.insert(observation.key, price);
                } else {
                    self.previous.remove(&observation.key);
                }
            }
        }
    }

    pub(crate) fn clear(&mut self) {
        self.previous.clear();
    }
}


