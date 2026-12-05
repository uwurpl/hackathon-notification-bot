#[derive(Debug, Eq, PartialEq)]
pub enum Command {
    Help,
    ClearDb,
    Scan,
    Johnny,
    SetChannel(u64),
    InvalidChannel,
    Unknown,
}

pub const HELP: &str = "Hackathon notifications\n\
!help — display this help.\n\
!channel <#channel or channel ID> — set the reporting channel in this server.\n\
!clear_db — clear stored hackathons and report history; keep the channel. The next scan may report events again.\n\
!scan — force an immediate scan without changing the daily schedule.\n\
!johnny — show days until UWr winter semester ends.\n";

pub fn parse_command(username: &str, is_bot: bool, content: &str) -> Option<Command> {
    if username != "__pawlos" || is_bot {
        return None;
    }
    let mut parts = content.split_whitespace();
    let command = parts.next()?;
    if !command.starts_with('!') {
        return None;
    }
    Some(match command {
        "!help" if parts.next().is_none() => Command::Help,
        "!clear_db" if parts.next().is_none() => Command::ClearDb,
        "!scan" if parts.next().is_none() => Command::Scan,
        "!johnny" if parts.next().is_none() => Command::Johnny,
        "!channel" => {
            let id = parts.next().and_then(|argument| {
                let raw = argument
                    .strip_prefix("<#")
                    .and_then(|mention| mention.strip_suffix('>'))
                    .unwrap_or(argument);
                if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
                    return None;
                }
                raw.parse::<u64>().ok().filter(|id| *id > 0)
            });
            match (id, parts.next()) {
                (Some(id), None) => Command::SetChannel(id),
                _ => Command::InvalidChannel,
            }
        }
        _ => Command::Unknown,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_johnny_only_without_arguments() {
        assert_eq!(
            parse_command("__pawlos", false, "!johnny"),
            Some(Command::Johnny)
        );
        assert_eq!(
            parse_command("__pawlos", false, " !johnny \n"),
            Some(Command::Johnny)
        );
        for content in ["!johnny extra", "!johnny_now", "!Johnny"] {
            assert_eq!(
                parse_command("__pawlos", false, content),
                Some(Command::Unknown),
                "{content}"
            );
        }
    }

    #[test]
    fn restricts_johnny_to_the_authorized_human() {
        for username in ["someone", "pawlos", "__Pawlos", "__pawlos "] {
            assert_eq!(
                parse_command(username, false, "!johnny"),
                None,
                "{username}"
            );
        }
        assert_eq!(parse_command("__pawlos", true, "!johnny"), None);
    }

    #[test]
    fn only_accepts_commands_from_the_exact_authorized_human_username() {
        assert_eq!(
            parse_command("__pawlos", false, "!help"),
            Some(Command::Help)
        );
        for username in ["someone", "pawlos", "__Pawlos", "__pawlos "] {
            assert_eq!(parse_command(username, false, "!help"), None);
            assert_eq!(parse_command(username, false, "!channel 123"), None);
        }
        assert_eq!(parse_command("__pawlos", true, "!help"), None);
        assert_eq!(parse_command("__pawlos", false, "hello"), None);
    }

    #[test]
    fn accepts_clear_db_and_scan_only_without_arguments() {
        assert_eq!(
            parse_command("__pawlos", false, "!clear_db"),
            Some(Command::ClearDb)
        );
        assert_eq!(
            parse_command("__pawlos", false, " !scan \n"),
            Some(Command::Scan)
        );
        for content in [
            "!clear_db extra",
            "!scan extra",
            "!scan_now",
            "!clear_db_now",
        ] {
            assert_eq!(
                parse_command("__pawlos", false, content),
                Some(Command::Unknown),
                "{content}"
            );
        }
    }

    #[test]
    fn restricts_clear_db_and_scan_to_the_authorized_human() {
        for content in ["!clear_db", "!scan"] {
            for username in ["someone", "pawlos", "__Pawlos", "__pawlos "] {
                assert_eq!(
                    parse_command(username, false, content),
                    None,
                    "{username}: {content}"
                );
            }
            assert_eq!(parse_command("__pawlos", true, content), None, "{content}");
        }
    }

    #[test]
    fn accepts_channel_mentions_or_ids_and_rejects_bad_arguments() {
        for content in [
            "!channel <#123456789012345678>",
            " !channel 123456789012345678 ",
        ] {
            assert_eq!(
                parse_command("__pawlos", false, content),
                Some(Command::SetChannel(123456789012345678))
            );
        }
        for content in [
            "!channel",
            "!channel general",
            "!channel 0",
            "!channel -1",
            "!channel +1",
            "!channel <@123>",
            "!channel 123 extra",
            "!channel 18446744073709551616",
        ] {
            assert_eq!(
                parse_command("__pawlos", false, content),
                Some(Command::InvalidChannel),
                "{content}"
            );
        }
        assert_eq!(
            parse_command("__pawlos", false, "!unknown"),
            Some(Command::Unknown)
        );
    }
}
