//! The gateway's telemetry store: the outbox's records in SQLite, kept
//! through a crash or `kill -9` until the host acknowledges them. It's
//! designed to keep them through a power cut too, since each record is synced
//! to disk before `push` returns, but that hasn't been tested yet.
//!
//! One file holds the records, the ID of their stream, the last sequence
//! number used, and how many samples the stream has lost. The stream ID is
//! chosen when the file is made and stays with it, so after a restart the
//! records carry on under the same stream, and the host can tell which ones
//! it already has. A new file starts a new stream.
//!
//! Each record is its own transaction, and `push` returns only once it's on
//! disk: WAL mode, with `synchronous=FULL`. An acknowledgment deletes
//! everything it covers with one statement. The file stays locked while the
//! gateway has it open, so a second gateway can't share it.

use std::fmt;
use std::path::Path;
use std::time::Duration;

use governor_core::outbox::{Record, Storage};
use governor_uplink::Sample;
use rusqlite::{Connection, OptionalExtension, params};

/// The layout's version, kept in the file's `user_version`. A file from
/// layout 1 or 2 is brought up to this one when it's opened; a file with any
/// other version is refused rather than misread.
pub const VERSION: i32 = 3;

const SCHEMA: &str = "
    CREATE TABLE stream (
        id INTEGER NOT NULL,
        -- 0 until the first record. Kept here and not worked out from the
        -- records, so it outlasts them.
        last_sequence INTEGER NOT NULL,
        -- Samples the stream has lost: refused by the store, or never handed
        -- to it. Layout 2 added it.
        lost INTEGER NOT NULL DEFAULT 0
    ) STRICT;
    CREATE TABLE samples (
        sequence INTEGER PRIMARY KEY,
        time_ms INTEGER NOT NULL,
        output_w INTEGER NOT NULL,
        soc_permille INTEGER NOT NULL,
        lease_w INTEGER,
        -- The reactive output and the lease's reactive setpoint. Layout 3
        -- added them, last, where ALTER TABLE puts them.
        output_var INTEGER NOT NULL DEFAULT 0,
        lease_var INTEGER
    ) STRICT;
";

/// Brings a layout 2 file to layout 3. Every lease before layout 3 was
/// 0 var, so a record with a lease gets a lease of 0 var.
const TO_LAYOUT_3: &str = "
    ALTER TABLE samples ADD COLUMN output_var INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE samples ADD COLUMN lease_var INTEGER;
    UPDATE samples SET lease_var = 0 WHERE lease_w IS NOT NULL;
";

#[derive(Debug)]
pub enum Error {
    /// The store holds as many records as it may.
    Full,
    /// The file isn't a store this gateway can read: another program's
    /// database, or a store from a later version.
    NotAStore,
    /// SQLite failed: the disk is full, say, or the file is damaged.
    Sqlite(rusqlite::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Full => f.write_str("the store is full"),
            Error::NotAStore => f.write_str("not a telemetry store this gateway can read"),
            Error::Sqlite(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::Sqlite(e)
    }
}

/// The records of one telemetry stream, in one SQLite file.
pub struct Store {
    db: Connection,
    stream: u64,
    capacity: usize,
    /// Kept in step with the file, so the outbox's questions about it never
    /// touch the disk.
    len: usize,
    last_sequence: Option<u64>,
    /// The stream's loss count as the file had it when it was opened.
    /// `Telemetry` keeps the running count and saves it with `save_lost`.
    lost_at_open: u64,
    /// The earlier layout opening it brought the file up from, if any.
    upgraded_from: Option<i32>,
    /// How long each write blocks the thread first, in tests that need a
    /// slow disk.
    #[cfg(test)]
    slow: Duration,
}

impl Store {
    /// Opens the store at `path`, or makes a new one there. A new store's
    /// stream ID is `new_stream`; an existing one keeps its own. Fails if the
    /// file is something else, or another gateway has it open.
    pub fn open(path: &Path, capacity: usize, new_stream: u64) -> Result<Self, Error> {
        let db = Connection::open(path)?;
        // Nothing else should want the file, so there's no waiting for it.
        db.busy_timeout(Duration::ZERO)?;
        // From its first access, the journal_mode line, the connection holds
        // the file's lock until it closes, so a second gateway on the same
        // file fails as it starts. This also keeps WAL's index in RAM, so
        // there's no -shm file.
        db.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "FULL")?;
        Self::load(db, capacity, new_stream)
    }

