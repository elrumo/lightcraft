//! What a photo must show, in a filter: "a dog", "at least two people", "no car" ([`crate::Filter::objects`]).
//!
//! The catalog doesn't know what its photos show: that is derived data of the engine's (`vision::objects`), which
//! narrows its views by these. Here are only the question and what answers it.

use serde::{Deserialize, Serialize};

/// One thing a photo must show, and how many of it. With neither number: at least one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ObjectRule {
    /// The thing, by the detector's name for it (`dog`, `person`).
    pub thing: String,
    /// At least this many.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<u8>,
    /// At most this many; 0: the photo doesn't show it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<u8>,
}

impl ObjectRule {
    /// At least one `thing`.
    pub fn shows(thing: &str) -> ObjectRule {
        ObjectRule { thing: thing.to_string(), ..ObjectRule::default() }
    }

    /// Whether it asks for photos that don't show the thing.
    pub fn is_without(&self) -> bool {
        self.max == Some(0)
    }

    /// The fewest and the most of it a photo may show. Only a most given: none will do.
    pub fn range(&self) -> (u8, u8) {
        (self.min.unwrap_or(u8::from(self.max.is_none())), self.max.unwrap_or(u8::MAX))
    }

    /// Whether any count answers it (a least above the most doesn't).
    pub fn can_hold(&self) -> bool {
        let (min, max) = self.range();
        min <= max
    }

    /// Whether a photo with `count` of the thing answers it. `suspected`: the detector saw something that may be one but
    /// isn't sure enough to count it, which is too much for a photo that is to show none.
    pub fn holds(&self, count: u8, suspected: bool) -> bool {
        let (min, max) = self.range();
        count >= min && count <= max && !(self.is_without() && suspected)
    }

    /// What it says, as a filter chip has it: `Shows: dog`, `Shows: 2+ person`, `Shows: 2–4 person`, `Without: car`.
    pub fn label(&self) -> String {
        let thing = &self.thing;
        match self.range() {
            (_, 0) => format!("Without: {thing}"),
            (1, u8::MAX) => format!("Shows: {thing}"),
            (min, u8::MAX) => format!("Shows: {min}+ {thing}"),
            (min, max) if min == max => format!("Shows: {min} {thing}"),
            (min, max) => format!("Shows: {min}–{max} {thing}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rule(v: serde_json::Value) -> ObjectRule {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn a_rule_asks_for_some_for_a_number_or_for_none() {
        let some = rule(json!({"thing": "dog"}));
        assert_eq!((some.holds(0, false), some.holds(0, true), some.holds(1, true), some.holds(9, true)), (false, false, true, true));
        let two = rule(json!({"thing": "person", "min": 2}));
        assert_eq!((two.holds(1, true), two.holds(2, true), two.holds(200, true)), (false, true, true));
        let exactly = rule(json!({"thing": "person", "min": 2, "max": 2}));
        assert_eq!((exactly.holds(1, true), exactly.holds(2, true), exactly.holds(3, true)), (false, true, false));
        let few = rule(json!({"thing": "person", "max": 2}));
        assert_eq!((few.holds(0, true), few.holds(2, true), few.holds(3, true)), (true, true, false));
        // (a photo that may show a car isn't one without cars)
        let none = rule(json!({"thing": "car", "max": 0}));
        assert_eq!((none.holds(0, false), none.holds(0, true), none.holds(1, true)), (true, false, false));
        assert!(!rule(json!({"thing": "car", "min": 3, "max": 2})).can_hold() && none.can_hold() && some.can_hold());
    }

    #[test]
    fn a_rule_says_what_it_asks() {
        let label = |v| rule(v).label();
        assert_eq!(label(json!({"thing": "dog"})), "Shows: dog");
        assert_eq!(label(json!({"thing": "person", "min": 2})), "Shows: 2+ person");
        assert_eq!(label(json!({"thing": "person", "min": 2, "max": 2})), "Shows: 2 person");
        assert_eq!(label(json!({"thing": "person", "max": 3})), "Shows: 0–3 person");
        assert_eq!(label(json!({"thing": "car", "max": 0})), "Without: car");
    }
}
