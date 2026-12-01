//! The table Android keeps device trees in: a `vendor_boot`'s device tree
//! section and a phone's `dtbo` partition are both one of these. A header
//! says where the table's entries are, and each entry names a tree, its
//! size, and the board and revision it is for; a bootloader picks the tree
//! whose board is the phone's and then applies the overlays, the entries of
//! the `dtbo` partition that are for the same board.
//!
//! A tree on its own, the flattened blob a kernel is handed, is taken as
//! well: a recovery is started from one whether or not it came out of a
//! table.

use anyhow::{ensure, Context, Result};

/// What every table starts with, and a flattened tree too.
const TABLE_MAGIC: u32 = 0xD7B7_AB1E;
const TREE_MAGIC: &[u8; 4] = b"\xd0\x0d\xfe\xed";
const HEADER_LEN: usize = 32;
const ENTRY_LEN: usize = 32;

/// One tree in a table: where it is, how long, and the board it is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tree {
    pub size: u32,
    pub offset: u32,
    /// The board the tree or the overlay is for, as the bootloader matches
    /// it against the phone it runs on.
    pub board: u32,
    pub revision: u32,
}

/// A table of device trees, the bytes it was read from kept so that a tree
/// can be taken out of it.
pub struct Table<'a> {
    bytes: &'a [u8],
    pub trees: Vec<Tree>,
}

fn be32(bytes: &[u8], at: usize) -> Result<u32> {
    let word = bytes.get(at..at + 4).with_context(|| format!("the table ends before {at}"))?;
    Ok(u32::from_be_bytes(word.try_into().expect("four bytes")))
}

impl<'a> Table<'a> {
    /// Read the table `bytes` starts with, or the single tree of a flattened
    /// blob, which then has the board and revision of no particular board.
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        ensure!(bytes.len() >= 8, "a device tree table is shorter than its magic number");
        if bytes[..4] == TREE_MAGIC[..] {
            ensure!(bytes.len() >= 4, "a device tree is shorter than its magic number");
            let size = u32::try_from(bytes.len())?;
            return Ok(Self { bytes, trees: vec![Tree { size, offset: 0, board: 0, revision: 0 }] });
        }
        let magic = be32(bytes, 0)?;
        ensure!(magic == TABLE_MAGIC, "what is read is neither a device tree nor a table of them: {magic:#010x}");
        let header = be32(bytes, 8)? as usize;
        let entry_len = be32(bytes, 12)? as usize;
        let count = be32(bytes, 16)? as usize;
        let at = be32(bytes, 20)? as usize;
        ensure!(header >= HEADER_LEN, "the table's header says it is {header} bytes, where {HEADER_LEN} are the least");
        ensure!(entry_len >= ENTRY_LEN, "the table's entries are {entry_len} bytes, where {ENTRY_LEN} are the least");
        let end = at.checked_add(count.checked_mul(entry_len).context("the table's entries are too many")?).context("the table's entries are at no place")?;
        ensure!(end <= bytes.len(), "the table's entries end at {end}, past the {} bytes read", bytes.len());
        let mut trees = Vec::with_capacity(count);
        for index in 0..count {
            let at = at + index * entry_len;
            let tree = Tree { size: be32(bytes, at)?, offset: be32(bytes, at + 4)?, board: be32(bytes, at + 8)?, revision: be32(bytes, at + 12)? };
            let end = tree.offset as usize + tree.size as usize;
            ensure!(end <= bytes.len(), "the table's tree {index} ends at {end}, past the {} bytes read", bytes.len());
            trees.push(tree);
        }
        ensure!(!trees.is_empty(), "the table holds no tree");
        Ok(Self { bytes, trees })
    }

    /// The tree at `index` in the table.
    pub fn tree(&self, index: usize) -> Result<&'a [u8]> {
        let tree = *self.trees.get(index).with_context(|| format!("the table holds {} trees, where {index} is asked for", self.trees.len()))?;
        let at = tree.offset as usize;
        Ok(&self.bytes[at..at + tree.size as usize])
    }

    /// The one tree of a table that has one, which is where a `vendor_boot`
    /// keeps the tree the bootloader starts from.
    pub fn only(&self) -> Result<&'a [u8]> {
        ensure!(self.trees.len() == 1, "the table holds {} trees, where this one is expected to hold one", self.trees.len());
        self.tree(0)
    }

    /// Whether the table's first tree starts as a device tree does, rather
    /// than as another table: what a caller is given is a tree, not a table.
    pub fn holds_trees(&self) -> bool {
        self.trees.first().is_some_and(|tree| {
            let at = tree.offset as usize;
            self.bytes.get(at..at + 4) == Some(TREE_MAGIC.as_slice())
        })
    }
}

