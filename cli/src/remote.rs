//! A client for a server that runs, so that `query` needs no other program for it.
//!
//! It speaks as little of the protocol of PostgreSQL as that takes: a login with
//! SCRAM-SHA-256, and statements as text, which come back as text.

use std::{
    io::{self, IsTerminal, Read, Write},
    net::TcpStream,
    sync::Arc,
};

use bytes::BytesMut;
use fallible_iterator::FallibleIterator;
use postgres_protocol::{
    authentication::sasl::{ChannelBinding, SCRAM_SHA_256, ScramSha256},
    message::{
        backend::{ErrorFields, Message},
        frontend,
    },
};
use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{CryptoProvider, aws_lc_rs, verify_tls12_signature, verify_tls13_signature},
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use visaldb::{
    relational::{Decimal, Value},
    sql::QueryResult,
};

use crate::Failure;

/// What an address starts with.
const SCHEMES: [&str; 2] = ["postgres://", "postgresql://"];

/// The environment variables that the server makes its first user from. In its container they
/// are set, so there an address needs neither.
const USER: &str = "VISALDB_USER";
const PASSWORD: &str = "VISALDB_PASSWORD";

pub fn is_address(text: &str) -> bool {
    SCHEMES.iter().any(|scheme| text.starts_with(scheme))
}

#[derive(Debug, PartialEq)]
enum Tls {
    Never,
    /// If the server has it.
    Maybe,
    Always,
}

/// `postgres://user:password@host:port/database?sslmode=require`, of which only the host
/// has to be there.
#[derive(Debug, PartialEq)]
struct Address {
    host: String,
    port: u16,
    user: String,
    password: Option<String>,
    database: String,
    tls: Tls,
}

impl Address {
    fn parse(text: &str) -> Result<Self, String> {
        let chosen = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
        let rest = SCHEMES.iter().find_map(|scheme| text.strip_prefix(scheme));
        let rest = rest.ok_or("an address starts with postgres://")?;
        let (rest, options) = rest.split_once('?').unwrap_or((rest, ""));
        let (login, rest) = match rest.rsplit_once('@') {
            Some((login, rest)) => (Some(login), rest),
            None => (None, rest),
        };
        let (place, database) = rest.split_once('/').unwrap_or((rest, ""));
        // An address of IPv6 has colons of its own, and is in brackets.
        let (host, port) = match place.rsplit_once(':') {
            Some((host, port)) if !port.contains(']') => (host, Some(port)),
            _ => (place, None),
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if host.is_empty() {
            return Err("the address has no host, such as postgres://localhost".to_owned());
        }
        let port = match port {
            Some(port) => port
                .parse()
                .map_err(|_| format!("{port:?} is not a port"))?,
            None => 5432,
        };
        let (user, password) = match login.map(|login| login.split_once(':').unwrap_or((login, "")))
        {
            Some((user, password)) => (decoded(user)?, decoded(password)?),
            None => (String::new(), String::new()),
        };
        let filled = |text: String| Some(text).filter(|text| !text.is_empty());
        let mut tls = Tls::Maybe;
        for option in options.split('&').filter(|option| !option.is_empty()) {
            tls = match option {
                "sslmode=disable" => Tls::Never,
                "sslmode=prefer" => Tls::Maybe,
                "sslmode=require" => Tls::Always,
                other => {
                    return Err(format!(
                        "unknown option {other:?} in the address: there is only \
                         sslmode=disable, sslmode=prefer and sslmode=require"
                    ));
                }
            };
        }
        Ok(Self {
            host: host.to_owned(),
            port,
            user: filled(user)
                .or_else(|| chosen(USER))
                .unwrap_or_else(|| "postgres".to_owned()),
            password: filled(password).or_else(|| chosen(PASSWORD)),
            database: filled(decoded(database)?).unwrap_or_else(|| "postgres".to_owned()),
            tls,
        })
    }
}

/// Turns `%40` into `@` and so on, which is how an address has the characters that mean
/// something in it.
fn decoded(text: &str) -> Result<String, String> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let [first, others @ ..] = rest {
        rest = others;
        if *first != b'%' {
            bytes.push(*first);
            continue;
        }
        let digits = others
            .get(..2)
            .and_then(|digits| str::from_utf8(digits).ok());
        let byte = digits.and_then(|digits| u8::from_str_radix(digits, 16).ok());
        bytes.push(byte.ok_or_else(|| format!("{text:?} in the address has a % without a code"))?);
        rest = &others[2..];
    }
    String::from_utf8(bytes).map_err(|_| format!("{text:?} in the address is not UTF-8"))
}

