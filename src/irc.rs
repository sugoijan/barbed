use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use thiserror::Error;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TwitchIrcConfig {
    pub login: String,
    pub token: String,
    pub channel: String,
    pub host: String,
    pub port: u16,
    pub request_capabilities: bool,
    pub raw_mode: bool,
}

impl TwitchIrcConfig {
    pub fn new(
        login: impl Into<String>,
        token: impl Into<String>,
        channel: impl Into<String>,
    ) -> Self {
        Self {
            login: login.into(),
            token: token.into(),
            channel: channel.into(),
            host: "irc.chat.twitch.tv".to_string(),
            // Twitch's plaintext port: see `TwitchIrcClient::connect`.
            port: 6667,
            request_capabilities: true,
            raw_mode: false,
        }
    }

    pub fn with_host(mut self, host: impl Into<String>) -> Self {
        self.host = host.into();
        self
    }

    pub fn with_port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    pub fn with_request_capabilities(mut self, request_capabilities: bool) -> Self {
        self.request_capabilities = request_capabilities;
        self
    }

    pub fn with_raw_mode(mut self, raw_mode: bool) -> Self {
        self.raw_mode = raw_mode;
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TwitchIrcPrivmsg {
    pub channel: String,
    pub login: String,
    pub display_name: Option<String>,
    pub badges: Vec<String>,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TwitchIrcEvent {
    Privmsg(TwitchIrcPrivmsg),
    Notice(String),
    Ping { payload: Option<String> },
    Raw(String),
    Other(String),
}

#[derive(Debug, Error)]
pub enum IrcError {
    #[error("twitch IRC I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("twitch IRC client is already closed")]
    Closed,
}

#[async_trait]
pub trait TwitchIrcApi: Send {
    async fn next_event(&mut self) -> Result<Option<TwitchIrcEvent>, IrcError>;

    async fn send_raw(&mut self, line: &str) -> Result<(), IrcError>;

    async fn close(&mut self) -> Result<(), IrcError>;
}

pub fn normalize_token(token: &str) -> String {
    // By bytes: a token that is not ASCII there has no such prefix.
    let has_prefix = token
        .as_bytes()
        .get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"oauth:"));
    if has_prefix {
        format!("oauth:{}", &token[6..])
    } else {
        format!("oauth:{token}")
    }
}

pub fn connect_commands(config: &TwitchIrcConfig) -> Vec<String> {
    let mut commands = vec![
        format!("PASS {}", normalize_token(&config.token)),
        format!("NICK {}", config.login.to_lowercase()),
    ];
    if config.request_capabilities {
        commands
            .push("CAP REQ :twitch.tv/tags twitch.tv/commands twitch.tv/membership".to_string());
    }
    commands.push(format!("JOIN #{}", channel_name(config)));
    commands
}

pub fn disconnect_commands(config: &TwitchIrcConfig) -> Vec<String> {
    vec![
        format!("PART #{}", channel_name(config)),
        "QUIT".to_string(),
    ]
}

/// The channel as Twitch names it: lowercase, without the `#` a caller may
/// have written before it (`JOIN ##channel` joins nothing, without a word).
fn channel_name(config: &TwitchIrcConfig) -> String {
    config.channel.trim_start_matches('#').to_lowercase()
}

/// Refuses a line that would be more than one on the wire: after a CR or an
/// LF, the rest of it would be read as a command of its own.
fn check_single_line(line: &str) -> Result<(), IrcError> {
    if line.contains(['\r', '\n']) {
        return Err(IrcError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "an IRC line cannot contain a line break",
        )));
    }
    Ok(())
}

pub fn ping_response(line: &str) -> Option<String> {
    let payload = line.strip_prefix("PING")?.trim_start();
    if payload.is_empty() {
        Some("PONG".to_string())
    } else {
        Some(format!("PONG {payload}"))
    }
}

pub fn unescape_irc_tag(value: &str) -> String {
    let mut result = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                match next {
                    's' => result.push(' '),
                    ':' => result.push(';'),
                    'r' => result.push('\r'),
                    'n' => result.push('\n'),
                    '\\' => result.push('\\'),
                    // IRCv3: a backslash before any other character is
                    // dropped and the character kept.
                    other => result.push(other),
                }
            }
            // IRCv3: a backslash that ends the value is dropped.
        } else {
            result.push(ch);
        }
    }
    result
}

