//! `muundo view`: the page written with `--out`, the local server and its
//! token, and the checksum of the embedded viewer. `MUUNDO_NO_BROWSER` is set
//! on every run, so that no test opens a browser.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use serde_json::Value;
use sha2::{Digest, Sha256};

const BIN: &str = env!("CARGO_BIN_EXE_muundo");
const VIEWER: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/elili-view");
/// How long a test waits for the server before it fails.
const PATIENCE: Duration = Duration::from_secs(60);

/// A tree of two units, a call crossing from one to the other.
fn tree() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-view-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    for (path, text) in [
        ("app/pyproject.toml", "[project]\nname = \"app\"\n"),
        (
            "app/main.py",
            "from lib.core import helper\n\n\ndef run():\n    helper()\n    return step()\n\n\ndef step():\n    return \"</script>\"\n",
        ),
        ("lib/pyproject.toml", "[project]\nname = \"lib\"\n"),
        ("lib/__init__.py", ""),
        ("lib/core.py", "def helper():\n    return 1\n"),
    ] {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    dir
}

/// `muundo view --root <root>`, opening no browser.
fn view(root: &Path) -> Command {
    let mut command = Command::new(BIN);
    command
        .args(["view", "--root"])
        .arg(root)
        .env("MUUNDO_NO_BROWSER", "1");
    command
}

/// The page `view --out` writes, with environment variables set.
fn page(root: &Path, envs: &[(&str, &str)]) -> String {
    let out = root.join("view.html");
    let run = view(root)
        .arg("--out")
        .arg(&out)
        .envs(envs.iter().copied())
        .output()
        .expect("run view --out");
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    std::fs::read_to_string(out).expect("the page")
}

/// The data the page's script starts from.
fn data_of(page: &str) -> Value {
    let (_, after) = page.split_once("const MUUNDO = ").expect("the data");
    let mut values = serde_json::Deserializer::from_str(after).into_iter();
    values.next().expect("a value").expect("json")
}

/// The level of a graph that has this id.
fn level<'a>(graph: &'a Value, id: &str) -> &'a Value {
    graph["levels"]
        .as_array()
        .expect("levels")
        .iter()
        .find(|level| level["id"] == id)
        .expect("the level")
}

#[test]
fn the_page_holds_the_viewer_the_graph_and_its_evidence() {
    let dir = tree();
    let page = page(&dir, &[]);

    let viewer = std::fs::read_to_string(format!("{VIEWER}/elili-view.min.js")).unwrap();
    assert!(page.contains(&viewer.replace("</script", "<\\/script")));
    assert!(page.contains("Third-party notices"));
    // Nothing of the analysed tree closes the script that carries it: the
    // page's own two closing tags are the only ones.
    assert_eq!(page.matches("</script>").count(), 2);

    let data = data_of(&page);
    let graph = &data["graph"];
    let ids: Vec<&str> = graph["levels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|level| level["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["unit", "file", "entity"]);
    for id in ids {
        for node in level(graph, id)["model"]["nodes"].as_array().unwrap() {
            let element = node["id"].as_str().unwrap();
            let sections = data["evidence"][element].as_array();
            assert!(sections.is_some_and(|s| !s.is_empty()), "{element}");
        }
    }
}

#[test]
fn the_page_declares_what_the_budget_cut() {
    let dir = tree();
    let page = page(&dir, &[("MUUNDO_GRAPH_MAX_ENTITIES", "2")]);
    let data = data_of(&page);
    let entities = level(&data["graph"], "entity");
    assert_eq!(entities["partial"]["shown"], 2);
    assert_eq!(entities["partial"]["total"], 3);
    assert_eq!(entities["model"]["nodes"].as_array().unwrap().len(), 2);
    // The coarser levels are whole.
    // `lib/__init__.py` holds nothing, so two files hold the three entities.
    assert_eq!(level(&data["graph"], "file")["partial"]["shown"], 2);
}