    /// A store in RAM, for tests.
    #[cfg(test)]
    pub fn in_memory(capacity: usize, new_stream: u64) -> Self {
        let db = Connection::open_in_memory().expect("an in-memory database");
        Self::load(db, capacity, new_stream).expect("a new store")
    }

    /// Makes the tables if the file is new, brings a file from an earlier
    /// layout up to date, then reads back what the outbox asks about.
    fn load(mut db: Connection, capacity: usize, new_stream: u64) -> Result<Self, Error> {
        let tx = db.transaction()?;
        let version: i32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
        let upgraded_from = match version {
            0 => {
                // A new file, unless something else already uses it.
                let tables: u64 =
                    tx.query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))?;
                if tables > 0 {
                    return Err(Error::NotAStore);
                }
                tx.execute_batch(SCHEMA)?;
                // SQLite's integers are signed, so the stream ID goes in as
                // its bits, and comes out the same way below.
                tx.execute(
                    "INSERT INTO stream (id, last_sequence) VALUES (?1, 0)",
                    [new_stream.cast_signed()],
                )?;
                tx.pragma_update(None, "user_version", VERSION)?;
                None
            }
            // Each step from an earlier layout, in order. The change commits
            // with the rest of the transaction, or not at all.
            1 | 2 => {
                if version < 2 {
                    // Layout 1 kept no loss count, so the count starts at 0.
                    tx.execute_batch(
                        "ALTER TABLE stream ADD COLUMN lost INTEGER NOT NULL DEFAULT 0",
                    )?;
                }
                tx.execute_batch(TO_LAYOUT_3)?;
                tx.pragma_update(None, "user_version", VERSION)?;
                Some(version)
            }
            VERSION => None,
            _ => return Err(Error::NotAStore),
        };
        let (id, last, lost): (i64, u64, u64) =
            tx.query_row("SELECT id, last_sequence, lost FROM stream", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
        let len = tx.query_row("SELECT count(*) FROM samples", [], |row| row.get(0))?;
        tx.commit()?;
        Ok(Self {
            db,
            stream: id.cast_unsigned(),
            capacity,
            len,
            last_sequence: (last > 0).then_some(last),
            lost_at_open: lost,
            upgraded_from,
            #[cfg(test)]
            slow: Duration::ZERO,
        })
    }

    /// The ID of the stream these records belong to.
    pub fn stream(&self) -> u64 {
        self.stream
    }

    /// The most records the store keeps.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// How many samples the stream had lost when the store was opened.
    pub fn lost_at_open(&self) -> u64 {
        self.lost_at_open
    }

    /// The earlier layout opening the store brought the file up from, if
    /// it was one.
    pub fn upgraded_from(&self) -> Option<i32> {
        self.upgraded_from
    }

    /// Saves the stream's count of lost samples. The count is written
    /// whole, so after a failed write the next one catches up.
    pub fn save_lost(&self, lost: u64) -> Result<(), Error> {
        self.db.execute("UPDATE stream SET lost = ?1", [lost])?;
        Ok(())
    }

    /// The loss count in the file now.
    #[cfg(test)]
    pub fn saved_lost(&self) -> u64 {
        self.db
            .query_row("SELECT lost FROM stream", [], |row| row.get(0))
            .unwrap()
    }

    /// Makes every write fail, as a failing disk would, or stops doing so.
    #[cfg(test)]
    pub fn fail_writes(&self, fail: bool) {
        self.db.pragma_update(None, "query_only", fail).unwrap();
    }

    /// The same database, read back from scratch, as at a restart.
    #[cfg(test)]
    pub fn reopen(self) -> Self {
        Self::load(self.db, self.capacity, 0).unwrap()
    }

    /// Makes every write block the thread for `delay` first, as a slow
    /// disk's flushes would.
    #[cfg(test)]
    pub fn slow_writes(&mut self, delay: Duration) {
        self.slow = delay;
    }
}

