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

impl Chains {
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
        // The price may rise before the transaction is mined.
        let price = self.quantity(chain, "eth_gasPrice", json!([])).await?;
        Ok(Fees { max: price.saturating_mul(U256::from(5)) / U256::from(4), priority: None })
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
    fn a_replacement_always_pays_more() {
        assert_eq!(replacement_fee(U256::ZERO), U256::from(1));
        assert_eq!(replacement_fee(U256::from(100)), U256::from(110));
        assert_eq!(replacement_fee(U256::from(101)), U256::from(112));
    }
}
