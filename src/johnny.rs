use anyhow::{Context, Result, ensure};
use chrono::NaiveDate;
use html_scraper::{ElementRef, Html, Selector};
use std::time::Duration;

pub const UWR_CALENDAR_URL: &str = "https://uwr.edu.pl/organizacja-roku-akademickiego/";

pub struct UwrCalendar {
    client: reqwest::Client,
    url: String,
}

impl UwrCalendar {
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
            url: UWR_CALENDAR_URL.into(),
        })
    }

    pub async fn semester_end(&self) -> Result<NaiveDate> {
        let html = self
            .client
            .get(&self.url)
            .send()
            .await
            .context("fetching UWr academic calendar")?
            .error_for_status()
            .context("UWr academic calendar HTTP status")?
            .text()
            .await
            .context("reading UWr academic calendar")?;
        parse_semester_end(&html)
    }
}

fn parse_semester_end(html: &str) -> Result<NaiveDate> {
    let document = Html::parse_document(html);
    let headings = Selector::parse("h1, h2, h3, h4, h5, h6").expect("valid selector");
    let heading = document
        .select(&headings)
        .find(|heading| {
            heading
                .text()
                .collect::<Vec<_>>()
                .join(" ")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .eq_ignore_ascii_case("SEMESTR ZIMOWY")
        })
        .context("UWr calendar: winter semester heading is missing")?;
    let paragraph = heading
        .next_siblings()
        .filter_map(ElementRef::wrap)
        .find(|element| {
            matches!(
                element.value().name(),
                "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
            )
        })
        .filter(|element| element.value().name() == "p")
        .context("UWr calendar: winter semester date range is missing")?;
    let text = paragraph.text().collect::<Vec<_>>().join(" ");
    let dates = text.split(['–', '—', '-']).collect::<Vec<_>>();
    ensure!(
        dates.len() == 2,
        "UWr calendar: invalid winter semester date range"
    );
    let start = NaiveDate::parse_from_str(dates[0].trim(), "%d.%m.%Y")
        .context("UWr calendar: invalid winter semester start date")?;
    let end = NaiveDate::parse_from_str(dates[1].trim(), "%d.%m.%Y")
        .context("UWr calendar: invalid winter semester end date")?;
    ensure!(
        end >= start,
        "UWr calendar: winter semester end precedes its start"
    );
    Ok(end)
}

pub fn format_countdown(today: NaiveDate, end: NaiveDate) -> String {
    let days = end.signed_duration_since(today).num_days().max(0);
    let unit = if days == 1 { "dzień" } else { "dni" };
    format!(
        "@math_mate Johnny rusz pizde z inżynierką bo zostało ci {days} {unit} do końca semestru."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../tests/fixtures/uwr-calendar.html");

    fn serve(responses: Vec<(&'static str, String)>) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            for (status, body) in responses {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                let (mut stream, _) = loop {
                    match listener.accept() {
                        Ok(connection) => break connection,
                        Err(error)
                            if error.kind() == std::io::ErrorKind::WouldBlock
                                && std::time::Instant::now() < deadline =>
                        {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => {
                            panic!("calendar test server did not receive request: {error}")
                        }
                    }
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut buffer = [0; 4096];
                let _ = stream.read(&mut buffer).unwrap();
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        (url, handle)
    }

    #[tokio::test]
    async fn uses_full_winter_semester_end_not_teaching_or_summer_end() {
        let (url, server) = serve(vec![("200 OK", FIXTURE.into())]);
        let mut calendar = UwrCalendar::new().unwrap();
        calendar.url = url;
        assert_eq!(
            calendar.semester_end().await.unwrap(),
            NaiveDate::from_ymd_opt(2027, 2, 23).unwrap()
        );
        server.join().unwrap();
    }

    #[tokio::test]
    async fn fetches_current_calendar_for_every_request() {
        let updated = FIXTURE.replacen("23.02.2027", "24.02.2027", 1);
        let (url, server) = serve(vec![("200 OK", FIXTURE.into()), ("200 OK", updated)]);
        let mut calendar = UwrCalendar::new().unwrap();
        calendar.url = url;
        assert_eq!(
            calendar.semester_end().await.unwrap(),
            NaiveDate::from_ymd_opt(2027, 2, 23).unwrap()
        );
        assert_eq!(
            calendar.semester_end().await.unwrap(),
            NaiveDate::from_ymd_opt(2027, 2, 24).unwrap()
        );
        server.join().unwrap();
    }

    #[tokio::test]
    async fn rejects_failed_http_and_missing_winter_heading() {
        let (url, server) = serve(vec![
            ("503 Service Unavailable", FIXTURE.into()),
            ("200 OK", FIXTURE.replace("SEMESTR ZIMOWY", "SEMESTR LETNI")),
        ]);
        let mut calendar = UwrCalendar::new().unwrap();
        calendar.url = url;
        assert!(format!("{:#}", calendar.semester_end().await.unwrap_err()).contains("503"));
        assert!(calendar.semester_end().await.is_err());
        server.join().unwrap();
    }

    #[tokio::test]
    async fn rejects_missing_or_invalid_full_semester_range() {
        let (url, server) = serve(vec![
            (
                "200 OK",
                FIXTURE.replace(
                    "01.10.2026 &#8211; 23.02.2027",
                    "Termin jeszcze nieustalony",
                ),
            ),
            ("200 OK", FIXTURE.replacen("23.02.2027", "31.02.2027", 1)),
        ]);
        let mut calendar = UwrCalendar::new().unwrap();
        calendar.url = url;
        assert!(calendar.semester_end().await.is_err());
        assert!(calendar.semester_end().await.is_err());
        server.join().unwrap();
    }

    #[tokio::test]
    #[ignore = "uses the live public university calendar"]
    async fn live_uwr_calendar() {
        let calendar = UwrCalendar::new().unwrap();
        let end = calendar.semester_end().await.unwrap();
        println!("Winter semester ends on {end}");
    }

    #[test]
    fn countdown_uses_calendar_days_and_polish_singular() {
        let end = NaiveDate::from_ymd_opt(2027, 2, 23).unwrap();
        assert_eq!(
            format_countdown(NaiveDate::from_ymd_opt(2026, 12, 5).unwrap(), end),
            "@math_mate Johnny rusz pizde z inżynierką bo zostało ci 80 dni do końca semestru."
        );
        assert_eq!(
            format_countdown(NaiveDate::from_ymd_opt(2027, 2, 22).unwrap(), end),
            "@math_mate Johnny rusz pizde z inżynierką bo zostało ci 1 dzień do końca semestru."
        );
    }

    #[test]
    fn countdown_never_reports_negative_days() {
        let end = NaiveDate::from_ymd_opt(2027, 2, 23).unwrap();
        assert_eq!(
            format_countdown(NaiveDate::from_ymd_opt(2027, 2, 24).unwrap(), end),
            "@math_mate Johnny rusz pizde z inżynierką bo zostało ci 0 dni do końca semestru."
        );
    }
}
