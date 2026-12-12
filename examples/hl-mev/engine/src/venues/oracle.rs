//! Block-local, direction-specific quote curves for price-oracle venues.
//! Linear interpolation is only a proposal. Never extrapolate beyond depth.
use alloy_primitives::{Address, U256, address};

pub const HYPE_USDC: Address = address!("ed2ef1b02f2d82d238d6af17e6404a4977b0fefa");
pub const HYPE_USDT: Address = address!("b9fa3bdfa88da2dc78c20ca03472e043992c6671");
pub const WOO: Address = address!("5520385bfcf07ec87c4c53a7d8d65595dff69fa4");
pub const LEVELS: usize = 10;
pub const WOO_LEVELS: usize = 6;

#[derive(Default, Clone, Copy, Debug)]
pub struct Ladder {
    pub inputs: [u128; LEVELS],
    pub outputs: [u128; LEVELS],
}

impl Ladder {
    pub fn rate(&self) -> f64 {
        if self.inputs[0] == 0 {
            return 0.0;
        }
        self.outputs[0] as f64 / self.inputs[0] as f64
    }
    pub fn quote(&self, amount: U256) -> U256 {
        let Ok(q) = u128::try_from(amount) else {
            return U256::ZERO;
        };
        let (mut x0, mut y0) = (0, 0);
        for (&x, &y) in self.inputs.iter().zip(&self.outputs) {
            if x <= x0 || y <= y0 {
                break;
            }
            if q <= x {
                return U256::from(y0) + U256::from(q - x0) * U256::from(y - y0) / U256::from(x - x0);
            }
            (x0, y0) = (x, y);
        }
        U256::ZERO
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct QuotedPool {
    pub forward: Ladder,
    pub reverse: Ladder,
}
impl QuotedPool {
    pub fn side(&self, forward: bool) -> &Ladder {
        if forward { &self.forward } else { &self.reverse }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn oracle_depth_rejects_gaps_and_extrapolation() {
        let mut l = Ladder::default();
        l.inputs[..4].copy_from_slice(&[100, 200, 300, 400]);
        l.outputs[..4].copy_from_slice(&[170, 300, 0, 500]);
        assert_eq!(l.quote(U256::from(50)), U256::from(85));
        assert_eq!(l.quote(U256::from(150)), U256::from(235));
        assert_eq!(l.quote(U256::from(200)), U256::from(300));
        assert_eq!(l.quote(U256::from(201)), U256::ZERO);
        assert_eq!(l.quote(U256::from(400)), U256::ZERO);
        assert_eq!(l.quote(U256::MAX), U256::ZERO);
    }
}
