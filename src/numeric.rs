//! Number rules of the config and the hook texts: float formatting, rounding, floor division, and
//! Num for JSON numbers. Expected results are in tests/fixtures/conversions.json.

use std::fmt;

use serde_json::Value;

use crate::error::{Error, Result};

pub fn round_half_even(value: f64) -> i64 {
    value.round_ties_even() as i64
}

/// A float in its shortest form: the fewest digits that read back the same value, in fixed
/// notation from 1e-4 up to 1e16 and in exponent notation (two exponent digits at least) outside.
pub fn float_repr(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_string();
    }
    if value.is_infinite() {
        let infinity = if value > 0.0 { "inf" } else { "-inf" };
        return infinity.to_string();
    }
    let scientific = format!("{value:e}");
    let (mantissa, exponent_text) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent: i32 = exponent_text.parse().unwrap_or(0);
    let sign = if mantissa.starts_with('-') { "-" } else { "" };
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let uses_fixed = (-4..16).contains(&exponent);
    if uses_fixed {
        let fixed = fixed_notation(&digits, exponent);
        return format!("{sign}{fixed}");
    }
    let (first, rest) = digits.split_at(1);
    let exponent_sign = if exponent < 0 { "-" } else { "+" };
    let exponent_digits = format!("{:02}", exponent.abs());
    if rest.is_empty() {
        return format!("{sign}{first}e{exponent_sign}{exponent_digits}");
    }
    format!("{sign}{first}.{rest}e{exponent_sign}{exponent_digits}")
}

fn fixed_notation(digits: &str, exponent: i32) -> String {
    if exponent < 0 {
        let zeros = "0".repeat((-exponent - 1) as usize);
        return format!("0.{zeros}{digits}");
    }
    let integer_length = (exponent + 1) as usize;
    if digits.len() <= integer_length {
        let padding = "0".repeat(integer_length - digits.len());
        return format!("{digits}{padding}.0");
    }
    let (integer, fraction) = digits.split_at(integer_length);
    format!("{integer}.{fraction}")
}

/// Floor division of floats, rounded down. It derives the quotient from the remainder, so a
/// quotient close to a whole number rounds the same way as in the expected texts.
pub fn floor_div(numerator: f64, denominator: f64) -> f64 {
    let remainder = numerator % denominator;
    let mut quotient = (numerator - remainder) / denominator;
    let signs_differ = (denominator < 0.0) != (remainder < 0.0);
    let needs_step_down = remainder != 0.0 && signs_differ;
    if needs_step_down {
        quotient -= 1.0;
    }
    if quotient == 0.0 {
        return (0.0f64).copysign(numerator / denominator);
    }
    let mut floored = quotient.floor();
    if quotient - floored > 0.5 {
        floored += 1.0;
    }
    floored
}

/// An int or a float read from JSON, where a bool counts as an int. Equality and order compare by
/// value, so 3 == 3.0. An int beyond 64 bits, read or computed, becomes a float.
#[derive(Clone, Copy, Debug)]
pub enum Num {
    Int(i64),
    Float(f64),
}

impl PartialEq for Num {
    fn eq(&self, other: &Num) -> bool {
        self.partial_cmp(other) == Some(std::cmp::Ordering::Equal)
    }
}

impl PartialOrd for Num {
    fn partial_cmp(&self, other: &Num) -> Option<std::cmp::Ordering> {
        match (self, other) {
            (Num::Int(left), Num::Int(right)) => Some(left.cmp(right)),
            _ => self.as_f64().partial_cmp(&other.as_f64()),
        }
    }
}

impl std::ops::Add for Num {
    type Output = Num;

    fn add(self, other: Num) -> Num {
        if let (Num::Int(left), Num::Int(right)) = (self, other) {
            if let Some(sum) = left.checked_add(right) {
                return Num::Int(sum);
            }
        }
        Num::Float(self.as_f64() + other.as_f64())
    }
}

impl std::ops::Sub for Num {
    type Output = Num;

    fn sub(self, other: Num) -> Num {
        if let (Num::Int(left), Num::Int(right)) = (self, other) {
            if let Some(difference) = left.checked_sub(right) {
                return Num::Int(difference);
            }
        }
        Num::Float(self.as_f64() - other.as_f64())
    }
}

impl std::ops::Mul for Num {
    type Output = Num;

