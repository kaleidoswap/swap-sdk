//! The pair cards a client keeps, so a create that pins a `pairHash` is held to the

//! card the caller accepted.

use super::*;

/// How many routes of each kind a client keeps cards for, and how many cards
/// for each. Past the second, the cards the maker stopped serving longest ago
/// go first. A read serves one card a route, so other routes never push a
/// card out.
pub(super) const MAX_RETAINED_ROUTES: usize = 256;

pub(super) const MAX_RETAINED_CARDS_PER_ROUTE: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct PairCardKey {
    from: String,
    to: String,
    hash: String,
}

/// A pair card as a client retains it. A maker moves the limits with its
/// inventory and the miner fees with the chain without a new `hash`; every
/// other field is fixed by the hash.
trait PairCard: Clone + PartialEq {
    fn hash(&self) -> &str;
    fn copy_live_values(&mut self, from: &Self);

    fn same_terms(&self, other: &Self) -> bool {
        let mut card = self.clone();
        card.copy_live_values(other);
        card == *other
    }
}

#[derive(Debug)]
pub(super) struct RetainedPairCard<P> {
    /// `None` once the maker served other terms under the same hash.
    card: Option<P>,
    /// The read that last served it.
    last_read: u64,
}

macro_rules! impl_pair_card {
    ($($pair:ty),+) => {$(
        impl PairCard for $pair {
            fn hash(&self) -> &str {
                &self.hash
            }
            fn copy_live_values(&mut self, from: &Self) {
                self.limits = from.limits.clone();
                self.fees.miner_fees = from.fees.miner_fees.clone();
            }
        }
    )+};
}

impl_pair_card!(SubmarinePair, ReversePair, ChainPair);

#[derive(Debug, Default)]
pub(super) struct RetainedPairCards {
    pub(super) submarine: HashMap<PairCardKey, RetainedPairCard<SubmarinePair>>,
    pub(super) reverse: HashMap<PairCardKey, RetainedPairCard<ReversePair>>,
    pub(super) chain: HashMap<PairCardKey, RetainedPairCard<ChainPair>>,
    reads: u64,
}

impl RetainedPairCards {
    fn remember<P: PairCard>(
        retained: &mut HashMap<PairCardKey, RetainedPairCard<P>>,
        pairs: &HashMap<String, HashMap<String, P>>,
        read: u64,
        kind: &str,
    ) -> Result<(), Error> {
        let mut routes: HashSet<(&str, &str)> = retained
            .keys()
            .map(|key| (key.from.as_str(), key.to.as_str()))
            .collect();
        for (from, pairs) in pairs {
            routes.extend(pairs.keys().map(|to| (from.as_str(), to.as_str())));
        }
        if routes.len() > MAX_RETAINED_ROUTES {
            return Err(Error::Protocol(format!(
                "Too many distinct {kind} routes were served by this maker"
            )));
        }
        for (from, pairs) in pairs {
            for (to, pair) in pairs {
                let key = PairCardKey {
                    from: from.clone(),
                    to: to.clone(),
                    hash: pair.hash().to_owned(),
                };
                let entry = retained.entry(key).or_insert_with(|| RetainedPairCard {
                    card: Some(pair.clone()),
                    last_read: read,
                });
                entry.last_read = read;
                entry.card = entry
                    .card
                    .take()
                    .filter(|card| card.same_terms(pair))
                    .map(|_| pair.clone());
            }
        }
        for (from, pairs) in pairs {
            for to in pairs.keys() {
                let route = || {
                    retained
                        .iter()
                        .filter(|(key, _)| key.from == *from && key.to == *to)
                };
                if route().count() > MAX_RETAINED_CARDS_PER_ROUTE {
                    let oldest = route()
                        .min_by_key(|(_, entry)| entry.last_read)
                        .map(|(key, _)| key.clone());
                    oldest.and_then(|key| retained.remove(&key));
                }
            }
        }
        Ok(())
    }

    pub(super) fn accepted<P: Clone>(
        retained: &HashMap<PairCardKey, RetainedPairCard<P>>,
        from: &str,
        to: &str,
        pair_hash: Option<&str>,
        kind: &str,
    ) -> Result<Option<P>, Error> {
        let Some(pair_hash) = pair_hash else {
            return Ok(None);
        };
        let key = PairCardKey {
            from: from.to_owned(),
            to: to.to_owned(),
            hash: pair_hash.to_owned(),
        };
        match retained.get(&key) {
            Some(RetainedPairCard {
                card: Some(pair), ..
            }) => Ok(Some(pair.clone())),
            Some(_) => Err(Error::Protocol(format!(
                "The maker served different {kind} pair cards with the same pairHash"
            ))),
            None => Err(Error::Protocol(format!(
                "No retained {kind} pair card matches pairHash; fetch the pair card with this client before creating the swap"
            ))),
        }
    }

