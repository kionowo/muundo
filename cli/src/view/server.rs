//! The local server of `muundo view`: `GET` only, on the loopback interface,
//! every route behind a token drawn for this run.
//!
//! It is written on `std` so that viewing adds no HTTP stack to the command
//! line.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::time::Duration;

use muundo_core::viz::describe::Describer;
use muundo_core::viz::graph::ProjectionOptions;
use muundo_core::viz::slice::project_entity_slice;
use muundo_core::AnalysisReport;
use serde_json::{json, Value};

use super::page;
use crate::{Failure, Refusal};

/// The most bytes a request's head may hold.
const MAX_HEAD: u64 = 16 * 1024;
/// How long a client may take to send its request or read its answer.
const PATIENCE: Duration = Duration::from_secs(30);

/// What a request is answered from.
struct Site<'a> {
    report: &'a AnalysisReport,
    options: &'a ProjectionOptions,
    describer: Describer<'a>,
    graph: String,
    token: String,
    /// The only `Host` values answered, so that a page of another site cannot
    /// reach the server through a name that resolves to this machine.
    hosts: [String; 2],
}

/// An answer: status, content type, body.
type Answer = (&'static str, &'static str, String);

/// Serves the report until the process is interrupted.
pub(super) fn serve(report: &AnalysisReport, options: &ProjectionOptions) -> Result<(), Failure> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    let site = Site {
        report,
        options,
        describer: Describer::new(report, options),
        graph: page::leveled(report, options).to_string(),
        token: token()?,
        hosts: [format!("127.0.0.1:{port}"), format!("localhost:{port}")],
    };
    let url = format!("http://127.0.0.1:{port}/?token={}", site.token);
    println!("{url}");
    eprintln!("muundo view: serving on the loopback interface; Ctrl-C to stop.");
    open_browser(&url);
    std::thread::scope(|scope| {
        for stream in listener.incoming().flatten() {
            let site = &site;
            scope.spawn(move || {
                if let Err(error) = respond(site, stream) {
                    tracing::debug!("view request abandoned: {error}");
                }
            });
        }
    });
    Ok(())
}

/// 128 random bits, in hexadecimal.
fn token() -> Result<String, Failure> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| {
        Failure::refused(
            Refusal::InvalidRequest,
            format!("no source of randomness for the access token: {e}"),
        )
    })?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Reads one request and writes its answer.
fn respond(site: &Site, mut stream: TcpStream) -> std::io::Result<()> {
    stream.set_read_timeout(Some(PATIENCE))?;
    stream.set_write_timeout(Some(PATIENCE))?;
    let mut head = BufReader::new((&stream).take(MAX_HEAD)).lines();
    let request = head.next().transpose()?.unwrap_or_default();
    let mut host = String::new();
    for line in head {
        let line = line?;
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("host") {
                host = value.trim().to_owned();
            }
        }
    }
    let (status, content, body) = answer(site, &request, &host);
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {content}; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nReferrer-Policy: no-referrer\r\n\
         X-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body.as_bytes())
}

/// The answer to a request line from a client naming `host`.
fn answer(site: &Site, request: &str, host: &str) -> Answer {
    let mut words = request.split_whitespace();
    let (method, target) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let known_host = site.hosts.iter().any(|known| known == host);
    if !known_host || parameter(query, "token").as_deref() != Some(site.token.as_str()) {
        return ("403 Forbidden", "text/plain", "forbidden\n".into());
    }
    if method != "GET" {
        return ("405 Method Not Allowed", "text/plain", "GET only\n".into());
    }
    route(site, path, query)
}

/// The answer of an authorised `GET`.
fn route(site: &Site, path: &str, query: &str) -> Answer {
    let found = |body: Value| ("200 OK", "application/json", body.to_string());
    let missing = || ("404 Not Found", "text/plain", "not found\n".into());
    match path {
        "/" => {
            let data = json!({ "token": site.token });
            ("200 OK", "text/html", page::page(&data))
        }
        "/graph" => ("200 OK", "application/json", site.graph.clone()),
        "/level/entity" => parameter(query, "parent").map_or_else(missing, |unit| {
            let unit = unit.strip_prefix("unit:").unwrap_or(&unit);
            let slice = json!(project_entity_slice(site.report, unit, site.options));
            let mut model = page::model("entity", &slice);
            model["provenance"] = json!({
                "producer": "muundo",
                "attributes": { "slice": slice["provenance"]["attributes"]["slice"] },
            });
            found(model)
        }),
        "/describe" => parameter(query, "ref").map_or_else(missing, |element| {
            // `<node|edge>:<id>`; the identifier says what it is by itself.
            let id = element.split_once(':').map_or("", |(_, id)| id);
            let root = site.options.root.as_deref();
            found(page::sections(site.describer.describe(id), root))
        }),
        _ => missing(),
    }
}

/// The decoded value of one parameter of a query string.
fn parameter(query: &str, name: &str) -> Option<String> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| decode(value))
}

/// Percent-decoding, as `encodeURIComponent` writes it.
fn decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let escaped = bytes
            .get(at + 1..at + 3)
            .filter(|_| bytes[at] == b'%')
            .and_then(|pair| std::str::from_utf8(pair).ok())
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        out.push(escaped.unwrap_or(bytes[at]));
        at += if escaped.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Asks the desktop to open the page, unless `MUUNDO_NO_BROWSER` is set. A
/// machine without a browser still has the printed address.
fn open_browser(url: &str) {
    if std::env::var_os("MUUNDO_NO_BROWSER").is_some() {
        return;
    }
    let (program, arguments): (&str, &[&str]) = if cfg!(windows) {
        ("cmd", &["/c", "start", ""])
    } else if cfg!(target_os = "macos") {
        ("open", &[])
    } else {
        ("xdg-open", &[])
    };
    let opened = std::process::Command::new(program)
        .args(arguments)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    if let Err(error) = opened {
        tracing::debug!("could not open a browser: {error}");
    }
}
