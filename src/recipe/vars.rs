//! Variables: `${name}` in a string value. Written `$${` it stays a literal `${`.
//!
//! A value is inserted as it is. It is never read as YAML and never searched for more
//! variables, so a value that holds `${x}` or YAML syntax cannot change the recipe.

use std::collections::BTreeMap;

pub fn is_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Whether the text has a `${` that is not escaped: it needs a look at the variables.
pub fn has_reference(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && bytes.get(i + 1) == Some(&b'$') && bytes.get(i + 2) == Some(&b'{') {
            i += 3;
        } else if bytes[i] == b'$' && bytes.get(i + 1) == Some(&b'{') {
            return true;
        } else {
            i += 1;
        }
    }
    false
}

/// Replaces the references in `text`. Errors are plain sentences; a text with several
/// bad references gives one error for each.
pub fn substitute(text: &str, vars: &BTreeMap<String, String>) -> Result<String, Vec<String>> {
    let mut out = String::with_capacity(text.len());
    let mut errors = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if let Some(after) = rest.strip_prefix("$${") {
            out.push_str("${");
            rest = after;
        } else if let Some(after) = rest.strip_prefix("${") {
            match after.find('}') {
                None => {
                    errors.push("a ${ is not closed; write $${ for a literal ${".to_owned());
                    out.push_str(rest);
                    rest = "";
                }
                Some(end) => {
                    let name = &after[..end];
                    rest = &after[end + 1..];
                    if !is_name(name) {
                        errors.push(format!(
                            "{name:?} is not a variable name; use letters, digits and _, and write $${{ for a literal ${{"
                        ));
                    } else if let Some(value) = vars.get(name) {
                        out.push_str(value);
                    } else {
                        errors.push(format!("the variable {name} has no value"));
                    }
                }
            }
        } else {
            out.push('$');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    if errors.is_empty() {
        Ok(out)
    } else {
        Err(errors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn references_are_replaced_and_the_rest_stays() {
        let v = vars(&[("a", "1"), ("b_2", "two")]);
        assert_eq!(substitute("x ${a} y ${b_2}!", &v).unwrap(), "x 1 y two!");
        assert_eq!(substitute("${a}${a}", &v).unwrap(), "11");
        assert_eq!(substitute("plain", &v).unwrap(), "plain");
        assert_eq!(substitute("", &v).unwrap(), "");
        assert_eq!(substitute("cost $5 or $", &v).unwrap(), "cost $5 or $");
        assert_eq!(substitute("héllo ${a} ✓", &v).unwrap(), "héllo 1 ✓");
    }

    #[test]
    fn a_doubled_dollar_is_a_literal() {
        let v = vars(&[("a", "1")]);
        assert_eq!(substitute("$${a}", &v).unwrap(), "${a}");
        assert_eq!(substitute("$${a} ${a}", &v).unwrap(), "${a} 1");
        assert_eq!(substitute("$$ and $${", &v).unwrap(), "$$ and ${");
    }

    #[test]
    fn a_value_is_never_read_again() {
        let v = vars(&[
            ("tricky", "${other}"),
            ("other", "no"),
            ("yaml", "a: b\n- c\n&x *x"),
            ("esc", "$${a}"),
        ]);
        assert_eq!(substitute("${tricky}", &v).unwrap(), "${other}");
        assert_eq!(substitute("[${yaml}]", &v).unwrap(), "[a: b\n- c\n&x *x]");
        assert_eq!(substitute("${esc}", &v).unwrap(), "$${a}");
    }

    #[test]
    fn every_bad_reference_is_reported() {
        let v = vars(&[("a", "1")]);
        let errors = substitute("${missing} ${a} ${} ${bad name} ${open", &v).unwrap_err();
        assert_eq!(errors.len(), 4, "{errors:?}");
        assert!(errors[0].contains("missing has no value"));
        assert!(errors[1].contains("not a variable name"));
        assert!(errors[2].contains("not a variable name"));
        assert!(errors[3].contains("not closed"));
    }

    #[test]
    fn names_follow_the_identifier_rules() {
        for ok in ["a", "_a", "A1", "message_text"] {
            assert!(is_name(ok), "{ok}");
        }
        for bad in ["", "1a", "a-b", "a b", "é"] {
            assert!(!is_name(bad), "{bad}");
        }
    }

    #[test]
    fn has_reference_ignores_escapes() {
        assert!(has_reference("a ${x}"));
        assert!(has_reference("$${a} ${x}"));
        assert!(!has_reference("$${a}"));
        assert!(!has_reference("no refs $"));
    }
}