pub fn split_tags(line: &str) -> Option<(Option<&str>, &str)> {
    if let Some(stripped) = line.strip_prefix('@') {
        let space = stripped.find(' ')?;
        let tags = &stripped[..space];
        let remainder = stripped[space + 1..].trim_start();
        Some((Some(tags), remainder))
    } else {
        Some((None, line.trim_start()))
    }
}

pub fn parse_privmsg(line: &str) -> Option<TwitchIrcPrivmsg> {
    let (tags_section, mut remainder) = split_tags(line)?;

    if !remainder.starts_with(':') {
        return None;
    }

    let prefix_end = remainder.find(' ')?;
    let prefix = &remainder[1..prefix_end];
    remainder = remainder[prefix_end + 1..].trim_start();

    if !remainder.starts_with("PRIVMSG ") {
        return None;
    }

    remainder = &remainder["PRIVMSG ".len()..];
    let message_sep = remainder.find(" :")?;
    let channel = remainder[..message_sep]
        .trim()
        .trim_start_matches('#')
        .to_string();
    let text = remainder[message_sep + 2..].to_string();

    let login = prefix.split('!').next().unwrap_or(prefix).to_string();
    let mut display_name = None;
    let mut badges = Vec::new();

    if let Some(tags) = tags_section {
        for tag in tags.split(';') {
            let mut parts = tag.splitn(2, '=');
            let key = parts.next().unwrap_or_default();
            let value = parts.next().unwrap_or_default();
            match key {
                "display-name" if !value.is_empty() => {
                    display_name = Some(unescape_irc_tag(value));
                }
                "badges" if !value.is_empty() => {
                    badges = value
                        .split(',')
                        .filter(|entry| !entry.is_empty())
                        .map(ToOwned::to_owned)
                        .collect();
                }
                _ => {}
            }
        }
    }

    Some(TwitchIrcPrivmsg {
        channel,
        login,
        display_name,
        badges,
        text,
    })
}

pub fn parse_notice(line: &str) -> Option<String> {
    let (_, mut remainder) = split_tags(line)?;

    if remainder.starts_with(':') {
        let prefix_end = remainder.find(' ')?;
        remainder = remainder[prefix_end + 1..].trim_start();
    }

    if !remainder.starts_with("NOTICE ") {
        return None;
    }

    remainder = &remainder["NOTICE ".len()..];
    // The text as it is: only tag values are escaped, never a message.
    let text = remainder.split_once(" :")?.1;
    Some(text.to_string())
}

pub fn parse_line(line: &str, raw_mode: bool) -> TwitchIrcEvent {
    if let Some(payload) = line.strip_prefix("PING") {
        let payload = payload.trim_start();
        return TwitchIrcEvent::Ping {
            payload: if payload.is_empty() {
                None
            } else {
                Some(payload.to_string())
            },
        };
    }

    if raw_mode {
        return TwitchIrcEvent::Raw(line.to_string());
    }

    if let Some(message) = parse_privmsg(line) {
        TwitchIrcEvent::Privmsg(message)
    } else if let Some(notice) = parse_notice(line) {
        TwitchIrcEvent::Notice(notice)
    } else {
        TwitchIrcEvent::Other(line.to_string())
    }
}

#[derive(Clone, Default)]
struct InMemoryState {
    inbound: VecDeque<String>,
    outbound: Vec<String>,
    closed: bool,
}

#[derive(Clone)]
pub struct InMemoryTwitchIrcClient {
    config: TwitchIrcConfig,
    state: Arc<Mutex<InMemoryState>>,
}

impl InMemoryTwitchIrcClient {
    pub fn new(config: TwitchIrcConfig) -> Self {
        let state = InMemoryState {
            inbound: VecDeque::new(),
            outbound: connect_commands(&config),
            closed: false,
        };
        Self {
            config,
            state: Arc::new(Mutex::new(state)),
        }
    }

    pub fn push_inbound_line(&self, line: impl Into<String>) {
        self.state
            .lock()
            .expect("in-memory IRC client lock poisoned")
            .inbound
            .push_back(line.into());
    }

    pub fn outbound_lines(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("in-memory IRC client lock poisoned")
            .outbound
            .clone()
    }
}

#[async_trait]
impl TwitchIrcApi for InMemoryTwitchIrcClient {
    async fn next_event(&mut self) -> Result<Option<TwitchIrcEvent>, IrcError> {
        let mut state = self
            .state
            .lock()
            .expect("in-memory IRC client lock poisoned");
        let Some(line) = state.inbound.pop_front() else {
            return Ok(None);
        };
        if let Some(response) = ping_response(&line) {
            state.outbound.push(response);
        }
        Ok(Some(parse_line(&line, self.config.raw_mode)))
    }

