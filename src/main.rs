mod commands;
mod johnny;
mod scraper;
mod storage;

use std::{sync::Arc, time::Duration};

use anyhow::{Context as _, Result, bail, ensure};
use chrono::NaiveDate;
use commands::{Command, HELP, parse_command};
use scraper::Scraper;
use serenity::all::{
    Channel, ChannelId, ChannelType, Context, CreateAllowedMentions, CreateMessage, EventHandler,
    GatewayIntents, Http, Message, Ready, UserId,
};
use serenity::{Client, async_trait};
use storage::Store;
use tokio::sync::{Mutex, Notify, mpsc, oneshot};

const SCAN_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
type SharedStore = Arc<Mutex<Store>>;

enum WorkerCommand {
    Scan,
    ClearDb {
        reply: oneshot::Sender<Result<usize>>,
    },
}

fn discord_message(content: &str) -> CreateMessage {
    CreateMessage::new().content(content).allowed_mentions(
        CreateAllowedMentions::new()
            .all_users(false)
            .all_roles(false)
            .everyone(false)
            .replied_user(false),
    )
}

fn johnny_message(now: chrono::DateTime<chrono::Utc>, end: NaiveDate) -> String {
    johnny::format_countdown(
        now.with_timezone(&chrono_tz::Europe::Warsaw).date_naive(),
        end,
    )
}

fn johnny_discord_message(content: &str, target: Option<UserId>) -> CreateMessage {
    let Some(target) = target else {
        return discord_message(content);
    };
    let content = content.replacen("@math_mate", &format!("<@{}>", target.get()), 1);
    discord_message(&content).allowed_mentions(
        CreateAllowedMentions::new()
            .all_users(false)
            .all_roles(false)
            .everyone(false)
            .replied_user(false)
            .users([target]),
    )
}

#[async_trait]
trait Reporter: Send + Sync {
    async fn send(&self, channel: u64, content: &str) -> Result<u64>;
}

struct DiscordReporter(Arc<Http>);

#[async_trait]
impl Reporter for DiscordReporter {
    async fn send(&self, channel: u64, content: &str) -> Result<u64> {
        let message = ChannelId::new(channel)
            .send_message(&self.0, discord_message(content))
            .await?;
        Ok(message.id.get())
    }
}

async fn scan_sources(
    scrapers: &[Box<dyn Scraper>],
    store: &SharedStore,
    today: NaiveDate,
) -> Result<()> {
    let deleted = store.lock().await.delete_past_events(today)?;
    if deleted > 0 {
        println!("Deleted {deleted} finished hackathons from storage");
    }
    for scraper in scrapers {
        let source = scraper.source_url();
        store.lock().await.register_source(source)?;
        match scraper.scrape().await {
            Ok(events) => {
                store.lock().await.save_events(source, &events)?;
                println!(
                    "Scanned {source}: {} valid upcoming hackathons",
                    events.len()
                );
            }
            Err(error) => eprintln!("Failed to scan {source}: {error:#}"),
        }
    }
    Ok(())
}

async fn report_pending(
    store: &SharedStore,
    reporter: &impl Reporter,
    today: NaiveDate,
) -> Result<()> {
    let pending = {
        let store = store.lock().await;
        if store.channel()?.is_none() {
            return Ok(());
        }
        store.pending(today)?
    };
    for event in pending {
        // Read the latest channel setting; never hold the database lock over HTTP.
        let Some(channel) = store.lock().await.channel()? else {
            break;
        };
        let content = match event.info.format_message() {
            Ok(content) => content,
            Err(error) => {
                eprintln!("Cannot format event {}: {error:#}", event.info.id);
                continue;
            }
        };
        match reporter.send(channel, &content).await {
            Ok(message) => {
                store
                    .lock()
                    .await
                    .mark_reported(&event.source_url, &event.info.id, channel, message)
                    .context("Discord accepted a report but SQLite could not record it")?;
                println!("Reported {} to channel {channel}", event.info.name);
            }
            Err(error) => eprintln!(
                "Failed to report {}: {error:#}; keeping it pending",
                event.info.id
            ),
        }
    }
    Ok(())
}

