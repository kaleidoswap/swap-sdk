//! The layers and assets a swap moves between.

use std::fmt;

use serde::{Deserialize, Serialize};

use super::errors::{SwapError, SwapErrorCode};

/// The layer an asset lives on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Layer {
    Bitcoin,
    Lightning,
    Liquid,
    Arkade,
    Spark,
}

/// What a swap pays or receives, and where it lives. Naming the layer is
/// what makes a wrong-network destination a local error instead of an
/// unrecoverable payout.
///
/// On the wire an asset is `<layer>:<asset>`: `lightning:BTC`, `liquid:USDT`,
/// `bitcoin:rgb:<contract>`, `spark:<token>`. RGB contracts and Spark tokens
/// are named by id, so a new asset is data, not a new variant.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Asset {
    BtcOnchain,
    BtcLightning,
    BtcLiquid,
    UsdtLiquid,
    BtcArkade,
    BtcSpark,
    /// An RGB asset on Bitcoin L1. `contract_id` is the full `rgb:…` id.
    RgbOnchain {
        contract_id: String,
    },
    /// An RGB asset over RGB Lightning channels.
    RgbLightning {
        contract_id: String,
    },
    /// A token on Spark, by its `btkn…` identifier.
    SparkToken {
        token_id: String,
    },
}

impl Asset {
    pub fn layer(&self) -> Layer {
        match self {
            Asset::BtcOnchain | Asset::RgbOnchain { .. } => Layer::Bitcoin,
            Asset::BtcLightning | Asset::RgbLightning { .. } => Layer::Lightning,
            Asset::BtcLiquid | Asset::UsdtLiquid => Layer::Liquid,
            Asset::BtcArkade => Layer::Arkade,
            Asset::BtcSpark | Asset::SparkToken { .. } => Layer::Spark,
        }
    }

    /// The settlement-layer code KaleidoSwap's market API and wallet-engine
    /// use (`BTC_LN`, `RGB_L1`, …).
    pub fn code(&self) -> &'static str {
        match self {
            Asset::BtcOnchain => "BTC_L1",
            Asset::BtcLightning => "BTC_LN",
            Asset::BtcLiquid => "BTC_LIQUID",
            Asset::UsdtLiquid => "LIQUID_ASSET",
            Asset::BtcArkade => "BTC_ARKADE",
            Asset::BtcSpark => "BTC_SPARK",
            Asset::RgbOnchain { .. } => "RGB_L1",
            Asset::RgbLightning { .. } => "RGB_LN",
            Asset::SparkToken { .. } => "SPARK_SPARK",
        }
    }

    /// The maker's Boltz `/v2` catalogue symbol, on the routes this layer
    /// creates swaps for.
    pub(super) fn boltz_symbol(&self) -> Result<&'static str, SwapError> {
        match self {
            Asset::BtcOnchain | Asset::BtcLightning => Ok("BTC"),
            Asset::BtcLiquid => Ok("L-BTC"),
            other => Err(SwapError::new(
                SwapErrorCode::PairUnavailable,
                format!("{other} is not started by this layer"),
            )),
        }
    }
}

impl fmt::Display for Asset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Asset::BtcOnchain => f.write_str("bitcoin:BTC"),
            Asset::BtcLightning => f.write_str("lightning:BTC"),
            Asset::BtcLiquid => f.write_str("liquid:BTC"),
            Asset::UsdtLiquid => f.write_str("liquid:USDT"),
            Asset::BtcArkade => f.write_str("arkade:BTC"),
            Asset::BtcSpark => f.write_str("spark:BTC"),
            Asset::RgbOnchain { contract_id } => write!(f, "bitcoin:{contract_id}"),
            Asset::RgbLightning { contract_id } => write!(f, "lightning:{contract_id}"),
            Asset::SparkToken { token_id } => write!(f, "spark:{token_id}"),
        }
    }
}

impl std::str::FromStr for Asset {
    type Err = SwapError;
    fn from_str(s: &str) -> Result<Self, SwapError> {
        let unknown = || {
            SwapError::new(
                SwapErrorCode::PairUnavailable,
                format!(
                    "unknown asset {s}; expected <layer>:<asset>, such as lightning:BTC, \
                     bitcoin:BTC, liquid:BTC, liquid:USDT, arkade:BTC, spark:BTC, \
                     bitcoin:rgb:<contract> or spark:<token>"
                ),
            )
        };
        let (layer, asset) = s.split_once(':').ok_or_else(unknown)?;
        let id_ok = |id: &str| !id.is_empty() && !id.contains(char::is_whitespace);
        let rgb = |id: &str| id.strip_prefix("rgb:").is_some_and(id_ok);
        Ok(match (layer, asset) {
            ("bitcoin", "BTC") => Asset::BtcOnchain,
            ("lightning", "BTC") => Asset::BtcLightning,
            ("liquid", "BTC") => Asset::BtcLiquid,
            ("liquid", "USDT") => Asset::UsdtLiquid,
            ("arkade", "BTC") => Asset::BtcArkade,
            ("spark", "BTC") => Asset::BtcSpark,
            ("bitcoin", id) if rgb(id) => Asset::RgbOnchain {
                contract_id: id.to_string(),
            },
            ("lightning", id) if rgb(id) => Asset::RgbLightning {
                contract_id: id.to_string(),
            },
            ("spark", id) if id_ok(id) => Asset::SparkToken {
                token_id: id.to_string(),
            },
            _ => return Err(unknown()),
        })
    }
}

impl Serialize for Asset {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Asset {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse()
            .map_err(|e: SwapError| serde::de::Error::custom(e.message))
    }
}