    pub(super) fn remember_submarine(
        &mut self,
        pairs: &GetSubmarinePairsResponse,
    ) -> Result<(), Error> {
        self.reads += 1;
        Self::remember(&mut self.submarine, &pairs.pairs, self.reads, "submarine")
    }

    pub(super) fn remember_reverse(
        &mut self,
        pairs: &GetReversePairsResponse,
    ) -> Result<(), Error> {
        self.reads += 1;
        Self::remember(&mut self.reverse, &pairs.pairs, self.reads, "reverse")
    }

    pub(super) fn remember_chain(&mut self, pairs: &GetChainPairsResponse) -> Result<(), Error> {
        self.reads += 1;
        Self::remember(&mut self.chain, &pairs.pairs, self.reads, "chain")
    }
}

/// Resolve a pair card within a caller-retained response snapshot. `None` when
/// no `pair_hash` was pinned (the response is then a fresh quote); otherwise
/// the card in this snapshot has to carry exactly that hash. This does not turn
/// a later response into the snapshot the caller originally accepted.
pub(super) fn accepted_pair<'a, P>(
    pair: Option<&'a P>,
    hash_of: impl Fn(&P) -> &str,
    pair_hash: Option<&str>,
    kind: &str,
) -> Result<Option<&'a P>, Error> {
    let Some(pair_hash) = pair_hash else {
        return Ok(None);
    };
    match pair {
        Some(pair) if hash_of(pair) == pair_hash => Ok(Some(pair)),
        Some(_) => Err(Error::Protocol(format!(
            "The served {kind} pair no longer matches the accepted pairHash; fetch the pair card again"
        ))),
        None => Err(Error::Protocol(format!(
            "The maker serves no {kind} pair for the accepted pairHash"
        ))),
    }
}

pub(super) fn require_pair_asset_context(
    asset_id: Option<&str>,
    fee_asset_id: Option<&str>,
    pair: &str,
) -> Result<LiquidAssetContext, Error> {
    LiquidAssetContext::from_asset_ids(asset_id, fee_asset_id)?.ok_or_else(|| {
        Error::Protocol(format!(
            "{pair} must provide both the swap and fee asset ids"
        ))
    })
}

impl BoltzApiClientV2 {
    /// Fetch only the current submarine card's Liquid asset claim for a local
    /// trust cross-check. This internal create-time read is deliberately not
    /// retained as a card the caller accepted.
    pub async fn get_submarine_pair_asset_context(
        &self,
        from: Currency,
        to: Currency,
    ) -> Result<Option<LiquidAssetContext>, Error> {
        let pairs: GetSubmarinePairsResponse = self.get_json("swap/submarine").await?;
        pairs.expected_liquid_asset_context(from, to)
    }

    /// See [`Self::get_submarine_pair_asset_context`].
    pub async fn get_reverse_pair_asset_context(
        &self,
        from: Currency,
        to: Currency,
    ) -> Result<Option<LiquidAssetContext>, Error> {
        let pairs: GetReversePairsResponse = self.get_json("swap/reverse").await?;
        pairs.expected_liquid_asset_context(from, to)
    }

    /// See [`Self::get_submarine_pair_asset_context`].
    pub async fn get_chain_pair_asset_context(
        &self,
        from: Currency,
        to: Currency,
    ) -> Result<Option<LiquidAssetContext>, Error> {
        let pairs: GetChainPairsResponse = self.get_json("swap/chain").await?;
        pairs.expected_liquid_asset_context(from, to)
    }

    /// The submarine card this client previously returned for the route and
    /// hash, with the limits and miner fees of its latest read. A pinned create
    /// must resolve here before any maker I/O.
    pub fn retained_submarine_pair(
        &self,
        from: &str,
        to: &str,
        pair_hash: Option<&str>,
    ) -> Result<Option<SubmarinePair>, Error> {
        let retained = self
            .retained_pair_cards
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        RetainedPairCards::accepted(&retained.submarine, from, to, pair_hash, "submarine")
    }

    /// See [`Self::retained_submarine_pair`].
    pub fn retained_reverse_pair(
        &self,
        from: &str,
        to: &str,
        pair_hash: Option<&str>,
    ) -> Result<Option<ReversePair>, Error> {
        let retained = self
            .retained_pair_cards
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        RetainedPairCards::accepted(&retained.reverse, from, to, pair_hash, "reverse")
    }

    /// See [`Self::retained_submarine_pair`].
    pub fn retained_chain_pair(
        &self,
        from: &str,
        to: &str,
        pair_hash: Option<&str>,
    ) -> Result<Option<ChainPair>, Error> {
        let retained = self
            .retained_pair_cards
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        RetainedPairCards::accepted(&retained.chain, from, to, pair_hash, "chain")
    }
}