#[test]
fn a_page_that_cannot_be_written_is_refused() {
    let dir = tree();
    let run = view(&dir)
        .arg("--out")
        .arg(dir.join("absent/view.html"))
        .output()
        .expect("run view");
    assert_eq!(run.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&run.stderr).contains("cannot write"));
}

#[test]
fn the_embedded_viewer_matches_its_checksum() {
    let bytes = std::fs::read(format!("{VIEWER}/elili-view.min.js")).unwrap();
    let recorded = std::fs::read_to_string(format!("{VIEWER}/elili-view.min.js.sha256")).unwrap();
    let digest: String = Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(recorded.split_whitespace().next(), Some(digest.as_str()));
}

/// A running `muundo view`, killed if the test ends before stopping it.
struct Served {
    child: Child,
    address: SocketAddr,
    token: String,
}

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Served {
    fn start(root: &Path) -> Self {
        let mut command = view(root);
        command.stdout(Stdio::piped()).stderr(Stdio::null());
        heed_interrupts(&mut command);
        let mut child = command.spawn().expect("run view");
        let stdout = child.stdout.take().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let _ = BufReader::new(stdout).read_line(&mut line);
            let _ = sender.send(line);
        });
        let url = receiver.recv_timeout(PATIENCE).unwrap_or_default();
        let parsed = url
            .trim()
            .strip_prefix("http://")
            .and_then(|rest| rest.split_once("/?token="))
            .and_then(|(address, token)| Some((address.parse().ok()?, token.to_owned())));
        let Some((address, token)) = parsed else {
            let _ = child.kill();
            panic!("no address in {url:?}");
        };
        Served {
            child,
            address,
            token,
        }
    }

    /// The status and body of one request.
    fn request(&self, method: &str, target: &str, host: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(self.address).expect("connect");
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        write!(stream, "{method} {target} HTTP/1.1\r\nHost: {host}\r\n\r\n").unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).expect("an answer");
        let status = answer.split_whitespace().nth(1).unwrap().parse().unwrap();
        let body = answer.split_once("\r\n\r\n").expect("a body").1.to_owned();
        (status, body)
    }

    fn get(&self, target: &str) -> (u16, String) {
        self.request("GET", target, &self.address.to_string())
    }

    /// `route` with the token of this run.
    fn authorised(&self, route: &str) -> String {
        let mark = if route.contains('?') { '&' } else { '?' };
        format!("{route}{mark}token={}", self.token)
    }

    fn json(&self, route: &str) -> Value {
        let (status, body) = self.get(&self.authorised(route));
        assert_eq!(status, 200, "{route}: {body}");
        serde_json::from_str(&body).expect("json")
    }
}

/// A shell that runs the tests in the background leaves `SIGINT` ignored, and
/// a child inherits that: give it the default back, as a terminal would.
#[allow(unsafe_code)]
fn heed_interrupts(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `signal` is async-signal-safe and nothing else runs between
        // the fork and the exec.
        unsafe {
            command.pre_exec(|| {
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                Ok(())
            });
        }
    }
    #[cfg(not(unix))]
    let _ = command;
}

const ROUTES: [&str; 4] = [
    "/",
    "/graph",
    "/level/entity?parent=unit%3Aapp",
    "/describe?ref=node%3Aunit%3Aapp",
];

#[test]
fn every_route_answers_with_the_token_and_refuses_without_it() {
    let served = Served::start(&tree());
    let host = served.address.to_string();
    for route in ROUTES {
        let (status, body) = served.get(&served.authorised(route));
        assert_eq!(status, 200, "{route}: {body}");
        let mark = if route.contains('?') { '&' } else { '?' };
        for refused in [route.to_owned(), format!("{route}{mark}token=0000")] {
            assert_eq!(served.get(&refused).0, 403, "{refused}");
        }
        let elsewhere = served.request("GET", &served.authorised(route), "example.test");
        assert_eq!(elsewhere.0, 403, "{route} under another host name");
    }
    let local = format!("localhost:{}", served.address.port());
    assert_eq!(
        served.request("GET", &served.authorised("/"), &local).0,
        200
    );
    assert_eq!(
        served.request("POST", &served.authorised("/"), &host).0,
        405
    );
    assert_eq!(served.get(&served.authorised("/elsewhere")).0, 404);
    assert_eq!(served.get("/elsewhere").0, 403);
}

