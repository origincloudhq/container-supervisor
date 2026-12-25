//! Where the reading is, on disk.

use std::fs;
use std::io;
use std::path::Path;

/// A place in the journal: the last entry that is done with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Position {
    /// journald's cursor of that entry; empty before the first entry.
    pub cursor: String,
    /// The journal's sequence: numbers of two sequences don't compare.
    pub sequence: String,
    /// The entry's number in it. It has no gaps unless entries are lost.
    pub seqnum: u64,
}

impl Position {
    /// Reads the position saved at `path`; `None` without a usable one.
    pub(crate) fn load(path: &Path) -> Option<Position> {
        let text = fs::read_to_string(path).ok()?;
        let mut lines = text.lines();
        let position = Position {
            cursor: lines.next()?.to_string(),
            sequence: lines.next()?.to_string(),
            seqnum: lines.next()?.parse().ok()?,
        };
        (!position.sequence.is_empty()).then_some(position)
    }

    /// Saves the position, whole or not at all.
    pub(crate) fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let new = path.with_extension("new");
        fs::write(
            &new,
            format!("{}\n{}\n{}\n", self.cursor, self.sequence, self.seqnum),
        )?;
        fs::rename(new, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_position_is_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/position");
        assert_eq!(Position::load(&path), None);
        for cursor in ["", "s=abc;i=1f"] {
            let position = Position {
                cursor: cursor.into(),
                sequence: "abc".into(),
                seqnum: 31,
            };
            position.save(&path).unwrap();
            assert_eq!(Position::load(&path), Some(position));
        }
        fs::write(&path, "garbage").unwrap();
        assert_eq!(Position::load(&path), None);
    }
}
