use derive_more::Display;
use regex::Regex;

use crate::{
    registry::MetaSchema,
    validation::{Validator, ValidatorMeta},
};

#[derive(Display)]
#[display("pattern(\"{pattern}\")")]
pub struct Pattern {
    pattern: &'static str,
    regex: Regex,
}

impl Pattern {
    /// Compiles the regex. The derive macros keep one `Pattern` per field in a
    /// static, so the regex is not compiled again for every checked value.
    #[inline]
    pub fn new(pattern: &'static str) -> Self {
        Self {
            pattern,
            regex: Regex::new(pattern).unwrap(),
        }
    }
}

impl<T: AsRef<str>> Validator<T> for Pattern {
    #[inline]
    fn check(&self, value: &T) -> bool {
        self.regex.is_match(value.as_ref())
    }
}

impl<T: AsRef<str>> Validator<T> for &Pattern {
    #[inline]
    fn check(&self, value: &T) -> bool {
        (**self).check(value)
    }
}

impl ValidatorMeta for Pattern {
    fn update_meta(&self, meta: &mut MetaSchema) {
        meta.pattern = Some(self.pattern.to_string());
    }
}

impl ValidatorMeta for &Pattern {
    fn update_meta(&self, meta: &mut MetaSchema) {
        (**self).update_meta(meta)
    }
}