    async fn send_raw(&mut self, line: &str) -> Result<(), IrcError> {
        let mut state = self
            .state
            .lock()
            .expect("in-memory IRC client lock poisoned");
        if state.closed {
            return Err(IrcError::Closed);
        }
        check_single_line(line)?;
        state.outbound.push(line.to_string());
        Ok(())
    }

    async fn close(&mut self) -> Result<(), IrcError> {
        let mut state = self
            .state
            .lock()
            .expect("in-memory IRC client lock poisoned");
        if state.closed {
            return Err(IrcError::Closed);
        }
        state.outbound.extend(disconnect_commands(&self.config));
        state.closed = true;
        Ok(())
    }
}

#[cfg(feature = "tokio-irc")]
pub struct TwitchIrcClient {
    raw_mode: bool,
    /// Commands sent on `close`, precomputed so the OAuth token is not retained.
    disconnect: Vec<String>,
    reader: tokio::io::BufReader<tokio::net::tcp::OwnedReadHalf>,
    writer: tokio::net::tcp::OwnedWriteHalf,
    /// The line being read. It is kept between calls: a `next_event` dropped
    /// part-way through a line (as `select!` does) loses none of it.
    line: Vec<u8>,
    /// A `PONG` not written yet. It is kept between calls like `line`: a
    /// `next_event` dropped part-way through the write loses none of it, and
    /// the next call sends the rest.
    outbox: Vec<u8>,
    closed: bool,
}

#[cfg(feature = "tokio-irc")]
impl TwitchIrcClient {
    /// Connects to `config.host:config.port` over plain TCP and logs in.
    ///
    /// **The connection is not encrypted**: the OAuth token and the chat are
    /// readable by anyone on the network path. This client has no TLS yet
    /// (Twitch's TLS port, 6697, will not work with it), so use it only on a
    /// network you trust, or read chat through EventSub instead.
    pub async fn connect(config: TwitchIrcConfig) -> Result<Self, IrcError> {
        use tokio::net::TcpStream;

        let address = format!("{}:{}", config.host, config.port);
        let stream = TcpStream::connect(&address).await?;
        let (read_half, mut write_half) = stream.into_split();

        for command in connect_commands(&config) {
            send_line(&mut write_half, &command).await?;
        }

        Ok(Self {
            raw_mode: config.raw_mode,
            disconnect: disconnect_commands(&config),
            reader: tokio::io::BufReader::new(read_half),
            writer: write_half,
            line: Vec::new(),
            outbox: Vec::new(),
            closed: false,
        })
    }

    /// Writes what is left of `outbox`. Bytes leave it only once they are
    /// written, so a call that is dropped here can be made again.
    async fn flush_outbox(&mut self) -> Result<(), IrcError> {
        use tokio::io::AsyncWriteExt;

        while !self.outbox.is_empty() {
            let written = self.writer.write(&self.outbox).await?;
            if written == 0 {
                return Err(std::io::Error::from(std::io::ErrorKind::WriteZero).into());
            }
            self.outbox.drain(..written);
        }
        Ok(())
    }
}

#[cfg(feature = "tokio-irc")]
#[async_trait]
impl TwitchIrcApi for TwitchIrcClient {
    async fn next_event(&mut self) -> Result<Option<TwitchIrcEvent>, IrcError> {
        use tokio::io::AsyncBufReadExt;

        if self.closed {
            return Ok(None);
        }

        loop {
            // A `PONG` that a dropped call left unsent goes out first.
            self.flush_outbox().await?;

            // `read_until` keeps what it has read in `self.line` if this
            // future is dropped, where `read_line` would lose it.
            let read = self.reader.read_until(b'\n', &mut self.line).await?;
            if read == 0 && self.line.is_empty() {
                return Ok(None);
            }

            let line = String::from_utf8_lossy(&self.line)
                .trim_end_matches(['\r', '\n'])
                .to_string();
            self.line.clear();
            if line.is_empty() {
                continue;
            }

            if let Some(response) = ping_response(&line) {
                // Queued before it is written: the line is already taken, so
                // a write dropped half-way must not lose the `PONG` with it.
                self.outbox.extend_from_slice(response.as_bytes());
                self.outbox.extend_from_slice(b"\r\n");
                self.flush_outbox().await?;
            }
            return Ok(Some(parse_line(&line, self.raw_mode)));
        }
    }

