//! The incoming side of src/core/mail and the account login check:
//! pop3.ts (`Pop3Client`: STLS, USER/PASS, UIDL, LIST, TOP, RETR, QUIT;
//! nothing is deleted), sources.ts `checkIncoming` (IMAP or POP3 login),
//! send.ts `checkOutgoing` (SMTP login) and accounts.ts `testMailAccount`.
//! Every connection goes to the account's pinned host ([`pin_mail_host`]),
//! so a local host needs the admin's allowance and plain text is refused
//! off the local network.

use std::time::Duration;

use lettre::transport::smtp::authentication::{Credentials, DEFAULT_MECHANISMS};
use lettre::transport::smtp::client::{AsyncSmtpConnection, TlsParameters};
use lettre::transport::smtp::extension::ClientId;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use super::{
    MailAccount, MailHost, MailServer, PinnedHost, SEND_DEADLINE, TIMEOUT, imap_line, imap_quote,
    imap_tagged, outgoing_password, pin_mail_host, smtp_error, tls,
};

/// The longest a login check may take (`checkIncoming`).
const CHECK_DEADLINE: Duration = Duration::from_mins(3);
/// Messages above this size are stored without their raw source.
pub const MAX_RAW_BYTES: usize = 25 * 1024 * 1024;
const REFUSED: &str = "The server refused the login";

/// A byte stream, plain or TLS.
pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// `MailDeadlineError`'s message.
fn deadline(what: &str) -> String {
    format!("{what} took too long and was stopped")
}

/// Connect to the pinned address; a refusal reads as Node's socket error.
async fn connect(address: &str, port: u16) -> Result<TcpStream, String> {
    match tokio::time::timeout(TIMEOUT, TcpStream::connect((address, port))).await {
        Err(_) => Err("Connection timed out".into()),
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
            Err(format!("connect ECONNREFUSED {address}:{port}"))
        }
        Ok(Err(e)) => Err(e.to_string()),
        Ok(Ok(s)) => Ok(s),
    }
}

fn servername(pinned: &PinnedHost) -> String {
    pinned
        .servername
        .clone()
        .unwrap_or_else(|| pinned.address.clone())
}

// ── POP3 ────────────────────────────────────────────────────────────

/// `Pop3Options`.
pub struct Pop3Options<'a> {
    /// The pinned address.
    pub pinned: &'a PinnedHost,
    pub port: u16,
    /// `tls`, `starttls` or `none`.
    pub security: &'a str,
    pub username: &'a str,
    pub password: &'a str,
    pub timeout: Duration,
    /// The largest response accepted.
    pub max_response_bytes: usize,
}

/// `Pop3Client`: a minimal RFC 1939 client (STLS from RFC 2595).
pub struct Pop3Client<S = Box<dyn Io>> {
    s: BufReader<S>,
    timeout: Duration,
    max: usize,
}

impl Pop3Client {
    /// Connect, upgrade with STLS when asked, and log in; greeting, STLS
    /// and login must finish within twice the timeout.
    ///
    /// # Errors
    /// `Pop3Error`'s messages (`The server refused the login`, …).
    pub async fn connect(opts: &Pop3Options<'_>) -> Result<Self, String> {
        let work = async {
            let tcp = connect(&opts.pinned.address, opts.port).await?;
            let name = servername(opts.pinned);
            let mut client = match opts.security {
                "tls" => {
                    let mut c = over(Box::new(tls(tcp, &name).await?) as Box<dyn Io>, opts);
                    c.expect_ok(false).await?;
                    c
                }
                "starttls" => {
                    let mut plain = over(tcp, opts);
                    plain.expect_ok(false).await?;
                    plain.command("STLS", false).await?;
                    // Plain bytes after STLS are dropped (Node resets its buffer).
                    let tcp = plain.s.into_inner();
                    let tls = tokio::time::timeout(opts.timeout, tls(tcp, &name))
                        .await
                        .map_err(|_| "The TLS handshake timed out".to_owned())??;
                    over(Box::new(tls) as Box<dyn Io>, opts)
                }
                _ => {
                    let mut c = over(Box::new(tcp) as Box<dyn Io>, opts);
                    c.expect_ok(false).await?;
                    c
                }
            };
            client
                .command(&format!("USER {}", opts.username), false)
                .await?;
            client.login_pass(opts.password).await?;
            Ok(client)
        };
        tokio::time::timeout(opts.timeout * 2, work)
            .await
            .map_err(|_| "The server took too long to log in".to_owned())?
    }
}

