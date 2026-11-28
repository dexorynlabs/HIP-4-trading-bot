//! Exchange action wire types and number formatting.
//!
//! Field names and field ORDER matter: the struct is serialised both to JSON
//! (request body) and to msgpack (signature hash), and the msgpack bytes must
//! match what Hyperliquid computes server-side.

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct LimitWire {
    pub tif: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct OrderTypeWire {
    pub limit: LimitWire,
}

/// One order: `a` asset, `b` isBuy, `p` price, `s` size, `r` reduceOnly, `t` type, `c` cloid.
#[derive(Debug, Clone, Serialize)]
pub struct OrderWire {
    pub a: u32,
    pub b: bool,
    pub p: String,
    pub s: String,
    pub r: bool,
    pub t: OrderTypeWire,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub c: Option<String>,
}

/// Builder code: `b` builder address (lower-case), `f` fee in tenths of a basis point.
#[derive(Debug, Clone, Serialize)]
pub struct BuilderWire {
    pub b: String,
    pub f: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct OrderAction {
    #[serde(rename = "type")]
    kind: &'static str,
    pub orders: Vec<OrderWire>,
    grouping: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub builder: Option<BuilderWire>,
}

impl OrderAction {
    pub fn new(orders: Vec<OrderWire>, builder: Option<BuilderWire>) -> Self {
        Self { kind: "order", orders, grouping: "na", builder }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CancelWire {
    pub a: u32,
    pub o: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CancelAction {
    #[serde(rename = "type")]
    kind: &'static str,
    pub cancels: Vec<CancelWire>,
}

impl CancelAction {
    pub fn new(cancels: Vec<CancelWire>) -> Self {
        Self { kind: "cancel", cancels }
    }
}

// ---------------------------------------------------------------------------
// Numbers
// ---------------------------------------------------------------------------

/// Same as the SDK's `float_to_wire`: 8 decimals, trailing zeros stripped.
pub fn float_to_wire(x: f64) -> String {
    let mut s = format!("{x:.8}");
    if s.contains('.') {
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
    }
    if s == "-0" || s.is_empty() {
        s = "0".into();
    }
    s
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rounding {
    /// Toward zero. Buys use this so the cap is never exceeded.
    Down,
    /// Away from zero. Sells use this so the floor is never undercut.
    Up,
}

/// Hyperliquid price rule: at most 5 significant figures and at most
/// `8 - sz_decimals` decimals (spot/outcome). If `tick > 0`, snap to that
/// tick instead.
pub fn round_price(px: f64, sz_decimals: u32, tick: f64, dir: Rounding) -> f64 {
    if !(px.is_finite() && px > 0.0) {
        return px;
    }
    const EPS: f64 = 1e-9;
    if tick > 0.0 {
        let n = px / tick;
        let n = match dir {
            Rounding::Down => (n + EPS).floor(),
            Rounding::Up => (n - EPS).ceil(),
        };
        return clean(n * tick);
    }
    let magnitude = px.log10().floor() as i32;
    let sig_decimals = 4 - magnitude; // 5 significant figures
    let decimals = sig_decimals.min(8 - sz_decimals as i32).max(0);
    let f = 10f64.powi(decimals);
    let v = match dir {
        Rounding::Down => ((px * f) + EPS).floor() / f,
        Rounding::Up => ((px * f) - EPS).ceil() / f,
    };
    clean(v)
}

/// Round a share count down to `sz_decimals`.
pub fn round_size_down(sz: f64, sz_decimals: u32) -> f64 {
    if !(sz.is_finite() && sz > 0.0) {
        return 0.0;
    }
    let f = 10f64.powi(sz_decimals as i32);
    clean(((sz * f) + 1e-9).floor() / f)
}

/// Strip binary noise (0.30000000000000004 -> 0.3) so `float_to_wire` is exact.
fn clean(x: f64) -> f64 {
    (x * 1e8).round() / 1e8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_format() {
        assert_eq!(float_to_wire(100.0), "100");
        assert_eq!(float_to_wire(0.52), "0.52");
        assert_eq!(float_to_wire(0.00024), "0.00024");
        assert_eq!(float_to_wire(12.0), "12");
        assert_eq!(float_to_wire(-0.0), "0");
        assert_eq!(float_to_wire(1670.1), "1670.1");
    }

    #[test]
    fn price_rounding() {
        assert_eq!(round_price(0.523456, 0, 0.0, Rounding::Down), 0.52345);
        assert_eq!(round_price(0.523456, 0, 0.0, Rounding::Up), 0.52346);
        assert_eq!(round_price(0.000241234, 0, 0.0, Rounding::Down), 0.00024123);
        assert_eq!(round_price(0.52, 0, 0.0, Rounding::Down), 0.52);
        assert_eq!(round_price(0.5234, 0, 0.001, Rounding::Down), 0.523);
        assert_eq!(round_price(0.5234, 0, 0.001, Rounding::Up), 0.524);
        assert_eq!(round_price(0.3, 0, 0.001, Rounding::Up), 0.3);
    }

    #[test]
    fn size_rounding() {
        assert_eq!(round_size_down(21.9, 0), 21.0);
        assert_eq!(round_size_down(21.999, 2), 21.99);
        assert_eq!(round_size_down(-1.0, 0), 0.0);
    }
}
