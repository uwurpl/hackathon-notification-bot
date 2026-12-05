use std::path::Path;

use anyhow::{Context, Result, ensure};
use chrono::{Months, NaiveDate};
use rusqlite::{Connection, OptionalExtension, params};

use crate::scraper::HackathonInfo;

pub struct Store {
    connection: Connection,
}

pub struct PendingHackathon {
    pub source_url: String,
    pub info: HackathonInfo,
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let connection = Connection::open(path).context("opening SQLite database")?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        connection.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS sources (
                 url TEXT PRIMARY KEY,
                 last_scanned_at TEXT
             );
             CREATE TABLE IF NOT EXISTS hackathons (
                 source_url TEXT NOT NULL REFERENCES sources(url),
                 event_id TEXT NOT NULL,
                 payload TEXT NOT NULL,
                 reported_channel_id TEXT,
                 reported_message_id TEXT,
                 reported_at TEXT,
                 PRIMARY KEY (source_url, event_id)
             );
             CREATE TABLE IF NOT EXISTS settings (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );",
        )?;
        Ok(Self { connection })
    }

    pub fn register_source(&self, url: &str) -> Result<()> {
        self.connection
            .execute("INSERT OR IGNORE INTO sources (url) VALUES (?1)", [url])?;
        Ok(())
    }

    pub fn save_events(&mut self, source_url: &str, events: &[HackathonInfo]) -> Result<()> {
        let transaction = self.connection.transaction()?;
        for event in events {
            transaction.execute(
                "INSERT INTO hackathons (source_url, event_id, payload) VALUES (?1, ?2, ?3)
                 ON CONFLICT (source_url, event_id) DO UPDATE SET payload = excluded.payload",
                params![source_url, event.id, serde_json::to_string(event)?],
            )?;
        }
        transaction.execute(
            "UPDATE sources SET last_scanned_at = CURRENT_TIMESTAMP WHERE url = ?1",
            [source_url],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn pending(&self, today: NaiveDate) -> Result<Vec<PendingHackathon>> {
        let horizon = today
            .checked_add_months(Months::new(3))
            .context("three-month reporting horizon is outside the supported date range")?;
        let mut statement = self.connection.prepare(
            "SELECT source_url, payload FROM hackathons WHERE reported_message_id IS NULL ORDER BY source_url, event_id"
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut pending = Vec::new();
        for row in rows {
            let (source_url, payload) = row?;
            let info: HackathonInfo =
                serde_json::from_str(&payload).context("reading stored hackathon")?;
            if info.end_date.unwrap_or(info.start_date) >= today && info.start_date <= horizon {
                pending.push(PendingHackathon { source_url, info });
            }
        }
        pending.sort_by_key(|event| event.info.start_date);
        Ok(pending)
    }

    pub fn delete_past_events(&self, today: NaiveDate) -> Result<usize> {
        self.connection
            .execute(
                "DELETE FROM hackathons
                 WHERE COALESCE(json_extract(payload, '$.end_date'),
                                json_extract(payload, '$.start_date')) < ?1",
                [today.to_string()],
            )
            .context("deleting finished hackathons")
    }

    pub fn clear_hackathons(&self) -> Result<usize> {
        self.connection
            .execute("DELETE FROM hackathons", [])
            .context("clearing stored hackathons and report history")
    }

    pub fn mark_reported(&self, source: &str, id: &str, channel: u64, message: u64) -> Result<()> {
        let changed = self.connection.execute(
            "UPDATE hackathons SET reported_channel_id = ?3, reported_message_id = ?4,
                 reported_at = CURRENT_TIMESTAMP WHERE source_url = ?1 AND event_id = ?2
                 AND reported_message_id IS NULL",
            params![source, id, channel.to_string(), message.to_string()],
        )?;
        ensure!(changed == 1, "could not record delivery of event {id}");
        Ok(())
    }

    pub fn channel(&self) -> Result<Option<u64>> {
        let value: Option<String> = self
            .connection
            .query_row(
                "SELECT value FROM settings WHERE key = 'report_channel'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        value
            .map(|s| s.parse().context("invalid stored channel ID"))
            .transpose()
    }

    pub fn set_channel(&self, channel: u64) -> Result<()> {
        ensure!(channel > 0, "channel ID must be positive");
        self.connection.execute(
            "INSERT INTO settings (key, value) VALUES ('report_channel', ?1)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [channel.to_string()],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scraper::{NAHACKATHON_URL, parse_nahackathon};

    fn today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 5).unwrap()
    }

    fn event() -> HackathonInfo {
        parse_nahackathon(include_str!("../tests/fixtures/nahackathon.html"), today())
            .unwrap()
            .remove(0)
    }

    #[test]
    fn persists_channel_and_pending_events_across_restarts() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("bot.sqlite3");
        {
            let mut store = Store::open(&path).unwrap();
            assert_eq!(store.channel().unwrap(), None);
            store.set_channel(123456789012345678).unwrap();
            store.register_source(NAHACKATHON_URL).unwrap();
            store
                .save_events(NAHACKATHON_URL, &[event(), event()])
                .unwrap();
        }
        let store = Store::open(path).unwrap();
        assert_eq!(store.channel().unwrap(), Some(123456789012345678));
        let events = store.pending(today()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].source_url, NAHACKATHON_URL);
        assert_eq!(events[0].info, event());
    }

    #[test]
    fn never_requeues_reported_id_when_rescraped_or_restarted() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("bot.sqlite3");
        {
            let mut store = Store::open(&path).unwrap();
            store.register_source(NAHACKATHON_URL).unwrap();
            store.save_events(NAHACKATHON_URL, &[event()]).unwrap();
            store
                .mark_reported(NAHACKATHON_URL, &event().id, 123, 456)
                .unwrap();
        }
        let mut store = Store::open(path).unwrap();
        let mut changed = event();
        changed.name = "Updated name".into();
        store.save_events(NAHACKATHON_URL, &[changed]).unwrap();
        assert!(store.pending(today()).unwrap().is_empty());
    }

    #[test]
    fn keeps_source_ids_independent_and_updates_pending_details() {
        let mut store = Store::open(":memory:").unwrap();
        for source in [NAHACKATHON_URL, "https://other.example/"] {
            store.register_source(source).unwrap();
            store.save_events(source, &[event()]).unwrap();
        }
        let mut changed = event();
        changed.name = "Updated name".into();
        store.save_events(NAHACKATHON_URL, &[changed]).unwrap();
        let events = store.pending(today()).unwrap();
        assert_eq!(events.len(), 2);
        assert!(events.iter().any(|e| e.info.name == "Updated name"));
        assert!(
            store
                .pending(NaiveDate::from_ymd_opt(2026, 12, 6).unwrap())
                .unwrap()
                .is_empty()
        );
    }

    fn dated_event(id: &str, start: &str, end: Option<&str>) -> HackathonInfo {
        let mut info = event();
        info.id = id.to_owned();
        info.start_date = start.parse().unwrap();
        info.end_date = end.map(|value| value.parse().unwrap());
        info
    }

    #[test]
    fn pending_includes_three_month_boundary_and_excludes_later_events() {
        let mut store = Store::open(":memory:").unwrap();
        store.register_source(NAHACKATHON_URL).unwrap();
        store
            .save_events(
                NAHACKATHON_URL,
                &[
                    dated_event("ongoing", "2026-12-04", Some("2026-12-06")),
                    dated_event("today", "2026-12-05", None),
                    dated_event("boundary", "2027-03-05", None),
                    dated_event("too-late", "2027-03-06", None),
                ],
            )
            .unwrap();
        let ids = store
            .pending(today())
            .unwrap()
            .into_iter()
            .map(|event| event.info.id)
            .collect::<Vec<_>>();
        assert_eq!(ids, ["ongoing", "today", "boundary"]);
    }

    #[test]
    fn pending_horizon_uses_calendar_months_and_clamps_to_month_end() {
        let mut store = Store::open(":memory:").unwrap();
        store.register_source(NAHACKATHON_URL).unwrap();
        store
            .save_events(
                NAHACKATHON_URL,
                &[
                    dated_event("boundary", "2027-04-30", None),
                    dated_event("too-late", "2027-05-01", None),
                ],
            )
            .unwrap();
        let pending = store.pending("2027-01-31".parse().unwrap()).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].info.id, "boundary");
    }

    #[test]
    fn deletes_finished_records_including_reported_events_and_preserves_other_data() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("bot.sqlite3");
        {
            let mut store = Store::open(&path).unwrap();
            store.register_source(NAHACKATHON_URL).unwrap();
            store.set_channel(123).unwrap();
            store
                .save_events(
                    NAHACKATHON_URL,
                    &[
                        dated_event("past-pending", "2026-12-03", None),
                        dated_event("past-reported", "2026-12-01", Some("2026-12-04")),
                        dated_event("ongoing", "2026-12-04", Some("2026-12-06")),
                        dated_event("ends-today", "2026-12-04", Some("2026-12-05")),
                        dated_event("today", "2026-12-05", None),
                        dated_event("future", "2027-01-01", None),
                    ],
                )
                .unwrap();
            store
                .mark_reported(NAHACKATHON_URL, "past-reported", 123, 456)
                .unwrap();
            assert_eq!(store.delete_past_events(today()).unwrap(), 2);
            assert_eq!(store.delete_past_events(today()).unwrap(), 0);
        }
        let store = Store::open(path).unwrap();
        let mut query = store
            .connection
            .prepare("SELECT event_id FROM hackathons ORDER BY event_id")
            .unwrap();
        let ids = query
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(ids, ["ends-today", "future", "ongoing", "today"]);
        assert_eq!(store.channel().unwrap(), Some(123));
        let sources: usize = store
            .connection
            .query_row("SELECT count(*) FROM sources", [], |row| row.get(0))
            .unwrap();
        assert_eq!(sources, 1);
    }

    #[test]
    fn clearing_hackathons_persists_and_retains_sources_and_channel() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("bot.sqlite3");
        {
            let mut store = Store::open(&path).unwrap();
            store.register_source(NAHACKATHON_URL).unwrap();
            store.register_source("https://other.example/").unwrap();
            store.set_channel(123).unwrap();
            store.save_events(NAHACKATHON_URL, &[event()]).unwrap();
            store
                .mark_reported(NAHACKATHON_URL, &event().id, 123, 456)
                .unwrap();
            store
                .save_events("https://other.example/", &[event()])
                .unwrap();
            assert_eq!(store.clear_hackathons().unwrap(), 2);
            assert_eq!(store.clear_hackathons().unwrap(), 0);
        }
        let store = Store::open(path).unwrap();
        let remaining: usize = store
            .connection
            .query_row("SELECT count(*) FROM hackathons", [], |row| row.get(0))
            .unwrap();
        assert_eq!(remaining, 0);
        assert!(store.pending(today()).unwrap().is_empty());
        assert_eq!(store.channel().unwrap(), Some(123));
        let mut query = store
            .connection
            .prepare("SELECT url FROM sources ORDER BY url")
            .unwrap();
        let urls = query
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(urls, [NAHACKATHON_URL, "https://other.example/"]);
    }

    #[test]
    fn cleared_reported_event_becomes_pending_when_scraped_again() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("bot.sqlite3");
        {
            let mut store = Store::open(&path).unwrap();
            store.register_source(NAHACKATHON_URL).unwrap();
            store.save_events(NAHACKATHON_URL, &[event()]).unwrap();
            store
                .mark_reported(NAHACKATHON_URL, &event().id, 123, 456)
                .unwrap();
            assert!(store.pending(today()).unwrap().is_empty());
            assert_eq!(store.clear_hackathons().unwrap(), 1);
        }
        let mut store = Store::open(path).unwrap();
        store.save_events(NAHACKATHON_URL, &[event()]).unwrap();
        let pending = store.pending(today()).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].info, event());
    }
}