enum Stream {
    Plain(TcpStream),
    Secure(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Read for Stream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(stream) => stream.read(buffer),
            Stream::Secure(stream) => stream.read(buffer),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(stream) => stream.write(buffer),
            Stream::Secure(stream) => stream.write(buffer),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(stream) => stream.flush(),
            Stream::Secure(stream) => stream.flush(),
        }
    }
}

/// Takes any certificate, as `sslmode=require` does: a server often has one that it made
/// itself, which nobody vouches for. So others cannot read along, but nothing proves that
/// this is the server that was meant. The password is safe anyway, as SCRAM never sends it.
#[derive(Debug)]
struct AnyCertificate(Arc<CryptoProvider>);

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _certificate: &CertificateDer<'_>,
        _others: &[CertificateDer<'_>],
        _name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.0.signature_verification_algorithms;
        verify_tls12_signature(message, certificate, signed, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.0.signature_verification_algorithms;
        verify_tls13_signature(message, certificate, signed, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// A connection to a server, with one session.
pub struct Client {
    stream: Stream,
    /// What came from the server and is not read yet.
    received: BytesMut,
    in_transaction: bool,
}

impl Client {
    /// Connects and logs in. Asks for the password if there is none and someone can type it.
    pub fn connect(address: &str) -> Result<Self, Failure> {
        let mut address = Address::parse(address)?;
        let place = format!("{}:{}", address.host, address.port);
        let failed = |error: &dyn std::fmt::Display| format!("cannot connect to {place}: {error}");
        let socket = TcpStream::connect((address.host.as_str(), address.port))
            .map_err(|error| failed(&error))?;
        socket.set_nodelay(true)?;
        let stream = secure(socket, &address).map_err(|error| failed(&error))?;
        let mut client = Self {
            stream,
            received: BytesMut::new(),
            in_transaction: false,
        };
        client
            .log_in(&mut address)
            .map_err(|error| failed(&error))?;
        Ok(client)
    }

    pub fn in_transaction(&self) -> bool {
        self.in_transaction
    }

    fn send(&mut self, message: &BytesMut) -> io::Result<()> {
        self.stream.write_all(message)?;
        self.stream.flush()
    }

    fn receive(&mut self) -> io::Result<Message> {
        loop {
            if let Some(message) = Message::parse(&mut self.received)? {
                return Ok(message);
            }
            let mut buffer = [0; 16 << 10];
            let count = self.stream.read(&mut buffer)?;
            if count == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the server closed the connection",
                ));
            }
            self.received.extend_from_slice(&buffer[..count]);
        }
    }

    fn log_in(&mut self, address: &mut Address) -> Result<(), Failure> {
        let mut message = BytesMut::new();
        let parameters = [
            ("user", address.user.as_str()),
            ("database", address.database.as_str()),
            ("client_encoding", "UTF8"),
            ("application_name", "visaldb query"),
        ];
        frontend::startup_message(parameters, &mut message)?;
        self.send(&message)?;
        let mut scram = None;
        loop {
            message.clear();
            match self.receive()? {
                Message::AuthenticationOk => {}
                Message::AuthenticationSasl(body) => {
                    if !body.mechanisms().any(|name| Ok(name == SCRAM_SHA_256))? {
                        return Err("the server has no login with SCRAM-SHA-256".into());
                    }
                    let password = match address.password.take() {
                        Some(password) => password,
                        None if io::stdin().is_terminal() => {
                            let prompt = format!("Password of {}: ", address.user);
                            rpassword::prompt_password(prompt)?
                        }
                        None => {
                            let reason = "the server asks for a password: put it in the \
                                          environment as";
                            return Err(format!("{reason} {PASSWORD}").into());
                        }
                    };
                    // Without the certificate in it, which a server does not insist on.
                    let binding = ChannelBinding::unsupported();
                    let first = ScramSha256::new(password.as_bytes(), binding);
                    frontend::sasl_initial_response(SCRAM_SHA_256, first.message(), &mut message)?;
                    self.send(&message)?;
                    scram = Some(first);
                }
                Message::AuthenticationSaslContinue(body) => {
                    let scram = scram.as_mut().ok_or("the server answered out of turn")?;
                    scram.update(body.data())?;
                    frontend::sasl_response(scram.message(), &mut message)?;
                    self.send(&message)?;
                }
                Message::AuthenticationSaslFinal(body) => {
                    let scram = scram.as_mut().ok_or("the server answered out of turn")?;
                    scram.finish(body.data())?;
                }
                Message::ErrorResponse(body) => return Err(problem(body.fields()).into()),
                Message::NoticeResponse(body) => eprintln!("{}", notice(body.fields())),
                Message::ReadyForQuery(_) => return Ok(()),
                Message::ParameterStatus(_) | Message::BackendKeyData(_) => {}
                _ => return Err("the server asks for a login that is not SCRAM-SHA-256".into()),
            }
        }
    }

    /// Runs one statement. Notices are printed as they come.
    pub fn execute(&mut self, statement: &str) -> Result<QueryResult, Failure> {
        let mut message = BytesMut::new();
        frontend::query(statement, &mut message)?;
        self.send(&message)?;
        let mut result = QueryResult::default();
        let mut numbers = Vec::new();
        let mut failure = None;
        loop {
            match self.receive()? {
                Message::RowDescription(body) => {
                    let mut fields = body.fields();
                    while let Some(field) = fields.next()? {
                        result.columns.push(field.name().to_owned());
                        result.types.push(None);
                        numbers.push(field.type_oid());
                    }
                }
                Message::DataRow(body) => {
                    let buffer = body.buffer();
                    let mut ranges = body.ranges();
                    let mut row = Vec::with_capacity(numbers.len());
                    while let Some(range) = ranges.next()? {
                        let text = range.map(|range| String::from_utf8_lossy(&buffer[range]));
                        let number = numbers.get(row.len()).copied().unwrap_or_default();
                        row.push(text.map_or(Value::Null, |text| value(number, text.into_owned())));
                    }
                    result.rows.push(row);
                }
                Message::CommandComplete(body) => {
                    // Such as `INSERT 0 3`: the last word is the number of rows.
                    let count = body
                        .tag()?
                        .rsplit(' ')
                        .next()
                        .and_then(|word| word.parse().ok());
                    result.changes = count.unwrap_or(0);
                }
                Message::CopyInResponse(_) => {
                    let mut message = BytesMut::new();
                    frontend::copy_fail("query cannot send the rows of a COPY", &mut message)?;
                    self.send(&message)?;
                }
                Message::ErrorResponse(body) => {
                    failure = Some(format!("error: {}", problem(body.fields())));
                }
                Message::NoticeResponse(body) => eprintln!("{}", notice(body.fields())),
                Message::ReadyForQuery(body) => {
                    self.in_transaction = body.status() != b'I';
                    return match failure {
                        Some(failure) => Err(failure.into()),
                        None => Ok(result),
                    };
                }
                _ => {}
            }
        }
    }
}

