use embedded_io_async::{Read, Write};
use heapless::Vec;
use nanofish::codec::{self, Framing, FramingError};
use nanofish::error::Error;
use nanofish::handler::HttpHandler;
use nanofish::header::headers::{CONNECTION, CONTENT_LENGTH, EXPECT};
use nanofish::header::{HttpHeader, mime_types};
use nanofish::method::HttpMethod;
use nanofish::protocol::{self, DOUBLE_CRLF_LEN};
use nanofish::request::HttpRequest;
use nanofish::server::body::{BodyFailure, BodyParts, DRAIN_BYTES_MAX, RequestBody, reply_status};
use nanofish::server::response::ServerResponse;
use nanofish::status_code::StatusCode;

pub(super) const DEFAULT_REQUEST_SIZE: usize = 4096;
pub(super) const DEFAULT_RESPONSE_SIZE: usize = 4096;
const SMALL_REQUEST_SIZE: usize = 1024;
const SMALL_RESPONSE_SIZE: usize = 1024;

/// Transport-generic HTTP server for already-accepted streams.
///
/// `REQ_SIZE` is the connection buffer: the request head is read into it,
/// and what is left behind the head is the room the body is read through
/// ([`RequestBody::all`] needs the whole body to fit there; streaming with
/// [`RequestBody::chunk`] needs no more than one piece). A larger head
/// leaves less room for the body.
pub struct HttpServer<
    const REQ_SIZE: usize = DEFAULT_REQUEST_SIZE,
    const MAX_RESPONSE_SIZE: usize = DEFAULT_RESPONSE_SIZE,
>;

impl<const REQ_SIZE: usize, const MAX_RESPONSE_SIZE: usize>
    HttpServer<REQ_SIZE, MAX_RESPONSE_SIZE>
{
    /// Create a new transport-generic server.
    ///
    /// Buffer sizes come from the type parameters; see [`DefaultHttpServer`]
    /// and [`SmallHttpServer`] for ready-made configurations.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Handle one request/response cycle over an already-accepted stream.
    ///
    /// # Errors
    ///
    /// Returns an error if stream IO fails, request parsing fails, handler execution
    /// fails, or response serialization exceeds the configured response buffer.
    pub async fn handle_connection<S, H>(
        &self,
        stream: &mut S,
        handler: &mut H,
    ) -> Result<(), Error>
    where
        S: Read + Write,
        H: HttpHandler,
    {
        handle_http_connection_with_sizes::<S, H, REQ_SIZE, MAX_RESPONSE_SIZE>(stream, handler)
            .await
    }
}

impl Default for HttpServer<DEFAULT_REQUEST_SIZE, DEFAULT_RESPONSE_SIZE> {
    fn default() -> Self {
        Self::new()
    }
}

/// Type alias for `HttpServer` with default request and response buffer sizes.
pub type DefaultHttpServer = HttpServer<DEFAULT_REQUEST_SIZE, DEFAULT_RESPONSE_SIZE>;

/// Type alias for `HttpServer` with smaller request and response buffer sizes.
pub type SmallHttpServer = HttpServer<SMALL_REQUEST_SIZE, SMALL_RESPONSE_SIZE>;

/// Handle a single HTTP server connection over a generic async stream.
///
/// # Errors
///
/// Returns an error if stream IO fails, request parsing fails, handler execution
/// fails, or response serialization exceeds the configured response buffer.
///
/// Where the peer can still be answered, it first gets an error response:
/// `400` for a malformed request or bad chunk framing, `413` for a body the
/// handler collects with [`RequestBody::all`] that does not fit the request
/// buffer, `431` for headers that do not fit, and `500` when the handler
/// fails or its response cannot be serialized. The original error is still
/// returned. Nothing is sent when the stream itself failed or the peer closed
/// the connection mid-request.
///
/// The body is read by the handler. What it leaves unread is read and
/// discarded after the response (up to 16 KiB; the stream's own timeout bounds
/// how long a stalled peer can hold the connection), and the connection is
/// closed. A body larger than the buffer is therefore only refused when the
/// handler asks for all of it.
pub async fn handle_http_connection<S, H>(stream: &mut S, handler: &mut H) -> Result<(), Error>
where
    S: Read + Write,
    H: HttpHandler,
{
    handle_http_connection_with_sizes::<S, H, DEFAULT_REQUEST_SIZE, DEFAULT_RESPONSE_SIZE>(
        stream, handler,
    )
    .await
}

/// Handle a single HTTP server connection with custom request/response buffer sizes.
///
/// # Errors
///
/// Returns an error if stream IO fails, request parsing fails, handler execution
/// fails, or response serialization exceeds the configured response buffer.
///
/// Where the peer can still be answered, it first gets an error response:
/// `400` for a malformed request or bad chunk framing, `413` for a body the
/// handler collects with [`RequestBody::all`] that does not fit the request
/// buffer, `431` for headers that do not fit, and `500` when the handler
/// fails or its response cannot be serialized. The original error is still
/// returned. Nothing is sent when the stream itself failed or the peer closed
/// the connection mid-request.
///
/// The body is read by the handler. What it leaves unread is read and
/// discarded after the response (up to 16 KiB; the stream's own timeout bounds
/// how long a stalled peer can hold the connection), and the connection is
/// closed. A body larger than the buffer is therefore only refused when the
/// handler asks for all of it.
pub async fn handle_http_connection_with_sizes<
    S,
    H,
    const REQ_SIZE: usize,
    const MAX_RESPONSE_SIZE: usize,
>(
    stream: &mut S,
    handler: &mut H,
) -> Result<(), Error>
where
    S: Read + Write,
    H: HttpHandler,
{
    let mut request_buffer = [0; REQ_SIZE];
    let Received { request, body } =
        receive_request::<S, MAX_RESPONSE_SIZE>(stream, &mut request_buffer, false).await?;

    // One request per connection: say so, or an HTTP/1.1 client assumes the
    // connection stays open and sends its next request into a socket that is
    // already gone.
    exchange::<S, H, MAX_RESPONSE_SIZE>(stream, handler, &request, body, true)
        .await
        .map(|_| ())
}

/// Run the handler on one request and send its response.
///
/// Returns whether the connection must be closed now. It must when the caller
/// asked for it (`close`), when the handler left part of the body unread (the
/// connection would be out of step), or when bytes of a further request were
/// read along with this one.
///
/// A body the handler did not finish is read and discarded after the response,
/// up to a limit, so that closing the connection does not reset it and take
/// the response with it.
async fn exchange<T, H, const MAX_RESPONSE_SIZE: usize>(
    stream: &mut T,
    handler: &mut H,
    request: &HttpRequest<'_>,
    parts: BodyParts<'_>,
    close: bool,
) -> Result<bool, Error>
where
    T: Read + Write,
    H: HttpHandler,
{
    let mut body = RequestBody::new(stream, parts);

    let response = handler.handle_request(request, &mut body).await;
    let (stream, mut reader) = body.into_parts();
    if let Err(cut_off) = reader.check_interim() {
        // Part of `100 Continue` may be on the wire: no response after it
        // would be framed, so the connection is closed unanswered.
        return Err(response.err().unwrap_or(cut_off));
    }
    let close = close || !reader.is_done() || reader.pipelined();
    let result =
        answer::<T, MAX_RESPONSE_SIZE>(stream, response, request.method, close, reader.failure())
            .await;
    if !reader.is_done()
        && let Err(error) = reader.drain(stream, DRAIN_BYTES_MAX).await
    {
        // The connection closes either way; this only explains why the peer
        // may see a reset.
        debug!("Request body not drained: {:?}", error);
    }
    result
}

/// Send the handler's `response` (or a `500` when it failed), framed for a
/// connection that stays open unless `close`, and return whether the
/// connection must be closed now.
///
/// The handler's error, or the error that kept its response from being
/// serialized, is returned after the client got its `500`.
///
/// A handler that fails with the error of a failed body read (`failure`) gets
/// the status for that failure instead of a `500`: `400` for bad framing,
/// `413` for a body that does not fit, nothing for a peer that is gone.
async fn answer<S, const MAX_RESPONSE_SIZE: usize>(
    stream: &mut S,
    response: Result<ServerResponse<'_>, Error>,
    method: HttpMethod,
    close: bool,
    failure: Option<BodyFailure>,
) -> Result<bool, Error>
where
    S: Write,
{
    let response = match response {
        Ok(response) => response,
        Err(error) => {
            if let Some(status) = reply_status(failure, &error) {
                send_status(stream, status).await;
            }
            return Err(error);
        }
    };
    let (head, close) = match persistent_head::<MAX_RESPONSE_SIZE>(&response, method, close) {
        Ok(built) => built,
        Err(error) => {
            // The response could not be serialized (for example an invalid
            // header or a body larger than the response buffer).
            send_status(stream, StatusCode::InternalServerError).await;
            return Err(error);
        }
    };

    // The body is written straight from the handler's slice, not copied
    // into the response buffer behind the head.
    stream.write_all(&head).await.map_err(Error::io)?;
    if method != HttpMethod::HEAD {
        stream
            .write_all(response.sent_body())
            .await
            .map_err(Error::io)?;
    }
    stream.flush().await.map_err(Error::io)?;
    Ok(close)
}

/// Serve up to `max_requests` requests on one connection (HTTP/1.1
/// keep-alive).
///
/// Each request is answered like [`handle_http_connection_with_sizes`]. The
/// connection stays open for the next request while the client allows it and
/// the response could be framed: the loop ends when the client sent
/// `Connection: close`, spoke `HTTP/1.0`, sent bytes of a further request
/// before the response (pipelining is not supported), after `max_requests`
/// requests, after any error, or when the client closes or stalls the idle
/// connection. The response then carries `Connection: close`, and responses
/// without a body get an explicit `Content-Length: 0`.
///
/// While the connection waits for the next request it occupies the server, so
/// pair this with a short idle timeout on the stream and a small
/// `max_requests`, or run several server tasks.
///
/// # Errors
///
/// Returns the same errors as [`handle_http_connection_with_sizes`]; a client
/// that simply goes away between requests is not an error.
pub async fn serve_http_connection_with_sizes<
    S,
    H,
    const REQ_SIZE: usize,
    const MAX_RESPONSE_SIZE: usize,