    async fn send_raw(&mut self, line: &str) -> Result<(), IrcError> {
        if self.closed {
            return Err(IrcError::Closed);
        }
        check_single_line(line)?;
        self.flush_outbox().await?;
        send_line(&mut self.writer, line).await
    }

    async fn close(&mut self) -> Result<(), IrcError> {
        use tokio::io::AsyncWriteExt;

        if self.closed {
            return Err(IrcError::Closed);
        }
        self.flush_outbox().await?;
        for command in &self.disconnect {
            send_line(&mut self.writer, command).await?;
        }
        self.writer.shutdown().await?;
        self.closed = true;
        Ok(())
    }
}

#[cfg(feature = "tokio-irc")]
async fn send_line(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    line: &str,
) -> Result<(), IrcError> {
    use tokio::io::AsyncWriteExt;

    check_single_line(line)?;
    writer.write_all(format!("{line}\r\n").as_bytes()).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_commands_match_twitch_cli_sequence() {
        let config = TwitchIrcConfig::new("Viewer", "secret", "CoolChannel");
        assert_eq!(
            connect_commands(&config),
            vec![
                "PASS oauth:secret".to_string(),
                "NICK viewer".to_string(),
                "CAP REQ :twitch.tv/tags twitch.tv/commands twitch.tv/membership".to_string(),
                "JOIN #coolchannel".to_string(),
            ]
        );
    }

    #[test]
    fn a_channel_written_with_its_hash_is_joined_once() {
        let config = TwitchIrcConfig::new("viewer", "secret", "#CoolChannel");
        assert_eq!(
            connect_commands(&config).last().map(String::as_str),
            Some("JOIN #coolchannel")
        );
        assert_eq!(disconnect_commands(&config)[0], "PART #coolchannel");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_line_with_a_line_break_is_refused() {
        let config = TwitchIrcConfig::new("viewer", "secret", "coolchannel");
        let mut client = InMemoryTwitchIrcClient::new(config);
        let sent = client.outbound_lines().len();
        for line in [
            "PRIVMSG #coolchannel :hi\r\nPRIVMSG #coolchannel :/ban someone",
            "PRIVMSG #coolchannel :hi\nQUIT",
            "PRIVMSG #coolchannel :hi\rQUIT",
        ] {
            assert!(matches!(
                client.send_raw(line).await,
                Err(IrcError::Io(error)) if error.kind() == std::io::ErrorKind::InvalidInput
            ));
        }
        assert_eq!(client.outbound_lines().len(), sent);
        client
            .send_raw("PRIVMSG #coolchannel :hi")
            .await
            .expect("one line is sent");
    }

    #[test]
    fn unescape_follows_the_message_tags_specification() {
        assert_eq!(unescape_irc_tag(r"a\sb\:c\\d\re\nf"), "a b;c\\d\re\nf");
        // A backslash before a character with no escape, or at the end, is
        // dropped.
        assert_eq!(unescape_irc_tag(r"a\bc"), "abc");
        assert_eq!(unescape_irc_tag(r"abc\"), "abc");
        assert_eq!(unescape_irc_tag(r"abc\\"), "abc\\");
    }

    #[test]
    fn parse_privmsg_extracts_tags_and_payload() {
        let line = "@badges=moderator/1,subscriber/6;display-name=Viewer\\sName :viewer!viewer@viewer.tmi.twitch.tv PRIVMSG #coolchannel :hello there";
        let message = parse_privmsg(line).expect("privmsg should parse");
        assert_eq!(message.channel, "coolchannel");
        assert_eq!(message.login, "viewer");
        assert_eq!(message.display_name.as_deref(), Some("Viewer Name"));
        assert_eq!(message.badges, vec!["moderator/1", "subscriber/6"]);
        assert_eq!(message.text, "hello there");
    }

    /// A read that is dropped part-way through a line, as `select!` drops the
    /// branch it did not take, loses none of it: the next read gives the
    /// whole line.
    #[cfg(feature = "tokio-irc")]
    #[tokio::test(flavor = "current_thread")]
    async fn a_dropped_read_loses_no_part_of_a_line() {
        use std::time::Duration;
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a local port");
        let mut config = TwitchIrcConfig::new("viewer", "secret", "chan");
        config.host = "127.0.0.1".to_string();
        config.port = listener.local_addr().expect("its address").port();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("the client");
            socket
                .write_all(b":friend!friend@friend.tmi.twitch.tv PRIVMSG #chan :hel")
                .await
                .expect("the first half");
            tokio::time::sleep(Duration::from_millis(200)).await;
            socket.write_all(b"lo\r\n").await.expect("the second half");
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        let mut client = TwitchIrcClient::connect(config)
            .await
            .expect("a connection");
        let dropped = tokio::time::timeout(Duration::from_millis(100), client.next_event()).await;
        assert!(dropped.is_err(), "the line was not whole yet");
        let event = client
            .next_event()
            .await
            .expect("a read")
            .expect("an event");
        match event {
            TwitchIrcEvent::Privmsg(message) => assert_eq!(message.text, "hello"),
            other => panic!("expected the whole message, got {other:?}"),
        }
        server.await.expect("the server task");
    }

    #[cfg(feature = "tokio-irc")]
    #[tokio::test(flavor = "current_thread")]
    async fn a_ping_is_answered_on_the_wire() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a local port");
        let mut config = TwitchIrcConfig::new("viewer", "secret", "chan");
        config.host = "127.0.0.1".to_string();
        config.port = listener.local_addr().expect("its address").port();

        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.expect("the client");
            let (read_half, mut write_half) = socket.into_split();
            write_half
                .write_all(b"PING :tmi.twitch.tv\r\n")
                .await
                .expect("a ping");
            let mut lines = BufReader::new(read_half).lines();
            let mut sent = Vec::new();
            while let Some(line) = lines.next_line().await.expect("a line") {
                sent.push(line);
            }
            sent
        });

        let mut client = TwitchIrcClient::connect(config)
            .await
            .expect("a connection");
        let event = client
            .next_event()
            .await
            .expect("a read")
            .expect("an event");
        assert_eq!(
            event,
            TwitchIrcEvent::Ping {
                payload: Some(":tmi.twitch.tv".to_string())
            }
        );
        assert!(matches!(
            client.send_raw("PRIVMSG #chan :hi\r\nQUIT").await,
            Err(IrcError::Io(_))
        ));
        client.close().await.expect("close");

        let sent = server.await.expect("the server task");
        assert_eq!(
            sent[sent.len() - 3..],
            ["PONG :tmi.twitch.tv", "PART #chan", "QUIT"]
        );
    }

    #[test]
    fn normalize_token_takes_any_text() {
        assert_eq!(normalize_token("abc"), "oauth:abc");
        assert_eq!(normalize_token("oauth:abc"), "oauth:abc");
        assert_eq!(normalize_token("OAuth:abc"), "oauth:abc");
        assert_eq!(normalize_token(""), "oauth:");
        // A character that straddles the prefix's length is no prefix, and
        // no panic.
        assert_eq!(normalize_token("abcd€xyz"), "oauth:abcd€xyz");
    }

    #[test]
    fn parse_notice_keeps_backslashes() {
        let line = r":tmi.twitch.tv NOTICE #chan :Use \server or C:\path\s";
        assert_eq!(
            parse_notice(line).expect("notice should parse"),
            r"Use \server or C:\path\s"
        );
    }

    #[test]
    fn parse_notice_extracts_body() {
        let line = ":tmi.twitch.tv NOTICE #coolchannel :Login authentication failed";
        assert_eq!(
            parse_notice(line).expect("notice should parse"),
            "Login authentication failed"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn in_memory_client_records_pong_and_shutdown() {
        let config = TwitchIrcConfig::new("viewer", "secret", "coolchannel");
        let mut client = InMemoryTwitchIrcClient::new(config);
        client.push_inbound_line("PING :tmi.twitch.tv");

        let event = client
            .next_event()
            .await
            .expect("event should succeed")
            .expect("event should exist");
        assert_eq!(
            event,
            TwitchIrcEvent::Ping {
                payload: Some(":tmi.twitch.tv".to_string())
            }
        );

        client.close().await.expect("close should succeed");
        let outbound = client.outbound_lines();
        assert!(outbound.contains(&"PONG :tmi.twitch.tv".to_string()));
        assert!(outbound.contains(&"QUIT".to_string()));
    }

    #[test]
    fn raw_mode_preserves_original_line() {
        let event = parse_line(":tmi.twitch.tv ROOMSTATE #coolchannel", true);
        assert_eq!(
            event,
            TwitchIrcEvent::Raw(":tmi.twitch.tv ROOMSTATE #coolchannel".to_string())
        );
    }
}
