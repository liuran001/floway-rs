//! Exact decimal strings with the semantics of Floway's `libs/pricing/src/decimal.ts`
//! (big.js, `DP = 100`, `RM = roundHalfUp`). Prices, quantities, sums and
//! products stay exact; only division rounds, half away from zero, to 100
//! fractional digits.

use num_bigint::BigUint;
use num_integer::Integer;

use crate::PricingError;

/// A canonical decimal string, as `Big#toFixed()` prints it.
pub type DecimalString = String;

struct Limits {
    input_length: usize,
    significant_digits: usize,
    integer_digits: usize,
    scale: usize,
    exponent: u32,
}

const PUBLIC_LIMITS: Limits = Limits {
    input_length: 512,
    significant_digits: 100,
    integer_digits: 400,
    scale: 400,
    exponent: 400,
};
const ARITHMETIC_LIMITS: Limits = Limits {
    input_length: 2_048,
    significant_digits: 1_000,
    integer_digits: 1_000,
    scale: 1_000,
    exponent: 400,
};
const DIVISION_SCALE: u32 = 100;

/// `coefficient / 10^scale`, negative when `negative`; trailing fractional
/// zeros stripped and zero never negative (big.js prints `-0` as `0`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Decimal {
    negative: bool,
    coefficient: BigUint,
    scale: u32,
}

fn quoted(value: &str) -> String {
    serde_json::to_string(value).expect("a string serializes")
}

/// The pieces of `/^([+-]?)(\d+)(?:[.](\d+))?(?:[eE]([+-]?\d+))?$/`.
struct Parts<'a> {
    sign: &'a str,
    integer: &'a str,
    fraction: &'a str,
    exponent: &'a str,
}

fn split(value: &str) -> Option<Parts<'_>> {
    let digits_end = |s: &str| s.bytes().position(|b| !b.is_ascii_digit()).unwrap_or(s.len());
    let (sign, rest) = match value.as_bytes().first() {
        Some(b'+' | b'-') => value.split_at(1),
        _ => ("", value),
    };
    let int_len = digits_end(rest);
    if int_len == 0 {
        return None;
    }
    let (integer, mut rest) = rest.split_at(int_len);
    let mut fraction = "";
    if let Some(after_dot) = rest.strip_prefix('.') {
        let len = digits_end(after_dot);
        if len == 0 {
            return None;
        }
        (fraction, rest) = after_dot.split_at(len);
    }
    let mut exponent = "0";
    if let Some(after_e) = rest.strip_prefix(['e', 'E']) {
        let signed = after_e.strip_prefix(['+', '-']).map_or(0, |_| 1);
        let len = digits_end(&after_e[signed..]);
        if len == 0 {
            return None;
        }
        (exponent, rest) = after_e.split_at(signed + len);
    }
    rest.is_empty().then_some(Parts {
        sign,
        integer,
        fraction,
        exponent,
    })
}

fn parse(value: &str, label: &str, limits: &Limits) -> Result<Decimal, PricingError> {
    // JS `length` counts UTF-16 code units.
    if value.is_empty() || value.encode_utf16().count() > limits.input_length {
        return Err(PricingError::type_error(format!(
            "{label} must be a decimal string of at most {} characters: {}",
            limits.input_length,
            quoted(value)
        )));
    }
    let Some(parts) = split(value) else {
        return Err(PricingError::type_error(format!(
            "{label} must be a decimal string: {}",
            quoted(value)
        )));
    };
    // `Number(rawExponent)` must be a safe integer within the limit.
    let exponent_value: f64 = parts.exponent.parse().expect("digits parse as f64");
    if exponent_value.abs() > 9_007_199_254_740_991.0 || exponent_value.abs() > f64::from(limits.exponent) {
        return Err(PricingError::range_error(format!(
            "{label} exponent must be between -{0} and {0}: {1}",
            limits.exponent,
            quoted(value)
        )));
    }
    let exponent = exponent_value as i64;

    let mut digits = format!("{}{}", parts.integer, parts.fraction)
        .trim_start_matches('0')
        .to_owned();
    if digits.is_empty() {
        return Ok(Decimal {
            negative: false,
            coefficient: BigUint::ZERO,
            scale: 0,
        });
    }
    if digits.trim_end_matches('0').len() > limits.significant_digits {
        return Err(PricingError::range_error(format!(
            "{label} must have at most {} significant digits: {}",
            limits.significant_digits,
            quoted(value)
        )));
    }
    let mut scale = parts.fraction.len() as i64 - exponent;
    if scale < 0 {
        digits.push_str(&"0".repeat((-scale) as usize));
        scale = 0;
    }
    while scale > 0 && digits.ends_with('0') {
        digits.pop();
        scale -= 1;
    }
    let integer_digits = (digits.len() as i64 - scale).max(1);
    if integer_digits > limits.integer_digits as i64 || scale > limits.scale as i64 {
        return Err(PricingError::range_error(format!(
            "{label} exceeds the supported {}-digit integer or {}-digit scale: {}",
            limits.integer_digits,
            limits.scale,
            quoted(value)
        )));
    }
    let coefficient = BigUint::parse_bytes(digits.as_bytes(), 10).expect("decimal digits");
    Ok(Decimal {
        negative: parts.sign == "-",
        coefficient,
        scale: scale as u32,
    }
    .canonical())
}