>(
    stream: &mut S,
    handler: &mut H,
    max_requests: usize,
) -> Result<(), Error>
where
    S: Read + Write,
    H: HttpHandler,
{
    let mut request_buffer = [0; REQ_SIZE];
    let mut served = 0;
    loop {
        let Received { request, body } =
            match receive_request::<S, MAX_RESPONSE_SIZE>(stream, &mut request_buffer, served > 0)
                .await
            {
                Ok(received) => received,
                Err(Error::NoResponse) if served > 0 => return Ok(()),
                Err(error) => return Err(error),
            };
        served += 1;
        let close_requested = served >= max_requests || !is_persistent(&request);

        let close =
            exchange::<S, H, MAX_RESPONSE_SIZE>(stream, handler, &request, body, close_requested)
                .await?;
        if close {
            return Ok(());
        }
    }
}

/// Whether the client allows the connection to stay open after this request.
fn is_persistent(request: &HttpRequest<'_>) -> bool {
    request.version.eq_ignore_ascii_case("HTTP/1.1")
        && !has_connection_token(request.header(CONNECTION), "close")
}

/// Whether a `Connection` header value lists `token`.
fn has_connection_token(value: Option<&str>, token: &str) -> bool {
    value.is_some_and(|value| {
        value
            .split(',')
            .any(|candidate| candidate.trim().eq_ignore_ascii_case(token))
    })
}

/// Serialize the head of `response` for a connection that stays open unless
/// `close`.
///
/// Returns the head and whether the connection must be closed afterwards.
/// A response that must end the connection says `Connection: close`; one that
/// keeps it open needs a length, so an empty body gets `Content-Length: 0`
/// (except for statuses that never have a body).
///
/// # Errors
///
/// The errors of [`ServerResponse::build_head_for`], including
/// [`Error::BufferOverflow`] when head and body together exceed
/// `MAX_RESPONSE_SIZE`: that bound still applies, although the body is no
/// longer copied into the buffer.
fn persistent_head<const MAX_RESPONSE_SIZE: usize>(
    response: &ServerResponse<'_>,
    method: HttpMethod,
    close: bool,
) -> Result<(Vec<u8, MAX_RESPONSE_SIZE>, bool), Error> {
    let handler_closes = response.headers.iter().any(|h| {
        h.name.eq_ignore_ascii_case(CONNECTION) && has_connection_token(Some(h.value), "close")
    });
    let mut close = close || handler_closes;

    let mut headers = response.headers.clone();
    if close && !handler_closes {
        // Without room to announce it, the connection still closes.
        let _ = headers.push(HttpHeader::new(CONNECTION, "close"));
    }
    let has_length = headers
        .iter()
        .any(|h| h.name.eq_ignore_ascii_case(CONTENT_LENGTH));
    let bodyless_status = !response.status_code.allows_body();
    if !close
        && !has_length
        && !bodyless_status
        && response.body.is_empty()
        && headers.push(HttpHeader::new(CONTENT_LENGTH, "0")).is_err()
    {
        // Without a length the end of the body is the end of the connection.
        close = true;
    }

    let framed = ServerResponse {
        status_code: response.status_code,
        headers,
        body: response.body,
    };
    let head = framed.build_head_for::<MAX_RESPONSE_SIZE>()?;
    if method != HttpMethod::HEAD && head.len() + response.sent_body().len() > MAX_RESPONSE_SIZE {
        return Err(Error::BufferOverflow);
    }
    Ok((head, close))
}

/// One request read from a connection: its head, parsed, and what is needed
/// to read its body.
pub(super) struct Received<'b> {
    /// The request line and headers. Its `body` is empty: the body is read
    /// through [`RequestBody`].
    pub request: HttpRequest<'b>,
    pub body: BodyParts<'b>,
}

/// Read and parse the head of one request into `buffer`.
///
/// A malformed request or headers that do not fit are answered with the
/// matching error status (see [`handle_http_connection_with_sizes`]) before
/// the error is returned. The body is not read: the buffer behind the head,
/// with the bytes of the body that arrived with it, is handed over to read it
/// from. The head and the body share `buffer`, so the body gets what the
/// head leaves.
///
/// With `allow_idle`, a connection that is closed or fails before sending a
/// single byte is reported as [`Error::NoResponse`] instead of a read error,
/// for the wait between requests on a persistent connection.
pub(super) async fn receive_request<'b, S, const MAX_RESPONSE_SIZE: usize>(
    stream: &mut S,
    buffer: &'b mut [u8],
    allow_idle: bool,
) -> Result<Received<'b>, Error>
where
    S: Read + Write,
{
    let head = match read_head(stream, buffer, allow_idle).await {
        Ok(head) => head,
        Err(failure) => {
            if let Some(status) = failure.reply {
                send_status(stream, status).await;
            }
            return Err(failure.error);
        }
    };

    let (head_bytes, body_buf) = buffer.split_at_mut(head.body_start);
    let head_bytes: &'b [u8] = head_bytes;
    match HttpRequest::try_from(head_bytes) {
        Ok(request) => {
            let expect_continue = request.version.eq_ignore_ascii_case("HTTP/1.1")
                && request
                    .header(EXPECT)
                    .is_some_and(|value| value.eq_ignore_ascii_case("100-continue"));
            Ok(Received {
                body: BodyParts {
                    buf: body_buf,
                    buffered: head.total_read - head.body_start,
                    framing: head.framing,
                    expect_continue,
                },
                request,
            })
        }
        Err(error) => {
            send_status(stream, StatusCode::BadRequest).await;
            Err(error)
        }
    }
}

/// Why a request could not be read, and the status to answer with, if any.
struct ReadFailure {
    error: Error,
    reply: Option<StatusCode>,
}

impl ReadFailure {
    /// The peer cannot (or need not) be answered.
    const fn silent(error: Error) -> Self {
        Self { error, reply: None }
    }

    const fn reply(error: Error, status: StatusCode) -> Self {
        Self {
            error,
            reply: Some(status),
        }
    }
}

/// Where the head of a request ends and how its body is delimited.
struct Head {
    /// Offset of the first byte behind the head.
    body_start: usize,
    /// How many bytes were read in all.
    total_read: usize,
    framing: Framing,
}

/// Read from `stream` until the request head is complete.
///
/// # Errors
///
/// - [`Error::TcpError`] if the stream fails.
/// - [`Error::InvalidRequest`] if the peer closes the connection before the
///   request headers are complete, or the framing headers are malformed.
/// - [`Error::BufferOverflow`] if the headers do not fit in `buf`, answered
///   with `431`.
async fn read_head<S>(stream: &mut S, buf: &mut [u8], allow_idle: bool) -> Result<Head, ReadFailure>
where
    S: Read,
{
    let mut total_read = 0;
    // Where to resume looking for the end of the headers, so a client that
    // sends one byte per read costs linear rather than quadratic time.
    let mut searched: usize = 0;

    while total_read < buf.len() {
        let n = match stream.read(&mut buf[total_read..]).await {
            // A connection that is idle between requests is just closed.
            Ok(0) | Err(_) if allow_idle && total_read == 0 => {
                return Err(ReadFailure::silent(Error::NoResponse));
            }
            Ok(0) => {
                return Err(ReadFailure::silent(Error::InvalidRequest(
                    "Incomplete request",
                )));
            }
            Ok(n) => n,
            Err(error) => return Err(ReadFailure::silent(Error::io(error))),
        };
        total_read += n;

        // A terminator split across reads starts up to 3 bytes back.
        let from = searched.saturating_sub(DOUBLE_CRLF_LEN - 1);
        searched = total_read;
        if let Some(pos) = protocol::find_double_crlf(&buf[from..total_read]) {
            let header_end = from + pos;
            let framing = codec::request_framing(&buf[..header_end]).map_err(framing_failure)?;
            return Ok(Head {
                body_start: header_end + DOUBLE_CRLF_LEN,
                total_read,
                framing,
            });
        }
    }

    Err(ReadFailure::reply(
        Error::BufferOverflow,
        StatusCode::RequestHeaderFieldsTooLarge,
    ))
}

/// Map a request framing error to the response the peer should get.
const fn framing_failure(error: FramingError) -> ReadFailure {
    match error {
        FramingError::Invalid(reason) => {
            ReadFailure::reply(Error::InvalidRequest(reason), StatusCode::BadRequest)
        }
        FramingError::UnsupportedCoding => ReadFailure::reply(
            Error::InvalidRequest("Unsupported transfer coding"),
            StatusCode::NotImplemented,
        ),
    }
}

/// Room for an error response: a status line, two headers and the reason
/// phrase as the body. Independent of the configured response size, so error
/// paths do not put another response-sized buffer in every future.
const ERROR_RESPONSE_SIZE: usize = 256;

/// Best-effort plain-text error response; a failure to send it is ignored
/// because the caller already has an error to report.
pub(super) async fn send_status<S>(stream: &mut S, status: StatusCode)
where
    S: Write,
{
    let mut headers = Vec::new();
    let _ = headers.push(HttpHeader::content_type(mime_types::TEXT));
    let _ = headers.push(HttpHeader::new(CONNECTION, "close"));
    let response = ServerResponse {
        status_code: status,
        headers,
        body: status.text().as_bytes(),
    };
    if let Ok(response) = response.build_bytes::<ERROR_RESPONSE_SIZE>()
        && stream.write_all(&response).await.is_ok()
    {
        let _ = stream.flush().await;
    }
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "every mock here implements an async trait (embedded-io-async or this crate's own); the trait decides the signature, so the impl cannot drop `async`, and a `future::ready` mock buys nothing a test measures"
)]
#[cfg(test)]
mod tests {
    use core::convert::Infallible;

    use embedded_io_async::ErrorType;
    use nanofish::SimpleHandler;
    use nanofish::server::io::*;

    struct MockStream<const IN: usize, const OUT: usize> {
        input: Vec<u8, IN>,
        output: Vec<u8, OUT>,
        read_pos: usize,
    }

    impl<const IN: usize, const OUT: usize> MockStream<IN, OUT> {
        fn new(input: &[u8]) -> Self {
            Self {
                input: Vec::from_slice(input).unwrap(),
                output: Vec::new(),
                read_pos: 0,
            }
        }
    }

    impl<const IN: usize, const OUT: usize> ErrorType for MockStream<IN, OUT> {
        type Error = Infallible;
    }

