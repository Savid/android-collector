//! A single HTTP(S) request per connection, with bodies of any size streamed. Never
//! follows redirects, which would hand credentials or a link to another host.
use http::{HeaderName, HeaderValue, Uri};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned, pki_types::ServerName};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

/// Longest wait for a connection. While a server is away, visits wait for this too.
const CONNECT: Duration = Duration::from_secs(5);
/// Longest wait for a read or a write. `Paced` limits a whole transfer.
const TIMEOUT: Duration = Duration::from_secs(30);
/// Longest answer kept in memory. Receivers acknowledge with a few bytes.
const ANSWER: u64 = 1 << 20;

pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

static TLS: LazyLock<Arc<ClientConfig>> = LazyLock::new(|| {
    let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    tls_config(roots)
});

fn tls_config(roots: RootCertStore) -> Arc<ClientConfig> {
    // ring cross-compiles for Android without a separate CMake build.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    Arc::new(
        ClientConfig::builder_with_provider(provider.into())
            .with_safe_default_protocol_versions()
            .expect("supported TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

pub fn endpoint(url: &str) -> Result<Uri, String> {
    let invalid =
        "Enter a complete http:// or https:// receiver URL without credentials or a fragment.";
    if url.contains('#') || url.contains('\\') {
        return Err(invalid.into());
    }
    let uri: Uri = url.parse().map_err(|_| invalid)?;
    let authority = uri.authority().ok_or(invalid)?;
    if !matches!(uri.scheme_str(), Some("http" | "https"))
        || authority.as_str().contains('@')
        || authority.host().is_empty()
        || (authority.as_str() != authority.host() && authority.port_u16().is_none())
        || authority.port_u16() == Some(0)
    {
        return Err(invalid.into());
    }
    Ok(uri)
}

pub fn validate_headers(headers: &[(String, String)]) -> Result<(), String> {
    for (k, v) in headers {
        let name = HeaderName::try_from(k.as_str()).map_err(|_| "Invalid header name")?;
        if matches!(
            name.as_str(),
            "host" | "content-length" | "connection" | "transfer-encoding"
        ) || HeaderValue::try_from(v.as_str()).is_err()
        {
            return Err("Invalid or reserved request header".into());
        }
    }
    Ok(())
}

/// Slowest transfer to put up with, in bytes a second.
const PACE: u64 = 10_000;

/// A connection that ends if it only trickles: past the first minute, everything
/// sent and received so far has to have kept up with `PACE`.
struct Paced {
    stream: TcpStream,
    start: Instant,
    bytes: u64,
}
impl Paced {
    fn check(&self) -> io::Result<()> {
        if self.start.elapsed() > 2 * TIMEOUT + Duration::from_secs(self.bytes / PACE) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the server is too slow",
            ));
        }
        Ok(())
    }
    fn count(&mut self, n: usize) -> usize {
        self.bytes += n as u64;
        n
    }
}
impl Read for Paced {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.check()?;
        self.stream.read(out).map(|n| self.count(n))
    }
}
impl Write for Paced {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.check()?;
        self.stream.write(data).map(|n| self.count(n))
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

enum Framing {
    Sized(u64),
    /// Bytes left of the current chunk. At 0 the next chunk header follows.
    Chunked(u64),
    /// Until the connection ends.
    Close,
    Done,
}

/// The answer to a request. Reading it gives the body, and an error if that is cut short.
pub struct Reply {
    pub status: u16,
    headers: Vec<(String, String)>,
    stream: BufReader<Box<dyn Stream>>,
    framing: Framing,
}

pub fn post(url: &str, headers: &[(String, String)], body: &[u8]) -> Result<Response, String> {
    request("POST", url, headers, &mut &*body, body.len() as u64)?.finish()
}

/// Sends `length` bytes of `body`. A 2xx status means that all of them were sent.
pub fn request(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: &mut dyn Read,
    length: u64,
) -> Result<Reply, String> {
    send(method, url, headers, body, length, &TLS)
}

fn send(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: &mut dyn Read,
    length: u64,
    tls: &Arc<ClientConfig>,
) -> Result<Reply, String> {
    let uri = endpoint(url)?;
    validate_headers(headers)?;
    let https = uri.scheme_str() == Some("https");
    let host = uri
        .host()
        .unwrap()
        .trim_start_matches('[')
        .trim_end_matches(']');
    let port = uri.port_u16().unwrap_or(if https { 443 } else { 80 });
    let addrs = (host, port).to_socket_addrs().map_err(|e| e.to_string())?;
    let mut last = String::from("no address");
    let mut stream = None;
    for a in addrs {
        match TcpStream::connect_timeout(&a, CONNECT) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last = e.to_string(),
        }
    }
    let s = stream.ok_or(last)?;
    s.set_read_timeout(Some(TIMEOUT))
        .and_then(|()| s.set_write_timeout(Some(TIMEOUT)))
        .map_err(|e| e.to_string())?;
    let s = Paced {
        stream: s,
        start: Instant::now(),
        bytes: 0,
    };
    let stream: Box<dyn Stream> = if https {
        let name = ServerName::try_from(host.to_owned()).map_err(|_| "Invalid HTTPS hostname")?;
        let client = ClientConnection::new(tls.clone(), name).map_err(|e| e.to_string())?;
        Box::new(StreamOwned::new(client, s))
    } else {
        Box::new(s)
    };
    exchange(stream, method, &uri, headers, body, length)
}