async fn run_worker(
    scrapers: Vec<Box<dyn Scraper>>,
    store: SharedStore,
    reporter: impl Reporter,
    flush: Arc<Notify>,
    shutdown: Arc<Notify>,
    mut commands: mpsc::Receiver<WorkerCommand>,
) {
    let mut interval = tokio::time::interval(SCAN_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let should_scan = tokio::select! {
            biased;
            _ = shutdown.notified() => break,
            _ = interval.tick() => true,
            Some(command) = commands.recv() => match command {
                WorkerCommand::Scan => true,
                WorkerCommand::ClearDb { reply } => {
                    let result = store.lock().await.clear_hackathons();
                    let _ = reply.send(result);
                    continue;
                }
            },
            _ = flush.notified() => false,
        };
        if should_scan
            && let Err(error) =
                scan_sources(&scrapers, &store, chrono::Utc::now().date_naive()).await
        {
            eprintln!("Scan failed: {error:#}");
        }
        if let Err(error) = report_pending(&store, &reporter, chrono::Utc::now().date_naive()).await
        {
            eprintln!("Reporting failed: {error:#}");
        }
    }
}

struct Handler {
    store: SharedStore,
    flush: Arc<Notify>,
    commands: mpsc::Sender<WorkerCommand>,
    calendar: johnny::UwrCalendar,
}

impl Handler {
    async fn johnny(&self, ctx: &Context, msg: &Message) -> Result<(String, UserId)> {
        let guild = msg.guild_id.context("Użyj !johnny na serwerze Discord.")?;
        let members = guild
            .search_members(&ctx.http, "math_mate", Some(1000))
            .await
            .context("Nie udało się odnaleźć użytkownika @math_mate.")?;
        let target = members
            .into_iter()
            .find(|member| member.user.name == "math_mate" && !member.user.bot)
            .context("Nie znaleziono użytkownika @math_mate na tym serwerze.")?
            .user
            .id;
        let end = self
            .calendar
            .semester_end()
            .await
            .context("Nie udało się sprawdzić daty końca semestru na stronie UWr.")?;
        Ok((johnny_message(chrono::Utc::now(), end), target))
    }

    async fn clear_db(&self) -> Result<String> {
        let (reply, result) = oneshot::channel();
        self.commands
            .send(WorkerCommand::ClearDb { reply })
            .await
            .map_err(|_| anyhow::anyhow!("scan worker is unavailable"))?;
        let removed = result
            .await
            .context("scan worker stopped before clearing the database")??;
        Ok(format!(
            "Cleared {removed} stored hackathons and their report history. Channel settings were kept. Use !scan to fetch and report them again."
        ))
    }

    async fn set_channel(&self, ctx: &Context, msg: &Message, id: u64) -> Result<String> {
        let guild_id = msg
            .guild_id
            .context("Use !channel in the destination server.")?;
        let Channel::Guild(channel) = ChannelId::new(id)
            .to_channel(&ctx.http)
            .await
            .context("Cannot access that channel. Check its ID and the bot's permissions.")?
        else {
            bail!("Choose a text channel in this server.");
        };
        ensure!(
            channel.guild_id == guild_id,
            "Choose a channel in this server."
        );
        ensure!(
            matches!(
                channel.kind,
                ChannelType::Text
                    | ChannelType::News
                    | ChannelType::NewsThread
                    | ChannelType::PublicThread
                    | ChannelType::PrivateThread
            ),
            "Choose a text channel or a message thread."
        );
        self.store.lock().await.set_channel(id)?;
        self.flush.notify_one();
        Ok(format!(
            "Hackathon reports will be sent to <#{id}>. Pending hackathons will be delivered now."
        ))
    }
}

