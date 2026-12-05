use anyhow::{Context, Result, bail, ensure};
use chrono::NaiveDate;
use html_scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serenity::async_trait;
use std::time::Duration;

pub const NAHACKATHON_URL: &str = "https://nahackathon.pl/";
// Reserve eight characters for the opening and closing code fences and newlines.
const REPORT_CONTENT_LIMIT: usize = 2000 - 8;

#[async_trait]
pub trait Scraper: Send + Sync {
    fn source_url(&self) -> &str;
    async fn scrape(&self) -> Result<Vec<HackathonInfo>>;
}

pub struct Nahackathon {
    client: reqwest::Client,
    url: String,
}

impl Nahackathon {
    pub fn new() -> Result<Self> {
        Ok(Self {
            client: reqwest::Client::builder()
                .user_agent(concat!(
                    "hackathon-notification-bot/",
                    env!("CARGO_PKG_VERSION")
                ))
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(30))
                .build()?,
            url: NAHACKATHON_URL.to_owned(),
        })
    }
}

pub fn registered_scrapers() -> Result<Vec<Box<dyn Scraper>>> {
    Ok(vec![Box::new(Nahackathon::new()?)])
}

#[async_trait]
impl Scraper for Nahackathon {
    fn source_url(&self) -> &str {
        &self.url
    }

