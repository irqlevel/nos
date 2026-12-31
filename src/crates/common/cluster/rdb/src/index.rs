//! Two-level ordered index. Only the directory and touched leaves need
//! copying while readers or a snapshot hold the old root. Never store an
//! entire database, or even all its keys, in one contiguous allocation.

use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::Entry;

const MAX: usize = 64;
const MIN: usize = MAX / 2;

type Leaf = Vec<Entry>;

#[derive(Clone, Default)]
pub(super) struct Index {
    pages: Arc<Vec<Arc<Leaf>>>,
}

impl Index {
    // All leaves are nonempty. The insertion point may be past the last leaf.
    fn page(&self, key: &[u8]) -> usize {
        self.pages.partition_point(|p| p.last().is_some_and(|e| e.key.as_ref() < key))
    }

    pub fn get(&self, key: &[u8]) -> Option<&Entry> {
        let leaf = self.pages.get(self.page(key))?;
        let i = leaf.binary_search_by(|e| e.key.as_ref().cmp(key)).ok()?;
        leaf.get(i)
    }

    pub fn from<'a>(&'a self, key: &[u8]) -> impl Iterator<Item = &'a Entry> {
        let pages = &self.pages[self.page(key)..];
        let skip = pages.first().map_or(0, |p| p.partition_point(|e| e.key.as_ref() < key));
        pages.iter().flat_map(|p| p.iter()).skip(skip)
    }

    // A snapshot walks its own immutable directory, with no borrowed cursor
    // held across writes and no key lookup per row.
    pub fn next(&self, page: &mut usize, row: &mut usize) -> Option<&Entry> {
        let leaf = self.pages.get(*page)?;
        let entry = leaf.get(*row)?;
        *row += 1;
        if *row == leaf.len() {
            *page += 1;
            *row = 0;
        }
        Some(entry)
    }

    pub fn put(&mut self, entry: Entry) {
        let at = self.page(&entry.key);
        let pages = Arc::make_mut(&mut self.pages);
        if pages.is_empty() {
            pages.push(Arc::new(alloc::vec![entry]));
            return;
        }
        let at = at.min(pages.len() - 1);
        let leaf = Arc::make_mut(&mut pages[at]);
        match leaf.binary_search_by(|e| e.key.cmp(&entry.key)) {
            Ok(i) => leaf[i] = entry,
            Err(i) => leaf.insert(i, entry),
        }
        if leaf.len() > MAX {
            let right = leaf.split_off(MIN);
            pages.insert(at + 1, Arc::new(right));
        }
    }

    pub fn delete(&mut self, key: &[u8]) {
        let at = self.page(key);
        let Some(leaf) = self.pages.get(at) else { return };
        let Ok(i) = leaf.binary_search_by(|e| e.key.as_ref().cmp(key)) else { return };
        let pages = Arc::make_mut(&mut self.pages);
        let leaf = Arc::make_mut(&mut pages[at]);
        leaf.remove(i);
        if leaf.is_empty() {
            pages.remove(at);
        } else if leaf.len() < MIN && pages.len() > 1 {
            // Merge with one neighbor. If the combined page is too full,
            // redistribute so both pages are at least half full again.
            let left = at.min(pages.len() - 2);
            let right = pages.remove(left + 1);
            let both = Arc::make_mut(&mut pages[left]);
            both.extend(right.iter().cloned());
            if both.len() > MAX {
                let split = both.split_off(both.len() / 2);
                pages.insert(left + 1, Arc::new(split));
            }
        }
    }
}