fn over<S: Io>(io: S, opts: &Pop3Options<'_>) -> Pop3Client<S> {
    Pop3Client {
        s: BufReader::new(io),
        timeout: opts.timeout,
        max: opts.max_response_bytes,
    }
}

impl<S: Io> Pop3Client<S> {
    async fn login_pass(&mut self, password: &str) -> Result<(), String> {
        match self.command(&format!("PASS {password}"), false).await {
            Err(e) if e.starts_with("The server answered") => Err(REFUSED.into()),
            other => other.map(|_| ()),
        }
    }

    /// One line of at most `budget` bytes; reading stops one byte past it,
    /// so a server that never sends a line break cannot grow `buf`.
    async fn line(&mut self, buf: &mut Vec<u8>, budget: usize) -> Result<(), String> {
        let cap = u64::try_from(budget).unwrap_or(u64::MAX).saturating_add(1);
        let mut capped = (&mut self.s).take(cap);
        let n = tokio::time::timeout(self.timeout, capped.read_until(b'\n', buf))
            .await
            .map_err(|_| "The server stopped answering".to_owned())?
            .map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("The connection closed".into());
        }
        if buf.len() > budget {
            return Err("The message is too large".into());
        }
        Ok(())
    }

    /// The status line, and for a multi-line `+OK` the dot-unstuffed body.
    async fn read(&mut self, multi: bool) -> Result<(String, Vec<u8>), String> {
        let mut first = Vec::new();
        self.line(&mut first, self.max).await?;
        let status = String::from_utf8_lossy(&first)
            .trim_end_matches(['\r', '\n'])
            .to_owned();
        let mut body = Vec::new();
        if multi && status.starts_with("+OK") {
            loop {
                let mut l = Vec::new();
                // The rest of the allowance, plus room for ".\r\n" and a stuffing dot.
                self.line(&mut l, self.max.saturating_sub(body.len()) + 3)
                    .await?;
                if l == b".\r\n" {
                    break;
                }
                // Undo dot-stuffing (RFC 1939 §3).
                body.extend_from_slice(if l.starts_with(b"..") { &l[1..] } else { &l });
                if body.len() > self.max {
                    return Err("The message is too large".into());
                }
            }
        }
        Ok((status, body))
    }

    async fn expect_ok(&mut self, multi: bool) -> Result<(String, Vec<u8>), String> {
        let (status, body) = self.read(multi).await?;
        if !status.starts_with("+OK") {
            let cut = super::js_slice(&status, 200);
            return Err(format!("The server answered: {cut}"));
        }
        Ok((status, body))
    }

    async fn command(&mut self, line: &str, multi: bool) -> Result<(String, Vec<u8>), String> {
        if line.contains(['\r', '\n']) {
            return Err("A POP3 command cannot contain a line break".into());
        }
        self.s
            .get_mut()
            .write_all(format!("{line}\r\n").as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        self.expect_ok(multi).await
    }

    /// `uidl()`: every message's number and unique id.
    ///
    /// # Errors
    /// The command failing.
    pub async fn uidl(&mut self) -> Result<Vec<(u32, String)>, String> {
        let (_, body) = self.command("UIDL", true).await?;
        Ok(String::from_utf8_lossy(&body)
            .split("\r\n")
            .filter_map(|l| {
                let mut it = l.split_whitespace();
                let num = it.next()?.parse::<u32>().ok().filter(|n| *n > 0)?;
                Some((num, it.next()?.to_owned()))
            })
            .collect())
    }

    /// `list()`: every message's number and size.
    ///
    /// # Errors
    /// The command failing.
    pub async fn list(&mut self) -> Result<Vec<(u32, u64)>, String> {
        let (_, body) = self.command("LIST", true).await?;
        Ok(String::from_utf8_lossy(&body)
            .split("\r\n")
            .filter_map(|l| {
                let mut it = l.split_whitespace();
                let num = it.next()?.parse::<u32>().ok().filter(|n| *n > 0)?;
                Some((num, it.next().and_then(|s| s.parse().ok()).unwrap_or(0)))
            })
            .collect())
    }

    /// `top(num, lines)`: the headers and `lines` lines of the body.
    ///
    /// # Errors
    /// The command failing (TOP is optional in RFC 1939).
    pub async fn top(&mut self, num: u32, lines: u32) -> Result<Vec<u8>, String> {
        Ok(self.command(&format!("TOP {num} {lines}"), true).await?.1)
    }

    /// `retr(num)`: the whole message.
    ///
    /// # Errors
    /// The command failing.
    pub async fn retr(&mut self, num: u32) -> Result<Vec<u8>, String> {
        Ok(self.command(&format!("RETR {num}"), true).await?.1)
    }

    /// `quit()`: end politely; never deletes (no DELE is ever sent).
    pub async fn quit(mut self) {
        let _ = self.command("QUIT", false).await;
        let _ = self.s.get_mut().shutdown().await;
    }
}

