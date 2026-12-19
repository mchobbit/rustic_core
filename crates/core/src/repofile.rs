use std::{borrow::Cow, ops::Deref, str::FromStr};

use jiff::{
    Timestamp, Zoned,
    civil::Time,
    fmt::temporal::{DateTimePrinter, Pieces},
    tz::{Offset, TimeZone},
};
use serde::{Deserialize, Deserializer, Serialize, de, de::DeserializeOwned};
use serde_with::{DeserializeAs, SerializeAs};

pub(crate) mod configfile;
pub(crate) mod indexfile;
pub(crate) mod keyfile;
pub(crate) mod packfile;
pub(crate) mod snapshotfile;

/// Marker trait for repository files which are stored as JSON
pub trait RepoFile: Serialize + DeserializeOwned + Sized + Send + Sync + 'static {
    /// The [`FileType`] associated with the repository file
    const TYPE: FileType;
    /// Indicate whether the files are stored encrypted
    const ENCRYPTED: bool = true;
    /// The Id type associated with the repository file
    type Id: RepoId;
}

/// Marker trait for Ids which identify repository files
pub trait RepoId: Deref<Target = Id> + From<Id> + Sized + Copy + Send + Sync + 'static {
    /// The [`FileType`] associated with Id type
    const TYPE: FileType;
}

#[macro_export]
/// Generate newtypes for `Id`s identifying Repository files
macro_rules! impl_repoid {
    ($a:ident, $b: expr) => {
        $crate::define_new_id_struct!($a, concat!("repository file of type", stringify!($b)));
        impl $crate::repofile::RepoId for $a {
            const TYPE: FileType = $b;
        }
    };
}

#[macro_export]
/// Generate newtypes for `Id`s identifying Repository files implementing `RepoFile`
macro_rules! impl_repofile {
    ($a:ident, $b: expr, $c: ty) => {
        $crate::impl_repoid!($a, $b);
        impl RepoFile for $c {
            const TYPE: FileType = $b;
            type Id = $a;
        }
    };
}

/// helper struct for serializing and deserializing
///
/// This is used in order to stay compatible with the restic repository format.
/// It can be directly used via `serde_as` or by using its methods for parsing and printing.
#[derive(Debug, Clone, Copy)]
pub struct RusticTime;

impl RusticTime {
    /// best-effort parsing of a string into a `Zoned`.
    ///
    /// # Errors
    pub fn parse(
        s: &str,
        default_time: Time,
        default_zone: TimeZone,
    ) -> Result<Zoned, jiff::Error> {
        if let Ok(zoned) = Zoned::from_str(s) {
            return Ok(zoned);
        }
        let pieces = Pieces::parse(&s)?;
        let time = pieces.time().unwrap_or(default_time);
        let dt = pieces.date().to_datetime(time);
        let zone = pieces.to_time_zone()?.unwrap_or_else(|| {
            pieces
                .to_numeric_offset()
                .map_or_else(|| default_zone, TimeZone::fixed)
        });
        dt.to_zoned(zone)
    }

    /// Best-effort parsing of a string into a `Zoned`.
    ///
    /// Uses 00:00 if no time is given and the system timezone if no zone is given.
    ///
    /// # Errors
    pub fn parse_system(s: &str) -> Result<Zoned, jiff::Error> {
        Self::parse(s, Time::MIN, TimeZone::system())
    }

    /// Best-effort parsing of a string into a `Zoned`.
    ///
    /// Uses 00:00 if no time is given and UTC if no zone is given.
    ///
    /// # Errors
    pub fn parse_utc(s: &str) -> Result<Zoned, jiff::Error> {
        Self::parse(s, Time::MIN, TimeZone::UTC)
    }

    /// Display a `Zoned` in a restic-compatible way, i.e. with offset, but without timezone
    #[must_use]
    pub fn to_string(source: &Zoned) -> String {
        DateTimePrinter::new().timestamp_with_offset_to_string(&source.timestamp(), source.offset())
    }
}

impl SerializeAs<Zoned> for RusticTime {
    fn serialize_as<S>(source: &Zoned, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.collect_str(&Self::to_string(source))
    }
}

impl<'de> DeserializeAs<'de, Zoned> for RusticTime {
    fn deserialize_as<D>(deserializer: D) -> Result<Zoned, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = <Cow<'de, str>>::deserialize(deserializer)?;
        Self::parse_utc(&s).map_err(de::Error::custom)
    }
}

impl SerializeAs<Timestamp> for RusticTime {
    fn serialize_as<S>(source: &Timestamp, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let offset = TimeZone::system().to_offset(*source);
        serializer.collect_str(&timestamp_to_string(*source, offset))
    }
}

/// BackOtter: a node's time `ts` at `offset`, as restic writes it (Go's
/// RFC 3339 with nanoseconds): with `Z` for a zero offset, not `+00:00`.
/// Either form is read; only the trees' bytes, and so their ids, differ.
/// In UTC too where the offset has seconds (a zone's local mean time,
/// before it took a standard time: Paris +00:09:21 until 1911, Monrovia
/// -00:44:30 until 1972): RFC 3339 has no place for them, so the time
/// would be read back wrong by up to half a minute.
fn timestamp_to_string(ts: Timestamp, offset: Offset) -> String {
    if offset == Offset::UTC || offset.seconds() % 60 != 0 {
        ts.to_string()
    } else {
        ts.display_with_offset(offset).to_string()
    }
}

