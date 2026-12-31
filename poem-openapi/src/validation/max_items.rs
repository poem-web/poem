use derive_more::Display;

use crate::{
    registry::MetaSchema,
    validation::{ItemCount, Validator, ValidatorMeta},
};

#[derive(Display)]
#[display("maxItems({len})")]
pub struct MaxItems {
    len: usize,
}

impl MaxItems {
    #[inline]
    pub fn new(len: usize) -> Self {
        Self { len }
    }
}

impl<T: ItemCount> Validator<T> for MaxItems {
    #[inline]
    fn check(&self, value: &T) -> bool {
        value.item_count() <= self.len
    }
}

impl ValidatorMeta for MaxItems {
    fn update_meta(&self, meta: &mut MetaSchema) {
        meta.max_items = Some(self.len);
    }
}