fn pow10(exponent: u32) -> BigUint {
    BigUint::from(10u8).pow(exponent)
}

impl Decimal {
    fn canonical(mut self) -> Self {
        let ten = BigUint::from(10u8);
        while self.scale > 0 && (&self.coefficient % &ten) == BigUint::ZERO {
            self.coefficient /= &ten;
            self.scale -= 1;
        }
        if self.coefficient == BigUint::ZERO {
            self.negative = false;
            self.scale = 0;
        }
        self
    }

    fn is_zero(&self) -> bool {
        self.coefficient == BigUint::ZERO
    }

    /// `Big#toFixed()`: plain notation, every digit.
    fn to_fixed(&self) -> String {
        let digits = self.coefficient.to_str_radix(10);
        let scale = self.scale as usize;
        let body = if scale == 0 {
            digits
        } else if digits.len() > scale {
            format!(
                "{}.{}",
                &digits[..digits.len() - scale],
                &digits[digits.len() - scale..]
            )
        } else {
            format!("0.{}{digits}", "0".repeat(scale - digits.len()))
        };
        if self.negative && !self.is_zero() {
            format!("-{body}")
        } else {
            body
        }
    }

    fn aligned(&self, scale: u32) -> BigUint {
        &self.coefficient * pow10(scale - self.scale)
    }

    fn add(&self, other: &Decimal) -> Decimal {
        let scale = self.scale.max(other.scale);
        let (a, b) = (self.aligned(scale), other.aligned(scale));
        let (negative, coefficient) = if self.negative == other.negative {
            (self.negative, a + b)
        } else if a >= b {
            (self.negative, a - b)
        } else {
            (other.negative, b - a)
        };
        Decimal {
            negative,
            coefficient,
            scale,
        }
        .canonical()
    }

    fn multiply(&self, other: &Decimal) -> Decimal {
        Decimal {
            negative: self.negative != other.negative,
            coefficient: &self.coefficient * &other.coefficient,
            scale: self.scale + other.scale,
        }
        .canonical()
    }

    fn divide(&self, other: &Decimal) -> Decimal {
        // a / b * 10^DP = (ca * 10^(sb + DP)) / (cb * 10^sa), rounded half up.
        let numerator = &self.coefficient * pow10(other.scale + DIVISION_SCALE);
        let denominator = &other.coefficient * pow10(self.scale);
        let (mut quotient, remainder) = numerator.div_rem(&denominator);
        if remainder * 2u8 >= denominator {
            quotient += 1u8;
        }
        Decimal {
            negative: self.negative != other.negative,
            coefficient: quotient,
            scale: DIVISION_SCALE,
        }
        .canonical()
    }
}

/// A non-negative decimal to add up over many rows without going through
/// strings: 128-bit integers for as long as they suffice.
#[derive(Debug, Clone)]
pub struct ExactDecimal(Exact);

#[derive(Debug, Clone)]
enum Exact {
    Small { coefficient: u128, scale: u32 },
    Big(Decimal),
}

impl ExactDecimal {
    /// `value` when it is spelled the canonical way and short, which every
    /// stored quantity and price is.
    pub fn parse_canonical(value: &str) -> Option<Self> {
        let (integer, fraction) = value.split_once('.').map_or((value, None), |(i, f)| (i, Some(f)));
        let is_canonical = value.len() <= 36
            && (integer == "0" || !integer.is_empty() && !integer.starts_with('0'))
            && fraction.is_none_or(|digits| !digits.is_empty() && !digits.ends_with('0'));
        if !is_canonical {
            return None;
        }
        let mut coefficient: u128 = 0;
        for byte in integer.bytes().chain(fraction.unwrap_or_default().bytes()) {
            if !byte.is_ascii_digit() {
                return None;
            }
            coefficient = coefficient * 10 + u128::from(byte - b'0');
        }
        let scale = fraction.map_or(0, str::len) as u32;
        Some(Self(Exact::Small { coefficient, scale }))
    }

    /// Any decimal [`parse_non_negative_decimal_string`] reads.
    pub fn parse(value: &str, label: &str) -> Result<Self, PricingError> {
        if let Some(small) = Self::parse_canonical(value) {
            return Ok(small);
        }
        Ok(Self(Exact::Big(parse(value, label, &PUBLIC_LIMITS)?)))
    }

    fn big(&self) -> Decimal {
        match &self.0 {
            Exact::Small { coefficient, scale } => Decimal {
                negative: false,
                coefficient: BigUint::from(*coefficient),
                scale: *scale,
            },
            Exact::Big(decimal) => decimal.clone(),
        }
    }