    impl<const IN: usize, const OUT: usize> Read for MockStream<IN, OUT> {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
            if self.read_pos >= self.input.len() {
                return Ok(0);
            }
            let n = buf.len().min(self.input.len() - self.read_pos);
            buf[..n].copy_from_slice(&self.input[self.read_pos..self.read_pos + n]);
            self.read_pos += n;
            Ok(n)
        }
    }

    impl<const IN: usize, const OUT: usize> Write for MockStream<IN, OUT> {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
            self.output.extend_from_slice(buf).unwrap();
            Ok(buf.len())
        }

        async fn flush(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    #[test]
    fn test_handle_http_connection() {
        let request = b"GET /health HTTP/1.1\r\nHost: example.com\r\n\r\n";
        let mut stream = MockStream::<128, 512>::new(request);
        let mut handler = SimpleHandler;

        futures_lite::future::block_on(handle_http_connection_with_sizes::<_, _, 128, 512>(
            &mut stream,
            &mut handler,
        ))
        .unwrap();

        let response = core::str::from_utf8(&stream.output).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(response.contains("{\"status\":\"ok\"}"));
    }

    #[test]
    fn single_request_connections_announce_that_they_close() {
        let request = b"GET /health HTTP/1.1\r\nHost: example.com\r\n\r\n";
        let mut stream = MockStream::<128, 512>::new(request);
        let mut handler = SimpleHandler;

        futures_lite::future::block_on(handle_http_connection_with_sizes::<_, _, 128, 512>(
            &mut stream,
            &mut handler,
        ))
        .unwrap();

        let response = core::str::from_utf8(&stream.output).unwrap();
        assert_eq!(
            response.matches("Connection: close\r\n").count(),
            1,
            "{response}"
        );
    }

    #[test]
    fn test_io_server_handle_connection() {
        let request = b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n";
        let mut stream = MockStream::<128, 512>::new(request);
        let mut handler = SimpleHandler;
        let server = HttpServer::<128, 512>::new();

        futures_lite::future::block_on(server.handle_connection(&mut stream, &mut handler))
            .unwrap();

        let response = core::str::from_utf8(&stream.output).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(response.contains("Hello from nanofish HTTP server"));
    }

    /// Handler that asserts the parsed request body equals `hello`.
    struct BodyCheckHandler;

    impl HttpHandler for BodyCheckHandler {
        async fn handle_request<S: Read + Write>(
            &mut self,
            request: &HttpRequest<'_>,
            body: &mut RequestBody<'_, S>,
        ) -> Result<ServerResponse<'_>, Error> {
            let mut headers = Vec::new();
            let _ = headers.push(HttpHeader::content_type(mime_types::TEXT));
            let payload = body.all().await?;
            let body = if payload == b"hello".as_slice() && request.content_length() == Some(5) {
                "body-ok"
            } else {
                "body-bad"
            };
            Ok(ServerResponse {
                status_code: StatusCode::Ok,
                headers,
                body: body.as_bytes(),
            })
        }
    }

    #[test]
    fn test_handle_post_with_content_length_body() {
        let request = b"POST /echo HTTP/1.1\r\nHost: example.com\r\nContent-Length: 5\r\n\r\nhello";
        let mut stream = MockStream::<128, 512>::new(request);
        let mut handler = BodyCheckHandler;

        futures_lite::future::block_on(handle_http_connection_with_sizes::<_, _, 128, 512>(
            &mut stream,
            &mut handler,
        ))
        .unwrap();

        let response = core::str::from_utf8(&stream.output).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(response.ends_with("body-ok"));
    }

    /// Handler that reflects request input into a response header.
    struct ReflectHandler;

    impl HttpHandler for ReflectHandler {
        async fn handle_request<S: Read + Write>(
            &mut self,
            _request: &HttpRequest<'_>,
            _body: &mut RequestBody<'_, S>,
        ) -> Result<ServerResponse<'_>, Error> {
            let mut headers = Vec::new();
            let _ = headers.push(HttpHeader::new("Location", "/a\r\nSet-Cookie: evil=1"));
            Ok(ServerResponse {
                status_code: StatusCode::Found,
                headers,
                body: &[],
            })
        }
    }

    #[test]
    fn test_response_header_injection_gets_500() {
        let request = b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n";
        let mut stream = MockStream::<128, 512>::new(request);
        let mut handler = ReflectHandler;

        let err = futures_lite::future::block_on(
            handle_http_connection_with_sizes::<_, _, 128, 512>(&mut stream, &mut handler),
        )
        .unwrap_err();

        assert!(matches!(err, Error::HeaderError("Invalid header value")));
        // The injected header never reaches the peer; it gets a 500 instead.
        let response = core::str::from_utf8(&stream.output).unwrap();
        assert!(response.starts_with("HTTP/1.1 500 Internal Server Error\r\n"));
        assert!(!response.contains("Set-Cookie"));
    }

    #[test]
    fn test_incomplete_request_body_is_rejected() {
        // Declares Content-Length: 100 but the peer closes after 5 body bytes.
        let request =
            b"POST /echo HTTP/1.1\r\nHost: example.com\r\nContent-Length: 100\r\n\r\nhello";
        let mut stream = MockStream::<128, 512>::new(request);
        let mut handler = BodyCheckHandler;

        let err = futures_lite::future::block_on(
            handle_http_connection_with_sizes::<_, _, 256, 512>(&mut stream, &mut handler),
        )
        .unwrap_err();

        assert!(matches!(err, Error::InvalidRequest("Incomplete request")));
        assert!(stream.output.is_empty());
    }

    #[test]
    fn test_incomplete_request_headers_are_rejected() {
        let request = b"GET / HTTP/1.1\r\nHost: exa";
        let mut stream = MockStream::<128, 512>::new(request);
        let mut handler = SimpleHandler;

        let err = futures_lite::future::block_on(
            handle_http_connection_with_sizes::<_, _, 128, 512>(&mut stream, &mut handler),
        )
        .unwrap_err();

        assert!(matches!(err, Error::InvalidRequest("Incomplete request")));
    }

    #[test]
    fn test_request_larger_than_buffer_is_rejected() {
        let mut raw = Vec::<u8, 256>::new();
        raw.extend_from_slice(b"GET /").unwrap();
        for _ in 0..200 {
            raw.push(b'a').unwrap();
        }
        raw.extend_from_slice(b" HTTP/1.1\r\nHost: h\r\n\r\n")
            .unwrap();

        let mut stream = MockStream::<256, 512>::new(&raw);
        let mut handler = SimpleHandler;

        let err = futures_lite::future::block_on(
            handle_http_connection_with_sizes::<_, _, 128, 512>(&mut stream, &mut handler),
        )
        .unwrap_err();

        assert!(matches!(err, Error::BufferOverflow));
        assert_status(&stream.output, "431 Request Header Fields Too Large");
    }

    #[test]
    fn test_absurd_content_length_does_not_overflow() {
        // usize::MAX must not overflow the completion check in debug builds.
        let request =
            b"POST /echo HTTP/1.1\r\nHost: h\r\nContent-Length: 18446744073709551615\r\n\r\nhi";
        let mut stream = MockStream::<128, 512>::new(request);
        let mut handler = BodyCheckHandler;

        let err = futures_lite::future::block_on(
            handle_http_connection_with_sizes::<_, _, 128, 512>(&mut stream, &mut handler),
        )
        .unwrap_err();

        assert!(matches!(err, Error::BufferOverflow));
        assert_status(&stream.output, "413 Request Entity Too Large");
    }

    /// Assert that `output` is an error response with the given status text
    /// that tells the peer the connection is closing.
    fn assert_status(output: &[u8], status: &str) {
        let response = core::str::from_utf8(output).unwrap();
        assert!(
            response.starts_with(
                heapless::format!(64; "HTTP/1.1 {status}\r\n")
                    .unwrap()
                    .as_str()
            ),
            "{response}"
        );
        assert!(response.contains("Connection: close\r\n"), "{response}");
    }

    #[test]
    fn test_content_length_larger_than_buffer_is_rejected_early() {
        // Only the headers have arrived, but the declared body can never fit
        // in the 128-byte request buffer.
        let request = b"POST /echo HTTP/1.1\r\nHost: h\r\nContent-Length: 1000\r\n\r\n";
        let mut stream = MockStream::<128, 512>::new(request);
        let mut handler = BodyCheckHandler;

        let err = futures_lite::future::block_on(
            handle_http_connection_with_sizes::<_, _, 128, 512>(&mut stream, &mut handler),
        )
        .unwrap_err();

        assert!(matches!(err, Error::BufferOverflow));
        assert_status(&stream.output, "413 Request Entity Too Large");
    }

    /// Reads at most `max` bytes at a time, like a slow peer.
    struct SlowStream<const IN: usize, const OUT: usize> {
        inner: MockStream<IN, OUT>,
        max: usize,
    }

    impl<const IN: usize, const OUT: usize> ErrorType for SlowStream<IN, OUT> {
        type Error = Infallible;
    }

    impl<const IN: usize, const OUT: usize> Read for SlowStream<IN, OUT> {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
            let n = buf.len().min(self.max);
            self.inner.read(&mut buf[..n]).await
        }
    }

    impl<const IN: usize, const OUT: usize> Write for SlowStream<IN, OUT> {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
            self.inner.write(buf).await
        }

        async fn flush(&mut self) -> Result<(), Self::Error> {
            self.inner.flush().await
        }
    }

    /// Handler that reports whether the request body equals `hello`.
    struct HelloBodyHandler;

    impl HttpHandler for HelloBodyHandler {
        async fn handle_request<S: Read + Write>(
            &mut self,
            _request: &HttpRequest<'_>,
            body: &mut RequestBody<'_, S>,
        ) -> Result<ServerResponse<'_>, Error> {
            let body = if body.all().await? == b"hello".as_slice() {
                "body-ok"
            } else {
                "body-bad"
            };
            Ok(ServerResponse {
                status_code: StatusCode::Ok,
                headers: Vec::new(),
                body: body.as_bytes(),
            })
        }
    }

    const CHUNKED_POST: &[u8] = b"POST /echo HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nhel\r\n2\r\nlo\r\n0\r\n\r\n";

    #[test]
    fn test_chunked_request_body_is_decoded() {
        let mut stream = MockStream::<256, 512>::new(CHUNKED_POST);
        let mut handler = HelloBodyHandler;

        futures_lite::future::block_on(handle_http_connection_with_sizes::<_, _, 256, 512>(
            &mut stream,
            &mut handler,
        ))
        .unwrap();

        let response = core::str::from_utf8(&stream.output).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(response.ends_with("body-ok"), "{response}");
    }

    #[test]
    fn test_chunked_request_body_arriving_in_small_pieces() {
        // Every read ends mid-frame at some point; the server must keep reading
        // until the last chunk and its terminating line are in.
        for max in [1, 2, 3, 5, 7] {
            let mut stream = SlowStream {
                inner: MockStream::<256, 512>::new(CHUNKED_POST),
                max,
            };
            let mut handler = HelloBodyHandler;

            futures_lite::future::block_on(handle_http_connection_with_sizes::<_, _, 256, 512>(
                &mut stream,
                &mut handler,
            ))
            .unwrap();

            let response = core::str::from_utf8(&stream.inner.output).unwrap();
            assert!(response.ends_with("body-ok"), "max={max}: {response}");
        }
    }

    #[test]
    fn test_chunked_request_with_trailers() {
        let request = b"POST /echo HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\nX-Sum: 1\r\n\r\n";
        let mut stream = MockStream::<256, 512>::new(request);
        let mut handler = HelloBodyHandler;

        futures_lite::future::block_on(handle_http_connection_with_sizes::<_, _, 256, 512>(
            &mut stream,
            &mut handler,
        ))
        .unwrap();

        let response = core::str::from_utf8(&stream.output).unwrap();
        assert!(response.ends_with("body-ok"), "{response}");
    }

    #[test]
    fn test_chunked_request_larger_than_buffer_gets_413() {
        // 100 bytes of chunk data cannot fit a 128-byte buffer with the headers.
        let mut raw = Vec::<u8, 256>::new();
        raw.extend_from_slice(
            b"POST /echo HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: chunked\r\n\r\n64\r\n",
        )
        .unwrap();
        for _ in 0..100 {
            raw.push(b'a').unwrap();
        }
        raw.extend_from_slice(b"\r\n0\r\n\r\n").unwrap();
        let mut stream = MockStream::<256, 512>::new(&raw);
        let mut handler = HelloBodyHandler;

        let err = futures_lite::future::block_on(
            handle_http_connection_with_sizes::<_, _, 128, 512>(&mut stream, &mut handler),
        )
        .unwrap_err();

        assert!(matches!(err, Error::BufferOverflow));
        assert_status(&stream.output, "413 Request Entity Too Large");
        // The rest of the body was read and discarded, so closing the
        // connection does not reset it under the 413.
        assert_eq!(stream.read_pos, stream.input.len());
    }

    #[test]
    fn test_malformed_chunked_request_gets_400() {
        let request = b"POST /echo HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\nhello\r\n0\r\n\r\n";
        let mut stream = MockStream::<256, 512>::new(request);
        let mut handler = HelloBodyHandler;

        let err = futures_lite::future::block_on(
            handle_http_connection_with_sizes::<_, _, 256, 512>(&mut stream, &mut handler),
        )
        .unwrap_err();

        assert!(matches!(err, Error::InvalidRequest("Invalid chunk size")));
        assert_status(&stream.output, "400 Bad Request");
    }

    #[test]
    fn test_ambiguous_request_framing_gets_400() {
        for request in [
            &b"POST /echo HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: chunked\r\nContent-Length: 5\r\n\r\n5\r\nhello\r\n0\r\n\r\n"[..],
            b"POST /echo HTTP/1.1\r\nHost: h\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\nhello!",
            b"POST /echo HTTP/1.1\r\nHost: h\r\nContent-Length: abc\r\n\r\nhello",
            b"POST /echo HTTP/1.1\r\nHost: h\r\nContent-Length: +5\r\n\r\nhello",
        ] {
            let mut stream = MockStream::<256, 512>::new(request);
            let mut handler = HelloBodyHandler;

            let err = futures_lite::future::block_on(
                handle_http_connection_with_sizes::<_, _, 256, 512>(&mut stream, &mut handler),
            )
            .unwrap_err();

            assert!(matches!(err, Error::InvalidRequest(_)));
            assert_status(&stream.output, "400 Bad Request");
        }
    }

    #[test]
    fn test_unsupported_transfer_coding_gets_501() {
        for coding in ["gzip", "gzip, chunked", "deflate"] {
            let mut request = Vec::<u8, 256>::new();
            request
                .extend_from_slice(b"POST /echo HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: ")
                .unwrap();
            request.extend_from_slice(coding.as_bytes()).unwrap();
            request
                .extend_from_slice(b"\r\n\r\n5\r\nhello\r\n0\r\n\r\n")
                .unwrap();
            let mut stream = MockStream::<256, 512>::new(&request);
            let mut handler = HelloBodyHandler;

            let err =
                futures_lite::future::block_on(
                    handle_http_connection_with_sizes::<_, _, 256, 512>(&mut stream, &mut handler),
                )
                .unwrap_err();

            assert!(
                matches!(err, Error::InvalidRequest("Unsupported transfer coding")),
                "{coding}"
            );
            assert_status(&stream.output, "501 Not Implemented");
        }
    }

    #[test]
    fn test_repeated_identical_content_length_is_accepted() {
        let request = b"POST /echo HTTP/1.1\r\nHost: h\r\nContent-Length: 5\r\nContent-Length: 5\r\n\r\nhello";
        let mut stream = MockStream::<256, 512>::new(request);
        let mut handler = HelloBodyHandler;

        futures_lite::future::block_on(handle_http_connection_with_sizes::<_, _, 256, 512>(
            &mut stream,
            &mut handler,
        ))
        .unwrap();

        let response = core::str::from_utf8(&stream.output).unwrap();
        assert!(response.ends_with("body-ok"), "{response}");
    }

    #[test]
    fn test_head_request_gets_headers_without_body() {
        let request = b"HEAD /health HTTP/1.1\r\nHost: h\r\n\r\n";
        let mut stream = MockStream::<128, 512>::new(request);
        let mut handler = SimpleHandler;

        futures_lite::future::block_on(handle_http_connection_with_sizes::<_, _, 128, 512>(
            &mut stream,
            &mut handler,
        ))
        .unwrap();

        let response = core::str::from_utf8(&stream.output).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(response.contains("Content-Length: 15\r\n"), "{response}");
        assert!(response.ends_with("\r\n\r\n"), "{response}");
    }

    /// Handler that answers `304` when the client's `ETag` is current.
    struct EtagHandler;

    impl HttpHandler for EtagHandler {
        async fn handle_request<S: Read + Write>(
            &mut self,
            request: &HttpRequest<'_>,
            _body: &mut RequestBody<'_, S>,
        ) -> Result<ServerResponse<'_>, Error> {
            let builder = nanofish::ServerResponseBuilder::new();
            if request.if_none_match("\"v1\"") {
                builder
                    .status(StatusCode::NotModified)
                    .etag("\"v1\"")?
                    .build()
            } else {
                builder.etag("\"v1\"")?.text("body").build()
            }
        }
    }

    #[test]
    fn test_conditional_get_with_etag() {
        let cached = b"GET / HTTP/1.1\r\nHost: h\r\nIf-None-Match: \"v1\"\r\n\r\n";
        let mut stream = MockStream::<128, 512>::new(cached);
        futures_lite::future::block_on(handle_http_connection_with_sizes::<_, _, 128, 512>(
            &mut stream,
            &mut EtagHandler,
        ))
        .unwrap();
        let response = core::str::from_utf8(&stream.output).unwrap();
        assert!(
            response.starts_with("HTTP/1.1 304 Not Modified\r\n"),
            "{response}"
        );
        assert!(!response.contains("body"));

        let fresh = b"GET / HTTP/1.1\r\nHost: h\r\n\r\n";
        let mut stream = MockStream::<128, 512>::new(fresh);
        futures_lite::future::block_on(handle_http_connection_with_sizes::<_, _, 128, 512>(
            &mut stream,
            &mut EtagHandler,
        ))
        .unwrap();
        let response = core::str::from_utf8(&stream.output).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        assert!(response.ends_with("body"));
    }

    /// A client that sends its next request only after the server answered
    /// the previous one, and closes the connection after the last.
    struct ClientStream<'r, const OUT: usize> {
        requests: &'r [&'r [u8]],
        next: usize,
        readable: std::vec::Vec<u8>,
        /// Where each delivered request ends in `readable`.
        ends: std::vec::Vec<usize>,
        read_pos: usize,
        output: Vec<u8, OUT>,
    }

    impl<'r, const OUT: usize> ClientStream<'r, OUT> {
        fn new(requests: &'r [&'r [u8]]) -> Self {
            Self {
                requests,
                next: 1,
                readable: requests[0].to_vec(),
                ends: std::vec![requests[0].len()],
                read_pos: 0,
                output: Vec::new(),
            }
        }

        fn output(&self) -> &str {
            core::str::from_utf8(&self.output).unwrap()
        }

        /// Number of requests the server read completely.
        fn consumed(&self) -> usize {
            self.ends
                .iter()
                .filter(|&&end| end <= self.read_pos)
                .count()
        }
    }

    impl<const OUT: usize> ErrorType for ClientStream<'_, OUT> {
        type Error = Infallible;
    }

    impl<const OUT: usize> Read for ClientStream<'_, OUT> {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
            let available = &self.readable[self.read_pos..];
            let n = buf.len().min(available.len());
            buf[..n].copy_from_slice(&available[..n]);
            self.read_pos += n;
            Ok(n)
        }
    }

    impl<const OUT: usize> Write for ClientStream<'_, OUT> {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
            self.output.extend_from_slice(buf).unwrap();
            Ok(buf.len())
        }

        async fn flush(&mut self) -> Result<(), Self::Error> {
            // The response is complete: the client sends its next request.
            if self.read_pos == self.readable.len()
                && let Some(request) = self.requests.get(self.next)
            {
                self.readable.extend_from_slice(request);
                self.ends.push(self.readable.len());
                self.next += 1;
            }
            Ok(())
        }
    }

    /// Handler with a route per keep-alive behavior.
    struct KeepAliveHandler;

    impl HttpHandler for KeepAliveHandler {
        async fn handle_request<S: Read + Write>(
            &mut self,
            request: &HttpRequest<'_>,
            body: &mut RequestBody<'_, S>,
        ) -> Result<ServerResponse<'_>, Error> {
            let builder = nanofish::ServerResponseBuilder::new();
            match request.route_path() {
                "/" => builder.text("hi").build(),
                "/empty" => builder.build(),
                "/204" => builder.status(StatusCode::NoContent).build(),
                "/close" => builder.header("Connection", "Close")?.text("bye").build(),
                "/echo" => builder
                    .text(match body.all().await? {
                        b"hello" => "got-hello",
                        b"abc" => "got-abc",
                        b"" => "got-empty",
                        _ => "got-other",
                    })
                    .build(),
                _ => Err(Error::NoResponse),
            }
        }
    }

    const GET_ROOT: &[u8] = b"GET / HTTP/1.1\r\nHost: h\r\n\r\n";

    fn serve_keep_alive<const OUT: usize>(
        requests: &[&[u8]],
        max_requests: usize,
    ) -> (Result<(), Error>, usize, std::string::String) {
        let mut stream = ClientStream::<OUT>::new(requests);
        let result =
            futures_lite::future::block_on(serve_http_connection_with_sizes::<_, _, 256, 256>(
                &mut stream,
                &mut KeepAliveHandler,
                max_requests,
            ));
        let output = stream.output().into();
        (result, stream.consumed(), output)
    }

    #[test]
    fn test_keep_alive_serves_several_requests_on_one_connection() {
        let (result, consumed, output) =
            serve_keep_alive::<1024>(&[GET_ROOT, GET_ROOT, GET_ROOT], 10);
        result.unwrap();
        assert_eq!(consumed, 3);
        assert_eq!(output.matches("HTTP/1.1 200 OK\r\n").count(), 3);
        assert_eq!(output.matches("hi").count(), 3);
        // Nothing asks the client to close while the connection stays open.
        assert!(!output.contains("Connection:"), "{output}");
    }

    #[test]
    fn test_keep_alive_ends_when_the_client_asks_to_close() {
        let close = b"GET / HTTP/1.1\r\nHost: h\r\nConnection: keep-alive, Close\r\n\r\n";
        let (result, consumed, output) = serve_keep_alive::<1024>(&[GET_ROOT, close, GET_ROOT], 10);
        result.unwrap();
        // The third request is never read.
        assert_eq!(consumed, 2);
        assert_eq!(output.matches("HTTP/1.1 200 OK\r\n").count(), 2);
        assert_eq!(output.matches("Connection: close\r\n").count(), 1);
        assert!(output.ends_with("hi"));
    }

    #[test]
    fn test_keep_alive_request_limit() {
        let (result, consumed, output) =
            serve_keep_alive::<1024>(&[GET_ROOT, GET_ROOT, GET_ROOT], 2);
        result.unwrap();
        assert_eq!(consumed, 2);
        assert_eq!(output.matches("HTTP/1.1 200 OK\r\n").count(), 2);
        // Only the last response announces the close.
        let last = output.rsplit("HTTP/1.1 200 OK\r\n").next().unwrap();
        assert!(last.contains("Connection: close\r\n"), "{output}");
        assert_eq!(output.matches("Connection: close").count(), 1);
    }

    #[test]
    fn test_keep_alive_closes_for_http10() {
        let http10 = b"GET / HTTP/1.0\r\nHost: h\r\n\r\n";
        let (result, consumed, output) = serve_keep_alive::<1024>(&[http10, GET_ROOT], 10);
        result.unwrap();
        assert_eq!(consumed, 1);
        assert!(output.contains("Connection: close\r\n"));
    }

    #[test]
    fn test_keep_alive_does_not_support_pipelining() {
        // Two requests in the same read: answer the first, then close.
        let pipelined: [&[u8]; 1] =
            [b"GET / HTTP/1.1\r\nHost: h\r\n\r\nGET / HTTP/1.1\r\nHost: h\r\n\r\n"];
        let (result, _, output) = serve_keep_alive::<1024>(&pipelined, 10);
        result.unwrap();
        assert_eq!(output.matches("HTTP/1.1 200 OK\r\n").count(), 1);
        assert!(output.contains("Connection: close\r\n"));
    }

    #[test]
    fn test_keep_alive_frames_empty_bodies() {
        let request =
            |path: &str| std::format!("GET {path} HTTP/1.1\r\nHost: h\r\n\r\n").into_bytes();
        let empty = request("/empty");
        let no_content = request("/204");
        let (result, _, output) = serve_keep_alive::<1024>(&[&empty, &no_content, GET_ROOT], 10);
        result.unwrap();
        let (first, rest) = output.split_once("HTTP/1.1 204").unwrap();
        // A 200 without a body must say so, or the client would wait for close.
        assert!(first.contains("Content-Length: 0\r\n"), "{output}");
        // A 204 never has a body or a length.
        let (second, _) = rest.split_once("HTTP/1.1 200").unwrap();
        assert!(!second.contains("Content-Length"), "{output}");
    }

    #[test]
    fn test_keep_alive_respects_handler_connection_close() {
        let close = b"GET /close HTTP/1.1\r\nHost: h\r\n\r\n";
        let (result, consumed, output) = serve_keep_alive::<1024>(&[close, GET_ROOT], 10);
        result.unwrap();
        assert_eq!(consumed, 1);
        // Not announced twice.
        assert_eq!(
            output
                .to_ascii_lowercase()
                .matches("connection: close")
                .count(),
            1
        );
    }

    #[test]
    fn test_keep_alive_handler_error_ends_the_connection() {
        let fail = b"GET /nope HTTP/1.1\r\nHost: h\r\n\r\n";
        let (result, consumed, output) = serve_keep_alive::<1024>(&[fail, GET_ROOT], 10);
        // The handler's error is returned after the client got its 500.
        assert!(matches!(result, Err(Error::NoResponse)), "{result:?}");
        assert_eq!(consumed, 1);
        assert!(output.starts_with("HTTP/1.1 500 Internal Server Error\r\n"));
        assert!(output.contains("Connection: close\r\n"));
    }

    #[test]
    fn test_keep_alive_bodies_do_not_leak_into_the_next_request() {
        let post = b"POST /echo HTTP/1.1\r\nHost: h\r\nContent-Length: 5\r\n\r\nhello";
        let chunked = b"POST /echo HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n";
        let (result, consumed, output) = serve_keep_alive::<1024>(&[post, chunked, GET_ROOT], 10);
        result.unwrap();
        assert_eq!(consumed, 3);
        assert_eq!(output.matches("HTTP/1.1 200 OK\r\n").count(), 3);
        assert!(output.contains("\r\n\r\ngot-hello"), "{output}");
        assert!(output.contains("\r\n\r\ngot-abc"), "{output}");
        assert!(!output.contains("got-other"), "{output}");
        assert!(output.ends_with("hi"));
    }

    #[test]
    fn test_keep_alive_head_request() {
        let head = b"HEAD / HTTP/1.1\r\nHost: h\r\n\r\n";
        let (result, consumed, output) = serve_keep_alive::<1024>(&[head, GET_ROOT], 10);
        result.unwrap();
        assert_eq!(consumed, 2);
        let (first, second) = output.split_once("\r\n\r\n").unwrap();
        assert!(first.contains("Content-Length: 2"), "{output}");
        // No body after the HEAD response; the next response follows at once.
        assert!(second.starts_with("HTTP/1.1 200 OK"), "{output}");
    }

    #[test]
    fn test_keep_alive_first_request_must_arrive() {
        let mut stream = MockStream::<8, 64>::new(b"");
        let err =
            futures_lite::future::block_on(serve_http_connection_with_sizes::<_, _, 128, 128>(
                &mut stream,
                &mut KeepAliveHandler,
                10,
            ))
            .unwrap_err();
        assert!(matches!(err, Error::InvalidRequest("Incomplete request")));
    }

    #[test]
    fn test_keep_alive_errors_are_still_answered() {
        let bad: [&[u8]; 2] = [GET_ROOT, b"GARBAGE\r\n\r\n"];
        let (result, _, output) = serve_keep_alive::<1024>(&bad, 10);
        assert!(matches!(result, Err(Error::InvalidRequest(_))));
        assert!(output.ends_with("Bad Request"), "{output}");
        assert!(output.contains("HTTP/1.1 400 Bad Request\r\n"));
    }

    #[test]
    fn test_malformed_request_gets_400() {
        for request in [
            &b"GARBAGE\r\n\r\n"[..],
            b"FETCH / HTTP/1.1\r\nHost: h\r\n\r\n",
            b"GET\r\n\r\n",
        ] {
            let mut stream = MockStream::<128, 512>::new(request);
            let mut handler = SimpleHandler;

            let err =
                futures_lite::future::block_on(
                    handle_http_connection_with_sizes::<_, _, 128, 512>(&mut stream, &mut handler),
                )
                .unwrap_err();

            assert!(matches!(err, Error::InvalidRequest(_)));
            assert_status(&stream.output, "400 Bad Request");
        }
    }

    /// Handler that always fails.
    struct FailingHandler;

    impl HttpHandler for FailingHandler {
        async fn handle_request<S: Read + Write>(
            &mut self,
            _request: &HttpRequest<'_>,
            _body: &mut RequestBody<'_, S>,
        ) -> Result<ServerResponse<'_>, Error> {
            Err(Error::NoResponse)
        }
    }

    #[test]
    fn test_handler_error_gets_500_and_is_returned() {
        let request = b"GET / HTTP/1.1\r\nHost: h\r\n\r\n";
        let mut stream = MockStream::<128, 512>::new(request);
        let mut handler = FailingHandler;

        let err = futures_lite::future::block_on(
            handle_http_connection_with_sizes::<_, _, 128, 512>(&mut stream, &mut handler),
        )
        .unwrap_err();

        assert!(matches!(err, Error::NoResponse), "{err:?}");
        assert_status(&stream.output, "500 Internal Server Error");
    }

    #[test]
    fn test_oversized_response_in_tiny_buffer_still_gets_500() {
        // The `GET /` page does not fit a 64-byte response buffer. The 500
        // has a buffer of its own, so the client is still told, and the
        // error is returned.
        let request = b"GET / HTTP/1.1\r\nHost: h\r\n\r\n";
        let mut stream = MockStream::<128, 512>::new(request);
        let mut handler = SimpleHandler;

        let err = futures_lite::future::block_on(
            handle_http_connection_with_sizes::<_, _, 128, 64>(&mut stream, &mut handler),
        )
        .unwrap_err();

        assert!(matches!(err, Error::BufferOverflow));
        assert_status(&stream.output, "500 Internal Server Error");
    }

    #[test]
    fn test_oversized_response_gets_500() {
        // The page is too large for a 160-byte response buffer, but the short
        // 500 response fits.
        let request = b"GET / HTTP/1.1\r\nHost: h\r\n\r\n";
        let mut stream = MockStream::<128, 512>::new(request);
        let mut handler = LargeBodyHandler;

        let err = futures_lite::future::block_on(
            handle_http_connection_with_sizes::<_, _, 128, 160>(&mut stream, &mut handler),
        )
        .unwrap_err();

        assert!(matches!(err, Error::BufferOverflow));
        assert_status(&stream.output, "500 Internal Server Error");
    }

    /// Handler whose response is larger than a small response buffer.
    struct LargeBodyHandler;

    impl HttpHandler for LargeBodyHandler {
        async fn handle_request<S: Read + Write>(
            &mut self,
            _request: &HttpRequest<'_>,
            _body: &mut RequestBody<'_, S>,
        ) -> Result<ServerResponse<'_>, Error> {
            Ok(ServerResponse {
                status_code: StatusCode::Ok,
                headers: Vec::new(),
                body: b"0123456789012345678901234567890123456789012345678901234567890123456789\
                     0123456789012345678901234567890123456789012345678901234567890123456789",
            })
        }
    }

    #[test]
    fn test_stream_failure_gets_no_response() {
        // A broken stream cannot be answered: nothing is written.
        let mut stream = MockStream::<128, 512>::new(b"");
        let mut handler = SimpleHandler;

        let err = futures_lite::future::block_on(
            handle_http_connection_with_sizes::<_, _, 128, 512>(&mut stream, &mut handler),
        )
        .unwrap_err();

        assert!(matches!(err, Error::InvalidRequest("Incomplete request")));
        assert!(stream.output.is_empty());
    }

    /// Serve one connection whose bytes arrive in a single read, and return
    /// the result and everything the server wrote.
    fn serve_raw(input: &[u8]) -> (Result<(), Error>, std::string::String) {
        let mut stream = MockStream::<512, 2048>::new(input);
        let result =
            futures_lite::future::block_on(serve_http_connection_with_sizes::<_, _, 512, 512>(
                &mut stream,
                &mut KeepAliveHandler,
                10,
            ));
        let output = core::str::from_utf8(&stream.output).unwrap().into();
        (result, output)
    }

    #[test]
    fn test_pipelined_bytes_are_not_part_of_the_body() {
        // The next request arrives in the same read as this one's body.
        let (result, output) = serve_raw(
            b"POST /echo HTTP/1.1\r\nHost: h\r\nContent-Length: 5\r\n\r\nhelloGET / HTTP/1.1\r\nHost: h\r\n\r\n",
        );
        result.unwrap();
        assert!(output.contains("\r\n\r\ngot-hello"), "{output}");

        let (result, output) =
            serve_raw(b"GET /echo HTTP/1.1\r\nHost: h\r\n\r\nGET / HTTP/1.1\r\nHost: h\r\n\r\n");
        result.unwrap();
        assert!(output.contains("\r\n\r\ngot-empty"), "{output}");

        let (result, output) = serve_raw(
            b"POST /echo HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\nGET / HTTP/1.1\r\n\r\n",
        );
        result.unwrap();
        assert!(output.contains("\r\n\r\ngot-abc"), "{output}");
    }

    #[test]
    fn test_lax_chunk_framing_gets_400() {
        for body in [
            &b"+5\r\nhello\r\n0\r\n\r\n"[..],
            b" 5\r\nhello\r\n0\r\n\r\n",
            b"5 x\r\nhello\r\n0\r\n\r\n",
            b"5\r\nhelloXX0\r\n\r\n",
            b"5\nhello\r\n0\r\n\r\n",
            b"5\r\nhello\r\n0\r\n\n",
            b"0x5\r\nhello\r\n0\r\n\r\n",
        ] {
            let mut request = std::vec::Vec::from(
                &b"POST /echo HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: chunked\r\n\r\n"[..],
            );
            request.extend_from_slice(body);
            let (result, output) = serve_raw(&request);
            assert!(result.is_err(), "{body:?}");
            assert!(
                output.starts_with("HTTP/1.1 400 Bad Request\r\n"),
                "{body:?}: {output}"
            );
            assert!(!output.contains("got-"), "{body:?}: {output}");
        }
    }

    #[test]
    fn test_chunk_extensions_and_whitespace_before_them_are_accepted() {
        let (result, output) = serve_raw(
            b"POST /echo HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: chunked\r\n\r\n3 ;a=b\r\nabc\r\n0\r\nX-T: 1\r\n\r\n",
        );
        result.unwrap();
        assert!(output.contains("got-abc"), "{output}");
    }

    #[test]
    fn test_split_transfer_encoding_headers_count_as_one_list() {
        // `chunked` then `gzip` is the list `chunked, gzip`: not decodable.
        let (result, output) = serve_raw(
            b"POST /echo HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: chunked\r\nTransfer-Encoding: gzip\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
        );
        assert!(result.is_err());
        assert!(
            output.starts_with("HTTP/1.1 501 Not Implemented\r\n"),
            "{output}"
        );
    }

    #[test]
    fn test_malformed_request_heads_get_400() {
        for request in [
            // A bare LF hides a header from one parser but not another.
            &b"POST /echo HTTP/1.1\r\nX: a\nContent-Length: 5\r\n\r\nhello"[..],
            b"GET / HTTP/1.1 junk\r\nHost: h\r\n\r\n",
            b"GET  / HTTP/1.1\r\nHost: h\r\n\r\n",
            b"GET / HTTP/2.0\r\nHost: h\r\n\r\n",
            b"GET / HTTP/1.1\r\nno colon here\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost : h\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: h\r\n folded\r\n\r\n",
            b"GET / HTTP/1.1\r\nX: a\x00b\r\n\r\n",
        ] {
            let (result, output) = serve_raw(request);
            assert!(result.is_err(), "{request:?}");
            assert!(
                output.starts_with("HTTP/1.1 400 Bad Request\r\n"),
                "{request:?}: {output}"
            );
        }
    }

    /// Hands the request out one byte per read.
    struct TrickleStream<'a> {
        input: &'a [u8],
        reads: usize,
        output: std::vec::Vec<u8>,
    }

    impl ErrorType for TrickleStream<'_> {
        type Error = Infallible;
    }

    impl Read for TrickleStream<'_> {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
            let Some((&first, rest)) = self.input.split_first() else {
                return Ok(0);
            };
            buf[0] = first;
            self.input = rest;
            self.reads += 1;
            Ok(1)
        }
    }

    impl Write for TrickleStream<'_> {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
            self.output.extend_from_slice(buf);
            Ok(buf.len())
        }

        async fn flush(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    #[test]
    fn test_request_trickled_one_byte_per_read_is_served() {
        let request = b"GET / HTTP/1.1\r\nHost: h\r\nX-Pad: aaaaaaaaaaaaaaaa\r\n\r\n";
        let mut stream = TrickleStream {
            input: request,
            reads: 0,
            output: std::vec::Vec::new(),
        };
        futures_lite::future::block_on(handle_http_connection_with_sizes::<_, _, 256, 256>(
            &mut stream,
            &mut KeepAliveHandler,
        ))
        .unwrap();
        assert_eq!(stream.reads, request.len());
        assert!(stream.output.ends_with(b"hi"));
    }

    /// Handler that reads the body piece by piece and reports its length, the
    /// sum of its bytes, and the number and largest size of the pieces.
    struct StreamSum {
        out: heapless::String<96>,
    }

    impl StreamSum {
        const fn new() -> Self {
            Self {
                out: heapless::String::new(),
            }
        }
    }

    impl HttpHandler for StreamSum {
        async fn handle_request<S: Read + Write>(
            &mut self,
            _request: &HttpRequest<'_>,
            body: &mut RequestBody<'_, S>,
        ) -> Result<ServerResponse<'_>, Error> {
            use core::fmt::Write as _;
            let (mut len, mut sum, mut largest) = (0usize, 0usize, 0usize);
            while let Some(piece) = body.chunk().await? {
                assert_ne!(piece, []);
                len += piece.len();
                largest = largest.max(piece.len());
                sum += piece.iter().map(|&b| usize::from(b)).sum::<usize>();
            }
            self.out.clear();
            write!(self.out, "len={len} sum={sum} largest={largest}")
                .map_err(|_| Error::BufferOverflow)?;
            Ok(ServerResponse {
                status_code: StatusCode::Ok,
                headers: Vec::new(),
                body: self.out.as_bytes(),
            })
        }
    }

    /// A request whose chunked body is `len` bytes of `b'a'` in chunks of 50.
    fn chunked_post(len: usize) -> std::vec::Vec<u8> {
        let mut raw = std::vec::Vec::from(
            b"POST /up HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: chunked\r\n\r\n".as_slice(),
        );
        let mut left = len;
        while left > 0 {
            let size = left.min(50);
            raw.extend_from_slice(std::format!("{size:x}\r\n").as_bytes());
            raw.extend(core::iter::repeat_n(b'a', size));
            raw.extend_from_slice(b"\r\n");
            left -= size;
        }
        raw.extend_from_slice(b"0\r\n\r\n");
        raw
    }

    fn response_text(output: &[u8]) -> &str {
        core::str::from_utf8(output).unwrap()
    }

    #[test]
    fn test_chunked_body_larger_than_the_buffer_streams_through() {
        // Goal: a body far larger than the request buffer reaches the handler whole.
        // Method: stream 600 chunked bytes through a 128-byte buffer and sum them.
        // 600 bytes through a 128-byte buffer: far too big for `all()`.
        let raw = chunked_post(600);
        let mut stream = MockStream::<2048, 512>::new(&raw);
        let mut handler = StreamSum::new();

        futures_lite::future::block_on(handle_http_connection_with_sizes::<_, _, 128, 512>(
            &mut stream,
            &mut handler,
        ))
        .unwrap();

        let response = response_text(&stream.output);
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        let sum = 600 * usize::from(b'a');
        assert!(
            response.ends_with(&std::format!("len=600 sum={sum} largest=50")),
            "{response}"
        );
    }

    #[test]
    fn test_chunked_body_streams_when_the_buffer_cuts_framing_lines() {
        // Goal: chunk framing survives being cut between two buffer fills.
        // Method: shrink the buffer so size lines and CRLFs straddle fills.
        // The body region is only a few bytes, so size lines and CRLFs are
        // split between buffer fills.
        let raw = chunked_post(130);
        for req_size in [80, 84, 90, 97] {
            let mut stream = MockStream::<1024, 512>::new(&raw);
            let mut handler = StreamSum::new();
            let result = match req_size {
                80 => futures_lite::future::block_on(handle_http_connection_with_sizes::<
                    _,
                    _,
                    80,
                    512,
                >(&mut stream, &mut handler)),
                84 => futures_lite::future::block_on(handle_http_connection_with_sizes::<
                    _,
                    _,
                    84,
                    512,
                >(&mut stream, &mut handler)),
                90 => futures_lite::future::block_on(handle_http_connection_with_sizes::<
                    _,
                    _,
                    90,
                    512,
                >(&mut stream, &mut handler)),
                _ => futures_lite::future::block_on(handle_http_connection_with_sizes::<
                    _,
                    _,
                    97,
                    512,
                >(&mut stream, &mut handler)),
            };
            result.unwrap();
            let response = response_text(&stream.output);
            let sum = 130 * usize::from(b'a');
            assert!(
                response.contains(&std::format!("len=130 sum={sum}")),
                "{req_size}: {response}"
            );
        }
    }

    #[test]
    fn test_streamed_chunked_body_arriving_in_small_pieces() {
        // Goal: the body is the same however the network splits it.
        // Method: deliver the request 1 to 50 bytes per read.
        let raw = chunked_post(120);
        for max in [1, 2, 3, 7, 50] {
            let mut stream = SlowStream {
                inner: MockStream::<1024, 512>::new(&raw),
                max,
            };
            let mut handler = StreamSum::new();

            futures_lite::future::block_on(handle_http_connection_with_sizes::<_, _, 128, 512>(
                &mut stream,
                &mut handler,
            ))
            .unwrap();

            let response = response_text(&stream.inner.output);
            let sum = 120 * usize::from(b'a');
            assert!(
                response.contains(&std::format!("len=120 sum={sum}")),
                "max={max}: {response}"
            );
        }
    }

    #[test]
    fn test_content_length_body_larger_than_the_buffer_streams_through() {
        // Goal: `Content-Length` bodies stream like chunked ones.
        // Method: send 300 bytes through a 128-byte buffer.
        let mut raw = std::vec::Vec::from(
            b"POST /up HTTP/1.1\r\nHost: h\r\nContent-Length: 300\r\n\r\n".as_slice(),
        );
        raw.extend(core::iter::repeat_n(b'b', 300));
        let mut stream = MockStream::<1024, 512>::new(&raw);
        let mut handler = StreamSum::new();

        futures_lite::future::block_on(handle_http_connection_with_sizes::<_, _, 128, 512>(
            &mut stream,
            &mut handler,
        ))
        .unwrap();

        let sum = 300 * usize::from(b'b');
        let response = response_text(&stream.output);
        assert!(
            response.contains(&std::format!("len=300 sum={sum}")),
            "{response}"
        );
    }

    #[test]
    fn test_streamed_body_is_not_copied_out_of_the_connection_buffer() {
        // Goal: pieces are slices of the connection buffer, not copies.
        // Method: a body that arrives in one read comes out as one piece of that size.
        // Pieces are slices of the buffer holding the request: the largest
        // piece is what one read delivered, not a bounded copy.
        let raw = chunked_post(50);
        let mut stream = MockStream::<256, 512>::new(&raw);
        let mut handler = StreamSum::new();

        futures_lite::future::block_on(handle_http_connection_with_sizes::<_, _, 256, 512>(
            &mut stream,
            &mut handler,
        ))
        .unwrap();

        assert!(response_text(&stream.output).contains("largest=50"));
    }

    #[test]
    fn test_unread_body_is_discarded_and_the_connection_closes() {
        // Goal: a handler that ignores the body leaves the connection in step.
        // Method: answer, then check the whole body was read off the stream and
        // the response says it closes.
        let mut raw = std::vec::Vec::from(
            b"POST /health HTTP/1.1\r\nHost: h\r\nContent-Length: 300\r\n\r\n".as_slice(),
        );
        raw.extend(core::iter::repeat_n(b'c', 300));
        let mut stream = MockStream::<1024, 512>::new(&raw);
        let mut handler = SimpleHandler;

        futures_lite::future::block_on(serve_http_connection_with_sizes::<_, _, 128, 512>(
            &mut stream,
            &mut handler,
            5,
        ))
        .unwrap();

        let response = response_text(&stream.output);
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        assert!(response.contains("Connection: close\r\n"), "{response}");
        // The rest of the body was read off the connection after the answer.
        assert_eq!(stream.read_pos, raw.len());
    }

    #[test]
    fn test_fully_read_body_keeps_the_connection_open() {
        // Goal: a body read to its end does not cost the connection.
        // Method: the response must not announce a close.
        let raw = chunked_post(20);
        let mut stream = MockStream::<1024, 512>::new(&raw);
        let mut handler = StreamSum::new();

        futures_lite::future::block_on(serve_http_connection_with_sizes::<_, _, 256, 512>(
            &mut stream,
            &mut handler,
            5,
        ))
        .unwrap();

        // Read to the end, so the response does not announce a close.
        let response = response_text(&stream.output);
        assert!(!response.contains("Connection: close"), "{response}");
        assert!(response.contains("len=20"), "{response}");
    }

    #[test]
    fn test_malformed_chunk_after_streaming_started_gets_400() {
        // Goal: bad framing found mid-stream is still answered with `400`.
        // Method: a valid chunk, then a bad size line, read piece by piece.
        let raw = b"POST /up HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\nZZ\r\nx\r\n0\r\n\r\n";
        let mut stream = MockStream::<256, 512>::new(raw);
        let mut handler = StreamSum::new();

        let err = futures_lite::future::block_on(
            handle_http_connection_with_sizes::<_, _, 128, 512>(&mut stream, &mut handler),
        )
        .unwrap_err();

        assert!(matches!(err, Error::InvalidRequest(_)), "{err:?}");
        assert_status(&stream.output, "400 Bad Request");
    }

    #[test]
    fn test_connection_closed_mid_body_is_not_answered() {
        // Goal: a peer that vanished mid-body gets nothing written.
        // Method: end the input inside a chunk.
        let raw = b"POST /up HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhel";
        let mut stream = MockStream::<256, 512>::new(raw);
        let mut handler = StreamSum::new();

        let err = futures_lite::future::block_on(
            handle_http_connection_with_sizes::<_, _, 128, 512>(&mut stream, &mut handler),
        )
        .unwrap_err();

        assert!(
            matches!(err, Error::InvalidRequest("Incomplete request")),
            "{err:?}"
        );
        assert!(stream.output.is_empty());
    }

    #[test]
    fn test_expect_continue_is_answered_when_the_body_is_read() {
        // Goal: `100 Continue` is sent when the handler asks for the body, and the
        // body is only sent after it.
        // Method: a client that withholds the body until it sees the interim response.
        let raw = b"POST /up HTTP/1.1\r\nHost: h\r\nExpect: 100-continue\r\nContent-Length: 5\r\n\r\nhello";
        let mut stream = MockStream::<256, 512>::new(raw);
        let mut handler = StreamSum::new();

        futures_lite::future::block_on(handle_http_connection_with_sizes::<_, _, 128, 512>(
            &mut stream,
            &mut handler,
        ))
        .unwrap();

        // The body arrived with the head, so there was nothing to wait for.
        let response = response_text(&stream.output);
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");

        // Headers only: the handler has to ask for the body.
        let head =
            b"POST /up HTTP/1.1\r\nHost: h\r\nExpect: 100-continue\r\nContent-Length: 5\r\n\r\n";
        let mut stream = ContinueStream {
            head: head.to_vec(),
            body_sent: false,
            output: std::vec::Vec::new(),
            continued_before_body: false,
        };
        let mut handler = StreamSum::new();
        futures_lite::future::block_on(handle_http_connection_with_sizes::<_, _, 128, 512>(
            &mut stream,
            &mut handler,
        ))
        .unwrap();
        assert!(stream.continued_before_body);
        assert!(
            response_text(&stream.output)
                .starts_with("HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\n"),
            "{}",
            response_text(&stream.output)
        );
    }

    #[test]
    fn test_expect_continue_is_not_sent_to_a_handler_that_ignores_the_body() {
        // Goal: a handler that never reads the body never invites it.
        // Method: the same waiting client against a handler that ignores the body.
        let head = b"POST /health HTTP/1.1\r\nHost: h\r\nExpect: 100-continue\r\nContent-Length: 5\r\n\r\n";
        let mut stream = ContinueStream {
            head: head.to_vec(),
            body_sent: false,
            output: std::vec::Vec::new(),
            continued_before_body: false,
        };
        let mut handler = SimpleHandler;

        futures_lite::future::block_on(handle_http_connection_with_sizes::<_, _, 128, 512>(
            &mut stream,
            &mut handler,
        ))
        .unwrap();

        let response = response_text(&stream.output);
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        assert!(!response.contains("100 Continue"), "{response}");
    }

    /// A client that sends the head and then waits for `100 Continue` before
    /// it sends the body.
    struct ContinueStream {
        head: std::vec::Vec<u8>,
        body_sent: bool,
        output: std::vec::Vec<u8>,
        continued_before_body: bool,
    }

    impl ErrorType for ContinueStream {
        type Error = Infallible;
    }

    impl Read for ContinueStream {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
            if !self.head.is_empty() {
                let n = buf.len().min(self.head.len());
                buf[..n].copy_from_slice(&self.head[..n]);
                self.head.drain(..n);
                return Ok(n);
            }
            if self.body_sent {
                return Ok(0);
            }
            // The body only comes after the interim response.
            self.continued_before_body = self.output.starts_with(b"HTTP/1.1 100 Continue\r\n\r\n");
            self.body_sent = true;
            buf[..5].copy_from_slice(b"hello");
            Ok(5)
        }
    }

    impl Write for ContinueStream {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
            self.output.extend_from_slice(buf);
            Ok(buf.len())
        }

        async fn flush(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    #[test]
    fn test_streaming_handler_reads_the_request_while_it_writes_the_response() {
        // Goal: a streaming handler reads the request and writes the response in turn.
        // Method: echo a chunked upload back as a chunked response and decode it.
        let raw = chunked_post(200);
        let mut stream = MockStream::<1024, 1024>::new(&raw);

        futures_lite::future::block_on(
            nanofish::server::handle_http_stream_connection_with_sizes::<_, _, 128, 256>(
                &mut stream,
                &mut Echo,
            ),
        )
        .unwrap();

        let response = response_text(&stream.output);
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        assert!(
            response.contains("Transfer-Encoding: chunked"),
            "{response}"
        );

        let mut raw_response = stream.output.to_vec();
        let total_len = raw_response.len();
        let total = codec::dechunk(&mut raw_response, total_len).unwrap();
        let head_len = protocol::find_double_crlf(&raw_response).unwrap() + DOUBLE_CRLF_LEN;
        assert_eq!(&raw_response[head_len..total], [b'a'; 200].as_slice());
    }

    /// Streaming handler that sends its head first and then echoes the
    /// request body back as it arrives.
    struct Echo;

    impl nanofish::server::StreamingHandler for Echo {
        async fn handle<S: Read + Write, const HEAD_SIZE: usize>(
            &mut self,
            _request: &HttpRequest<'_>,
            body: &mut nanofish::server::BodyReader<'_>,
            response: &mut nanofish::server::ResponseWriter<'_, S, HEAD_SIZE>,
        ) -> Result<(), Error> {
            response
                .send_head(StatusCode::Ok, &[], nanofish::server::BodyLength::Unknown)
                .await?;
            while let Some(piece) = body.chunk(response).await? {
                response.write(piece).await?;
            }
            response.finish().await
        }
    }

    #[test]
    fn test_expect_continue_is_never_sent_after_the_final_head() {
        // Goal: a streaming handler that starts its response before reading the
        // body never gets `100 Continue` written into that response.
        // Method: the echo handler against a client that asks for `100 Continue`
        // (and sends the body anyway, as a client does once the final response
        // starts); the response must decode cleanly to the body.
        let head =
            b"POST /up HTTP/1.1\r\nHost: h\r\nExpect: 100-continue\r\nContent-Length: 5\r\n\r\n";
        let mut stream = ContinueStream {
            head: head.to_vec(),
            body_sent: false,
            output: std::vec::Vec::new(),
            continued_before_body: false,
        };

        futures_lite::future::block_on(
            nanofish::server::handle_http_stream_connection_with_sizes::<_, _, 128, 256>(
                &mut stream,
                &mut Echo,
            ),
        )
        .unwrap();

        let response = response_text(&stream.output);
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        assert!(!response.contains("100 Continue"), "{response}");
        let mut raw_response = stream.output.clone();
        let total_len = raw_response.len();
        let total = codec::dechunk(&mut raw_response, total_len).unwrap();
        let head_len = protocol::find_double_crlf(&raw_response).unwrap() + DOUBLE_CRLF_LEN;
        assert_eq!(&raw_response[head_len..total], b"hello");
    }

    /// Handler that collects the body, and when that fails part way, checks
    /// that the body can no longer be read and passes the error on.
    struct RetryAfterFailedCollect;

    impl HttpHandler for RetryAfterFailedCollect {
        async fn handle_request<S: Read + Write>(
            &mut self,
            _request: &HttpRequest<'_>,
            body: &mut RequestBody<'_, S>,
        ) -> Result<ServerResponse<'_>, Error> {
            let Err(error) = body.all().await else {
                return Err(Error::InvalidState("collected a malformed body"));
            };
            assert!(
                matches!(body.all().await, Err(Error::InvalidState(_))),
                "all() after a partial failure must not return a truncated body"
            );
            assert!(
                matches!(body.chunk().await, Err(Error::InvalidState(_))),
                "chunk() after a partial failure must not resume mid-body"
            );
            Err(error)
        }
    }

    #[test]
    fn test_body_cannot_be_read_again_after_a_partial_collection_failed() {
        // Goal: a failed `all()` that already moved payload never lets a
        // retry return part of the body as if it were all of it.
        // Method: one good chunk, then malformed framing; the handler retries
        // with `all()` and `chunk()`, then passes the framing error on.
        let raw = b"POST /up HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\nZZ\r\n";
        let mut stream = MockStream::<256, 512>::new(raw);

        let err =
            futures_lite::future::block_on(handle_http_connection_with_sizes::<_, _, 256, 512>(
                &mut stream,
                &mut RetryAfterFailedCollect,
            ))
            .unwrap_err();

        assert!(matches!(err, Error::InvalidRequest(_)), "{err:?}");
        assert_status(&stream.output, "400 Bad Request");
    }

    /// Handler whose body read fails and which then fails with an error of
    /// its own of the same kind.
    struct OwnErrorAfterBodyFailure;

    impl HttpHandler for OwnErrorAfterBodyFailure {
        async fn handle_request<S: Read + Write>(
            &mut self,
            _request: &HttpRequest<'_>,
            body: &mut RequestBody<'_, S>,
        ) -> Result<ServerResponse<'_>, Error> {
            assert!(matches!(body.all().await, Err(Error::BufferOverflow)));
            Err(Error::InvalidRequest("handler rejected the request"))
        }
    }

    #[test]
    fn test_handler_error_after_a_body_failure_is_still_a_500() {
        // Goal: only the body read's own error is answered like the body
        // failure; a different error from the handler is a `500`.
        // Method: a body too large for `all()`, then the handler fails with
        // an unrelated `InvalidRequest`.
        let raw = b"POST /up HTTP/1.1\r\nHost: h\r\nContent-Length: 500\r\n\r\n";
        let mut stream = MockStream::<256, 512>::new(raw);

        let err =
            futures_lite::future::block_on(handle_http_connection_with_sizes::<_, _, 128, 512>(
                &mut stream,
                &mut OwnErrorAfterBodyFailure,
            ))
            .unwrap_err();

        assert!(matches!(err, Error::InvalidRequest(_)), "{err:?}");
        assert_status(&stream.output, "500 Internal Server Error");
    }

    /// Streaming handler that collects the whole body.
    struct CollectAll;

    impl nanofish::server::StreamingHandler for CollectAll {
        async fn handle<S: Read + Write, const HEAD_SIZE: usize>(
            &mut self,
            _request: &HttpRequest<'_>,
            body: &mut nanofish::server::BodyReader<'_>,
            response: &mut nanofish::server::ResponseWriter<'_, S, HEAD_SIZE>,
        ) -> Result<(), Error> {
            body.all(response).await?;
            response
                .send_head(StatusCode::Ok, &[], nanofish::server::BodyLength::Known(0))
                .await
        }
    }

    #[test]
    fn test_streaming_413_drains_the_rest_of_the_body() {
        // Goal: after a streaming handler fails with a body too large for the
        // buffer, the server still reads and discards the rest of the body,
        // so closing does not reset the connection under the 413.
        // Method: a chunked body larger than the buffer; all input consumed.
        let raw = chunked_post(600);
        let mut stream = MockStream::<1024, 512>::new(&raw);

        let err = futures_lite::future::block_on(
            nanofish::server::handle_http_stream_connection_with_sizes::<_, _, 256, 256>(
                &mut stream,
                &mut CollectAll,
            ),
        )
        .unwrap_err();

        assert!(matches!(err, Error::BufferOverflow), "{err:?}");
        assert_status(&stream.output, "413 Request Entity Too Large");
        assert_eq!(stream.read_pos, stream.input.len());
    }

    /// A client that asks for `100 Continue` on a connection whose writes of
    /// it never complete.
    struct StalledContinue {
        head: std::vec::Vec<u8>,
        output: std::vec::Vec<u8>,
    }

    impl ErrorType for StalledContinue {
        type Error = Infallible;
    }

    impl Read for StalledContinue {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
            let n = buf.len().min(self.head.len());
            buf[..n].copy_from_slice(&self.head[..n]);
            self.head.drain(..n);
            Ok(n)
        }
    }

    impl Write for StalledContinue {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
            if buf.starts_with(b"HTTP/1.1 100") {
                core::future::pending::<()>().await;
            }
            self.output.extend_from_slice(buf);
            Ok(buf.len())
        }

        async fn flush(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    /// Handler that gives up on a slow inner handler with a `503`, the way
    /// the Embassy server's handler timeout does.
    struct GiveUp<H>(H);

    impl<H: HttpHandler> HttpHandler for GiveUp<H> {
        async fn handle_request<S: Read + Write>(
            &mut self,
            request: &HttpRequest<'_>,
            body: &mut RequestBody<'_, S>,
        ) -> Result<ServerResponse<'_>, Error> {
            futures_lite::future::or(self.0.handle_request(request, body), async {
                futures_lite::future::yield_now().await;
                Ok(ServerResponse {
                    status_code: StatusCode::ServiceUnavailable,
                    headers: Vec::new(),
                    body: b"",
                })
            })
            .await
        }
    }

    #[test]
    fn test_nothing_is_sent_after_a_cut_off_100_continue() {
        // Goal: when the handler is abandoned while `100 Continue` is being
        // written, the server sends no response after the partial interim one.
        // Method: a write of `100 Continue` that never completes, raced against
        // a `503`; the connection must end with no output and an error.
        let head =
            b"POST /up HTTP/1.1\r\nHost: h\r\nExpect: 100-continue\r\nContent-Length: 5\r\n\r\n";
        let mut stream = StalledContinue {
            head: head.to_vec(),
            output: std::vec::Vec::new(),
        };
        let mut handler = GiveUp(StreamSum::new());

        let err = futures_lite::future::block_on(
            handle_http_connection_with_sizes::<_, _, 128, 512>(&mut stream, &mut handler),
        )
        .unwrap_err();

        assert!(matches!(err, Error::InvalidState(_)), "{err:?}");
        assert!(
            stream.output.is_empty(),
            "{}",
            response_text(&stream.output)
        );
    }
}
