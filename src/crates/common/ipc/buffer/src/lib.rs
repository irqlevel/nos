//! A reference-counted message buffer: bytes owned once and shared without
//! copying. Raw pointers belong to the kernel's ABI, not to this crate.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::sync::Arc;
use alloc::vec::Vec;

/// Bytes shared by a message's channel, router and receivers. The `Arc` is
/// private so ownership cannot be changed by accident; byte access is read-only
/// except through copy-on-write (`as_mut_slice`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedBuffer(Arc<Vec<u8>>);

impl SharedBuffer {
    #[inline]
    pub fn from_vec(bytes: Vec<u8>) -> Self {
        Self(Arc::new(bytes))
    }

    #[inline]
    pub fn from_slice(bytes: &[u8]) -> Self {
        Self::from_vec(bytes.to_vec())
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }

    /// The bytes, writable only when this is the sole owner; otherwise a
    /// copy is made for this owner, as `Arc::make_mut` does.
    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        if Arc::get_mut(&mut self.0).is_none() {
            self.0 = Arc::new(self.0.as_ref().clone());
        }
        Arc::get_mut(&mut self.0)
            .expect("a buffer made unique")
            .as_mut_slice()
    }

    /// The reference-counted allocation, borrowed, for an FFI boundary.
    #[inline]
    pub fn as_arc(&self) -> &Arc<Vec<u8>> {
        &self.0
    }

    /// The reference-counted allocation, moved, for an FFI boundary.
    #[inline]
    pub fn into_arc(self) -> Arc<Vec<u8>> {
        self.0
    }

    /// Whether two buffers point at the same allocation rather than merely
    /// holding equal bytes.
    #[inline]
    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    #[inline]
    pub fn strong_count(&self) -> usize {
        Arc::strong_count(&self.0)
    }
}

impl From<Vec<u8>> for SharedBuffer {
    #[inline]
    fn from(bytes: Vec<u8>) -> Self {
        Self::from_vec(bytes)
    }
}

impl From<Arc<Vec<u8>>> for SharedBuffer {
    #[inline]
    fn from(bytes: Arc<Vec<u8>>) -> Self {
        Self(bytes)
    }
}

impl AsRef<[u8]> for SharedBuffer {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl core::ops::Deref for SharedBuffer {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}
