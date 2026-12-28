//! The byte stream between the client and the server: a handshake, followed by
//! length-delimited bincode messages with bounded sizes.

use std::fmt;
use std::io::{self, Write};
use std::time::Duration;

use bincode::config::{Configuration, Limit, LittleEndian, Varint};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter,
};

/// Both sides must speak exactly this version.
pub(crate) const PROTOCOL_VERSION: u32 = 5;
const MAGIC: &[u8; 8] = b"DUETRPC\0";
const PREAMBLE_BYTES: usize = MAGIC.len() + std::mem::size_of::<u32>();

pub(crate) const STARTUP_TIMEOUT_ENV: &str = "DUET_STARTUP_TIMEOUT_MS";
const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
/// How long and how much to keep reading once the peer's output turns out not to be
/// Duet's, so that the error can quote it.
const STRAY_OUTPUT_GRACE: Duration = Duration::from_millis(200);
const MAX_STRAY_OUTPUT_BYTES: usize = 256;

pub(crate) const MAX_FRAME_BYTES: usize = 128 * 1024 * 1024;
/// Scans and plans of trees with millions of files take more than one frame.
pub(crate) const MAX_MESSAGE_BYTES: usize = 1024 * 1024 * 1024;
/// Counts decoded values. Their variable-length encoding takes at least an eighth of
/// that, so this admits every message that the other limit does.
const DECODE_LIMIT_BYTES: usize = MAX_MESSAGE_BYTES.saturating_mul(8);

const HEADER_BYTES: usize = 5;
const FLAG_FINAL: u8 = 0;
const FLAG_MORE: u8 = 1;

