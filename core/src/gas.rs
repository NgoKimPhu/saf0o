//! Fee estimates from recent blocks, with the same formulas as the Electron app.

use alloy_primitives::U256;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    chains::Chains,
    rpc::{RpcError, RpcResult, quantity},
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fees {
    /// `maxFeePerGas`, or `gasPrice` when there is no priority fee.
    pub max: U256,
    /// `None` on networks without EIP-1559.
    pub priority: Option<U256>,
}

/// Networks whose EIP-1559 support is not usable.
const LEGACY: [u64; 2] = [250, 4002];
const BLOCKS: u64 = 20;

/// OP Stack networks charge an extra fee for the data they post to the parent chain.
pub fn has_data_fee(chain: u64) -> bool {
    [10, 420, 8453, 84531, 84532, 7777777, 11155420].contains(&chain)
}

/// The most a transaction may cost in gas. Beyond this the wallet refuses to sign, whatever the user confirmed.
pub fn hard_limit(chain: u64) -> U256 {
    let units = match chain {
        1 | 3 | 4 | 5 | 6 | 10 | 42 | 61 | 62 | 63 | 69 | 8453 | 42161 | 421611 | 7777777 => 2,
        250 | 4002 => 250,
        _ => 50,
    };
    U256::from(units) * U256::from(10u64.pow(18))
}

/// Reads a hex quantity from a node. Leading zeros are tolerated.
pub fn parse_quantity(value: &Value) -> Option<U256> {
    let digits = value.as_str()?.strip_prefix("0x").filter(|digits| !digits.is_empty())?;
    U256::from_str_radix(digits, 16).ok()
}

struct Block {
    ratio: f64,
    rewards: [U256; 2],
}

/// The base fee of the next block and the blocks before it.
fn parse_history(history: &Value) -> Option<(U256, Vec<Block>)> {
    let (fees, ratios) = (history["baseFeePerGas"].as_array()?, history["gasUsedRatio"].as_array()?);
    let rewards = history["reward"].as_array()?;
    if ratios.is_empty() || fees.len() != ratios.len() + 1 || rewards.len() != ratios.len() {
        return None;
    }
    let block = |(ratio, rewards): (&Value, &Value)| {
        let ratio = ratio.as_f64().filter(|ratio| (0.0..=1.0).contains(ratio))?;
        let [low, high] = rewards.as_array()?.as_slice() else { return None };
        Some(Block { ratio, rewards: [parse_quantity(low)?, parse_quantity(high)?] })
    };
    let blocks = ratios.iter().zip(rewards).map(block).collect::<Option<Vec<_>>>()?;
    Some((parse_quantity(fees.last()?)?, blocks))
}

/// The typical tip: from recent blocks that were neither almost empty nor full if there are any.
fn typical_reward(blocks: &[Block], percentile: usize, average: bool) -> U256 {
    let recent = &blocks[blocks.len().saturating_sub(10)..];
    let samples =
        [(0.1, 0.9, recent), (0.1, 1.05, recent), (0.1, 1.05, blocks), (0.0, 2.0, recent), (0.0, 2.0, blocks)];
    let mut rewards = Vec::new();
    for (low, high, sample) in samples {
        rewards
            .extend(sample.iter().filter(|b| b.ratio > low && b.ratio <= high).map(|block| block.rewards[percentile]));
        if !rewards.is_empty() {
            break;
        }
    }
    if rewards.is_empty() {
        return blocks.last().map_or(U256::ZERO, |block| block.rewards[percentile]);
    }
    if average {
        let count = U256::from(rewards.len());
        return rewards.iter().fold(U256::ZERO, |sum, reward| sum.saturating_add(*reward)) / count;
    }
    rewards.sort_unstable();
    rewards[rewards.len() / 2]
}

fn from_history(chain: u64, base: U256, blocks: &[Block]) -> Option<Fees> {
    // Room for two full blocks, each raising the base fee by 12.5%.
    let base = base.checked_mul(U256::from(81))?.checked_add(U256::from(63))? / U256::from(64);
    let priority = match chain {
        137 => typical_reward(blocks, 0, false).max(U256::from(25_000_000_000u64)),
        _ if has_data_fee(chain) => typical_reward(blocks, 1, true),
        _ => typical_reward(blocks, 0, false),
    };
    Some(Fees { max: base.checked_add(priority)?, priority: Some(priority) })
}

/// Guesses the price two blocks ahead on networks without a fee market, where it can rise before a transaction
/// lands. Follows the trend and the noise of the changes from block to block.
#[derive(Default)]
pub(crate) struct Predictor {
    last: f64,
    drift: f64,
    variance: f64,
    samples: u32,
}

impl Predictor {
    const WEIGHT: f64 = 0.3;
    const AHEAD: f64 = 2.0;
    const MOST: f64 = 1.25;

    fn learn(&mut self, price: U256) {
        let price = price.saturating_to::<u128>() as f64;
        if price <= 0.0 {
            return;
        }
        if self.last > 0.0 {
            let change = (price / self.last).ln();
            self.drift = Self::WEIGHT * change + (1.0 - Self::WEIGHT) * self.drift;
            let noise = (change - self.drift).powi(2);
            self.variance = Self::WEIGHT * noise + (1.0 - Self::WEIGHT) * self.variance;
        }
        (self.last, self.samples) = (price, self.samples.saturating_add(1));
    }

