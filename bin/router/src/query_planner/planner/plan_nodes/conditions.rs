//! When a fetch runs, from the `@include`/`@skip` on its fields.

use std::fmt::{Display, Formatter, Result as FmtResult};

use serde::{Deserialize, Serialize};

/// Variables that all have to say yes: every `include_if` is `true` and no `skip_if` is. An
/// empty group always holds. `new` keeps the names sorted, and never one in both.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConditionGroup {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include_if: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skip_if: Vec<String>,
}

impl ConditionGroup {
    /// `None` when a variable would have to be both `true` and `false`.
    pub fn new(mut include_if: Vec<String>, mut skip_if: Vec<String>) -> Option<Self> {
        for names in [&mut include_if, &mut skip_if] {
            names.sort_unstable();
            names.dedup();
        }
        if include_if.iter().any(|name| skip_if.contains(name)) {
            return None;
        }
        Some(Self {
            include_if,
            skip_if,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.include_if.is_empty() && self.skip_if.is_empty()
    }

    pub fn holds(&self, is_true: impl Fn(&str) -> bool) -> bool {
        self.include_if.iter().all(|name| is_true(name))
            && !self.skip_if.iter().any(|name| is_true(name))
    }

    /// Both at once.
    pub fn and(&self, other: &Self) -> Option<Self> {
        Self::new(
            self.include_if
                .iter()
                .chain(&other.include_if)
                .cloned()
                .collect(),
            self.skip_if.iter().chain(&other.skip_if).cloned().collect(),
        )
    }

    /// Holds whenever `other` does, everything we ask for `other` asks for too.
    fn covers(&self, other: &Self) -> bool {
        self.include_if
            .iter()
            .all(|name| other.include_if.contains(name))
            && self.skip_if.iter().all(|name| other.skip_if.contains(name))
    }
}

impl Display for ConditionGroup {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        let names = self
            .include_if
            .iter()
            .map(|name| format!("${name}"))
            .chain(self.skip_if.iter().map(|name| format!("!${name}")));
        write!(f, "{}", names.collect::<Vec<_>>().join(" && "))
    }
}

/// When any of `groups` holds: `None` when that's always, an empty list for never. Leaves out a
/// group a smaller one already covers, `$a || ($a && $b)` is `$a`.
pub fn any_of(mut groups: Vec<ConditionGroup>) -> Option<Vec<ConditionGroup>> {
    if groups.iter().any(ConditionGroup::is_empty) {
        return None;
    }
    groups.sort_by_key(|group| group.include_if.len() + group.skip_if.len());
    let mut kept: Vec<ConditionGroup> = Vec::with_capacity(groups.len());
    for group in groups {
        if !kept.iter().any(|smaller| smaller.covers(&group)) {
            kept.push(group);
        }
    }
    kept.sort_unstable();
    Some(kept)
}

/// `$a || ($b && !$c)`, `false` for never.
pub fn display_run_if(groups: &[ConditionGroup]) -> String {
    if groups.is_empty() {
        return "false".to_string();
    }
    let parenthesize = groups.len() > 1;
    groups
        .iter()
        .map(
            |group| match parenthesize && group.include_if.len() + group.skip_if.len() > 1 {
                true => format!("({group})"),
                false => group.to_string(),
            },
        )
        .collect::<Vec<_>>()
        .join(" || ")
}

#[cfg(test)]
mod tests {
    use super::{any_of, ConditionGroup};

    fn group(include_if: &[&str], skip_if: &[&str]) -> ConditionGroup {
        let names = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
        ConditionGroup::new(names(include_if), names(skip_if)).unwrap()
    }

    #[test]
    fn a_smaller_group_covers_a_bigger_one() {
        let a = group(&["a"], &[]);
        assert_eq!(
            any_of(vec![group(&["a", "b"], &[]), a.clone()]),
            Some(vec![a])
        );
        assert_eq!(
            any_of(vec![group(&["a"], &[]), ConditionGroup::default()]),
            None
        );
        assert_eq!(any_of(Vec::new()), Some(Vec::new()));
    }
}