#[test]
fn the_routes_answer_from_the_report() {
    let served = Served::start(&tree());

    let (_, page) = served.get(&served.authorised("/"));
    assert_eq!(data_of(&page)["token"], served.token.as_str());

    let graph = served.json("/graph");
    assert_eq!(level(&graph, "unit")["partial"]["total"], 2);

    let slice = served.json("/level/entity?parent=unit%3Aapp");
    let labels: Vec<&str> = slice["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|node| node["label"].as_str())
        .collect();
    for name in ["run", "step"] {
        assert!(labels.contains(&name), "{name}: {labels:?}");
    }

    let node = slice["nodes"][0]["id"].as_str().unwrap();
    let encoded = node
        .replace('%', "%25")
        .replace('#', "%23")
        .replace('&', "%26");
    let sections = served.json(&format!("/describe?ref=node:{encoded}"));
    assert!(!sections.as_array().unwrap().is_empty(), "{node}");
}

#[test]
fn the_server_listens_on_the_loopback_interface_only() {
    let served = Served::start(&tree());
    assert_eq!(served.address.ip(), IpAddr::from([127, 0, 0, 1]));
    // The address this machine would use to reach others; connecting a datagram
    // socket sends nothing. Without a network there is no other to try.
    let outward = UdpSocket::bind("0.0.0.0:0")
        .and_then(|socket| socket.connect("192.0.2.1:9").and(socket.local_addr()));
    if let Ok(address) = outward.map(|local| local.ip()) {
        if !address.is_loopback() && !address.is_unspecified() {
            let other = SocketAddr::new(address, served.address.port());
            let reached = TcpStream::connect_timeout(&other, Duration::from_secs(2));
            assert!(reached.is_err(), "answered on {other}");
        }
    }
}

#[cfg(unix)]
#[test]
fn an_interrupt_stops_the_server() {
    let mut served = Served::start(&tree());
    let interrupted = Command::new("kill")
        .args(["-INT", &served.child.id().to_string()])
        .status()
        .expect("kill");
    assert!(interrupted.success());
    let deadline = Instant::now() + PATIENCE;
    while served.child.try_wait().expect("wait").is_none() {
        assert!(Instant::now() < deadline, "still serving");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(TcpStream::connect(served.address).is_err());
}

/// A name defined twice in a file is one node: a graph with a repeated
/// identifier is not drawn at all.
#[test]
fn a_name_defined_twice_is_one_node() {
    let dir = std::env::temp_dir().join(format!("muundo-view-twice-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a tree");
    std::fs::write(
        dir.join("twice.py"),
        "def again():\n    return 1\n\n\ndef again():\n    return 2\n",
    )
    .expect("a source file");
    let out = dir.join("page.html");
    let written = Command::new(BIN)
        .args(["view", "--no-parse-cache", "--root"])
        .arg(&dir)
        .arg("--out")
        .arg(&out)
        .env("MUUNDO_NO_BROWSER", "1")
        .output()
        .expect("muundo runs");
    assert!(written.status.success(), "{written:?}");
    let page = std::fs::read_to_string(&out).expect("a page");
    let nodes = page
        .matches("\"id\":\"entity:twice.py::again\",\"kind\"")
        .count();
    assert_eq!(nodes, 1);
    // The drawing carries the name; the path is not repeated in it.
    assert!(page.contains("\"label\":\"again\""));
    std::fs::remove_dir_all(&dir).expect("cleaned up");
}
