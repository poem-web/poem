use std::{
    borrow::Cow,
    collections::{BTreeSet, HashSet},
    rc::Rc,
    sync::Arc,
};

use crate::types::Type;

/// Number of items in an OpenAPI array for [`super::MinItems`] and
/// [`super::MaxItems`].
///
/// Implement this on the raw collection type used by [`Type::as_raw_value`].
/// Count every stored element, including nulls. Sets have already removed
/// duplicate inputs by the time validation runs.
///
/// ```
/// use poem_openapi::{
///     Validator,
///     validation::{ItemCount, MinItems},
/// };
///
/// struct Tags(Vec<String>);
///
/// impl ItemCount for Tags {
///     fn item_count(&self) -> usize {
///         self.0.len()
///     }
/// }
///
/// let tags = Tags(vec!["rust".to_owned()]);
/// assert!(MinItems::new(1).check(&tags));
/// ```
pub trait ItemCount {
    /// Returns the number of stored items.
    fn item_count(&self) -> usize;
}

// A blanket Deref<Target = [T]> implementation would overlap with the
// standard sets if they ever implemented Deref.
macro_rules! impl_item_count {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl<T: Type> ItemCount for $ty {
                #[inline]
                fn item_count(&self) -> usize {
                    self.len()
                }
            }
        )+
    };
}

impl_item_count!(
    Vec<T>,
    BTreeSet<T>,
    &[T],
    &mut [T],
    Box<[T]>,
    Rc<[T]>,
    Arc<[T]>,
);

impl<T: Type + Clone> ItemCount for Cow<'_, [T]> {
    #[inline]
    fn item_count(&self) -> usize {
        self.len()
    }
}

impl<T: Type, const N: usize> ItemCount for [T; N] {
    #[inline]
    fn item_count(&self) -> usize {
        N
    }
}

impl<T: Type, S> ItemCount for HashSet<T, S> {
    #[inline]
    fn item_count(&self) -> usize {
        self.len()
    }
}