// ── IMAP ────────────────────────────────────────────────────────────

/// Log in over IMAP and log out (`ImapFlow` `connect` + `logout`).
async fn imap_login(
    pinned: &PinnedHost,
    server: &MailServer,
    password: &str,
) -> Result<(), String> {
    let tcp = connect(&pinned.address, server.port).await?;
    let name = servername(pinned);
    match server.security.as_str() {
        "tls" => imap_session(tls(tcp, &name).await?, server, password, true).await,
        "starttls" => {
            let mut plain = BufReader::new(tcp);
            imap_line(&mut plain).await?;
            plain
                .get_mut()
                .write_all(b"s0 STARTTLS\r\n")
                .await
                .map_err(|e| e.to_string())?;
            imap_tagged(&mut plain, "s0").await?;
            imap_session(
                tls(plain.into_inner(), &name).await?,
                server,
                password,
                false,
            )
            .await
        }
        _ => imap_session(tcp, server, password, true).await,
    }
}

async fn imap_session<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    server: &MailServer,
    password: &str,
    greeting: bool,
) -> Result<(), String> {
    let mut s = BufReader::new(stream);
    if greeting {
        let hello = imap_line(&mut s).await?;
        if hello.starts_with("* BYE") {
            return Err(hello.trim().to_owned());
        }
    }
    let login = format!(
        "c1 LOGIN {} {}\r\n",
        imap_quote(&server.username),
        imap_quote(password)
    );
    s.get_mut()
        .write_all(login.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    // ImapFlow flags a refused LOGIN as `authenticationFailed`.
    imap_tagged(&mut s, "c1")
        .await
        .map_err(|_| REFUSED.to_owned())?;
    let _ = s.get_mut().write_all(b"c2 LOGOUT\r\n").await;
    let _ = imap_tagged(&mut s, "c2").await;
    Ok(())
}

// ── The checks ──────────────────────────────────────────────────────

/// `checkIncoming`: log in to the incoming server and leave.
///
/// # Errors
/// The host refusal, the connection or login failure, or the deadline.
pub async fn check_incoming(account: &MailAccount, password: &str) -> Result<(), String> {
    let server = &account.incoming;
    let work = async {
        let pinned = pin_mail_host(&server.host, &server.security, account.local_network).await?;
        if account.protocol == "pop3" {
            let client = pop3_connect(&pinned, server, password).await?;
            client.quit().await;
            Ok(())
        } else {
            imap_login(&pinned, server, password).await
        }
    };
    tokio::time::timeout(CHECK_DEADLINE, work)
        .await
        .map_err(|_| deadline("The login check"))?
}

/// `openPop3`'s connection: the pinned host, a 30 s timeout.
///
/// # Errors
/// [`Pop3Client::connect`]'s.
pub async fn pop3_connect(
    pinned: &PinnedHost,
    server: &MailServer,
    password: &str,
) -> Result<Pop3Client, String> {
    Pop3Client::connect(&Pop3Options {
        pinned,
        port: server.port,
        security: &server.security,
        username: &server.username,
        password,
        timeout: TIMEOUT,
        max_response_bytes: MAX_RAW_BYTES + 1024 * 1024,
    })
    .await
}

/// `checkOutgoing`: log in to the SMTP server (nodemailer `verify`).
///
/// # Errors
/// The host refusal, the server's answer, or the deadline.
pub async fn check_outgoing(account: &MailAccount, password: &str) -> Result<(), String> {
    let Some(server) = &account.outgoing else {
        return Ok(());
    };
    let pinned = pin_mail_host(&server.host, &server.security, account.local_network).await?;
    let tls = match server.security.as_str() {
        "tls" | "starttls" => Some((
            server.security == "tls",
            TlsParameters::new(servername(&pinned)).map_err(|e| e.to_string())?,
        )),
        _ => None,
    };
    let credentials = Credentials::new(server.username.clone(), password.to_owned());
    let work = async {
        let hello = ClientId::default();
        let (wrapper, starttls) = match tls {
            Some((true, p)) => (Some(p), None),
            Some((false, p)) => (None, Some(p)),
            None => (None, None),
        };
        let mut conn = AsyncSmtpConnection::connect_tokio1(
            (pinned.address.as_str(), server.port),
            Some(TIMEOUT),
            &hello,
            wrapper,
            None,
        )
        .await?;
        let result = async {
            if let Some(p) = starttls {
                conn.starttls(p, &hello).await?;
            }
            conn.auth(DEFAULT_MECHANISMS, &credentials)
                .await
                .map(|_| ())
        }
        .await;
        match &result {
            Ok(()) => {
                let _ = conn.quit().await;
            }
            Err(_) => conn.abort().await,
        }
        result
    };
    match tokio::time::timeout(SEND_DEADLINE, work).await {
        Err(_) => Err(deadline("The login check")),
        Ok(Err(e)) => Err(smtp_error(&e, &pinned.address, server.port)),
        Ok(Ok(())) => Ok(()),
    }
}

/// `MailAccountTest`: what failed, per side (`None`: fine).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MailAccountTest {
    pub incoming: Option<String>,
    pub outgoing: Option<String>,
}