/// Starts TLS if the address and the server want it.
fn secure(mut socket: TcpStream, address: &Address) -> Result<Stream, Failure> {
    if address.tls == Tls::Never {
        return Ok(Stream::Plain(socket));
    }
    let mut message = BytesMut::new();
    frontend::ssl_request(&mut message);
    socket.write_all(&message)?;
    let mut answer = [0];
    socket.read_exact(&mut answer)?;
    if answer != *b"S" {
        return match address.tls {
            Tls::Always => {
                Err("the server has no TLS, and the address says sslmode=require".into())
            }
            _ => Ok(Stream::Plain(socket)),
        };
    }
    let provider = Arc::new(aws_lc_rs::default_provider());
    let config = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCertificate(provider)))
        .with_no_client_auth();
    let name = ServerName::try_from(address.host.clone())?;
    let connection = ClientConnection::new(Arc::new(config), name)?;
    Ok(Stream::Secure(Box::new(StreamOwned::new(
        connection, socket,
    ))))
}

/// The value of a text from the server, so that it is printed like one from a directory.
/// `number` says which type of PostgreSQL it is.
fn value(number: u32, text: String) -> Value {
    let known = match number {
        16 => Some(Value::Boolean(text == "t")),
        20 | 21 | 23 => text.parse().ok().map(Value::Integer),
        700 | 701 => text.parse().ok().map(Value::Real),
        1700 => Decimal::parse_exact(&text).map(Value::Decimal),
        17 => blob(&text).map(Value::Blob),
        _ => None,
    };
    known.unwrap_or(Value::Text(text))
}

