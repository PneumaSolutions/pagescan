//! Best-effort check of a network scanner's document feeder through eSCL's
//! `ScannerStatus` page, for drivers that cannot say whether the feeder has
//! paper (the Windows eSCL class driver scans the flatbed instead and
//! reports success).
//!
//! It only ever asks (one plain HTTP GET, short timeouts), only a printer on
//! the local network (an IP address in a private, link-local or loopback
//! range, never a name or a public address), and only to refuse a scan that
//! cannot work. If the device has no such page, does not answer, or says
//! anything else, the answer is "unknown" and the scan goes ahead as it
//! would have without this check.
use crate::{ErrorKind, ScanError};
use std::{
    io::{Read, Write},
    net::{IpAddr, SocketAddr, TcpStream},
    time::{Duration, Instant},
};

/// What the feeder reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AdfState {
    Loaded,
    Empty,
    Jam,
    /// Anything else (door open, busy, a state this code does not know).
    Other,
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const READ_TIMEOUT: Duration = Duration::from_secs(3);
/// The status page is about a kilobyte; anything bigger is not it.
const MAXIMUM_RESPONSE: u64 = 64 * 1024;

/// The feeder state in an eSCL `ScannerStatus` document, whatever XML
/// namespace prefix the device uses (`scan:AdfState`, `AdfState`, ...).
pub(crate) fn parse_adf_state(document: &str) -> Option<AdfState> {
    let start = document.find("AdfState>")? + "AdfState>".len();
    // Only a complete value counts: the closing tag must have arrived.
    let (value, _) = document[start..].split_once('<')?;
    let value = value.trim();
    Some(match value {
        "ScannerAdfLoaded" => AdfState::Loaded,
        "ScannerAdfEmpty" => AdfState::Empty,
        "ScannerAdfJam" => AdfState::Jam,
        _ => AdfState::Other,
    })
}

/// The URL to ask for the status, from the eSCL root a driver recorded
/// (`https://192.168.50.93:443/eSCL`): the same host over plain http on the
/// default port, since the printer's own certificate cannot be verified. A
/// root that is already http keeps its port.
pub(crate) fn status_host_from_root(root: &str) -> Option<String> {
    let (https, rest) = match root.trim().strip_prefix("https://") {
        Some(rest) => (true, rest),
        None => (false, root.trim().strip_prefix("http://")?),
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    if https {
        // Drop the port of an https root; keep an IPv6 literal's brackets.
        let host = match authority.strip_prefix('[') {
            Some(v6) => format!("[{}]", v6.split_once(']')?.0),
            None => authority
                .rsplit_once(':')
                .map_or(authority, |(h, _)| h)
                .to_string(),
        };
        Some(format!("http://{host}/"))
    } else {
        Some(format!("http://{authority}/"))
    }
}

/// `(socket address, host header)` for a printer's presentation URL such as
/// `http://192.168.50.93/`, or `None` unless it is a plain http URL with a
/// local-network IP address.
fn local_target(url: &str) -> Option<(SocketAddr, String)> {
    let rest = url.trim().strip_prefix("http://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    // Credentials in a URL are never used.
    if authority.contains('@') || authority.is_empty() {
        return None;
    }
    let (host, port) = match authority.strip_prefix('[') {
        Some(v6) => {
            let (host, tail) = v6.split_once(']')?;
            let port = match tail.strip_prefix(':') {
                Some(p) => p.parse().ok()?,
                None if tail.is_empty() => 80,
                None => return None,
            };
            (host, port)
        }
        None => match authority.rsplit_once(':') {
            Some((host, port)) => (host, port.parse().ok()?),
            None => (authority, 80),
        },
    };
    // An address with a zone ("fe80::1%5") is not parsed here: skipped.
    let ip: IpAddr = host.parse().ok()?;
    if !is_local(ip) {
        return None;
    }
    let address = SocketAddr::new(ip, port);
    Some((address, authority.to_string()))
}

fn is_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            // Unique local (fc00::/7), link-local (fe80::/10) or loopback.
            v6.is_loopback()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

/// The whole probe, connecting and reading, may take at most this long: it
/// runs before the scan's own timeout and cancel are in place.
const TOTAL_DEADLINE: Duration = Duration::from_secs(5);

/// GET `path` from `address` and return what came back, only for a 200. Reads
/// until the feeder state has arrived, the connection ends, the response is
/// too big, or the deadline passes, and uses whatever arrived by then.
fn get(address: SocketAddr, host: &str, path: &str) -> Option<String> {
    let deadline = Instant::now() + TOTAL_DEADLINE;
    let mut stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT).ok()?;
    stream.set_write_timeout(Some(READ_TIMEOUT)).ok()?;
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nAccept: application/xml\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).ok()?;
    let mut response = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let left = deadline.checked_duration_since(Instant::now())?;
        stream
            .set_read_timeout(Some(left.min(READ_TIMEOUT).max(Duration::from_millis(1))))
            .ok()?;
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => response.extend_from_slice(&chunk[..n]),
        }
        let text = String::from_utf8_lossy(&response);
        // Enough: the state is there, whether or not the device closes.
        if parse_adf_state(&text).is_some() || response.len() as u64 >= MAXIMUM_RESPONSE {
            break;
        }
    }
    let text = String::from_utf8_lossy(&response);
    if !text.lines().next()?.contains(" 200") {
        return None;
    }
    Some(text.into_owned())
}