    async fn scrape(&self) -> Result<Vec<HackathonInfo>> {
        let html = self
            .client
            .get(&self.url)
            .send()
            .await
            .context("fetching nahackathon.pl")?
            .error_for_status()
            .context("nahackathon.pl HTTP status")?
            .text()
            .await
            .context("reading nahackathon.pl response")?;
        parse_nahackathon(&html, chrono::Utc::now().date_naive())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum HackathonType {
    Remote,
    Onsite,
    Hybrid,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HackathonInfo {
    pub id: String,
    pub name: String,
    pub event_type: HackathonType,
    pub url: String,
    pub start_date: NaiveDate,
    pub end_date: Option<NaiveDate>,
    pub location: Option<String>,
    pub prizes: Option<String>,
    pub date_confirmed: bool,
}

impl HackathonInfo {
    pub fn format_message(&self) -> Result<String> {
        let mut date = self.start_date.to_string();
        if let Some(end) = self.end_date.filter(|end| *end != self.start_date) {
            date.push_str(&format!(" – {end}"));
        }
        if !self.date_confirmed {
            date.push_str(" (estimated)");
        }
        let mut message = format!(
            "Name: {}\nType: {:?}\nURL: {}\nDate: {date}",
            one_line(&self.name),
            self.event_type,
            self.url
        );
        ensure!(
            message.encode_utf16().count() <= REPORT_CONTENT_LIMIT,
            "mandatory fields exceed Discord's message limit"
        );
        if let Some(location) = &self.location {
            append_optional(&mut message, "Location", location);
        }
        if let Some(prizes) = &self.prizes {
            append_optional(&mut message, "Prizes", prizes);
        }
        Ok(format!("```\n{message}\n```"))
    }
}

fn one_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn append_optional(message: &mut String, label: &str, value: &str) {
    let value = one_line(value);
    if value.is_empty() {
        return;
    }
    let prefix = format!("\n{label}: ");
    let remaining = REPORT_CONTENT_LIMIT - message.encode_utf16().count();
    if remaining <= prefix.len() {
        return;
    }
    message.push_str(&prefix);
    let mut budget = remaining - prefix.len();
    if value.encode_utf16().count() <= budget {
        message.push_str(&value);
    } else {
        budget -= 1; // Reserve space for the ellipsis.
        for ch in value.chars() {
            if ch.len_utf16() > budget {
                break;
            }
            message.push(ch);
            budget -= ch.len_utf16();
        }
        message.push('…');
    }
}

#[derive(Deserialize)]
struct NahackathonEvent {
    id: String,
    name: String,
    mode: String,
    url: String,
    start_date: NaiveDate,
    end_date: Option<NaiveDate>,
    city: Option<String>,
    prizes: Option<String>,
    prize_value_text: Option<String>,
    #[serde(default = "confirmed")]
    date_confirmed: bool,
}

fn confirmed() -> bool {
    true
}

fn nonempty(value: Option<String>) -> Option<String> {
    value.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

pub fn parse_nahackathon(html: &str, today: NaiveDate) -> Result<Vec<HackathonInfo>> {
    let document = Html::parse_document(html);
    let scripts = Selector::parse("script").expect("valid selector");
    let mut flight = String::new();
    for script in document.select(&scripts) {
        let text = script.text().collect::<String>();
        let Some(payload) = text.trim().strip_prefix("self.__next_f.push(") else {
            continue;
        };
        let Some(payload) = payload.trim_end_matches(';').strip_suffix(')') else {
            continue;
        };
        if let Ok(Value::Array(parts)) = serde_json::from_str::<Value>(payload)
            && parts.first().and_then(Value::as_u64) == Some(1)
            && let Some(chunk) = parts.get(1).and_then(Value::as_str)
        {
            flight.push_str(chunk);
        }
    }
    let tail = flight
        .match_indices("\"hackathons\"")
        .find_map(|(position, key)| {
            flight[position + key.len()..]
                .trim_start()
                .strip_prefix(':')
        })
        .context(
            "nahackathon.pl: embedded hackathons data is missing; the site may have changed",
        )?;
    // Deserialize only the array; the remainder is Next.js flight data.
    let mut deserializer = serde_json::Deserializer::from_str(tail.trim_start());
    let raw = Vec::<Value>::deserialize(&mut deserializer).context("invalid hackathons array")?;
    let total = raw.len();
    let mut valid = 0;
    let events = raw
        .into_iter()
        .filter_map(|value| match parse_event(value) {
            Ok(event) => {
                valid += 1;
                (event.end_date.unwrap_or(event.start_date) >= today).then_some(event)
            }
            Err(error) => {
                eprintln!("Skipping invalid nahackathon.pl event: {error:#}");
                None
            }
        })
        .collect();
    ensure!(
        total == 0 || valid > 0,
        "nahackathon.pl: all {total} event records were invalid"
    );
    Ok(events)
}

fn parse_event(value: Value) -> Result<HackathonInfo> {
    let event: NahackathonEvent = serde_json::from_value(value)?;
    ensure!(!event.id.trim().is_empty(), "missing event ID");
    ensure!(!event.name.trim().is_empty(), "missing event name");
    let url = reqwest::Url::parse(event.url.trim()).context("invalid organizer URL")?;
    ensure!(
        matches!(url.scheme(), "http" | "https") && url.host_str().is_some(),
        "organizer URL must use HTTP(S)"
    );
    ensure!(
        event.end_date.is_none_or(|end| end >= event.start_date),
        "end date precedes start date"
    );
    let event_type = match event.mode.as_str() {
        "online" => HackathonType::Remote,
        "onsite" => HackathonType::Onsite,
        "hybrid" => HackathonType::Hybrid,
        other => bail!("unknown hackathon mode: {other}"),
    };
    let info = HackathonInfo {
        id: event.id.trim().to_owned(),
        name: one_line(&event.name),
        event_type,
        url: url.to_string(),
        start_date: event.start_date,
        end_date: event.end_date,
        location: if event_type == HackathonType::Remote {
            Some("Internet".into())
        } else {
            nonempty(event.city)
        },
        prizes: nonempty(event.prizes).or_else(|| nonempty(event.prize_value_text)),
        date_confirmed: event.date_confirmed,
    };
    info.format_message()?;
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../tests/fixtures/nahackathon.html");

    fn today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 5).unwrap()
    }

    #[test]
    fn parses_embedded_nahackathon_events() {
        let events = parse_nahackathon(FIXTURE, today()).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0], HackathonInfo {
            id: "06e9d958-a946-4e39-ad49-1c8504a3b27e".into(),
            name: "RE // Hackathon 2026".into(),
            event_type: HackathonType::Onsite,
            url: "https://www.informatyka.agh.edu.pl/pl/blog/re-hackathon-2026-12-godzin-na-rozwiazanie-technologicznego-wyzwania/".into(),
            start_date: today(),
            end_date: None,
            location: Some("Kraków".into()),
            prizes: None,
            date_confirmed: true,
        });
        assert_eq!(
            events[1].prizes.as_deref(),
            Some(
                "Minimum: 1. miejsce 600 zł, 2. 400 zł, 3. 200 zł w każdej kategorii + nagroda publiczności"
            )
        );
    }

    #[test]
    fn formats_one_complete_hackathon_message() {
        let events = parse_nahackathon(FIXTURE, today()).unwrap();
        assert_eq!(
            events[1].format_message().unwrap(),
            "```\nName: Doba z kodem i danymi. Hackathon BIT Festival 2026\nType: Onsite\nURL: https://bit.bestgliwice.pl/\nDate: 2026-12-05 – 2026-12-06\nLocation: Gliwice\nPrizes: Minimum: 1. miejsce 600 zł, 2. 400 zł, 3. 200 zł w każdej kategorii + nagroda publiczności\n```"
        );
    }

