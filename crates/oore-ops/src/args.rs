//! Argument types that carry their own rules, so a flag, a tool argument and
//! the published schema cannot disagree about them.

use std::{borrow::Cow, fmt, str::FromStr};

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, de::Error};

/// An ID or name: trimmed, and never empty.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Id(String);

impl Id {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for Id {
    fn from(value: &str) -> Self {
        Self(value.trim().to_string())
    }
}

impl FromStr for Id {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim() {
            "" => Err("it must not be empty"),
            value => Ok(Self(value.to_string())),
        }
    }
}

impl<'de> Deserialize<'de> for Id {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(D::Error::custom)
    }
}

impl JsonSchema for Id {
    fn inline_schema() -> bool {
        true
    }
    fn schema_name() -> Cow<'static, str> {
        "Id".into()
    }
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({"type": "string"})
    }
}

/// A whole number from `MIN` to `MAX`, `DEFAULT` when left out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bounded<const MIN: u32, const MAX: u32, const DEFAULT: u32>(u32);

impl<const MIN: u32, const MAX: u32, const DEFAULT: u32> Bounded<MIN, MAX, DEFAULT> {
    pub fn get(self) -> u32 {
        self.0
    }

    fn new(value: i64) -> Result<Self, String> {
        u32::try_from(value)
            .ok()
            .filter(|value| (MIN..=MAX).contains(value))
            .map(Self)
            .ok_or_else(|| format!("{value} is not from {MIN} to {MAX}"))
    }
}

impl<const MIN: u32, const MAX: u32, const DEFAULT: u32> Default for Bounded<MIN, MAX, DEFAULT> {
    fn default() -> Self {
        const { assert!(MIN <= DEFAULT && DEFAULT <= MAX) }
        Self(DEFAULT)
    }
}

impl<const MIN: u32, const MAX: u32, const DEFAULT: u32> fmt::Display
    for Bounded<MIN, MAX, DEFAULT>
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl<const MIN: u32, const MAX: u32, const DEFAULT: u32> FromStr for Bounded<MIN, MAX, DEFAULT> {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, String> {
        Self::new(
            value
                .parse()
                .map_err(|_| "it is not a whole number".to_string())?,
        )
    }
}

impl<'de, const MIN: u32, const MAX: u32, const DEFAULT: u32> Deserialize<'de>
    for Bounded<MIN, MAX, DEFAULT>
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(i64::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

impl<const MIN: u32, const MAX: u32, const DEFAULT: u32> JsonSchema for Bounded<MIN, MAX, DEFAULT> {
    fn inline_schema() -> bool {
        true
    }
    fn schema_name() -> Cow<'static, str> {
        format!("Integer{MIN}To{MAX}Or{DEFAULT}").into()
    }
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({"type": "integer", "minimum": MIN, "maximum": MAX, "default": DEFAULT})
    }
}

/// A share of users in percent, above 0 and at most 100.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Percent(f64);

impl Percent {
    /// From 0 to 1, as the API counts it.
    pub fn fraction(self) -> f64 {
        self.0 / 100.0
    }

    fn new(value: f64) -> Result<Self, String> {
        match value > 0.0 && value <= 100.0 {
            true => Ok(Self(value)),
            false => Err(format!("{value} is not above 0 and at most 100")),
        }
    }
}

impl FromStr for Percent {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, String> {
        Self::new(
            value
                .parse()
                .map_err(|_| "it is not a number".to_string())?,
        )
    }
}

impl<'de> Deserialize<'de> for Percent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(f64::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

impl JsonSchema for Percent {
    fn inline_schema() -> bool {
        true
    }
    fn schema_name() -> Cow<'static, str> {
        "Percent".into()
    }
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({"type": "number", "exclusiveMinimum": 0, "maximum": 100})
    }
}

/// A moment in the past: how long ago (`30m`, `12h`, `7d`, `2w`) or the start
/// of a day in UTC (`2026-12-31`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Since(SinceWhen);

#[derive(Clone, Debug, PartialEq, Eq)]
enum SinceWhen {
    Ago(i64),
    At(i64),
}

impl Since {
    /// In Unix seconds, counted from `now`.
    pub fn unix(&self, now: i64) -> i64 {
        match self.0 {
            SinceWhen::Ago(seconds) => (now - seconds).max(0),
            SinceWhen::At(at) => at,
        }
    }
}

impl FromStr for Since {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        const WANTED: &str = "use how long ago, such as 12h or 7d, or a day, such as 2026-12-31";
        let value = value.trim();
        if let Ok(day) = value.parse::<chrono::NaiveDate>() {
            let at = day.and_time(chrono::NaiveTime::MIN).and_utc().timestamp();
            return match at >= 0 {
                true => Ok(Self(SinceWhen::At(at))),
                false => Err(WANTED),
            };
        }
        let unit = match value.chars().last() {
            Some('m') => 60,
            Some('h') => 3_600,
            Some('d') => 86_400,
            Some('w') => 604_800,
            _ => return Err(WANTED),
        };
        let count: u32 = value[..value.len() - 1].parse().map_err(|_| WANTED)?;
        Ok(Self(SinceWhen::Ago(i64::from(count) * unit)))
    }
}

impl<'de> Deserialize<'de> for Since {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(D::Error::custom)
    }
}

impl JsonSchema for Since {
    fn inline_schema() -> bool {
        true
    }
    fn schema_name() -> Cow<'static, str> {
        "Since".into()
    }
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({"type": "string"})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn since_takes_a_while_ago_or_a_day() {
        let at = |value: &str| value.parse::<Since>().map(|since| since.unix(1_000_000));
        assert_eq!(at("30m"), Ok(998_200));
        assert_eq!(at("1w"), Ok(395_200));
        assert_eq!(at("1970-01-02"), Ok(86_400));
        for wrong in ["", "7", "d", "-1d", "7é", "1969-12-31", "yesterday"] {
            assert!(at(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_percentage_is_above_0_and_at_most_100() {
        assert_eq!("25".parse::<Percent>().unwrap().fraction(), 0.25);
        assert_eq!("100".parse::<Percent>().unwrap().fraction(), 1.0);
        for bad in ["0", "-5", "100.5", "NaN", "x"] {
            assert!(bad.parse::<Percent>().is_err(), "{bad}");
        }
    }
}
