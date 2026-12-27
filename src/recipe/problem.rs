//! What is wrong with a recipe file. All problems are collected, so that one run of the
//! validation shows everything to fix.

use std::fmt;

use serde::Serialize;

/// A position in the YAML text, 1-based. `0` means that the parser gave none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Loc {
    pub line: u32,
    pub column: u32,
}

impl Loc {
    pub const NONE: Self = Self { line: 0, column: 0 };

    pub fn is_known(self) -> bool {
        self.line > 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    /// The step, counted from 1. `None` for the top level of the file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<usize>,
    /// The key, such as `click.x` or `repeat.times`. Empty if the problem is the whole step.
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<u32>,
    pub message: String,
}

impl Problem {
    pub fn new(step: Option<usize>, key: &str, loc: Loc, message: impl Into<String>) -> Self {
        Self {
            step,
            key: key.to_owned(),
            line: loc.is_known().then_some(loc.line),
            column: loc.is_known().then_some(loc.column),
            message: message.into(),
        }
    }
}

impl fmt::Display for Problem {
    /// `step 3, click.x (line 12, column 15): the message`
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut place = Vec::new();
        if let Some(step) = self.step {
            place.push(format!("step {step}"));
        }
        if !self.key.is_empty() {
            place.push(self.key.clone());
        }
        let mut head = place.join(", ");
        if let (Some(line), Some(column)) = (self.line, self.column) {
            if !head.is_empty() {
                head.push(' ');
            }
            head.push_str(&format!("(line {line}, column {column})"));
        }
        if head.is_empty() {
            write!(f, "{}", self.message)
        } else {
            write!(f, "{head}: {}", self.message)
        }
    }
}

/// Every problem of a file, in the order the file was read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Problems(pub Vec<Problem>);

impl Problems {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn iter(&self) -> std::slice::Iter<'_, Problem> {
        self.0.iter()
    }
}

impl fmt::Display for Problems {
    /// One problem per line, with the count first.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = self.0.len();
        write!(f, "{n} problem{}", if n == 1 { "" } else { "s" })?;
        for problem in &self.0 {
            write!(f, "\n- {problem}")?;
        }
        Ok(())
    }
}

impl std::error::Error for Problems {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_problem_names_the_step_the_key_and_the_place() {
        let p = Problem::new(
            Some(3),
            "click.x",
            Loc {
                line: 12,
                column: 15,
            },
            "too big",
        );
        assert_eq!(
            p.to_string(),
            "step 3, click.x (line 12, column 15): too big"
        );
        let p = Problem::new(None, "repeat.times", Loc::NONE, "must be 1 or more");
        assert_eq!(p.to_string(), "repeat.times: must be 1 or more");
        let p = Problem::new(Some(2), "", Loc { line: 4, column: 3 }, "no action");
        assert_eq!(p.to_string(), "step 2 (line 4, column 3): no action");
        let p = Problem::new(None, "", Loc::NONE, "just text");
        assert_eq!(p.to_string(), "just text");
    }

    #[test]
    fn problems_print_one_per_line_after_a_count() {
        let all = Problems(vec![
            Problem::new(Some(1), "x", Loc::NONE, "a"),
            Problem::new(Some(2), "y", Loc::NONE, "b"),
        ]);
        assert_eq!(
            all.to_string(),
            "2 problems\n- step 1, x: a\n- step 2, y: b"
        );
        assert_eq!(
            Problems(vec![Problem::new(None, "", Loc::NONE, "a")]).to_string(),
            "1 problem\n- a"
        );
    }
}