impl<'de> DeserializeAs<'de, Timestamp> for RusticTime {
    fn deserialize_as<D>(deserializer: D) -> Result<Timestamp, D::Error>
    where
        D: Deserializer<'de>,
    {
        Timestamp::deserialize(deserializer)
    }
}

/// BackOtter: a node's time (mtime, atime, ctime), written as [`RusticTime`]
/// writes it. Read as it reads it, except a time past the latest instant
/// jiff holds (9999-12-30T22:00:00Z), which restic writes (it clamps only
/// years above 9999: a "never" mtime of 9999-12-31, say): warned about and
/// left unset, so that one such time doesn't make its whole tree, and every
/// file in it, unreadable. What isn't a time at all is still an error.
#[derive(Debug, Clone, Copy)]
pub(crate) struct NodeTime;

impl SerializeAs<Option<Timestamp>> for NodeTime {
    fn serialize_as<S>(source: &Option<Timestamp>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        <Option<RusticTime> as SerializeAs<Option<Timestamp>>>::serialize_as(source, serializer)
    }
}

impl<'de> DeserializeAs<'de, Option<Timestamp>> for NodeTime {
    fn deserialize_as<D>(deserializer: D) -> Result<Option<Timestamp>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let Some(s) = <Option<Cow<'de, str>>>::deserialize(deserializer)? else {
            return Ok(None);
        };
        match Timestamp::from_str(&s) {
            Ok(ts) => Ok(Some(ts)),
            // A date and time that parse, at an instant jiff can't hold.
            Err(err) if Pieces::parse(s.as_ref()).is_ok() => {
                log::warn!("time {s} out of range, left unset: {err}");
                Ok(None)
            }
            Err(err) => Err(de::Error::custom(err)),
        }
    }
}

// Part of public API
use crate::Id;

pub use {
    crate::{
        backend::{
            ALL_FILE_TYPES, FileType,
            node::{Metadata, Node, NodeType},
        },
        blob::{ALL_BLOB_TYPES, BlobType, tree::Tree},
    },
    configfile::{Chunker, ConfigFile},
    indexfile::{IndexBlob, IndexFile, IndexId, IndexPack},
    keyfile::{KeyFile, KeyId, MasterKey},
    packfile::{HeaderEntry, PackHeader, PackHeaderLength, PackHeaderRef, PackId},
    snapshotfile::{
        DeleteOption, PathList, SnapshotFile, SnapshotId, SnapshotModification, SnapshotSummary,
        StringList,
    },
};

#[cfg(test)]
mod tests {
    use jiff::tz::offset;

    use super::*;

    #[test]
    fn node_times_as_restic_writes_them() {
        // BackOtter: Go writes "Z" for a zero offset, and trims trailing
        // zeros of the nanoseconds.
        let ts = Timestamp::new(1_000_000_000, 123_456_789).unwrap();
        assert_eq!(
            timestamp_to_string(ts, Offset::UTC),
            "2001-09-09T01:46:40.123456789Z"
        );
        let ts = Timestamp::new(1_000_000_000, 0).unwrap();
        assert_eq!(timestamp_to_string(ts, Offset::UTC), "2001-09-09T01:46:40Z");
        let ts = Timestamp::new(1_000_000_000, 500_000_000).unwrap();
        assert_eq!(
            timestamp_to_string(ts, offset(2)),
            "2001-09-09T03:46:40.5+02:00"
        );
        for s in ["2001-09-09T01:46:40.5Z", "2001-09-09T01:46:40.5+00:00"] {
            assert_eq!(s.parse::<Timestamp>().unwrap(), ts);
        }
    }

    #[test]
    fn node_times_at_offsets_with_seconds() {
        // BackOtter: an offset RFC 3339 can't hold gives the time in UTC,
        // which reads back as it was: Europe/Paris in 1850 (+00:09:21 gave
        // "1850-06-01T12:09:21+00:09", read back 21 s late), Africa/Monrovia
        // at the epoch (-00:44:30).
        let paris = Offset::from_seconds(9 * 60 + 21).unwrap();
        let ts: Timestamp = "1850-06-01T12:00:00Z".parse().unwrap();
        assert_eq!(timestamp_to_string(ts, paris), "1850-06-01T12:00:00Z");
        let monrovia = Offset::from_seconds(-(44 * 60 + 30)).unwrap();
        let epoch1 = Timestamp::new(1, 0).unwrap();
        assert_eq!(
            timestamp_to_string(epoch1, monrovia),
            "1970-01-01T00:00:01Z"
        );
        // Whole minutes keep their offset, as restic writes them.
        let kolkata = Offset::from_seconds(5 * 3600 + 30 * 60).unwrap();
        assert_eq!(
            timestamp_to_string(epoch1, kolkata),
            "1970-01-01T05:30:01+05:30"
        );
        // Whatever the offset, the string is the time.
        let nanos: Timestamp = "1850-06-01T12:00:00.123456789Z".parse().unwrap();
        for seconds in [
            0, 1, 29, 30, 59, 60, 561, -2670, 3600, 19_270, -86_399, 93_599,
        ] {
            let offset = Offset::from_seconds(seconds).unwrap();
            for ts in [ts, epoch1, nanos] {
                let s = timestamp_to_string(ts, offset);
                assert_eq!(s.parse::<Timestamp>().unwrap(), ts, "{s} at {seconds}");
            }
        }
    }
}