fn exchange(
    mut stream: Box<dyn Stream>,
    method: &str,
    uri: &Uri,
    headers: &[(String, String)],
    body: &mut dyn Read,
    length: u64,
) -> Result<Reply, String> {
    let mut head = format!(
        "{method} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nUser-Agent: android-collector/{}\r\n",
        uri.path_and_query().map_or("/", |v| v.as_str()),
        uri.authority().unwrap(),
        env!("CARGO_PKG_VERSION")
    );
    if method != "GET" {
        head.push_str(&format!("Content-Length: {length}\r\n"));
    }
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    // A server can refuse from the headers alone and close while we are still
    // writing. Read its answer even after a failed write.
    let written = (|| {
        stream.write_all(head.as_bytes())?;
        let sent = io::copy(&mut body.take(length), &mut stream)?;
        stream.flush()?;
        if sent != length {
            return Err(io::Error::other("the body is shorter than announced"));
        }
        Ok(())
    })();
    let mut stream = BufReader::new(stream);
    let answer = read_head(&mut stream);
    if let Ok((status, ..)) = &answer
        && !(200..300).contains(status)
    {
        // A refusal is final whether or not everything was sent.
    } else {
        written.map_err(|e| e.to_string())?;
    }
    let (status, headers) = answer.map_err(|e| e.to_string())?;
    let framing = framing(status, &headers)?;
    Ok(Reply {
        status,
        headers,
        stream,
        framing,
    })
}

