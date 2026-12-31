use derive_more::Display;

use crate::{
    registry::MetaSchema,
    validation::{ItemCount, Validator, ValidatorMeta},
};

#[derive(Display)]
#[display("minItems({len})")]
pub struct MinItems {
    len: usize,
}

impl MinItems {
    #[inline]
    pub fn new(len: usize) -> Self {
        Self { len }
    }
}

impl<T: ItemCount> Validator<T> for MinItems {
    #[inline]
    fn check(&self, value: &T) -> bool {
        value.item_count() >= self.len
    }
}

impl ValidatorMeta for MinItems {
    fn update_meta(&self, meta: &mut MetaSchema) {
        meta.min_items = Some(self.len);
    }
}