/// `failure(err)`: whitespace collapsed, at most 300 characters.
fn failure(e: &str) -> String {
    let collapsed = e.split_whitespace().collect::<Vec<_>>().join(" ");
    super::js_slice(&collapsed, 300).to_owned()
}

/// `testMailAccount`: log in to the account's servers with the stored passwords.
///
/// # Errors
/// A vault read failing.
pub async fn test_mail_account<H: MailHost>(
    host: &H,
    account: &MailAccount,
) -> Result<MailAccountTest, String> {
    let mut result = MailAccountTest {
        incoming: None,
        outgoing: None,
    };
    match host
        .password(&account.id, "incoming")
        .await?
        .filter(|p| !p.is_empty())
    {
        None => result.incoming = Some("No password is stored".into()),
        Some(p) => result.incoming = check_incoming(account, &p).await.err().map(|e| failure(&e)),
    }
    if account.outgoing.is_some() {
        match outgoing_password(host, account)
            .await?
            .filter(|p| !p.is_empty())
        {
            None => result.outgoing = Some("No password is stored".into()),
            Some(p) => {
                result.outgoing = check_outgoing(account, &p).await.err().map(|e| failure(&e));
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::sync::{Arc, Mutex};

    use base64::Engine as _;
    use tokio::net::TcpListener;

    use super::*;

    type Script = fn(&str) -> String;

    fn response_client(response: &[u8], max: usize) -> Pop3Client<std::io::Cursor<Vec<u8>>> {
        Pop3Client {
            s: BufReader::new(std::io::Cursor::new(response.to_vec())),
            timeout: Duration::from_secs(1),
            max,
        }
    }

    #[tokio::test]
    async fn pop3_response_size_boundary_and_dot_unstuffing() {
        let mut exact = response_client(b"+OK\r\n..x\r\n.\r\n", 5);
        assert_eq!(exact.read(true).await.unwrap().1, b".x\r\n");
        let mut too_big = response_client(b"+OK\r\n123456\r\n.\r\n", 5);
        assert_eq!(
            too_big.read(true).await.unwrap_err(),
            "The message is too large"
        );
        let mut aggregate = response_client(b"+OK\r\na\r\nb\r\n.\r\n", 5);
        assert_eq!(
            aggregate.read(true).await.unwrap_err(),
            "The message is too large"
        );
    }

    /// A server streaming bytes without a line break, in the status line or
    /// in a body, is cut off at the limit instead of filling memory.
    #[tokio::test]
    async fn pop3_unterminated_stream_stops_at_the_limit() {
        for head in [b"".as_slice(), b"+OK\r\nfirst\r\n".as_slice()] {
            let (client, mut peer) = tokio::io::duplex(4096);
            let head = head.to_vec();
            let feeder = tokio::spawn(async move {
                let chunk = [b'x'; 1024];
                let mut sent = peer.write_all(&head).await;
                while sent.is_ok() {
                    sent = peer.write_all(&chunk).await;
                }
            });
            // Unbounded, the read would only end at the 2 s timeout.
            let mut client = Pop3Client {
                s: BufReader::new(client),
                timeout: Duration::from_secs(2),
                max: 64 * 1024,
            };
            assert_eq!(
                client.read(true).await.unwrap_err(),
                "The message is too large"
            );
            drop(client);
            feeder.await.unwrap();
        }
    }

    #[tokio::test]
    async fn pop3_truncated_reply_and_refused_status_fail_loudly() {
        for bytes in [b"".as_slice(), b"+OK\r\nbody\r\n".as_slice()] {
            let mut client = response_client(bytes, 64);
            assert_eq!(
                client.read(true).await.unwrap_err(),
                "The connection closed"
            );
        }
        let mut client = response_client(b"-ERR unavailable\r\n", 64);
        assert_eq!(
            client.expect_ok(true).await.unwrap_err(),
            "The server answered: -ERR unavailable"
        );
    }

    #[tokio::test]
    async fn pop3_command_injection_writes_no_bytes() {
        use tokio::io::AsyncReadExt as _;
        for command in ["USER ann\r\nDELE 1", "PASS value\nQUIT"] {
            let (client, mut peer) = tokio::io::duplex(128);
            let mut client = Pop3Client {
                s: BufReader::new(client),
                timeout: Duration::from_secs(1),
                max: 64,
            };
            assert_eq!(
                client.command(command, false).await.unwrap_err(),
                "A POP3 command cannot contain a line break"
            );
            drop(client);
            let mut sent = Vec::new();
            peer.read_to_end(&mut sent).await.unwrap();
            assert!(sent.is_empty());
        }
    }

    /// A line server: `greeting`, then each command line answered by `script`
    /// ; every line received is logged.
    async fn server(greeting: &'static str, script: Script) -> (u16, Arc<Mutex<Vec<String>>>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let log = Arc::new(Mutex::new(Vec::new()));
        let seen = log.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = l.accept().await {
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut s = BufReader::new(stream);
                    let _ = s.get_mut().write_all(greeting.as_bytes()).await;
                    loop {
                        let mut line = String::new();
                        if s.read_line(&mut line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let line = line.trim_end().to_owned();
                        seen.lock().unwrap().push(line.clone());
                        let answer = script(&line);
                        let _ = s.get_mut().write_all(answer.as_bytes()).await;
                    }
                });
            }
        });
        (port, log)
    }

    fn pop3(line: &str) -> String {
        match line {
            "USER ann" => "+OK\r\n".into(),
            "PASS secret" => "+OK logged in\r\n".into(),
            l if l.starts_with("PASS ") => "-ERR [AUTH] wrong\r\n".into(),
            "UIDL" => "+OK\r\n1 u-1\r\n2 u-2\r\nbad\r\n.\r\n".into(),
            "LIST" => "+OK 2 messages\r\n1 120\r\n2 30\r\n.\r\n".into(),
            "TOP 1 0" => "+OK\r\nSubject: hi\r\n\r\n.\r\n".into(),
            "TOP 2 0" => "-ERR no TOP\r\n".into(),
            "RETR 1" => "+OK\r\nSubject: hi\r\n\r\n..dotted\r\nbody\r\n.\r\n".into(),
            "QUIT" => "+OK bye\r\n".into(),
            _ => "-ERR unknown\r\n".into(),
        }
    }

    fn imap(line: &str) -> String {
        if line == "c1 LOGIN \"ann\" \"secret\"" {
            "c1 OK LOGIN completed\r\n".into()
        } else if line.starts_with("c1 LOGIN") {
            "c1 NO [AUTHENTICATIONFAILED] Invalid credentials\r\n".into()
        } else if line == "c2 LOGOUT" {
            "* BYE\r\nc2 OK\r\n".into()
        } else {
            "* BAD\r\n".into()
        }
    }

    fn smtp(line: &str) -> String {
        let good = base64::engine::general_purpose::STANDARD.encode("\0ann\0secret");
        if line.starts_with("EHLO") {
            "250-fake\r\n250 AUTH PLAIN LOGIN\r\n".into()
        } else if line == format!("AUTH PLAIN {good}") {
            "235 2.7.0 Authentication successful\r\n".into()
        } else if line.starts_with("AUTH") {
            "535 5.7.8 Authentication   credentials invalid\r\n".into()
        } else if line == "QUIT" {
            "221 bye\r\n".into()
        } else {
            "502 no\r\n".into()
        }
    }

    fn account(protocol: &str, incoming: u16, outgoing: Option<u16>, local: bool) -> MailAccount {
        let side = |port| MailServer {
            host: "127.0.0.1".into(),
            port,
            security: "none".into(),
            username: "ann".into(),
        };
        serde_json::from_value(serde_json::json!({
            "id": "acc-1", "label": "Mail", "address": "ann@example.com", "displayName": null,
            "protocol": protocol, "incoming": side(incoming), "outgoing": outgoing.map(side),
            "enabled": true, "defaultProtectionLevel": null, "localNetwork": local,
            "lastSyncAt": null, "lastError": null,
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn pop3_reads_a_maildrop_without_deleting() {
        let (port, log) = server("+OK POP3 ready\r\n", pop3).await;
        let pinned = pin_mail_host("127.0.0.1", "none", true).await.unwrap();
        let mut c = pop3_connect(
            &pinned,
            &account("pop3", port, None, true).incoming,
            "secret",
        )
        .await
        .unwrap();
        assert_eq!(
            c.uidl().await.unwrap(),
            vec![(1, "u-1".to_owned()), (2, "u-2".to_owned())]
        );
        assert_eq!(c.list().await.unwrap(), vec![(1, 120), (2, 30)]);
        assert_eq!(c.top(1, 0).await.unwrap(), b"Subject: hi\r\n\r\n");
        assert_eq!(
            c.top(2, 0).await.unwrap_err(),
            "The server answered: -ERR no TOP"
        );
        assert_eq!(
            c.retr(1).await.unwrap(),
            b"Subject: hi\r\n\r\n.dotted\r\nbody\r\n"
        );
        c.quit().await;
        let seen = log.lock().unwrap().clone();
        assert!(!seen.iter().any(|l| l.starts_with("DELE")), "{seen:?}");
        assert_eq!(seen.last().map(String::as_str), Some("QUIT"));

        let wrong =
            pop3_connect(&pinned, &account("pop3", port, None, true).incoming, "nope").await;
        assert_eq!(wrong.err().as_deref(), Some(REFUSED));
    }

    #[tokio::test]
    async fn incoming_and_outgoing_checks() {
        let (imap_port, _) = server("* OK IMAP ready\r\n", imap).await;
        let (smtp_port, _) = server("220 fake ESMTP\r\n", smtp).await;
        let (pop_port, _) = server("+OK POP3 ready\r\n", pop3).await;
        let a = account("imap", imap_port, Some(smtp_port), true);
        check_incoming(&a, "secret").await.unwrap();
        assert_eq!(check_incoming(&a, "nope").await.unwrap_err(), REFUSED);
        check_outgoing(&a, "secret").await.unwrap();
        assert_eq!(
            failure(&check_outgoing(&a, "nope").await.unwrap_err()),
            "535 5.7.8 Authentication credentials invalid"
        );
        check_incoming(&account("pop3", pop_port, None, true), "secret")
            .await
            .unwrap();
        // Nothing listens: Node's socket error text.
        let closed = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        assert_eq!(
            check_incoming(&account("imap", closed, None, true), "secret")
                .await
                .unwrap_err(),
            format!("connect ECONNREFUSED 127.0.0.1:{closed}")
        );
    }

    #[tokio::test]
    async fn host_pinning_refuses_before_connecting() {
        let (port, log) = server("* OK IMAP ready\r\n", imap).await;
        // A local host without the admin's allowance.
        let a = account("imap", port, Some(port), false);
        let local = "127.0.0.1 is on the local network; only an admin can set up a mailbox there";
        assert_eq!(check_incoming(&a, "secret").await.unwrap_err(), local);
        assert_eq!(check_outgoing(&a, "secret").await.unwrap_err(), local);
        assert!(log.lock().unwrap().is_empty());
        // Plain text off the local network.
        let mut public = account("pop3", 110, Some(25), true);
        public.incoming.host = "93.184.216.34".into();
        public.outgoing.as_mut().unwrap().host = "93.184.216.34".into();
        let plain = "An unencrypted connection to 93.184.216.34 is refused; use TLS or STARTTLS";
        assert_eq!(check_incoming(&public, "x").await.unwrap_err(), plain);
        assert_eq!(check_outgoing(&public, "x").await.unwrap_err(), plain);
        // Ambiguous IP literals and bad names.
        assert_eq!(
            pin_mail_host("0x7f.1", "tls", true).await.unwrap_err(),
            "Ambiguous IP address: 0x7f.1"
        );
        assert_eq!(
            pin_mail_host("a b", "tls", true).await.unwrap_err(),
            "The host name is not valid"
        );
        let pinned = pin_mail_host("localhost", "tls", true).await.unwrap();
        assert!(pinned.local && pinned.servername.as_deref() == Some("localhost"));
    }
}