/// The trees a table holds, one line each, as a person reads them.
pub fn listed(table: &Table) -> String {
    let mut out = String::new();
    for (index, tree) in table.trees.iter().enumerate() {
        out.push_str(&format!("{index}: {} bytes at {}, board {}, revision {}\n", tree.size, tree.offset, tree.board, tree.revision));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(trees: &[(u32, u32, u32, &[u8])]) -> Vec<u8> {
        let first = HEADER_LEN + trees.len() * ENTRY_LEN;
        let mut payload = Vec::new();
        let mut entries = Vec::new();
        for (board, revision, _, bytes) in trees {
            entries.push((bytes.len() as u32, (first + payload.len()) as u32, *board, *revision));
            payload.extend_from_slice(bytes);
        }
        let mut out = vec![0u8; first];
        out[..4].copy_from_slice(&TABLE_MAGIC.to_be_bytes());
        out[8..12].copy_from_slice(&(HEADER_LEN as u32).to_be_bytes());
        out[12..16].copy_from_slice(&(ENTRY_LEN as u32).to_be_bytes());
        out[16..20].copy_from_slice(&(trees.len() as u32).to_be_bytes());
        out[20..24].copy_from_slice(&(HEADER_LEN as u32).to_be_bytes());
        for (index, entry) in entries.into_iter().enumerate() {
            let at = HEADER_LEN + index * ENTRY_LEN;
            for (word, value) in [(0, entry.0), (4, entry.1), (8, entry.2), (12, entry.3)] {
                out[at + word..at + word + 4].copy_from_slice(&value.to_be_bytes());
            }
        }
        out.extend_from_slice(&payload);
        let total = out.len() as u32;
        out[4..8].copy_from_slice(&total.to_be_bytes());
        out
    }

    #[test]
    fn a_tables_trees_come_out_in_the_order_they_are_in() {
        let bytes = table(&[(0, 0, 0, b"\xd0\x0d\xfe\xedfirst"), (3, 0, 0, b"\xd0\x0d\xfe\xedthird")]);
        let read = Table::parse(&bytes).unwrap();
        assert!(read.holds_trees());
        assert_eq!(read.trees.len(), 2);
        assert_eq!(read.tree(1).unwrap(), b"\xd0\x0d\xfe\xedthird");
        assert_eq!(read.trees[1].board, 3);
        assert!(read.only().is_err(), "two trees are not the one a vendor_boot holds");
    }

    #[test]
    fn a_tree_on_its_own_is_a_table_of_one() {
        let bytes = b"\xd0\x0d\xfe\xedon its own";
        let read = Table::parse(bytes).unwrap();
        assert_eq!(read.trees.len(), 1);
        assert_eq!(read.only().unwrap(), bytes);
    }

    #[test]
    fn a_tree_past_the_end_of_what_was_read_is_refused() {
        let mut bytes = table(&[(0, 0, 0, b"\xd0\x0d\xfe\xedone")]);
        bytes.truncate(bytes.len() - 1);
        assert!(Table::parse(&bytes).is_err());
    }

    #[test]
    fn what_is_neither_a_table_nor_a_tree_is_refused() {
        assert!(Table::parse(b"not a device tree at all").is_err());
    }
}