    #[test]
    fn filters_finished_events_but_keeps_events_in_progress() {
        let events =
            parse_nahackathon(FIXTURE, NaiveDate::from_ymd_opt(2026, 12, 6).unwrap()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].name,
            "Doba z kodem i danymi. Hackathon BIT Festival 2026"
        );
    }

    fn event() -> Value {
        serde_json::json!({"id":"stable-id", "name":"Test Hackathon", "mode":"online",
            "url":"https://organizer.example/", "start_date":"2026-12-05",
            "city":"Warszawa", "date_confirmed":false})
    }

    fn html(events: Vec<Value>) -> String {
        let data = format!(
            "17:[\"$\",\"$L2b\",null,{}]\n",
            serde_json::json!({"hackathons":events})
        );
        // The stream may split a record between scripts, including inside the key.
        let split = data.find("hackathons").unwrap() + 4;
        [&data[..split], &data[split..]]
            .iter()
            .map(|chunk| {
                format!(
                    "<script>self.__next_f.push({});</script>",
                    serde_json::json!([1, chunk])
                )
            })
            .collect()
    }

    #[test]
    fn parses_remote_and_hybrid_with_estimated_dates_and_optional_fields() {
        let mut hybrid = event();
        hybrid["id"] = "hybrid-id".into();
        hybrid["mode"] = "hybrid".into();
        hybrid["prize_value_text"] = "1000 zł".into();
        let events = parse_nahackathon(&html(vec![event(), hybrid]), today()).unwrap();
        assert_eq!(
            events[0].format_message().unwrap(),
            "```\nName: Test Hackathon\nType: Remote\nURL: https://organizer.example/\nDate: 2026-12-05 (estimated)\nLocation: Internet\n```"
        );
        assert_eq!(events[1].event_type, HackathonType::Hybrid);
        assert_eq!(events[1].location.as_deref(), Some("Warszawa"));
        assert_eq!(events[1].prizes.as_deref(), Some("1000 zł"));
    }

    #[test]
    fn skips_invalid_records_without_losing_valid_events() {
        let mut records = vec![event()];
        for field in ["id", "name", "url", "mode", "start_date"] {
            let mut bad = event();
            bad[field] = "".into();
            records.push(bad);
        }
        for (field, value) in [
            ("url", "javascript:alert(1)"),
            ("mode", "unknown"),
            ("start_date", "2026-02-30"),
            ("end_date", "2026-12-04"),
        ] {
            let mut bad = event();
            bad[field] = value.into();
            records.push(bad);
        }
        assert_eq!(parse_nahackathon(&html(records), today()).unwrap().len(), 1);
    }

    #[test]
    fn distinguishes_empty_listing_from_broken_source() {
        assert!(
            parse_nahackathon(&html(vec![]), today())
                .unwrap()
                .is_empty()
        );
        assert!(parse_nahackathon("<html>Loading...</html>", today()).is_err());
        assert!(parse_nahackathon(&html(vec![serde_json::json!({})]), today()).is_err());
    }

    #[test]
    fn ignores_react_text_named_hackathons_before_event_data() {
        let label =
            serde_json::json!([1, "9:[\"$\",\"span\",null,{\"children\":\"hackathons\"}]\n"]);
        let page = format!(
            "<script>self.__next_f.push({label})</script>{}",
            html(vec![event()])
        );
        let events = parse_nahackathon(&page, today()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].name, "Test Hackathon");
    }

    #[test]
    fn keeps_mandatory_fields_when_optional_text_exceeds_discord_limit() {
        let mut record = event();
        record["prizes"] = "🎉".repeat(3000).into();
        let message = parse_nahackathon(&html(vec![record]), today()).unwrap()[0]
            .format_message()
            .unwrap();
        assert!(message.encode_utf16().count() <= 2000);
        assert!(message.contains("Name: Test Hackathon\nType: Remote\nURL: https://organizer.example/\nDate: 2026-12-05 (estimated)"));
        assert!(message.starts_with("```\n"));
        assert!(message.ends_with("…\n```"));
    }

    fn serve_once(status: &str, body: &str) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buffer = [0; 4096];
            let _ = stream.read(&mut buffer).unwrap();
            stream.write_all(response.as_bytes()).unwrap();
        });
        (url, handle)
    }

    #[tokio::test]
    async fn backend_fetches_and_parses_html() {
        let mut future = event();
        future["start_date"] = "2099-12-05".into();
        let (url, server) = serve_once("200 OK", &html(vec![future]));
        let mut backend = Nahackathon::new().unwrap();
        backend.url = url;
        let events = backend.scrape().await.unwrap();
        assert_eq!(events[0].name, "Test Hackathon");
        server.join().unwrap();
    }

    #[tokio::test]
    async fn backend_rejects_unsuccessful_http_status() {
        let (url, server) = serve_once("503 Service Unavailable", &html(vec![event()]));
        let mut backend = Nahackathon::new().unwrap();
        backend.url = url;
        let error = backend.scrape().await.unwrap_err();
        assert!(format!("{error:#}").contains("503"));
        server.join().unwrap();
    }

    #[tokio::test]
    #[ignore = "uses the live public website"]
    async fn live_nahackathon() {
        let backends = registered_scrapers().unwrap();
        assert_eq!(backends[0].source_url(), NAHACKATHON_URL);
        let events = backends[0].scrape().await.unwrap();
        println!("Parsed {} upcoming events", events.len());
        for event in events {
            println!("{}", event.format_message().unwrap());
        }
    }
}