impl Storage<Sample> for Store {
    type Error = Error;

    fn push(&mut self, record: Record<Sample>) -> Result<(), Error> {
        if self.len >= self.capacity {
            return Err(Error::Full);
        }
        #[cfg(test)]
        std::thread::sleep(self.slow);
        let Record { sequence, payload } = record;
        let tx = self.db.transaction()?;
        tx.execute(
            "INSERT INTO samples
                 (sequence, time_ms, output_w, soc_permille, lease_w, output_var, lease_var)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                sequence,
                payload.time_ms,
                payload.output_w,
                payload.soc_permille,
                payload.lease_w,
                payload.output_var,
                payload.lease_var,
            ],
        )?;
        tx.execute("UPDATE stream SET last_sequence = ?1", [sequence])?;
        tx.commit()?;
        self.len += 1;
        self.last_sequence = Some(sequence);
        Ok(())
    }

    fn first_after(&self, after: Option<u64>) -> Result<Option<Record<Sample>>, Error> {
        // Sequence numbers start at 1, so "after 0" is from the oldest.
        let record = self
            .db
            .query_row(
                "SELECT sequence, time_ms, output_w, soc_permille, lease_w, output_var, lease_var
                 FROM samples WHERE sequence > ?1 ORDER BY sequence LIMIT 1",
                [after.unwrap_or(0)],
                |row| {
                    Ok(Record {
                        sequence: row.get(0)?,
                        payload: Sample {
                            time_ms: row.get(1)?,
                            output_w: row.get(2)?,
                            output_var: row.get(5)?,
                            soc_permille: row.get(3)?,
                            lease_w: row.get(4)?,
                            lease_var: row.get(6)?,
                        },
                    })
                },
            )
            .optional()?;
        Ok(record)
    }

    fn delete_through(&mut self, through: u64) -> Result<(), Error> {
        #[cfg(test)]
        std::thread::sleep(self.slow);
        let deleted = self
            .db
            .execute("DELETE FROM samples WHERE sequence <= ?1", [through])?;
        self.len = self.len.saturating_sub(deleted);
        Ok(())
    }

    fn len(&self) -> usize {
        self.len
    }

    fn last_sequence(&self) -> Option<u64> {
        self.last_sequence
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use governor_core::outbox::Outbox;
    use governor_core::ring::RingStorage;
    use proptest::prelude::*;
    use proptest::test_runner::FileFailurePersistence;
    use rusqlite::ErrorCode;

    use super::*;

    /// A directory of its own for one test's store, removed afterwards.
    struct Dir(PathBuf);

    impl Dir {
        fn new(test: &str) -> Self {
            let name = format!("governor-store-{}-{test}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }

        fn store(&self) -> PathBuf {
            self.0.join("telemetry.db")
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn sample(output_w: i32) -> Sample {
        Sample {
            time_ms: 1_764_370_000_000,
            output_w,
            output_var: -700,
            soc_permille: 496,
            lease_w: Some(3000),
            lease_var: Some(-1100),
        }
    }

    /// A record as one from before layout 3 reads back: 0 var, with a
    /// lease of 0 var.
    fn old_record(sequence: u64, output_w: i32) -> Record<Sample> {
        Record {
            sequence,
            payload: Sample {
                output_var: 0,
                lease_var: Some(0),
                ..sample(output_w)
            },
        }
    }

    /// The layout version in the store's file.
    fn version(store: &Store) -> i32 {
        store
            .db
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap()
    }

    fn record(sequence: u64, output_w: i32) -> Record<Sample> {
        Record {
            sequence,
            payload: sample(output_w),
        }
    }

    #[test]
    fn a_new_store_is_empty_and_takes_the_new_stream() {
        let dir = Dir::new("new");
        let store = Store::open(&dir.store(), 10, 7).unwrap();
        assert_eq!(store.stream(), 7);
        assert_eq!(store.len(), 0);
        assert_eq!(store.last_sequence(), None);
        assert_eq!(store.lost_at_open(), 0);
        assert_eq!(store.upgraded_from(), None);
        assert_eq!(version(&store), VERSION);
    }

    #[test]
    fn on_disk_it_runs_in_wal_mode_with_full_sync_and_a_lock() {
        let dir = Dir::new("pragmas");
        let store = Store::open(&dir.store(), 10, 7).unwrap();
        let text = |name| {
            store
                .db
                .pragma_query_value(None, name, |row| row.get::<_, String>(0))
                .unwrap()
        };
        assert_eq!(text("journal_mode"), "wal");
        assert_eq!(text("locking_mode"), "exclusive");
        let synchronous: i64 = store
            .db
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .unwrap();
        assert_eq!(synchronous, 2, "FULL");
        assert!(!dir.0.join("telemetry.db-shm").exists());
    }

    #[test]
    fn records_and_their_stream_outlast_a_restart() {
        let dir = Dir::new("restart");
        let mut store = Store::open(&dir.store(), 10, 7).unwrap();
        for (sequence, output_w) in [(1, 1000), (2, 2000), (3, 3000)] {
            store.push(record(sequence, output_w)).unwrap();
        }
        store.delete_through(1).unwrap();
        drop(store);

        // A new store would take stream 8. This one keeps its own.
        let store = Store::open(&dir.store(), 10, 8).unwrap();
        assert_eq!(store.stream(), 7);
        assert_eq!(store.len(), 2);
        assert_eq!(store.last_sequence(), Some(3));
        assert_eq!(store.first_after(None).unwrap(), Some(record(2, 2000)));
    }

    #[test]
    fn the_last_sequence_outlasts_its_record() {
        let dir = Dir::new("emptied");
        let mut store = Store::open(&dir.store(), 10, 7).unwrap();
        store.push(record(1, 1000)).unwrap();
        store.push(record(2, 2000)).unwrap();
        store.delete_through(2).unwrap();
        drop(store);

        let store = Store::open(&dir.store(), 10, 7).unwrap();
        assert_eq!(store.len(), 0);
        assert_eq!(store.last_sequence(), Some(2));
    }

    #[test]
    fn the_loss_count_outlasts_a_restart() {
        let dir = Dir::new("lost");
        let store = Store::open(&dir.store(), 10, 7).unwrap();
        assert_eq!(store.lost_at_open(), 0);
        store.save_lost(3).unwrap();
        drop(store);
        assert_eq!(Store::open(&dir.store(), 10, 7).unwrap().lost_at_open(), 3);
    }

    #[test]
    fn a_layout_1_store_is_brought_up_to_date_and_keeps_its_records() {
        let dir = Dir::new("upgrade");
        // A store as layout 1 left it: no loss count.
        let db = Connection::open(dir.store()).unwrap();
        db.execute_batch(
            "CREATE TABLE stream (id INTEGER NOT NULL, last_sequence INTEGER NOT NULL) STRICT;
             CREATE TABLE samples (
                 sequence INTEGER PRIMARY KEY, time_ms INTEGER NOT NULL,
                 output_w INTEGER NOT NULL, soc_permille INTEGER NOT NULL, lease_w INTEGER
             ) STRICT;
             INSERT INTO stream VALUES (7, 3);
             INSERT INTO samples VALUES (2, 1764370000000, 2000, 496, 3000);
             INSERT INTO samples VALUES (3, 1764370001000, 0, 496, NULL);
             PRAGMA user_version = 1;",
        )
        .unwrap();
        drop(db);

        let mut store = Store::open(&dir.store(), 10, 8).unwrap();
        assert_eq!(store.upgraded_from(), Some(1));
        assert_eq!(store.stream(), 7);
        assert_eq!(store.len(), 2);
        assert_eq!(store.last_sequence(), Some(3));
        assert_eq!(store.lost_at_open(), 0);
        assert_eq!(store.first_after(None).unwrap(), Some(old_record(2, 2000)));
        let unleased = store.first_after(Some(2)).unwrap().unwrap().payload;
        assert_eq!((unleased.lease_w, unleased.lease_var), (None, None));
        // New records keep their vars.
        store.push(record(4, 3000)).unwrap();
        assert_eq!(store.first_after(Some(3)).unwrap(), Some(record(4, 3000)));
        drop(store);

        // The next open finds the current layout.
        let store = Store::open(&dir.store(), 10, 8).unwrap();
        assert_eq!(store.upgraded_from(), None);
        assert_eq!(version(&store), VERSION);
        assert_eq!(store.len(), 3);
    }

    #[test]
    fn a_layout_2_store_is_brought_up_to_date_and_keeps_its_records() {
        let dir = Dir::new("upgrade-2");
        // A store as layout 2 left it: a loss count, and no vars.
        let db = Connection::open(dir.store()).unwrap();
        db.execute_batch(
            "CREATE TABLE stream (
                 id INTEGER NOT NULL, last_sequence INTEGER NOT NULL,
                 lost INTEGER NOT NULL DEFAULT 0
             ) STRICT;
             CREATE TABLE samples (
                 sequence INTEGER PRIMARY KEY, time_ms INTEGER NOT NULL,
                 output_w INTEGER NOT NULL, soc_permille INTEGER NOT NULL, lease_w INTEGER
             ) STRICT;
             INSERT INTO stream VALUES (7, 6, 4);
             INSERT INTO samples VALUES (5, 1764370000000, 1000, 496, 3000);
             INSERT INTO samples VALUES (6, 1764370000000, 2000, 496, 3000);
             PRAGMA user_version = 2;",
        )
        .unwrap();
        drop(db);

        let store = Store::open(&dir.store(), 10, 8).unwrap();
        assert_eq!(store.upgraded_from(), Some(2));
        assert_eq!(store.stream(), 7);
        assert_eq!(store.len(), 2);
        assert_eq!(store.last_sequence(), Some(6));
        assert_eq!(store.lost_at_open(), 4);
        assert_eq!(store.first_after(None).unwrap(), Some(old_record(5, 1000)));
        assert_eq!(
            store.first_after(Some(5)).unwrap(),
            Some(old_record(6, 2000))
        );
        assert_eq!(version(&store), VERSION);
    }

    #[test]
    fn records_come_back_oldest_first_and_whole() {
        let mut store = Store::in_memory(10, 7);
        let no_lease = Record {
            sequence: 2,
            payload: Sample {
                lease_w: None,
                lease_var: None,
                ..sample(0)
            },
        };
        store.push(record(1, 3000)).unwrap();
        store.push(no_lease).unwrap();
        store.push(record(3, -500)).unwrap();
        assert_eq!(store.first_after(None).unwrap(), Some(record(1, 3000)));
        assert_eq!(store.first_after(Some(1)).unwrap(), Some(no_lease));
        assert_eq!(store.first_after(Some(2)).unwrap(), Some(record(3, -500)));
        assert_eq!(store.first_after(Some(3)).unwrap(), None);
    }

    #[test]
    fn a_full_store_refuses_a_record_until_there_is_room() {
        let mut store = Store::in_memory(2, 7);
        store.push(record(1, 1000)).unwrap();
        store.push(record(2, 2000)).unwrap();
        assert!(matches!(store.push(record(3, 3000)), Err(Error::Full)));
        assert_eq!(store.len(), 2);
        assert_eq!(store.last_sequence(), Some(2));
        store.delete_through(1).unwrap();
        store.push(record(3, 3000)).unwrap();
    }

    #[test]
    fn a_failed_write_changes_nothing() {
        let mut store = Store::in_memory(10, 7);
        store.push(record(1, 1000)).unwrap();
        store.fail_writes(true);
        assert!(matches!(store.push(record(2, 2000)), Err(Error::Sqlite(_))));
        assert!(matches!(store.delete_through(1), Err(Error::Sqlite(_))));
        assert_eq!(store.len(), 1);
        assert_eq!(store.last_sequence(), Some(1));

        store.fail_writes(false);
        store.push(record(2, 2000)).unwrap();
        assert_eq!(store.first_after(Some(1)).unwrap(), Some(record(2, 2000)));
    }

    #[test]
    fn a_second_gateway_cant_open_a_store_in_use() {
        let dir = Dir::new("locked");
        let first = Store::open(&dir.store(), 10, 7).unwrap();
        let started = std::time::Instant::now();
        let second = Store::open(&dir.store(), 10, 8);
        assert!(matches!(
            &second,
            Err(Error::Sqlite(e)) if e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
        ));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "without waiting"
        );
        drop(first);
        assert_eq!(Store::open(&dir.store(), 10, 8).unwrap().stream(), 7);
    }

    #[test]
    fn other_databases_are_left_alone() {
        let dir = Dir::new("foreign");
        let db = Connection::open(dir.store()).unwrap();
        db.execute_batch("CREATE TABLE notes (text TEXT)").unwrap();
        drop(db);
        assert!(matches!(
            Store::open(&dir.store(), 10, 7),
            Err(Error::NotAStore)
        ));

        // And a store from a later version of the gateway.
        let later = Dir::new("later");
        drop(Store::open(&later.store(), 10, 7).unwrap());
        let db = Connection::open(later.store()).unwrap();
        db.pragma_update(None, "user_version", VERSION + 1).unwrap();
        drop(db);
        assert!(matches!(
            Store::open(&later.store(), 10, 7),
            Err(Error::NotAStore)
        ));
    }

    #[test]
    fn after_a_restart_the_outbox_carries_on_from_the_file() {
        let dir = Dir::new("outbox");
        let mut outbox = Outbox::new(Store::open(&dir.store(), 10, 7).unwrap(), 8);
        for output_w in [1000, 2000, 3000] {
            outbox.record(sample(output_w)).unwrap();
            outbox.next_to_send().unwrap();
        }
        // The host acknowledges 1 and 2, and the gateway stops before 3's
        // acknowledgment arrives.
        outbox.ack(2).unwrap();
        drop(outbox);

        let mut outbox = Outbox::new(Store::open(&dir.store(), 10, 8).unwrap(), 8);
        assert_eq!(outbox.record(sample(4000)).unwrap(), 4);
        // 3 may have reached the host before the restart, so it goes out as a
        // replay. 4 is new.
        let mut next = || {
            outbox
                .next_to_send()
                .unwrap()
                .map(|out| (out.record.sequence, out.replay))
        };
        assert_eq!(next(), Some((3, true)));
        assert_eq!(next(), Some((4, false)));
        assert_eq!(next(), None);
    }

    /// Something the gateway does to its outbox.
    #[derive(Clone, Debug)]
    enum Event {
        Record(i32),
        Send,
        Ack(u64),
        Reconnect,
        Restart,
    }

    fn event() -> impl Strategy<Value = Event> {
        prop_oneof![
            3 => (-5000..=5000).prop_map(Event::Record),
            3 => Just(Event::Send),
            2 => (0..30u64).prop_map(Event::Ack),
            1 => Just(Event::Reconnect),
            1 => Just(Event::Restart),
        ]
    }

    fn config() -> ProptestConfig {
        ProptestConfig {
            cases: 500,
            failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
                "proptest-regressions",
            ))),
            ..ProptestConfig::default()
        }
    }

    proptest! {
        #![proptest_config(config())]

        /// The same events, into an outbox over the core's ring and one over
        /// this store, small enough to fill: the two give the same answers,
        /// before and after restarts, which read the store back from scratch.
        #[test]
        fn the_store_answers_like_the_ring(events in prop::collection::vec(event(), 1..=100)) {
            const CAPACITY: usize = 8;
            let mut ring = Outbox::new(RingStorage::<Sample, CAPACITY>::new(), 6);
            let mut store = Outbox::new(Store::in_memory(CAPACITY, 7), 6);
            for event in events {
                match event {
                    Event::Record(output_w) => {
                        let ring_number = ring.record(sample(output_w)).ok();
                        prop_assert_eq!(ring_number, store.record(sample(output_w)).ok());
                    }
                    Event::Send => {
                        prop_assert_eq!(ring.next_to_send().unwrap(), store.next_to_send().unwrap());
                    }
                    Event::Ack(through) => {
                        ring.ack(through).unwrap();
                        store.ack(through).unwrap();
                    }
                    Event::Reconnect => {
                        ring.reconnected();
                        store.reconnected();
                    }
                    Event::Restart => {
                        ring = Outbox::new(ring.into_storage(), 6);
                        store = Outbox::new(store.into_storage().reopen(), 6);
                    }
                }
                prop_assert_eq!(ring.pending(), store.pending());
                prop_assert_eq!(ring.dropped(), store.dropped());
            }
        }
    }
}