/// The feeder's state, asked of the printer at `presentation_url`, or `None`
/// when it cannot be told.
pub(crate) fn adf_state(presentation_url: &str) -> Option<AdfState> {
    let (address, host) = local_target(presentation_url)?;
    let body = get(address, &host, "/eSCL/ScannerStatus")?;
    parse_adf_state(&body)
}

/// Refuse a feeder scan that cannot work: an empty feeder or a jam. Anything
/// unknown passes.
pub(crate) fn check_feeder(presentation_url: &str) -> Result<(), ScanError> {
    match adf_state(presentation_url) {
        Some(AdfState::Empty) => Err(ScanError::new(
            "The document feeder is empty. Load the pages and try again.",
        )
        .with_kind(ErrorKind::FeederEmpty)),
        Some(AdfState::Jam) => Err(ScanError::new(
            "The document feeder has a paper jam. Clear it at the scanner and try again.",
        )
        .with_kind(ErrorKind::FeederJam)),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    const STATUS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<scan:ScannerStatus xmlns:pwg="http://www.pwg.org/schemas/2010/12/sm" xmlns:scan="http://schemas.hp.com/imaging/escl/2011/05/03">
<pwg:Version>2.63</pwg:Version><pwg:State>Idle</pwg:State>
<scan:AdfState>STATE</scan:AdfState></scan:ScannerStatus>"#;

    /// Serves `body` once, as a printer would, and returns its URL.
    fn fake_printer(status_line: &'static str, body: String) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0u8; 1024];
                let n = stream.read(&mut request).unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..n]).into_owned();
                assert!(
                    request.starts_with("GET /eSCL/ScannerStatus HTTP/1.1"),
                    "{request}"
                );
                let _ = write!(
                    stream,
                    "{status_line}\r\nContent-Type: text/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        format!("http://127.0.0.1:{port}/")
    }

    fn status(state: &str) -> String {
        STATUS.replace("STATE", state)
    }

    #[test]
    fn the_feeder_state_is_read_with_any_namespace_prefix() {
        assert_eq!(
            parse_adf_state(&status("ScannerAdfEmpty")),
            Some(AdfState::Empty)
        );
        assert_eq!(
            parse_adf_state(&status("ScannerAdfLoaded")),
            Some(AdfState::Loaded)
        );
        assert_eq!(
            parse_adf_state(&status("ScannerAdfJam")),
            Some(AdfState::Jam)
        );
        assert_eq!(
            parse_adf_state("<x:AdfState> ScannerAdfDoorOpen </x:AdfState>"),
            Some(AdfState::Other)
        );
        assert_eq!(
            parse_adf_state("<AdfState>ScannerAdfEmpty</AdfState>"),
            Some(AdfState::Empty)
        );
        assert_eq!(parse_adf_state("<scan:ScannerStatus/>"), None);
        assert_eq!(parse_adf_state(""), None);
    }

    #[test]
    fn an_empty_feeder_is_refused_with_its_own_kind() {
        let url = fake_printer("HTTP/1.1 200 OK", status("ScannerAdfEmpty"));
        let error = check_feeder(&url).unwrap_err();
        assert_eq!(error.kind, ErrorKind::FeederEmpty);
        assert!(error.message.contains("feeder is empty"));
    }

    #[test]
    fn a_jam_is_refused_as_a_jam() {
        let url = fake_printer("HTTP/1.1 200 OK", status("ScannerAdfJam"));
        assert_eq!(check_feeder(&url).unwrap_err().kind, ErrorKind::FeederJam);
    }

    #[test]
    fn a_loaded_feeder_and_anything_unknown_pass() {
        let url = fake_printer("HTTP/1.1 200 OK", status("ScannerAdfLoaded"));
        assert!(check_feeder(&url).is_ok());
        let url = fake_printer("HTTP/1.1 404 Not Found", status("ScannerAdfEmpty"));
        assert!(check_feeder(&url).is_ok(), "an error page says nothing");
        let url = fake_printer("HTTP/1.1 200 OK", "not xml at all".into());
        assert!(check_feeder(&url).is_ok());
    }

    #[test]
    fn no_answer_passes_quickly() {
        // A port nothing listens on: refused at once.
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let started = std::time::Instant::now();
        assert!(check_feeder(&format!("http://127.0.0.1:{port}/")).is_ok());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn the_status_url_comes_from_the_drivers_root() {
        assert_eq!(
            status_host_from_root("https://192.168.50.93:443/eSCL").as_deref(),
            Some("http://192.168.50.93/")
        );
        assert_eq!(
            status_host_from_root("http://[fdf7:b421::1c]:80/eSCL").as_deref(),
            Some("http://[fdf7:b421::1c]:80/")
        );
        assert_eq!(
            status_host_from_root("https://[fd00::2]:443/eSCL").as_deref(),
            Some("http://[fd00::2]/")
        );
        assert_eq!(status_host_from_root("ftp://x/").as_deref(), None);
    }

    /// A printer that sends the status and then keeps the connection open,
    /// and one that sends a byte now and then, must not hold the probe.
    #[test]
    fn a_printer_that_never_closes_or_trickles_does_not_hold_the_probe() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            // Keeps the connection open after the answer.
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0u8; 1024];
                let _ = stream.read(&mut request);
                let body = status("ScannerAdfEmpty");
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/xml\r\n\r\n{body}"
                );
                std::thread::sleep(Duration::from_secs(20));
            }
        });
        let started = Instant::now();
        let error = check_feeder(&format!("http://127.0.0.1:{port}/")).unwrap_err();
        assert_eq!(error.kind, ErrorKind::FeederEmpty);
        assert!(started.elapsed() < Duration::from_secs(2));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0u8; 1024];
                let _ = stream.read(&mut request);
                let _ = write!(stream, "HTTP/1.1 200 OK\r\n\r\n");
                for _ in 0..40 {
                    if stream.write_all(b" ").is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
        });
        let started = Instant::now();
        assert!(check_feeder(&format!("http://127.0.0.1:{port}/")).is_ok());
        assert!(
            started.elapsed() < Duration::from_secs(7),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn only_local_network_addresses_are_ever_contacted() {
        for good in [
            "http://192.168.50.93/",
            "http://10.0.0.5:8080/x",
            "http://172.16.1.1",
            "http://169.254.3.4/",
            "http://127.0.0.1/",
            "http://[fd12::1]/",
            "http://[fe80::1]:80/",
        ] {
            assert!(local_target(good).is_some(), "{good}");
        }
        for bad in [
            "http://8.8.8.8/",
            "http://example.com/",
            "https://192.168.1.1/",
            "http://user:pw@192.168.1.1/",
            "http://192.168.1.1:notaport/",
            "http://[2001:db8::1]/",
            "ftp://192.168.1.1/",
            "",
        ] {
            assert!(local_target(bad).is_none(), "{bad}");
        }
    }
}