    fn mul(self, other: Num) -> Num {
        if let (Num::Int(left), Num::Int(right)) = (self, other) {
            if let Some(product) = left.checked_mul(right) {
                return Num::Int(product);
            }
        }
        Num::Float(self.as_f64() * other.as_f64())
    }
}

impl Num {
    pub fn require(value: Option<&Value>, what: &str) -> Result<Num> {
        match Num::of(value) {
            Some(number) => Ok(number),
            None => Err(Error::new(format!("{what} is not a number."))),
        }
    }

    pub fn equals(self, value: Option<&Value>) -> bool {
        Num::of(value) == Some(self)
    }

    pub fn to_value(self) -> Value {
        match self {
            Num::Int(int) => Value::from(int),
            Num::Float(float) => Value::from(float),
        }
    }

    pub fn of(value: Option<&Value>) -> Option<Num> {
        match value? {
            Value::Bool(flag) => Some(Num::Int(i64::from(*flag))),
            Value::Number(number) => {
                if let Some(int) = number.as_i64() {
                    return Some(Num::Int(int));
                }
                number.as_f64().map(Num::Float)
            }
            _ => None,
        }
    }

    pub fn as_f64(self) -> f64 {
        match self {
            Num::Int(int) => int as f64,
            Num::Float(float) => float,
        }
    }

    /// The integer this number equals: 3 for 3.0, None for 3.5.
    pub fn integral(self) -> Option<i64> {
        match self {
            Num::Int(int) => Some(int),
            Num::Float(float) if float.fract() == 0.0 => Some(float as i64),
            Num::Float(_) => None,
        }
    }
}

impl fmt::Display for Num {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Num::Int(int) => write!(formatter, "{int}"),
            Num::Float(float) => formatter.write_str(&float_repr(*float)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use crate::testing::fixture_cases;

    #[test]
    fn float_repr_matches_the_fixtures() {
        for case in fixture_cases("conversions", "float_repr") {
            let value = case["value"].as_f64().unwrap();
            assert_eq!(float_repr(value), case["repr"].as_str().unwrap(), "{value:e}");
        }
    }

    #[test]
    fn round_matches_the_fixtures() {
        for case in fixture_cases("conversions", "round") {
            let value = case["value"].as_f64().unwrap();
            assert_eq!(round_half_even(value), case["rounded"].as_i64().unwrap(), "{value}");
        }
    }

    #[test]
    fn bool_counts_as_a_number() {
        assert_eq!(Num::of(Some(&json!(true))), Some(Num::Int(1)));
        assert_eq!(Num::of(Some(&json!("3"))), None);
        assert_eq!(Num::of(Some(&json!(3.0))).unwrap().integral(), Some(3));
        assert_eq!(Num::of(Some(&json!(3.5))).unwrap().integral(), None);
        assert_eq!(Num::Float(30.0).to_string(), "30.0");
    }

    #[test]
    fn ints_and_floats_mix_in_arithmetic_and_comparison() {
        assert_eq!(Num::Int(3), Num::Float(3.0));
        assert!(Num::Int(2) < Num::Float(2.5));
        assert!(matches!(Num::Int(2) + Num::Int(1), Num::Int(3)));
        assert!(matches!(Num::Int(2) + Num::Float(1.0), Num::Float(_)));
        assert!(matches!(Num::Int(i64::MAX) + Num::Int(1), Num::Float(_)));
        assert!(matches!(Num::Int(3) * Num::Int(2), Num::Int(6)));
        assert!(Num::Int(1).equals(Some(&json!(true))));
        assert!(Num::Int(7).equals(Some(&json!(7.0))));
        assert!(!Num::Int(7).equals(Some(&json!("7"))));
        assert!(Num::require(Some(&json!(null)), "x").is_err());
        assert_eq!(Num::Int(4).to_value(), json!(4));
        assert_eq!(Num::Float(4.5).to_value(), json!(4.5));
    }

    #[test]
    fn floor_division_rounds_toward_negative_infinity() {
        assert_eq!(floor_div(119.0, 60.0), 1.0);
        assert_eq!(floor_div(-0.5, 60.0), -1.0);
        assert_eq!(floor_div(0.0, 60.0), 0.0);
        assert_eq!(floor_div(7200.25, 60.0), 120.0);
        assert_eq!(floor_div(-120.0, 60.0), -2.0);
    }
}