    pub fn add(&mut self, other: &Self) {
        if let (
            Exact::Small { coefficient, scale },
            Exact::Small {
                coefficient: added,
                scale: added_scale,
            },
        ) = (&self.0, &other.0)
        {
            let common = *scale.max(added_scale);
            let aligned = |coefficient: u128, scale: u32| coefficient.checked_mul(10u128.checked_pow(common - scale)?);
            let sum = aligned(*coefficient, *scale)
                .zip(aligned(*added, *added_scale))
                .and_then(|(left, right)| left.checked_add(right));
            if let Some(coefficient) = sum {
                self.0 = Exact::Small {
                    coefficient,
                    scale: common,
                };
                return;
            }
        }
        self.0 = Exact::Big(self.big().add(&other.big()));
    }

    pub fn times(&self, other: &Self) -> Self {
        if let (
            Exact::Small { coefficient, scale },
            Exact::Small {
                coefficient: factor,
                scale: factor_scale,
            },
        ) = (&self.0, &other.0)
            && let Some(coefficient) = coefficient.checked_mul(*factor)
        {
            return Self(Exact::Small {
                coefficient,
                scale: scale + factor_scale,
            });
        }
        Self(Exact::Big(self.big().multiply(&other.big())))
    }

    /// The canonical spelling.
    pub fn to_decimal_string(&self) -> DecimalString {
        self.big().canonical().to_fixed()
    }
}

/// `parseDecimalString`.
pub fn parse_decimal_string(value: &str, label: &str) -> Result<DecimalString, PricingError> {
    Ok(parse(value, label, &PUBLIC_LIMITS)?.to_fixed())
}

/// `parseNonNegativeDecimalString` for a string input.
pub fn parse_non_negative_decimal_string(value: &str, label: &str) -> Result<DecimalString, PricingError> {
    let parsed = parse(value, label, &PUBLIC_LIMITS)?;
    if parsed.negative {
        return Err(PricingError::range_error(format!(
            "{label} must be non-negative: {}",
            quoted(value)
        )));
    }
    Ok(parsed.to_fixed())
}

/// `parseNonNegativeDecimalString` for any JSON value: only strings are decimals.
pub fn parse_non_negative_decimal_value(value: &serde_json::Value, label: &str) -> Result<DecimalString, PricingError> {
    match value {
        serde_json::Value::String(text) => parse_non_negative_decimal_string(text, label),
        other => Err(PricingError::type_error(format!(
            "{label} must be a decimal string: {}",
            serde_json::to_string(other).expect("a JSON value serializes")
        ))),
    }
}

/// `addDecimalStrings`.
pub fn add_decimal_strings(left: &str, right: &str) -> Result<DecimalString, PricingError> {
    let a = parse(left, "left decimal", &ARITHMETIC_LIMITS)?;
    let b = parse(right, "right decimal", &ARITHMETIC_LIMITS)?;
    Ok(a.add(&b).to_fixed())
}

/// `multiplyDecimalStrings`.
pub fn multiply_decimal_strings(left: &str, right: &str) -> Result<DecimalString, PricingError> {
    let a = parse(left, "left decimal", &ARITHMETIC_LIMITS)?;
    let b = parse(right, "right decimal", &ARITHMETIC_LIMITS)?;
    Ok(a.multiply(&b).to_fixed())
}

/// `divideDecimalString`: rounds half away from zero to 100 fractional digits.
pub fn divide_decimal_string(value: &str, divisor: &str) -> Result<DecimalString, PricingError> {
    let dividend = parse(value, "decimal dividend", &ARITHMETIC_LIMITS)?;
    let denominator = parse(divisor, "decimal divisor", &ARITHMETIC_LIMITS)?;
    if denominator.is_zero() {
        return Err(PricingError::range_error("decimal divisor must not be zero".to_owned()));
    }
    Ok(dividend.divide(&denominator).to_fixed())
}

/// `decimalStringIsZero`.
pub fn decimal_string_is_zero(value: &str) -> Result<bool, PricingError> {
    Ok(parse(value, "decimal", &ARITHMETIC_LIMITS)?.is_zero())
}

/// `decimalStringToNumber`: the nearest f64, as `Number(toFixed())` gives.
pub fn decimal_string_to_number(value: &str) -> Result<f64, PricingError> {
    Ok(parse(value, "decimal", &ARITHMETIC_LIMITS)?
        .to_fixed()
        .parse()
        .expect("plain decimal parses as f64"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_decimals_agree_with_the_strings() {
        let values = [
            "0",
            "1",
            "10",
            "0.1",
            "0.000005",
            "123456789.000000001",
            "99999999999999999999999999999999.9999",
            "340282366920938463463374607431768211455",
            "0.0000000000000000000000000000000000000001",
            "7e3",
            "010.50",
        ];
        for left in values {
            for right in values {
                let [a, b] = [left, right].map(|value| ExactDecimal::parse(value, "value").unwrap());
                let mut sum = a.clone();
                sum.add(&b);
                assert_eq!(sum.to_decimal_string(), add_decimal_strings(left, right).unwrap());
                assert_eq!(
                    a.times(&b).to_decimal_string(),
                    multiply_decimal_strings(left, right).unwrap()
                );
            }
        }
        for value in ["", ".", "1.", ".5", "00", "01", "1.0", "-1", "+1", "1e3", "1_0", "0.0"] {
            assert!(ExactDecimal::parse_canonical(value).is_none(), "{value}");
        }
    }
}