    fn predict(&self, price: U256) -> U256 {
        // Two deviations of room, and all of it while there is too little to learn from.
        let room = (2.0 * (self.variance * Self::AHEAD).sqrt()).max(0.005);
        let factor = if self.samples < 5 {
            Self::MOST
        } else {
            ((Self::AHEAD * self.drift.max(0.0)).exp() * (1.0 + room)).min(Self::MOST)
        };
        price.saturating_mul(U256::from((factor * 1e6).round() as u64)) / U256::from(1_000_000)
    }
}

impl Chains {
    /// Notes the price of a new block, on networks that need the prediction.
    pub(crate) async fn watch_price(&self, chain: u64) {
        if (LEGACY.contains(&chain) || self.1.lock().unwrap().contains_key(&chain))
            && let Ok(price) = self.quantity(chain, "eth_gasPrice", json!([])).await
        {
            self.1.lock().unwrap().entry(chain).or_default().learn(price);
        }
    }

    pub async fn quantity(&self, chain: u64, method: &str, params: Value) -> RpcResult<U256> {
        let value = self.request(chain, method, params).await?;
        parse_quantity(&value).ok_or_else(|| RpcError::new(-32603, format!("Invalid {method} response")))
    }

    pub async fn fees(&self, chain: u64) -> RpcResult<Fees> {
        if !LEGACY.contains(&chain) {
            let params = json!([quantity(BLOCKS), "pending", [10, 60]]);
            let history = self.request(chain, "eth_feeHistory", params).await;
            let parsed = history.ok().and_then(|history| parse_history(&history));
            // Networks without EIP-1559 report a base fee of zero.
            if let Some((base, blocks)) = parsed.filter(|(base, _)| !base.is_zero())
                && let Some(fees) = from_history(chain, base, &blocks)
            {
                return Ok(fees);
            }
        }
        let price = self.quantity(chain, "eth_gasPrice", json!([])).await?;
        Ok(Fees { max: self.1.lock().unwrap().entry(chain).or_default().predict(price), priority: None })
    }
}

/// The least a replacement must pay: 10% more, and never the same.
pub fn replacement_fee(current: U256) -> U256 {
    let raised = current.saturating_mul(U256::from(11)).saturating_add(U256::from(9)) / U256::from(10);
    raised.max(current.saturating_add(U256::from(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history(blocks: &[(f64, u64, u64)]) -> Value {
        json!({
            "baseFeePerGas": vec!["0x40"; blocks.len() + 1],
            "gasUsedRatio": blocks.iter().map(|b| b.0).collect::<Vec<_>>(),
            "reward": blocks.iter().map(|b| [quantity(b.1), quantity(b.2)]).collect::<Vec<_>>(),
        })
    }

    fn fees(chain: u64, blocks: &[(f64, u64, u64)]) -> (u64, u64) {
        let (base, blocks) = parse_history(&history(blocks)).unwrap();
        let fees = from_history(chain, base, &blocks).unwrap();
        (fees.max.to(), fees.priority.unwrap().to())
    }

    #[test]
    fn unusual_blocks_do_not_set_the_tip() {
        // Empty and full blocks carry extreme tips. The median of the normal ones counts.
        let blocks = [(0.05, 900, 900), (0.5, 3, 8), (0.5, 5, 10), (0.5, 7, 12), (1.0, 800, 800)];
        assert_eq!(fees(1, &blocks), (81 + 5, 5));
        assert_eq!(fees(10, &blocks), (81 + 10, 10));
        assert_eq!(fees(137, &blocks).1, 25_000_000_000);
        assert_eq!(fees(1, &[(1.0, 4, 4), (0.0, 9, 9)]).1, 4);
        assert_eq!(fees(1, &[(0.0, 9, 9)]).1, 9);
    }

    #[test]
    fn malformed_history_is_refused() {
        assert!(parse_history(&json!({})).is_none());
        let mut bad = history(&[(0.5, 1, 1)]);
        bad["reward"] = json!([]);
        assert!(parse_history(&bad).is_none());
    }

    #[test]
    fn a_calm_price_gets_little_room_and_a_rising_one_more() {
        let after = |prices: &[u64]| {
            let mut predictor = Predictor::default();
            prices.iter().for_each(|price| predictor.learn(U256::from(*price)));
            predictor.predict(U256::from(1_000_000)).to::<u64>()
        };
        assert_eq!(after(&[]), 1_250_000, "unknown, so the most");
        assert_eq!(after(&[100; 6]), 1_005_000);
        let rising = after(&[100, 102, 104, 106, 108, 110]);
        assert!((1_030_000..1_150_000).contains(&rising), "{rising}");
        assert_eq!(after(&[100, 150, 100, 200, 100, 300]), 1_250_000, "never more than a quarter");
    }

    #[test]
    fn a_replacement_always_pays_more() {
        assert_eq!(replacement_fee(U256::ZERO), U256::from(1));
        assert_eq!(replacement_fee(U256::from(100)), U256::from(110));
        assert_eq!(replacement_fee(U256::from(101)), U256::from(112));
    }
}