fn bad(why: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

/// One line without its ending.
fn line(stream: &mut impl BufRead) -> io::Result<String> {
    let mut line = Vec::new();
    stream.take(16 * 1024).read_until(b'\n', &mut line)?;
    if !line.ends_with(b"\r\n") {
        return Err(bad("incomplete or oversized HTTP line"));
    }
    line.truncate(line.len() - 2);
    Ok(String::from_utf8_lossy(&line).into_owned())
}

type Head = (u16, Vec<(String, String)>);

/// The final status and headers, with lower-case names.
fn read_head(stream: &mut impl BufRead) -> io::Result<Head> {
    loop {
        let status = line(stream)?
            .strip_prefix("HTTP/")
            .and_then(|l| l.split_ascii_whitespace().nth(1)?.parse::<u16>().ok())
            .ok_or_else(|| bad("malformed HTTP status line"))?;
        let mut headers = Vec::new();
        loop {
            let line = line(stream)?;
            if line.is_empty() {
                break;
            }
            let (k, v) = line
                .split_once(':')
                .ok_or_else(|| bad("malformed HTTP header"))?;
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
            if headers.len() > 200 {
                return Err(bad("too many HTTP headers"));
            }
        }
        // Skip interim answers such as Early Hints. 101 would switch protocols.
        if !matches!(status, 100 | 102..=199) {
            return Ok((status, headers));
        }
    }
}

fn framing(status: u16, headers: &[(String, String)]) -> Result<Framing, String> {
    let mut found = None;
    for (k, v) in headers {
        let next = match k.as_str() {
            "content-length" => {
                Framing::Sized(v.parse().map_err(|_| "invalid HTTP content length")?)
            }
            "transfer-encoding" if v.eq_ignore_ascii_case("chunked") => Framing::Chunked(0),
            "transfer-encoding" => return Err("unsupported HTTP transfer encoding".into()),
            _ => continue,
        };
        match (&found, &next) {
            (None, _) => found = Some(next),
            (Some(Framing::Sized(a)), Framing::Sized(b)) if a == b => {}
            _ => return Err("ambiguous HTTP response framing".into()),
        }
    }
    Ok(match status {
        204 | 304 => Framing::Done,
        _ => found.unwrap_or(Framing::Close),
    })
}

impl Reply {
    pub fn header(&self, name: &str) -> &str {
        let mut all = self.headers.iter();
        all.find(|(k, _)| k == name).map_or("", |(_, v)| v)
    }

    /// Reads a short body. That of a refusal is only an explanation, and may be cut off.
    pub fn finish(mut self) -> Result<Response, String> {
        let mut body = Vec::new();
        let read = (&mut self).take(ANSWER + 1).read_to_end(&mut body);
        if (200..300).contains(&self.status) {
            read.map_err(|e| e.to_string())?;
            if body.len() as u64 > ANSWER {
                return Err("the answer is over 1 MiB".into());
            }
        }
        Ok(Response {
            status: self.status,
            body,
        })
    }

    fn end(&mut self) -> io::Result<()> {
        self.framing = Framing::Done;
        if self.stream.buffer().is_empty() {
            Ok(())
        } else {
            Err(bad("data after the HTTP response"))
        }
    }

    fn next_chunk(&mut self) -> io::Result<()> {
        let size = line(&mut self.stream)?;
        let size = u64::from_str_radix(size.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| bad("bad chunk size"))?;
        self.framing = Framing::Chunked(size);
        if size == 0 {
            loop {
                let trailer = line(&mut self.stream)?;
                if trailer.is_empty() {
                    return self.end();
                }
                if !trailer.contains(':') {
                    return Err(bad("malformed HTTP trailer"));
                }
            }
        }
        Ok(())
    }

    fn part(&mut self, left: u64, out: &mut [u8]) -> io::Result<u64> {
        let max = usize::try_from(left).unwrap_or(usize::MAX).min(out.len());
        match self.stream.read(&mut out[..max])? {
            0 => Err(io::ErrorKind::UnexpectedEof.into()),
            n => Ok(n as u64),
        }
    }
}

impl Read for Reply {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            match self.framing {
                Framing::Done => return Ok(0),
                Framing::Close => return self.stream.read(out),
                Framing::Sized(0) => self.end()?,
                Framing::Sized(left) => {
                    let n = self.part(left, out)?;
                    self.framing = Framing::Sized(left - n);
                    return Ok(n as usize);
                }
                Framing::Chunked(0) => self.next_chunk()?,
                Framing::Chunked(left) => {
                    let n = self.part(left, out)?;
                    self.framing = Framing::Chunked(left - n);
                    if left == n && !line(&mut self.stream)?.is_empty() {
                        return Err(bad("bad chunk ending"));
                    }
                    return Ok(n as usize);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_http_endpoints_and_safe_headers_are_accepted() {
        for url in [
            "https://example.org/v1/logs?x=2",
            "http://127.0.0.1:4318/v1/logs",
            "https://[::1]:8443/x",
        ] {
            assert!(endpoint(url).is_ok(), "{url}");
        }
        for url in [
            "https://",
            "http://host:0",
            "http://x:65536",
            "ftp://host/x",
            "https://someone@host/x",
            "http://host/\nabc",
            "http://host/#bad",
        ] {
            assert!(endpoint(url).is_err(), "{url}");
        }
        assert!(validate_headers(&[("X-Test".into(), "a\r\nb".into())]).is_err());
        assert!(validate_headers(&[("Host".into(), "other".into())]).is_err());
    }

    #[test]
    fn https_checks_the_certificate_and_preserves_the_path() {
        use rustls::{ServerConfig, ServerConnection, pki_types::PrivatePkcs8KeyDer};
        use std::net::TcpListener;
        let pair = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(pair.cert.der().clone()).unwrap();
        let tls = tls_config(roots);
        let key = PrivatePkcs8KeyDer::from(pair.signing_key.serialize_der());
        let server = ServerConfig::builder_with_provider(tls.crypto_provider().clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![pair.cert.der().clone()], key.into())
            .unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("https://{}/v1/logs?test=1", listener.local_addr().unwrap());
        let thread = std::thread::spawn(move || {
            let server = Arc::new(server);
            for trusted in [false, true] {
                let (socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut s =
                    StreamOwned::new(ServerConnection::new(server.clone()).unwrap(), socket);
                let mut data = Vec::new();
                let mut buf = [0; 1024];
                if !trusted {
                    assert!(s.read(&mut buf).is_err());
                    continue;
                }
                while !data.ends_with(b"\r\n\r\n{}") {
                    let n = s.read(&mut buf).unwrap();
                    assert!(n > 0);
                    data.extend_from_slice(&buf[..n]);
                }
                assert!(data.starts_with(b"POST /v1/logs?test=1 HTTP/1.1\r\n"));
                s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                    .unwrap();
                s.conn.send_close_notify();
                s.flush().unwrap();
            }
        });
        assert!(post(&url, &[], b"{}").is_err());
        let reply = send("POST", &url, &[], &mut &b"{}"[..], 2, &tls)
            .and_then(Reply::finish)
            .unwrap();
        assert_eq!(reply.status, 200);
        assert_eq!(reply.body, b"{}");
        thread.join().unwrap();
    }

    /// A server that has already answered, and takes only so much of the request.
    struct Canned(&'static [u8], usize);
    impl Read for Canned {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            self.0.read(out)
        }
    }
    impl Write for Canned {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            let n = data.len().min(self.1);
            self.1 -= n;
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    fn answer(bytes: &'static [u8], takes: usize) -> Result<Response, String> {
        let uri = "http://localhost/".parse().unwrap();
        exchange(
            Box::new(Canned(bytes, takes)),
            "PUT",
            &uri,
            &[],
            &mut &b"{}"[..],
            2,
        )?
        .finish()
    }

    #[test]
    fn a_server_that_only_trickles_is_given_up() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut server = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        server.write_all(b"ok").unwrap();
        let mut slow = Paced {
            stream: listener.accept().unwrap().0,
            start: Instant::now().checked_sub(Duration::from_secs(65)).unwrap(),
            bytes: 100_000, // earns ten seconds more
        };
        assert_eq!(slow.read(&mut [0]).unwrap(), 1);
        slow.bytes = 10_000;
        assert_eq!(
            slow.read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[test]
    fn a_refusal_counts_even_if_the_server_stopped_reading() {
        let refused = b"HTTP/1.1 412 Precondition Failed\r\nContent-Length: 900\r\n\r\n<Err";
        let accepted = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
        for takes in [40, usize::MAX] {
            assert_eq!(answer(refused, takes).unwrap().status, 412);
            assert_eq!(answer(accepted, takes).is_ok(), takes == usize::MAX);
        }
    }

    #[test]
    fn bodies_are_decoded_after_interim_answers() {
        for (bytes, body) in [
            (&b"HTTP/1.1 103 Early Hints\r\nLink: x\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"[..], "{}"),
            (b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1;x=y\r\n{\r\n1\r\n}\r\n0\r\nX-Trace: ok\r\n\r\n", "{}"),
            (b"HTTP/1.1 200 OK\r\n\r\nuntil the end", "until the end"),
            (b"HTTP/1.1 204 No Content\r\n\r\n", ""),
        ] {
            let answer = answer(bytes, usize::MAX).unwrap();
            assert_eq!(answer.body, body.as_bytes());
        }
    }

    #[test]
    fn a_damaged_success_is_never_an_acknowledgement() {
        for response in [
            "HTTP/1.1 100 Continue\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 0",
            "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nshort",
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\nrejected",
            "HTTP/1.1 200 OK\r\nContent-Length: 8\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: ?\r\n\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 0\r\n\r\n0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\n{}\r\n0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\nrejected",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nrejected\r\n\r\n",
        ] {
            assert!(
                answer(response.as_bytes(), usize::MAX).is_err(),
                "{response}"
            );
        }
    }
}