/// The bytes of a text such as `\x01ff`.
fn blob(text: &str) -> Option<Vec<u8>> {
    let digits = text.strip_prefix("\\x")?.as_bytes();
    let bytes = digits.chunks(2).map(|pair| {
        let pair = str::from_utf8(pair).ok().filter(|pair| pair.len() == 2)?;
        u8::from_str_radix(pair, 16).ok()
    });
    bytes.collect()
}

/// The parts of an error or a notice: how bad it is, what it says, and the detail and hint.
fn parts(mut fields: ErrorFields<'_>) -> [String; 4] {
    let mut parts = [const { String::new() }; 4];
    while let Ok(Some(field)) = fields.next() {
        let at = match field.type_() {
            b'S' => 0,
            b'M' => 1,
            b'D' => 2,
            b'H' => 3,
            _ => continue,
        };
        parts[at] = String::from_utf8_lossy(field.value_bytes()).into_owned();
    }
    parts
}

fn with_more(mut text: String, detail: &str, hint: &str) -> String {
    for (what, more) in [("DETAIL", detail), ("HINT", hint)] {
        if !more.is_empty() {
            text += &format!("\n{what}: {more}");
        }
    }
    text
}

fn problem(fields: ErrorFields<'_>) -> String {
    let [_, message, detail, hint] = parts(fields);
    with_more(message, &detail, &hint)
}

fn notice(fields: ErrorFields<'_>) -> String {
    let [severity, message, detail, hint] = parts(fields);
    with_more(format!("{severity}: {message}"), &detail, &hint)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_needs_only_the_host() {
        let address = Address::parse("postgres://ana:p%40ss@[::1]:6000/shop?sslmode=require");
        let expected = Address {
            host: "::1".to_owned(),
            port: 6000,
            user: "ana".to_owned(),
            password: Some("p@ss".to_owned()),
            database: "shop".to_owned(),
            tls: Tls::Always,
        };
        assert_eq!(address, Ok(expected));
        let address = Address::parse("postgresql://ana@db.example.com").unwrap();
        assert_eq!(
            (address.host.as_str(), address.port),
            ("db.example.com", 5432)
        );
        assert_eq!(
            (address.user.as_str(), address.database.as_str()),
            ("ana", "postgres")
        );
        assert_eq!(address.tls, Tls::Maybe);
        for wrong in [
            "postgres://",
            "postgres://host:port",
            "postgres://host?ssl=true",
            "postgres://a%4@host",
        ] {
            assert!(Address::parse(wrong).is_err(), "{wrong}");
        }
    }
}
