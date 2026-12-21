//! [`DeepDrop`], for operators that hold pullers nested deeply.

/// A value whose drop grows the stack as needed, for operators that hold
/// pullers nested as deeply as forks and switches nest (as rungen builds
/// them) and may be dropped before they run.
pub(crate) struct DeepDrop<T>(Option<T>);

impl<T> DeepDrop<T> {
    pub(crate) fn new(v: T) -> DeepDrop<T> {
        DeepDrop(Some(v))
    }

    pub(crate) fn take(&mut self) -> Option<T> {
        self.0.take()
    }
}

impl<T> std::ops::Deref for DeepDrop<T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.0.as_ref().expect("taken")
    }
}

impl<T> std::ops::DerefMut for DeepDrop<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.0.as_mut().expect("taken")
    }
}

impl<T> Drop for DeepDrop<T> {
    fn drop(&mut self) {
        if let Some(v) = self.0.take() {
            superdb_vector::stack::grow(|| drop(v))
        }
    }
}
