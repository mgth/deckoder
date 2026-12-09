//! Key positions and rectangular zones.
//!
//! In profile files a position is written `"row,col"`, 1-based, like Automation did
//! (`"1,1"` is the top-left key). Internally rows and columns are 0-based.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A key position on the deck, 0-based.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Pos {
    pub row: u8,
    pub col: u8,
}

impl Pos {
    pub const fn new(row: u8, col: u8) -> Self {
        Self { row, col }
    }

    /// Index of the key in row-major order on a deck with `cols` columns.
    pub fn index(self, cols: u8) -> usize {
        self.row as usize * cols as usize + self.col as usize
    }

    /// Inverse of [`Pos::index`].
    pub fn from_index(index: usize, cols: u8) -> Self {
        let cols = cols.max(1) as usize;
        Self::new((index / cols) as u8, (index % cols) as u8)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("position invalide « {0} » : attendu « ligne,colonne », numérotées à partir de 1")]
pub struct ParsePosError(String);

impl FromStr for Pos {
    type Err = ParsePosError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let err = || ParsePosError(s.to_owned());
        let (r, c) = s.split_once(',').ok_or_else(err)?;
        let r: u8 = r.trim().parse().map_err(|_| err())?;
        let c: u8 = c.trim().parse().map_err(|_| err())?;
        if r == 0 || c == 0 {
            return Err(err());
        }
        Ok(Self::new(r - 1, c - 1))
    }
}

impl fmt::Display for Pos {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{},{}", self.row + 1, self.col + 1)
    }
}

impl Serialize for Pos {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Pos {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// A rectangle of keys, inclusive. Written `"1,1-3,8"`, or `"2,4"` for a single key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Zone {
    pub from: Pos,
    pub to: Pos,
}

impl Zone {
    pub fn new(a: Pos, b: Pos) -> Self {
        Self {
            from: Pos::new(a.row.min(b.row), a.col.min(b.col)),
            to: Pos::new(a.row.max(b.row), a.col.max(b.col)),
        }
    }

    pub fn contains(&self, p: Pos) -> bool {
        (self.from.row..=self.to.row).contains(&p.row)
            && (self.from.col..=self.to.col).contains(&p.col)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("zone invalide « {0} » : attendu « l1,c1-l2,c2 » ou « l,c »")]
pub struct ParseZoneError(String);

impl FromStr for Zone {
    type Err = ParseZoneError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let err = |_| ParseZoneError(s.to_owned());
        match s.split_once('-') {
            Some((a, b)) => Ok(Zone::new(a.parse().map_err(err)?, b.parse().map_err(err)?)),
            None => {
                let p: Pos = s.parse().map_err(err)?;
                Ok(Zone::new(p, p))
            }
        }
    }
}

impl fmt::Display for Zone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.from == self.to {
            write!(f, "{}", self.from)
        } else {
            write!(f, "{}-{}", self.from, self.to)
        }
    }
}

impl Serialize for Zone {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Zone {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pos_roundtrip_is_one_based() {
        let p: Pos = "1,1".parse().unwrap();
        assert_eq!(p, Pos::new(0, 0));
        let p: Pos = " 4 , 8 ".parse().unwrap();
        assert_eq!(p, Pos::new(3, 7));
        assert_eq!(p.to_string(), "4,8");
        assert!("0,1".parse::<Pos>().is_err());
        assert!("1".parse::<Pos>().is_err());
    }

    #[test]
    fn index_is_row_major() {
        assert_eq!(Pos::new(1, 2).index(8), 10);
        assert_eq!(Pos::from_index(10, 8), Pos::new(1, 2));
    }

    #[test]
    fn zone_parses_and_normalises() {
        let z: Zone = "3,8-1,1".parse().unwrap();
        assert_eq!(z.from, Pos::new(0, 0));
        assert_eq!(z.to, Pos::new(2, 7));
        assert!(z.contains(Pos::new(2, 7)));
        assert!(!z.contains(Pos::new(3, 0)));
        let single: Zone = "2,4".parse().unwrap();
        assert!(single.contains(Pos::new(1, 3)));
        assert_eq!(single.to_string(), "2,4");
    }
}