#[async_trait]
impl EventHandler for Handler {
    async fn message(&self, ctx: Context, msg: Message) {
        let Some(command) = parse_command(&msg.author.name, msg.author.bot, &msg.content) else {
            return;
        };
        let mut mention_target = None;
        let response = match command {
            Command::Help => HELP.to_owned(),
            Command::Johnny => match self.johnny(&ctx, &msg).await {
                Ok((content, target)) => {
                    mention_target = Some(target);
                    content
                }
                Err(error) => {
                    eprintln!("Failed to prepare Johnny reminder: {error:#}");
                    format!("{error} Spróbuj ponownie później.")
                }
            },
            Command::Scan => match self.commands.send(WorkerCommand::Scan).await {
                Ok(()) => "Scan queued. It will run as soon as the worker is free; the daily schedule is unchanged.".into(),
                Err(_) => "Could not queue a scan: the scan worker is unavailable.".into(),
            },
            Command::ClearDb => match self.clear_db().await {
                Ok(response) => response,
                Err(error) => {
                    eprintln!("Failed to clear hackathons: {error:#}");
                    format!("Could not clear the database: {error}")
                }
            },
            Command::SetChannel(id) => match self.set_channel(&ctx, &msg, id).await {
                Ok(response) => response,
                Err(error) => {
                    eprintln!("Failed to select report channel: {error:#}");
                    format!("Could not set the reporting channel: {error}")
                }
            },
            Command::InvalidChannel => "Usage: !channel <#channel or channel ID>".into(),
            Command::Unknown => "Unknown command. Use !help for available commands.".into(),
        };
        if let Err(error) = msg
            .channel_id
            .send_message(&ctx.http, johnny_discord_message(&response, mention_target))
            .await
        {
            eprintln!("Failed to respond to command: {error}");
        }
    }

