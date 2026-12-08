use crate::error::Validation;

/// The shape class-validator's `isEmail` accepts in practice: one `@`, a
/// dotted domain, and no whitespace or control characters.
pub fn is_email(value: &str) -> bool {
    let Some((local, domain)) = value.rsplit_once('@') else {
        return false;
    };
    let local_ok = !local.is_empty()
        && local.len() <= 64
        && !local.starts_with('.')
        && !local.ends_with('.')
        && !local.contains("..")
        && local
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "!#$%&'*+/=?^_`{|}~.-".contains(c));
    let labels: Vec<&str> = domain.split('.').collect();
    let domain_ok = domain.len() <= 253
        && labels.len() >= 2
        && labels.iter().all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_alphanumeric() || c == '-')
        })
        && labels
            .last()
            .is_some_and(|tld| tld.len() >= 2 && tld.chars().all(char::is_alphabetic));
    local_ok && domain_ok
}

/// A BCP 47 language tag such as `en`, `sw`, `en-US` or `zh-Hant-TW`.
pub fn is_locale(value: &str) -> bool {
    let mut parts = value.split(['-', '_']);
    let language_ok = parts
        .next()
        .is_some_and(|l| (2..=3).contains(&l.len()) && l.chars().all(|c| c.is_ascii_alphabetic()));
    language_ok
        && parts.all(|p| (2..=8).contains(&p.len()) && p.chars().all(|c| c.is_ascii_alphanumeric()))
}

pub fn min_length(v: &mut Validation, field: &str, value: &str, min: usize) {
    v.check_with(
        field,
        value.chars().count() >= min,
        "minLength",
        &[("constraint1", &min.to_string())],
    );
}

pub fn max_length(v: &mut Validation, field: &str, value: Option<&str>, max: usize) {
    if let Some(value) = value {
        v.check_with(
            field,
            value.chars().count() <= max,
            "maxLength",
            &[("constraint1", &max.to_string())],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_real_email_addresses_only() {
        for good in ["a@b.co", "first.last+tag@sub.example.com", "x_y@domain.io"] {
            assert!(is_email(good), "{good}");
        }
        for bad in [
            "",
            "plain",
            "a@b",
            "a@b.c",
            "a b@c.com",
            "@c.com",
            "a@.com",
            "a@c..com",
            ".a@c.com",
            "a@-c.com",
            "a@c.com\n",
        ] {
            assert!(!is_email(bad), "{bad:?}");
        }
    }

    #[test]
    fn accepts_bcp47_tags() {
        for good in ["en", "sw", "en-US", "zh-Hant-TW", "pt_BR"] {
            assert!(is_locale(good), "{good}");
        }
        for bad in ["", "e", "english", "en-", "en-U", "12"] {
            assert!(!is_locale(bad), "{bad:?}");
        }
    }

    #[test]
    fn reports_length_limits_with_the_constraint() {
        let mut v = Validation::new();
        min_length(&mut v, "password", "short", 8);
        max_length(&mut v, "metaTitle", Some(&"x".repeat(71)), 70);
        max_length(&mut v, "metaDescription", None, 160);
        let err = v.finish().unwrap_err();
        assert_eq!(err.fields.len(), 2);
        assert!(
            err.fields[0].messages[0]
                .args
                .contains(&("constraint1".to_owned(), "8".to_owned()))
        );
    }
}