fn config() -> Configuration<LittleEndian, Varint, Limit<DECODE_LIMIT_BYTES>> {
    bincode::config::standard().with_limit::<DECODE_LIMIT_BYTES>()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RpcErrorKind {
    /// The server refused or failed an operation. The connection stays usable.
    Operation,
    /// A message was not sent because it is too large. The connection stays usable.
    TooLarge,
    /// The other side closed the connection.
    Disconnected,
    /// The connection cannot be used anymore.
    Transport,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcError {
    pub kind: RpcErrorKind,
    message: String,
}

pub type RpcResult<T> = Result<T, RpcError>;

impl RpcError {
    pub fn new(kind: RpcErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    fn transport(message: impl Into<String>) -> Self {
        Self::new(RpcErrorKind::Transport, message)
    }

    fn io(operation: &str, error: io::Error) -> Self {
        let kind = match error.kind() {
            io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe => RpcErrorKind::Disconnected,
            _ => RpcErrorKind::Transport,
        };
        Self::new(kind, format!("unable to {operation}: {error}"))
    }
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RpcError {}

/// How long to wait for the server to start.
pub(crate) fn startup_timeout() -> Duration {
    match std::env::var(STARTUP_TIMEOUT_ENV) {
        Ok(value) => match value.parse() {
            Ok(milliseconds) if milliseconds > 0 => Duration::from_millis(milliseconds),
            _ => {
                log::warn!("ignoring invalid {STARTUP_TIMEOUT_ENV}={value:?}");
                DEFAULT_STARTUP_TIMEOUT
            }
        },
        Err(_) => DEFAULT_STARTUP_TIMEOUT,
    }
}

#[derive(Debug, Clone, Copy)]
struct Limits {
    frame: usize,
    message: usize,
}

const LIMITS: Limits = Limits {
    frame: MAX_FRAME_BYTES,
    message: MAX_MESSAGE_BYTES,
};

/// A connection whose handshake has succeeded.
pub(crate) struct Transport {
    reader: BufReader<Box<dyn AsyncRead + Send + Unpin>>,
    writer: BufWriter<Box<dyn AsyncWrite + Send + Unpin>>,
    limits: Limits,
    /// Set while a message is in transit. If that fails or is cancelled, the position
    /// in the stream is unknown, so nothing may be read from or written to it again.
    broken: bool,
}

impl Transport {
    fn new(
        reader: impl AsyncRead + Send + Unpin + 'static,
        writer: impl AsyncWrite + Send + Unpin + 'static,
    ) -> Self {
        Self {
            reader: BufReader::new(Box::new(reader)),
            writer: BufWriter::new(Box::new(writer)),
            limits: LIMITS,
            broken: false,
        }
    }

    /// Connect to a server that is starting up.
    pub(crate) async fn connect(
        reader: impl AsyncRead + Send + Unpin + 'static,
        writer: impl AsyncWrite + Send + Unpin + 'static,
        timeout: Duration,
    ) -> RpcResult<Self> {
        let mut transport = Self::new(reader, writer);
        let sent = transport.send_preamble(PROTOCOL_VERSION).await;
        let mut received = Vec::new();
        let result = match tokio::time::timeout(
            timeout,
            read_preamble(&mut transport.reader, &mut received),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => {
                return Err(RpcError::transport(format!(
                    "the duet server did not answer within {} seconds{}. Check that the server \
                     command starts duet, and that duet is up to date on both sides; releases \
                     before protocol {PROTOCOL_VERSION} do not answer. Set {STARTUP_TIMEOUT_ENV} \
                     to wait longer",
                    timeout.as_secs_f64(),
                    quote_received(&received),
                )));
            }
        };
        match result {
            Ok(PROTOCOL_VERSION) => sent.map(|()| transport),
            Ok(version) => Err(version_mismatch("server", version)),
            Err(PreambleError::Unexpected) => {
                // Whoever wrote this may still be writing.
                let remaining = MAX_STRAY_OUTPUT_BYTES.saturating_sub(received.len()) as u64;
                let _ = tokio::time::timeout(
                    STRAY_OUTPUT_GRACE,
                    (&mut transport.reader)
                        .take(remaining)
                        .read_to_end(&mut received),
                )
                .await;
                Err(RpcError::transport(format!(
                    "the server command printed something other than duet's protocol{}. Check \
                     that shell startup files such as .bashrc print nothing in non-interactive \
                     sessions, and that the command starts duet",
                    quote_received(&received),
                )))
            }
            Err(PreambleError::Closed) => Err(RpcError::new(
                RpcErrorKind::Disconnected,
                format!(
                    "the server command exited before duet answered{}. Check that it starts \
                     duet, and that duet is installed there",
                    quote_received(&received),
                ),
            )),
            Err(PreambleError::Io(error)) => {
                Err(RpcError::io("read from the starting duet server", error))
            }
        }
    }

    /// Answer a client.
    pub(crate) async fn accept(
        reader: impl AsyncRead + Send + Unpin + 'static,
        writer: impl AsyncWrite + Send + Unpin + 'static,
    ) -> RpcResult<Self> {
        let mut transport = Self::new(reader, writer);
        transport.send_preamble(PROTOCOL_VERSION).await?;
        let mut received = Vec::new();
        match read_preamble(&mut transport.reader, &mut received).await {
            Ok(PROTOCOL_VERSION) => Ok(transport),
            Ok(version) => Err(version_mismatch("client", version)),
            // Do not wait for more: the client may be waiting for an answer.
            Err(PreambleError::Unexpected) => Err(RpcError::transport(format!(
                "the client does not speak protocol {PROTOCOL_VERSION}{}; use the same version \
                 of duet on both sides",
                quote_received(&received),
            ))),
            Err(PreambleError::Closed) => Err(RpcError::new(
                RpcErrorKind::Disconnected,
                "the client closed the connection before sending anything",
            )),
            Err(PreambleError::Io(error)) => Err(RpcError::io("read from the client", error)),
        }
    }

    async fn send_preamble(&mut self, version: u32) -> RpcResult<()> {
        let mut preamble = [0; PREAMBLE_BYTES];
        preamble[..MAGIC.len()].copy_from_slice(MAGIC);
        preamble[MAGIC.len()..].copy_from_slice(&version.to_le_bytes());
        let write = async {
            self.writer.write_all(&preamble).await?;
            self.writer.flush().await
        };
        write
            .await
            .map_err(|error| RpcError::io("start the duet protocol", error))
    }

    /// Fails without sending anything if the message is too large.
    pub(crate) fn encode<T: Serialize>(&self, message: &T) -> RpcResult<Vec<u8>> {
        let mut buffer = BoundedBuffer {
            bytes: Vec::new(),
            limit: self.limits.message,
            exceeded: false,
        };
        match bincode::serde::encode_into_std_write(message, &mut buffer, config()) {
            Ok(_) => Ok(buffer.bytes),
            Err(_) if buffer.exceeded => Err(self.too_large()),
            Err(error) => Err(RpcError::new(
                RpcErrorKind::Operation,
                format!("unable to encode a message: {error}"),
            )),
        }
    }

    fn too_large(&self) -> RpcError {
        RpcError::new(
            RpcErrorKind::TooLarge,
            format!(
                "a message between the duet client and server exceeds {}; synchronize fewer \
                 files at once by restricting the sync to a subdirectory",
                indicatif::HumanBytes(self.limits.message as u64)
            ),
        )
    }

    /// Like `encode`, leaves the connection usable if the message is too large.
    pub(crate) async fn send(&mut self, message: &[u8]) -> RpcResult<()> {
        if message.len() > self.limits.message {
            return Err(self.too_large());
        }
        self.start_transfer()?;
        self.write_frames(message)
            .await
            .map_err(|error| RpcError::io("send a message", error))?;
        self.broken = false;
        Ok(())
    }

    async fn write_frames(&mut self, message: &[u8]) -> io::Result<()> {
        let mut rest = message;
        loop {
            let (frame, more) = rest.split_at(rest.len().min(self.limits.frame));
            let flag = if more.is_empty() {
                FLAG_FINAL
            } else {
                FLAG_MORE
            };
            self.writer
                .write_all(&frame_header(frame.len(), flag))
                .await?;
            self.writer.write_all(frame).await?;
            if more.is_empty() {
                return self.writer.flush().await;
            }
            rest = more;
        }
    }

    /// Returns `None` if the other side closed the connection between messages.
    pub(crate) async fn receive<T: DeserializeOwned>(&mut self) -> RpcResult<Option<T>> {
        self.start_transfer()?;
        let Some(message) = self.read_frames().await? else {
            return Ok(None);
        };
        let (value, consumed) = bincode::serde::decode_from_slice(&message, config())
            .map_err(|error| RpcError::transport(format!("unable to decode a message: {error}")))?;
        if consumed != message.len() {
            return Err(RpcError::transport(format!(
                "a message has {} unexpected trailing bytes",
                message.len() - consumed
            )));
        }
        self.broken = false;
        Ok(Some(value))
    }

    async fn read_frames(&mut self) -> RpcResult<Option<Vec<u8>>> {
        let read_error = |error| RpcError::io("receive a message", error);
        let mut message = Vec::new();
        let mut header = [0; HEADER_BYTES];
        // Between messages is the only place where the connection may end.
        if self.reader.fill_buf().await.map_err(read_error)?.is_empty() {
            return Ok(None);
        }
        loop {
            self.reader
                .read_exact(&mut header)
                .await
                .map_err(read_error)?;
            if self.read_frame(header, &mut message).await? {
                return Ok(Some(message));
            }
        }
    }

    /// Append the contents of a frame to `message`, and return whether it is the last.
    async fn read_frame(
        &mut self,
        header: [u8; HEADER_BYTES],
        message: &mut Vec<u8>,
    ) -> RpcResult<bool> {
        let [a, b, c, d, flag] = header;
        let length = u32::from_le_bytes([a, b, c, d]) as usize;
        if flag != FLAG_FINAL && flag != FLAG_MORE || flag == FLAG_MORE && length == 0 {
            return Err(RpcError::transport("received an invalid message frame"));
        }
        if length > self.limits.frame {
            return Err(RpcError::transport(format!(
                "received a message frame of {length} bytes, but at most {} are allowed",
                self.limits.frame
            )));
        }
        let total = message.len() + length;
        if total > self.limits.message {
            return Err(RpcError::transport(format!(
                "received a message of more than {} bytes",
                self.limits.message
            )));
        }
        // The buffer grows as the contents arrive, whatever the header claims.
        (&mut self.reader)
            .take(length as u64)
            .read_to_end(message)
            .await
            .map_err(|error| RpcError::io("receive a message", error))?;
        if message.len() != total {
            return Err(RpcError::new(
                RpcErrorKind::Disconnected,
                "the connection closed in the middle of a message",
            ));
        }
        Ok(flag == FLAG_FINAL)
    }

    fn start_transfer(&mut self) -> RpcResult<()> {
        if self.broken {
            return Err(RpcError::transport(
                "the connection failed earlier and cannot be used anymore",
            ));
        }
        self.broken = true;
        Ok(())
    }
}

fn frame_header(length: usize, flag: u8) -> [u8; HEADER_BYTES] {
    let [a, b, c, d] = (length as u32).to_le_bytes();
    [a, b, c, d, flag]
}

enum PreambleError {
    Unexpected,
    Closed,
    Io(io::Error),
}

/// Read the version the other side speaks, stopping at the first byte that cannot be
/// part of a handshake. `received` keeps everything that was read.
async fn read_preamble(
    reader: &mut (impl AsyncRead + Unpin),
    received: &mut Vec<u8>,
) -> Result<u32, PreambleError> {
    while received.len() < PREAMBLE_BYTES {
        let mut buffer = [0; PREAMBLE_BYTES];
        let wanted = PREAMBLE_BYTES - received.len();
        let read = reader
            .read(&mut buffer[..wanted])
            .await
            .map_err(PreambleError::Io)?;
        if read == 0 {
            return Err(PreambleError::Closed);
        }
        received.extend_from_slice(&buffer[..read]);
        let magic = received.len().min(MAGIC.len());
        if received[..magic] != MAGIC[..magic] {
            return Err(PreambleError::Unexpected);
        }
    }
    let mut version = [0; 4];
    version.copy_from_slice(&received[MAGIC.len()..]);
    Ok(u32::from_le_bytes(version))
}

fn version_mismatch(peer: &str, version: u32) -> RpcError {
    RpcError::transport(format!(
        "protocol version mismatch: the {peer} speaks version {version}, but this duet needs \
         version {PROTOCOL_VERSION}; use the same version of duet on both sides"
    ))
}

fn quote_received(received: &[u8]) -> String {
    if received.is_empty() {
        String::new()
    } else {
        // Debug formatting escapes control characters.
        format!(": {:?}", String::from_utf8_lossy(received))
    }
}

struct BoundedBuffer {
    bytes: Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl Write for BoundedBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit - self.bytes.len() {
            self.exceeded = true;
            return Err(io::Error::other("message is too large"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, split, DuplexStream};

    const TIMEOUT: Duration = Duration::from_secs(20);

    fn connection(stream: DuplexStream) -> Transport {
        let (reader, writer) = split(stream);
        Transport::new(reader, writer)
    }

    fn pair(limits: Limits) -> (Transport, Transport) {
        let (client, server) = duplex(64);
        let (mut client, mut server) = (connection(client), connection(server));
        client.limits = limits;
        server.limits = limits;
        (client, server)
    }

    fn small_limits() -> Limits {
        Limits {
            frame: 16,
            message: 40,
        }
    }

    async fn connect(stream: DuplexStream, timeout: Duration) -> RpcResult<Transport> {
        let (reader, writer) = split(stream);
        Transport::connect(reader, writer, timeout).await
    }

    async fn accept(stream: DuplexStream) -> RpcResult<Transport> {
        let (reader, writer) = split(stream);
        Transport::accept(reader, writer).await
    }

    fn preamble(version: u32) -> Vec<u8> {
        [&MAGIC[..], &version.to_le_bytes()].concat()
    }

    fn error<T>(result: RpcResult<T>) -> RpcError {
        match result {
            Ok(_) => panic!("unexpectedly succeeded"),
            Err(error) => error,
        }
    }

    /// What a client reports when the server's output starts with `output`, and then
    /// either ends or stays open.
    async fn connect_error(output: &[u8], close: bool, timeout: Duration) -> RpcError {
        let (client, mut server) = duplex(1024);
        server.write_all(output).await.unwrap();
        let _open = (!close).then_some(server);
        error(connect(client, timeout).await)
    }

    #[tokio::test]
    async fn both_sides_exchange_messages_after_the_handshake() {
        let (client, server) = duplex(64);
        let (client, server) = tokio::join!(connect(client, TIMEOUT), accept(server));
        let (mut client, mut server) = (client.unwrap(), server.unwrap());

        for message in ["request", "", "another request"] {
            let bytes = client.encode(&message).unwrap();
            let (sent, received) = tokio::join!(client.send(&bytes), server.receive::<String>());
            sent.unwrap();
            assert_eq!(received.unwrap().as_deref(), Some(message));
        }
        drop(client);
        assert_eq!(server.receive::<String>().await.unwrap(), None);
    }

    #[tokio::test]
    async fn stray_server_output_is_quoted() {
        // An open connection must not make this wait for the timeout.
        for close in [false, true] {
            let error = connect_error(b"Welcome!\nLast login: \x1b[2J", close, TIMEOUT).await;
            assert_eq!(error.kind, RpcErrorKind::Transport);
            let message = error.to_string();
            assert!(
                message.contains(r#""Welcome!\nLast login: \u{1b}[2J""#),
                "{}",
                message
            );
            assert!(message.contains(".bashrc"), "{}", message);
        }
        // It can start like the handshake.
        let error = connect_error(b"DUET is great", false, TIMEOUT).await;
        assert!(error.to_string().contains("DUET is great"), "{}", error);

        let long = vec![b'x'; 1000];
        let message = connect_error(&long, false, TIMEOUT).await.to_string();
        assert!(message.contains(&"x".repeat(MAX_STRAY_OUTPUT_BYTES)));
        assert!(!message.contains(&"x".repeat(MAX_STRAY_OUTPUT_BYTES + 1)));
    }

    #[tokio::test]
    async fn stray_output_that_arrives_slowly_is_quoted_in_full() {
        let (client, mut server) = duplex(1024);
        let write = async {
            server.write_all(b"Wel").await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            server.write_all(b"come").await.unwrap();
        };
        let (result, ()) = tokio::join!(connect(client, TIMEOUT), write);
        let error = error(result);
        assert!(error.to_string().contains("\"Welcome\""), "{}", error);
    }

    #[tokio::test]
    async fn silent_servers_time_out() {
        for output in [&b""[..], &MAGIC[..4], &preamble(PROTOCOL_VERSION)[..10]] {
            let error = connect_error(output, false, Duration::from_millis(50)).await;
            assert_eq!(error.kind, RpcErrorKind::Transport);
            let message = error.to_string();
            assert!(message.contains("within 0.05 seconds"), "{}", message);
            assert!(message.contains(STARTUP_TIMEOUT_ENV), "{}", message);
        }
    }

    #[tokio::test]
    async fn servers_that_exit_early_are_reported() {
        for output in [&b""[..], &MAGIC[..4]] {
            let error = connect_error(output, true, TIMEOUT).await;
            assert_eq!(error.kind, RpcErrorKind::Disconnected);
            assert!(error.to_string().contains("exited before"), "{}", error);
        }
    }

    #[tokio::test]
    async fn both_sides_reject_other_protocol_versions() {
        for version in [0, PROTOCOL_VERSION - 1, PROTOCOL_VERSION + 1, u32::MAX] {
            let from_server = connect_error(&preamble(version), false, TIMEOUT).await;
            let (mut client, server) = duplex(1024);
            client.write_all(&preamble(version)).await.unwrap();
            let from_client = error(accept(server).await);

            for (error, peer) in [(from_server, "server"), (from_client, "client")] {
                let expected = format!("the {peer} speaks version {version}, ");
                assert!(error.to_string().contains(&expected), "{}", error);
            }
            // The client learns the server's version, and can report the mismatch too.
            let mut answer = vec![0; PREAMBLE_BYTES];
            client.read_exact(&mut answer).await.unwrap();
            assert_eq!(answer, preamble(PROTOCOL_VERSION));
        }
    }

    #[tokio::test]
    async fn servers_reject_clients_without_a_handshake() {
        let (mut client, server) = duplex(1024);
        client.write_all(b"\x05\0\0\0hello").await.unwrap();
        let unknown = error(accept(server).await);
        assert!(
            unknown.to_string().contains("does not speak"),
            "{}",
            unknown
        );

        let (client, server) = duplex(1024);
        drop(client);
        // Whether writing or reading fails first does not matter.
        assert_eq!(error(accept(server).await).kind, RpcErrorKind::Disconnected);
    }

    #[tokio::test]
    async fn messages_can_span_frames() {
        // Encoded, these take up to one byte less, as much as, and more than a frame.
        for length in [0, 14, 15, 16, 31, 39] {
            let (mut client, mut server) = pair(small_limits());
            let message = "m".repeat(length);
            let bytes = client.encode(&message).unwrap();
            assert_eq!(bytes.len(), length + 1);
            for _ in 0..2 {
                let (sent, received) =
                    tokio::join!(client.send(&bytes), server.receive::<String>());
                sent.unwrap();
                assert_eq!(received.unwrap().as_deref(), Some(&*message));
            }
        }
    }

    #[tokio::test]
    async fn oversized_messages_are_not_sent() {
        let (mut client, mut server) = pair(small_limits());
        let unsent = client.send(&[0; 41]).await.unwrap_err();
        for error in [client.encode(&"m".repeat(40)).unwrap_err(), unsent] {
            assert_eq!(error.kind, RpcErrorKind::TooLarge);
            assert!(error.to_string().contains("40 B"), "{}", error);
        }

        // The connection still works.
        let bytes = client.encode(&"small").unwrap();
        let (sent, received) = tokio::join!(client.send(&bytes), server.receive::<String>());
        sent.unwrap();
        assert_eq!(received.unwrap().as_deref(), Some("small"));
    }

    /// What receiving the raw `bytes` reports, after which the connection is unusable.
    async fn receive_error(limits: Limits, bytes: &[u8]) -> RpcError {
        let (mut client, server) = duplex(1024);
        let mut server = connection(server);
        server.limits = limits;
        client.write_all(bytes).await.unwrap();
        // Reading beyond the frame would wait forever.
        let received = tokio::time::timeout(TIMEOUT, server.receive::<String>()).await;
        let result = error(received.unwrap());
        for later in [
            error(server.receive::<String>().await),
            error(server.send(b"").await),
        ] {
            assert!(later.to_string().contains("failed earlier"), "{}", later);
        }
        result
    }

    #[tokio::test]
    async fn oversized_frames_and_messages_are_rejected_from_their_headers() {
        for length in [MAX_FRAME_BYTES + 1, u32::MAX as usize] {
            let error = receive_error(LIMITS, &frame_header(length, FLAG_FINAL)).await;
            assert!(error.to_string().contains("message frame of"), "{}", error);
        }

        let mut bytes = Vec::new();
        for length in [16, 16, 9] {
            bytes.extend_from_slice(&frame_header(length, FLAG_MORE));
            if length == 16 {
                bytes.extend_from_slice(&[b'x'; 16]);
            }
        }
        let error = receive_error(small_limits(), &bytes).await;
        assert!(
            error.to_string().contains("more than 40 bytes"),
            "{}",
            error
        );
    }

    #[tokio::test]
    async fn malformed_messages_are_rejected() {
        let frame = |flag, contents: &[u8]| {
            let mut bytes = frame_header(contents.len(), flag).to_vec();
            bytes.extend_from_slice(contents);
            bytes
        };
        for (bytes, expected) in [
            (frame(2, b""), "invalid message frame"),
            // This could go on forever without ever reaching a limit.
            (frame(FLAG_MORE, b""), "invalid message frame"),
            (frame(FLAG_FINAL, b"\x01ab"), "1 unexpected trailing bytes"),
            (frame(FLAG_FINAL, b"\x05ab"), "unable to decode"),
            (frame(FLAG_FINAL, b""), "unable to decode"),
            // A string that claims to have more bytes than any message.
            (
                frame(FLAG_FINAL, b"\xfd\xff\xff\xff\xff\xff\xff\xff\x7f"),
                "unable to decode",
            ),
        ] {
            let error = receive_error(LIMITS, &bytes).await;
            assert!(error.to_string().contains(expected), "{}", error);
        }
    }

    #[tokio::test]
    async fn connections_that_end_inside_a_message_are_errors() {
        let bytes = [&frame_header(4, FLAG_FINAL)[..], b"\x03abc"].concat();
        for end in 1..bytes.len() {
            let (mut client, server) = duplex(64);
            client.write_all(&bytes[..end]).await.unwrap();
            drop(client);
            let error = error(connection(server).receive::<String>().await);
            assert_eq!(error.kind, RpcErrorKind::Disconnected, "{}: {}", end, error);
        }
    }

    #[tokio::test]
    async fn cancelled_transfers_make_the_connection_unusable() {
        let (mut client, _server) = pair(LIMITS);
        let message = vec![0; 1024 * 1024];
        let send = tokio::time::timeout(Duration::from_millis(20), client.send(&message));
        assert!(send.await.is_err());
        assert!(client.send(b"").await.is_err());
    }

    #[test]
    fn the_decode_limit_admits_the_densest_messages() {
        // Zeros in 64-bit fields have the shortest encoding for their size.
        const LENGTH: usize = 1000;
        let encoded = connection(duplex(1).0).encode(&vec![0u64; LENGTH]).unwrap();
        assert_eq!(encoded.len(), LENGTH + 3);
        const LIMIT: usize = (LENGTH + 3) * (DECODE_LIMIT_BYTES / MAX_MESSAGE_BYTES);
        let config = bincode::config::standard().with_limit::<LIMIT>();
        let (decoded, _) =
            bincode::serde::decode_from_slice::<Vec<u64>, _>(&encoded, config).unwrap();
        assert_eq!(decoded, vec![0; LENGTH]);
    }
}