    async fn ready(&self, _ctx: Context, ready: Ready) {
        println!("{} is connected!", ready.user.name);
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let token = std::env::var("DISCORD_TOKEN")
        .context("Set the DISCORD_TOKEN environment variable to your bot token")?;
    let database_path =
        std::env::var("DATABASE_PATH").unwrap_or_else(|_| "hackathons.sqlite3".into());
    let store = Arc::new(Mutex::new(Store::open(database_path)?));
    let flush = Arc::new(Notify::new());
    let (commands, command_receiver) = mpsc::channel(32);
    let scrapers = scraper::registered_scrapers()?;
    let intents = GatewayIntents::GUILD_MESSAGES
        | GatewayIntents::DIRECT_MESSAGES
        | GatewayIntents::MESSAGE_CONTENT;
    let mut client = Client::builder(token, intents)
        .event_handler(Handler {
            store: store.clone(),
            flush: flush.clone(),
            commands,
            calendar: johnny::UwrCalendar::new()?,
        })
        .await?;
    // One worker per process; reconnecting the gateway cannot create extra scans.
    let shutdown = Arc::new(Notify::new());
    let worker = tokio::spawn(run_worker(
        scrapers,
        store,
        DiscordReporter(client.http.clone()),
        flush,
        shutdown.clone(),
        command_receiver,
    ));
    let shard_manager = client.shard_manager.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            shard_manager.shutdown_all().await;
        }
    });
    let result = client.start().await;
    // Let an active send and its SQLite update finish before stopping the worker.
    shutdown.notify_one();
    worker.await.context("scan worker stopped unexpectedly")?;
    result.context("Discord client stopped")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scraper::{HackathonInfo, NAHACKATHON_URL, parse_nahackathon};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 5).unwrap()
    }

    fn events() -> Vec<HackathonInfo> {
        parse_nahackathon(include_str!("../tests/fixtures/nahackathon.html"), today()).unwrap()
    }

    #[test]
    fn johnny_countdown_uses_the_polish_day_before_utc_midnight() {
        let now = "2027-02-21T23:30:00Z".parse().unwrap();
        let end = "2027-02-23".parse().unwrap();
        assert_eq!(
            johnny_message(now, end),
            "@math_mate Johnny rusz pizde z inżynierką bo zostało ci 1 dzień do końca semestru."
        );
    }

    #[test]
    fn johnny_message_only_allows_the_resolved_user_to_be_mentioned() {
        let content =
            "@math_mate Johnny rusz pizde z inżynierką bo zostało ci 1 dzień do końca semestru.";
        let payload =
            serde_json::to_value(johnny_discord_message(content, Some(UserId::new(42)))).unwrap();
        assert_eq!(
            payload["content"],
            "<@42> Johnny rusz pizde z inżynierką bo zostało ci 1 dzień do końca semestru."
        );
        assert_eq!(payload["allowed_mentions"]["parse"], serde_json::json!([]));
        assert_eq!(
            payload["allowed_mentions"]["users"],
            serde_json::json!(["42"])
        );
        assert_eq!(payload["allowed_mentions"]["replied_user"], false);
    }

    #[test]
    fn johnny_message_keeps_literal_text_when_no_user_is_resolved() {
        let payload =
            serde_json::to_value(johnny_discord_message("@math_mate Johnny", None)).unwrap();
        assert_eq!(payload["content"], "@math_mate Johnny");
        assert_eq!(payload["allowed_mentions"]["parse"], serde_json::json!([]));
    }

    struct FakeScraper {
        url: &'static str,
        events: Vec<HackathonInfo>,
        calls: Arc<AtomicUsize>,
        fails: bool,
        new_id_each_scan: bool,
    }

    impl FakeScraper {
        fn new() -> Self {
            Self {
                url: NAHACKATHON_URL,
                events: events(),
                calls: Arc::new(AtomicUsize::new(0)),
                fails: false,
                new_id_each_scan: false,
            }
        }
    }

    #[async_trait]
    impl Scraper for FakeScraper {
        fn source_url(&self) -> &str {
            self.url
        }
        async fn scrape(&self) -> Result<Vec<HackathonInfo>> {
            let count = self.calls.fetch_add(1, Ordering::SeqCst);
            ensure!(!self.fails, "source unavailable");
            let mut events = self.events.clone();
            if self.new_id_each_scan {
                for event in &mut events {
                    event.id = format!("{}-{count}", event.id);
                    event.start_date = chrono::Utc::now().date_naive();
                    event.end_date = None;
                }
            }
            Ok(events)
        }
    }

    #[derive(Clone, Default)]
    struct FakeReporter {
        messages: Arc<Mutex<Vec<(u64, String)>>>,
        fails: Arc<AtomicBool>,
    }

    #[async_trait]
    impl Reporter for FakeReporter {
        async fn send(&self, channel: u64, content: &str) -> Result<u64> {
            ensure!(!self.fails.load(Ordering::SeqCst), "Discord unavailable");
            let mut messages = self.messages.lock().await;
            messages.push((channel, content.to_owned()));
            Ok(messages.len() as u64)
        }
    }

    fn memory_store() -> SharedStore {
        Arc::new(Mutex::new(Store::open(":memory:").unwrap()))
    }

    #[tokio::test]
    async fn scan_reports_each_event_once_even_after_restart_and_rescrape() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("bot.sqlite3");
        let reporter = FakeReporter::default();
        {
            let store = Arc::new(Mutex::new(Store::open(&path).unwrap()));
            store.lock().await.set_channel(123).unwrap();
            scan_sources(&[Box::new(FakeScraper::new())], &store, today())
                .await
                .unwrap();
            report_pending(&store, &reporter, today()).await.unwrap();
        }
        let reopened = Arc::new(Mutex::new(Store::open(path).unwrap()));
        scan_sources(&[Box::new(FakeScraper::new())], &reopened, today())
            .await
            .unwrap();
        report_pending(&reopened, &reporter, today()).await.unwrap();
        let messages = reporter.messages.lock().await;
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0], (123, events()[0].format_message().unwrap()));
        assert_eq!(messages[1], (123, events()[1].format_message().unwrap()));
    }

    #[tokio::test]
    async fn retains_pending_events_without_channel_and_retries_failed_sends() {
        let store = memory_store();
        let reporter = FakeReporter::default();
        scan_sources(&[Box::new(FakeScraper::new())], &store, today())
            .await
            .unwrap();
        report_pending(&store, &reporter, today()).await.unwrap();
        assert!(reporter.messages.lock().await.is_empty());
        assert_eq!(store.lock().await.pending(today()).unwrap().len(), 2);
        store.lock().await.set_channel(456).unwrap();
        reporter.fails.store(true, Ordering::SeqCst);
        report_pending(&store, &reporter, today()).await.unwrap();
        assert_eq!(store.lock().await.pending(today()).unwrap().len(), 2);
        reporter.fails.store(false, Ordering::SeqCst);
        report_pending(&store, &reporter, today()).await.unwrap();
        assert_eq!(reporter.messages.lock().await.len(), 2);
        assert!(store.lock().await.pending(today()).unwrap().is_empty());
        store.lock().await.set_channel(789).unwrap();
        report_pending(&store, &reporter, today()).await.unwrap();
        assert_eq!(reporter.messages.lock().await.len(), 2);
    }

    #[tokio::test]
    async fn source_failure_does_not_stop_other_sources_or_pending_reports() {
        let store = memory_store();
        store.lock().await.set_channel(123).unwrap();
        let mut failed = FakeScraper::new();
        failed.fails = true;
        let mut healthy = FakeScraper::new();
        healthy.url = "https://other.example/";
        let reporter = FakeReporter::default();
        scan_sources(&[Box::new(failed), Box::new(healthy)], &store, today())
            .await
            .unwrap();
        report_pending(&store, &reporter, today()).await.unwrap();
        assert_eq!(reporter.messages.lock().await.len(), 2);
    }

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn scan_deletes_finished_records_even_when_all_sources_fail() {
        let store = memory_store();
        let mut finished = events();
        for event in &mut finished {
            event.start_date = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
            event.end_date = Some(today().pred_opt().unwrap());
        }
        let mut ongoing = finished[0].clone();
        ongoing.id = "ongoing".into();
        ongoing.end_date = Some(today().succ_opt().unwrap());
        {
            let mut store = store.lock().await;
            store.register_source(NAHACKATHON_URL).unwrap();
            store.save_events(NAHACKATHON_URL, &finished).unwrap();
            store.save_events(NAHACKATHON_URL, &[ongoing]).unwrap();
            store
                .mark_reported(NAHACKATHON_URL, &finished[0].id, 123, 456)
                .unwrap();
        }
        let mut failed = FakeScraper::new();
        failed.fails = true;
        scan_sources(&[Box::new(failed)], &store, today())
            .await
            .unwrap();
        let store = store.lock().await;
        assert_eq!(
            store.delete_past_events(today()).unwrap(),
            0,
            "scan left finished records in the database"
        );
        assert_eq!(store.pending(today()).unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn worker_scans_at_startup_and_once_every_24_hours() {
        let store = memory_store();
        store.lock().await.set_channel(123).unwrap();
        let mut scraper = FakeScraper::new();
        scraper.events.truncate(1);
        scraper.new_id_each_scan = true;
        let calls = scraper.calls.clone();
        let reporter = FakeReporter::default();
        let flush = Arc::new(Notify::new());
        let worker = tokio::spawn(run_worker(
            vec![Box::new(scraper)],
            store,
            reporter.clone(),
            flush.clone(),
            Arc::new(Notify::new()),
            mpsc::channel(32).1,
        ));
        settle().await;
        assert_eq!(reporter.messages.lock().await.len(), 1);
        tokio::time::advance(Duration::from_secs(23 * 60 * 60)).await;
        settle().await;
        assert_eq!(reporter.messages.lock().await.len(), 1);
        tokio::time::advance(Duration::from_secs(60 * 60)).await;
        settle().await;
        assert_eq!(reporter.messages.lock().await.len(), 2);
        flush.notify_one();
        settle().await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(reporter.messages.lock().await.len(), 2);
        worker.abort();
    }

    #[tokio::test]
    async fn graceful_shutdown_records_an_in_flight_delivery_before_exiting() {
        struct InFlightReporter {
            accepted: Arc<Notify>,
            finish: Arc<Notify>,
        }
        #[async_trait]
        impl Reporter for InFlightReporter {
            async fn send(&self, _channel: u64, _content: &str) -> Result<u64> {
                self.accepted.notify_one();
                self.finish.notified().await;
                Ok(456)
            }
        }
        let store = memory_store();
        store.lock().await.set_channel(123).unwrap();
        let accepted = Arc::new(Notify::new());
        let finish = Arc::new(Notify::new());
        let shutdown = Arc::new(Notify::new());
        let mut scraper = FakeScraper::new();
        scraper.events.truncate(1);
        scraper.new_id_each_scan = true;
        let worker = tokio::spawn(run_worker(
            vec![Box::new(scraper)],
            store.clone(),
            InFlightReporter {
                accepted: accepted.clone(),
                finish: finish.clone(),
            },
            Arc::new(Notify::new()),
            shutdown.clone(),
            mpsc::channel(32).1,
        ));
        accepted.notified().await;
        shutdown.notify_one();
        finish.notify_one();
        let result = tokio::time::timeout(Duration::from_secs(1), worker).await;
        assert!(
            result.is_ok(),
            "worker did not stop after completing delivery"
        );
        result.unwrap().unwrap();
        assert!(
            store
                .lock()
                .await
                .pending(chrono::Utc::now().date_naive())
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn forced_scans_run_immediately_without_resetting_the_daily_schedule() {
        let store = memory_store();
        store.lock().await.set_channel(123).unwrap();
        let mut scraper = FakeScraper::new();
        scraper.events.truncate(1);
        scraper.new_id_each_scan = true;
        let reporter = FakeReporter::default();
        let shutdown = Arc::new(Notify::new());
        let (commands, receiver) = mpsc::channel(32);
        let worker = tokio::spawn(run_worker(
            vec![Box::new(scraper)],
            store,
            reporter.clone(),
            Arc::new(Notify::new()),
            shutdown.clone(),
            receiver,
        ));
        settle().await;
        assert_eq!(reporter.messages.lock().await.len(), 1);
        tokio::time::advance(Duration::from_secs(60 * 60)).await;
        commands.send(WorkerCommand::Scan).await.unwrap();
        settle().await;
        assert_eq!(reporter.messages.lock().await.len(), 2);
        tokio::time::advance(Duration::from_secs(23 * 60 * 60)).await;
        settle().await;
        assert_eq!(reporter.messages.lock().await.len(), 3);
        commands.send(WorkerCommand::Scan).await.unwrap();
        commands.send(WorkerCommand::Scan).await.unwrap();
        settle().await;
        assert_eq!(reporter.messages.lock().await.len(), 5);
        shutdown.notify_one();
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn clearing_waits_for_active_delivery_and_allows_reporting_again_on_next_scan() {
        struct GatedReporter {
            inner: FakeReporter,
            accepted: Arc<Notify>,
            finish: Arc<Notify>,
        }
        #[async_trait]
        impl Reporter for GatedReporter {
            async fn send(&self, channel: u64, content: &str) -> Result<u64> {
                if self.inner.messages.lock().await.is_empty() {
                    self.accepted.notify_one();
                    self.finish.notified().await;
                }
                self.inner.send(channel, content).await
            }
        }
        let store = memory_store();
        store.lock().await.set_channel(123).unwrap();
        let mut scraper = FakeScraper::new();
        scraper.events.truncate(1);
        scraper.events[0].start_date = chrono::Utc::now().date_naive();
        scraper.events[0].end_date = None;
        let calls = scraper.calls.clone();
        let reporter = FakeReporter::default();
        let accepted = Arc::new(Notify::new());
        let finish = Arc::new(Notify::new());
        let shutdown = Arc::new(Notify::new());
        let (commands, receiver) = mpsc::channel(32);
        let worker = tokio::spawn(run_worker(
            vec![Box::new(scraper)],
            store.clone(),
            GatedReporter {
                inner: reporter.clone(),
                accepted: accepted.clone(),
                finish: finish.clone(),
            },
            Arc::new(Notify::new()),
            shutdown.clone(),
            receiver,
        ));
        accepted.notified().await;
        let (reply, mut result) = oneshot::channel();
        commands
            .send(WorkerCommand::ClearDb { reply })
            .await
            .unwrap();
        settle().await;
        assert!(matches!(
            result.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        finish.notify_one();
        let removed = tokio::time::timeout(Duration::from_secs(1), result)
            .await
            .expect("clear command was never processed")
            .unwrap()
            .unwrap();
        assert_eq!(removed, 1);
        assert_eq!(store.lock().await.channel().unwrap(), Some(123));
        assert!(
            store
                .lock()
                .await
                .pending(chrono::Utc::now().date_naive())
                .unwrap()
                .is_empty()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        commands.send(WorkerCommand::Scan).await.unwrap();
        settle().await;
        assert_eq!(reporter.messages.lock().await.len(), 2);
        commands.send(WorkerCommand::Scan).await.unwrap();
        settle().await;
        assert_eq!(reporter.messages.lock().await.len(), 2);
        shutdown.notify_one();
        worker.await.unwrap();
    }
}
