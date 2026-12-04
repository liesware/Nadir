use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{json, Value};

struct Workspace(PathBuf);

trait HasOrigin {
    fn origin(&self) -> &str;
}

impl HasOrigin for Service {
    fn origin(&self) -> &str {
        &self.origin
    }
}

impl Workspace {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("nadir-plan1-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn prepare(&self, service: &impl HasOrigin, max_cases: u8, steps: Value, paths: Value) -> PathBuf {
        self.write("openapi.yaml", &json!({"openapi":"3.1.0", "paths": paths}));
        self.write(
            "experiment.yaml",
            &json!({
                "version": 1,
                "experiment": {
                    "name": "plan1-local", "max_cases": max_cases,
                    "adapters": {"http": {
                        "base_url": service.origin(), "openapi": "openapi.yaml", "timeout_ms": 150
                    }},
                    "steps": steps
                }
            }),
        )
    }

    fn write(&self, name: &str, document: &Value) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, serde_json::to_vec(document).unwrap()).unwrap();
        path
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Request {
    method: String,
    path: String,
    body: Value,
    raw_body: Vec<u8>,
    content_type: Option<String>,
    content_type_count: usize,
    headers: Vec<(String, String)>,
}

struct Reply {
    status: u16,
    body: Vec<u8>,
    headers: Vec<(&'static str, String)>,
    delay_before_headers: Duration,
    delay_during_body: Duration,
}

impl Reply {
    fn empty(status: u16) -> Self {
        Self {
            status,
            body: Vec::new(),
            headers: vec![("Content-Type", "application/json".into())],
            delay_before_headers: Duration::ZERO,
            delay_during_body: Duration::ZERO,
        }
    }

    fn json(status: u16, body: Value) -> Self {
        Self {
            body: serde_json::to_vec(&body).unwrap(),
            ..Self::empty(status)
        }
    }

    fn send(&self, mut stream: TcpStream) -> std::io::Result<()> {
        thread::sleep(self.delay_before_headers);
        write!(
            stream,
            "HTTP/1.0 {} Fixture\r\nContent-Length: {}\r\n",
            self.status,
            self.body.len()
        )?;
        for (name, value) in &self.headers {
            write!(stream, "{name}: {value}\r\n")?;
        }
        stream.write_all(b"\r\n")?;
        thread::sleep(self.delay_during_body);
        stream.write_all(&self.body)
    }
}

fn read_request(stream: &mut TcpStream) -> Request {
    let mut reader = BufReader::new(stream);
    let mut first_line = String::new();
    reader.read_line(&mut first_line).unwrap();
    let method = first_line.split_whitespace().next().unwrap().to_string();
    let path = first_line.split_whitespace().nth(1).unwrap().to_string();
    let mut content_length = 0;
    let mut content_type = None;
    let mut content_type_count = 0;
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.to_owned(), value.trim().to_owned()));
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap();
            }
            if name.eq_ignore_ascii_case("content-type") {
                content_type = Some(value.trim().to_owned());
                content_type_count += 1;
            }
        }
    }
    let mut body = vec![0; content_length];
    reader.read_exact(&mut body).unwrap();
    Request {
        method,
        path,
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
        raw_body: body,
        content_type,
        content_type_count,
        headers,
    }
}

struct Service {
    origin: String,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Service {
    fn start(mut respond: impl FnMut(Request) -> Option<Reply> + Send + 'static) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let signal = stop.clone();
        let worker = thread::spawn(move || {
            while !signal.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        let request = read_request(&mut stream);
                        if let Some(reply) = respond(request) {
                            let _ = reply.send(stream);
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) => panic!("local fixture could not accept a request: {error}"),
                }
            }
        });
        Self {
            origin,
            stop,
            worker: Some(worker),
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let result = self.worker.take().unwrap().join();
        if !thread::panicking() {
            result.unwrap();
        }
    }
}

fn target_port() -> u16 {
    static NEXT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
    let base = 20_000 + (std::process::id() % 1_000) as u16 * 10;
    loop {
        let port = base + NEXT.fetch_add(1, Ordering::Relaxed) % 2_000;
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

fn call(command: &str, experiment: &Path, record: Option<&Path>) -> Output {
    let mut cli = Command::new(env!("CARGO_BIN_EXE_nadir"));
    cli.arg(command).arg(experiment);
    if let Some(record) = record {
        cli.arg("--case").arg(record);
    }
    cli.output().unwrap()
}

fn stderr(output: Output, exit: i32) -> String {
    let text = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(exit), "{text}");
    text
}

fn record_path(text: &str, prefix: &str) -> PathBuf {
    text.lines()
        .find_map(|line| line.strip_prefix(prefix))
        .map(PathBuf::from)
        .unwrap_or_else(|| panic!("missing {prefix}: {text}"))
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn operation(method: &str, name: &str, responses: Value) -> Value {
    json!({(method): {
        "operationId": name,
        "requestBody": {"content": {"application/json": {
            "schema": {"type": "object"}, "example": {"title": "baseline"}
        }}},
        "responses": responses
    }})
}

#[test]
fn timeout_diagnostics_are_redacted_linked_and_deduplicated() {
    let workspace = Workspace::new();
    let service = Service::start(|request| {
        let mut reply = Reply::json(200, json!({"ok": true}));
        if request.body["title"] != "baseline" {
            reply.delay_before_headers = Duration::from_millis(375);
        }
        Some(reply)
    });
    let mut path_item = operation("post", "preview", json!({"200":{"description":"OK"}}));
    path_item["post"]["parameters"] = json!([{
        "in":"path", "name":"kid", "required":true, "schema":{"type":"string"}
    }]);
    let experiment = workspace.prepare(&service, 3, json!([{
        "id":"preview", "protocol":"http", "operation_id":"preview",
        "bind":{"path.kid":"dynamic-route-value","header.X-API-Key":"sensitive-header-value"},
        "cases":{"mutators":[{"use":"json","mode":"alphanum","fields":["title"],
                              "values":["private message one","private message two"]}]}
    }]), json!({"/preview/{kid}":path_item}));

    let output = stderr(call("run", &experiment, None), 2);
    assert!(output.contains("Findings: 0") && output.contains("Transport errors: 2"), "{output}");
    assert!(output.contains("transport: transport_error · preview"), "{output}");
    assert!(output.contains("── transport errors") && !output.contains("── crashes"), "{output}");
    let run = read_json(&record_path(&output, "Run record: "));
    assert_eq!(run["counters"]["transport_errors"], 2);
    let directory = workspace.0.join("artifacts/transport-errors");
    assert_eq!(fs::read_dir(workspace.0.join("artifacts/crashes")).unwrap().count(), 0);
    let yaml: Vec<_> = fs::read_dir(&directory).unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "yaml"))
        .collect();
    assert_eq!(yaml.len(), 1);
    let text = fs::read_to_string(&yaml[0]).unwrap();
    for private_value in ["dynamic-route-value", "sensitive-header-value", "private message", "X-API-Key"] {
        assert!(!text.contains(private_value), "{text}");
    }
    let evidence: Value = serde_yaml::from_str(&text).unwrap();
    assert_eq!(evidence["artifact_version"], 1);
    assert_eq!(evidence["step_id"], "preview");
    assert_eq!(evidence["request"]["path_template"], "/preview/{kid}");
    assert_eq!(evidence["request"]["content_type"], "application/json");
    assert_eq!(evidence["request"]["body_shape"], "object");
    assert_eq!(evidence["outcome"]["kind"], "transport_error");
    assert_eq!(evidence["outcome"]["reason"], "timeout");
    assert_eq!(evidence["outcome"]["phase"], "before_headers");
    let json_path = directory.join(evidence["case_record"].as_str().unwrap());
    assert_eq!(json_path, yaml[0].with_extension("json"));
    let record = read_json(&json_path);
    assert_eq!(record["case_id"], evidence["case_id"]);
    assert!(record.get("regression_plan").is_none());
}

#[test]
fn oracle_failure_alone_keeps_the_existing_json_artifact() {
    let workspace = Workspace::new();
    let service = Service::start(|_| Some(Reply::json(200, json!({"ok": true}))));
    let experiment = workspace.prepare(&service, 1, json!([{
        "id":"preview", "protocol":"http", "operation_id":"preview",
        "oracles":[{"id":"created","use":"assert","select":"response.status","expect":{"equals":201}}]
    }]), json!({"/preview":operation("post", "preview", json!({"200":{"description":"OK"}}))}));
    let output = stderr(call("run", &experiment, None), 1);
    assert!(output.contains("Findings: 1"), "{output}");
    let files: Vec<_> = fs::read_dir(workspace.0.join("artifacts/crashes")).unwrap()
        .map(|entry| entry.unwrap().path()).collect();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].extension().unwrap(), "json");
}

#[test]
fn generated_json_keys_rename_one_property_and_replay_from_the_seed() {
    let workspace = Workspace::new();
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = requests.clone();
    let service = Service::start(move |request| {
        captured.lock().unwrap().push(request.body);
        Some(Reply::json(200, json!({"ok": true})))
    });
    let experiment = workspace.prepare(&service, 1, json!([{
        "id":"preview", "protocol":"http", "operation_id":"preview",
        "body_example":{"hash":{"alg":"SHA-256", "hex":"demo"}},
        "cases":{"mutators":[{"use":"json", "keys":["hash.alg","hash.hex"], "mode":"alpha", "expect_status":400}]}
    }]), json!({"/preview":operation("post", "preview", json!({"200":{"description":"OK"}}))}));
    let mut document = read_json(&experiment);
    document["experiment"]["exploration"] = json!({"strategy":"fuzz","duration_s":10,"max_execs":20,"seed":9});
    fs::write(&experiment, document.to_string()).unwrap();
    let output = stderr(call("run", &experiment, None), 1);
    assert!(output.contains("Enumeration cases: 0"), "{output}");
    assert!(output.contains("Cases: 21/21"), "{output}");
    let path = record_path(&output, "Run record: ");
    let run = read_json(&path);
    assert_eq!(run["fuzz"]["executed"], 20);
    assert_eq!(run["counters"]["findings_count"], 2);

    let original = requests.lock().unwrap().clone();
    assert_eq!(original[0], json!({"hash":{"alg":"SHA-256","hex":"demo"}}));
    for request in &original[1..] {
        let hash = request["hash"].as_object().unwrap();
        assert_eq!(hash.len(), 2);
        let (unchanged, changed) = if hash.contains_key("alg") {
            (("alg", "SHA-256"), "demo")
        } else {
            (("hex", "demo"), "SHA-256")
        };
        assert_eq!(hash[unchanged.0], unchanged.1);
        let (generated, value) = hash.iter().find(|(key, _)| *key != unchanged.0).unwrap();
        assert!((4..=24).contains(&generated.len()));
        assert!(generated.bytes().all(|byte| byte.is_ascii_alphabetic()));
        assert_eq!(value, changed);
    }
    let kept = path.parent().unwrap().join("cases/0001.json");
    let record = read_json(&kept);
    let iteration = record["regression_plan"]["fuzz"]["iteration"].as_u64().unwrap() as usize;
    stderr(call("replay", &experiment, Some(&kept)), 1);
    assert_eq!(requests.lock().unwrap().last(), Some(&original[iteration + 1]));
}

#[test]
fn raw_mode_generates_any_characters_for_values_and_keys_and_replays() {
    let workspace = Workspace::new();
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = requests.clone();
    let service = Service::start(move |request| {
        captured.lock().unwrap().push(request.body);
        Some(Reply::json(200, json!({"ok": true})))
    });
    let experiment = workspace.prepare(&service, 1, json!([{
        "id":"preview", "protocol":"http", "operation_id":"preview",
        "body_example":{"hash":{"alg":"SHA-256", "hex":"demo"}},
        "cases":{"mutators":[
            {"use":"json", "fields":["hash.hex"], "mode":"raw", "length":{"reference":4, "max":40}},
            {"use":"json", "keys":["hash.alg"], "mode":"raw", "expect_status":400}
        ]}
    }]), json!({"/preview":operation("post", "preview", json!({"200":{"description":"OK"}}))}));
    let mut document = read_json(&experiment);
    document["experiment"]["exploration"] = json!({"strategy":"fuzz","duration_s":10,"max_execs":60,"seed":3});
    fs::write(&experiment, document.to_string()).unwrap();
    stderr(call("validate", &experiment, None), 0);
    let output = stderr(call("run", &experiment, None), 1);
    let path = record_path(&output, "Run record: ");

    let original = requests.lock().unwrap().clone();
    let (mut values, mut keys, mut unusual) = (0, 0, 0);
    for request in &original[1..] {
        let hash = request["hash"].as_object().unwrap();
        let text = match hash.get("alg") {
            Some(_) => {
                values += 1;
                let hex = hash["hex"].as_str().unwrap();
                let length = hex.chars().count();
                assert!(length < 4 || (5..=40).contains(&length), "{length}");
                hex.to_owned()
            }
            None => {
                keys += 1;
                let (name, value) = hash.iter().find(|(key, _)| *key != "hex").unwrap();
                assert_eq!(value, "SHA-256");
                assert!((4..=24).contains(&name.chars().count()));
                name.clone()
            }
        };
        if text.chars().any(|character| !character.is_ascii_alphanumeric()) {
            unusual += 1;
        }
    }
    assert!(values > 0 && keys > 0, "values {values}, keys {keys}");
    assert!(unusual > values / 2, "{unusual} of {}", original.len() - 1);

    let kept = path.parent().unwrap().join("cases/0001.json");
    let iteration = read_json(&kept)["regression_plan"]["fuzz"]["iteration"].as_u64().unwrap() as usize;
    stderr(call("replay", &experiment, Some(&kept)), 1);
    assert_eq!(requests.lock().unwrap().last(), Some(&original[iteration + 1]));
}

#[test]
fn json_key_renames_and_syntax_examples_run_and_replay() {
    let workspace = Workspace::new();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = seen.clone();
    let service = Service::start(move |request| {
        assert_eq!(request.path, "/preview");
        assert_eq!(request.content_type.as_deref(), Some("application/json"));
        let status = match &request.body["message_hash"] {
            hash if hash.get("alg").is_some() && hash.get("hex").is_some() => 200,
            _ => 400,
        };
        captured.lock().unwrap().push(request.raw_body);
        Some(Reply::json(status, json!({"status": status})))
    });
    let experiment = workspace.prepare(&service, 7, json!([{
        "id":"preview", "protocol":"http", "operation_id":"preview",
        "body_example":{"message_hash":{"alg":"SHA-256", "hex":"demo"}, "unchanged":true},
        "cases":{
            "mutators":[{"use":"json", "keys":["message_hash.alg","message_hash.hex"],
                        "rename_to":["alias"], "expect_status":400}],
            "examples":[
                {"id":"before", "syntax":"leading_text", "expect_status":400},
                {"id":"inside", "syntax":"trailing_comma", "expect_status":400},
                {"id":"after", "syntax":"trailing_text", "expect_status":400},
                {"id":"incomplete", "syntax":"incomplete_object", "expect_status":400}
            ]
        }
    }]), json!({"/preview":operation("post", "preview", json!({"200":{"description":"OK"}, "400":{"description":"Rejected"}}))}));
    stderr(call("validate", &experiment, None), 0);
    let output = stderr(call("run", &experiment, None), 0);
    assert!(output.contains("Cases: 7/7") && output.contains("Findings: 0"), "{output}");
    let path = record_path(&output, "Run record: ");
    let run = read_json(&path);
    assert_eq!(run["baseline_case"]["step_results"][0]["status"], 200);
    for case in run["cases"].as_array().unwrap() {
        assert_eq!(case["artifact_version"], 4);
        assert_eq!(case["step_results"][0]["status"], 400);
        assert_eq!(case["step_results"][0]["oracle_verdicts"][0]["verdict"], "pass");
    }
    let original = seen.lock().unwrap().clone();
    for (index, expected) in [b"x{}".as_slice(), b"{\"sample\":1,}", b"{}x", b"{\"sample\":"].into_iter().enumerate() {
        assert_eq!(original[index + 1], expected);
    }
    assert_eq!(
        serde_json::from_slice::<Value>(&original[5]).unwrap(),
        json!({"message_hash":{"alias":"SHA-256","hex":"demo"},"unchanged":true}),
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&original[6]).unwrap(),
        json!({"message_hash":{"alg":"SHA-256","alias":"demo"},"unchanged":true}),
    );

    for index in [1, 5] {
        let saved = path.parent().unwrap().join(format!("cases/{index:04}.json"));
        let replay = stderr(call("replay", &experiment, Some(&saved)), 0);
        assert!(replay.contains("Replayed case:"), "{replay}");
        assert_eq!(seen.lock().unwrap().last(), Some(&original[index]));
    }

    let mut saved = read_json(&path.parent().unwrap().join("cases/0005.json"));
    saved["regression_plan"]["json_example"]["destination"] = json!("changed");
    let changed = workspace.write("changed-replay.json", &saved);
    let output = stderr(call("replay", &experiment, Some(&changed)), 2);
    assert!(output.contains("saved JSON example differs"), "{output}");
    assert_eq!(seen.lock().unwrap().len(), 9);
}

#[test]
fn json_examples_validate_key_targets_and_expected_statuses() {
    let workspace = Workspace::new();
    let service = Service::start(|_| panic!("validate must not send a request"));
    let path = workspace.prepare(&service, 2, json!([{
        "id":"preview", "protocol":"http", "operation_id":"preview",
        "body_example":{"hash":{"alg":"SHA-256","hex":"demo"}}
    }]), json!({"/preview":operation("post", "preview", json!({"200":{"description":"OK"}}))}));
    let original = read_json(&path);
    for (key, destination, binding, message) in [
        ("hash.unknown", "other", None, "source key is missing"),
        ("hash.alg", "hex", None, "destination key already exists"),
        ("hash.alg", "other", Some("body.hash.alg"), "overlaps bound path 'hash.alg'"),
        ("hash.alg", "other", Some("body.hash.other"), "overlaps bound path 'hash.other'"),
    ] {
        let mut document = original.clone();
        let step = &mut document["experiment"]["steps"][0];
        step["cases"] = json!({"mutators":[{"use":"json","keys":[key],"rename_to":[destination],"expect_status":400}]});
        if let Some(binding) = binding {
            step["bind"] = json!({(binding):"bound"});
        }
        let invalid = workspace.write("invalid.json", &document);
        let output = stderr(call("validate", &invalid, None), 2);
        assert!(output.contains(message), "{output}");
    }
    let mut document = original;
    document["experiment"]["steps"][0]["cases"] = json!({"examples":[
        {"id":"syntax","syntax":"trailing_comma","expect_status":200}
    ]});
    let invalid = workspace.write("invalid-syntax.json", &document);
    let output = stderr(call("validate", &invalid, None), 2);
    assert!(output.contains("4xx expect_status"), "{output}");
    document["experiment"]["steps"][0]["cases"] = json!({"examples":[
        {"id":"legacy-null","field":"hash.alg","value":null,"expect_status":200}
    ]});
    let legacy = workspace.write("legacy-null.json", &document);
    stderr(call("validate", &legacy, None), 0);
}

#[test]
fn corpus_cycles_replays_and_checks_budget_and_fingerprint() {
    use std::sync::Mutex;
    let workspace = Workspace::new();
    let received = Arc::new(Mutex::new(Vec::new()));
    let captured = received.clone();
    let service = Service::start(move |request| {
        captured.lock().unwrap().push(request.body["title"].as_str().unwrap().to_string());
        Some(Reply::json(200, json!({"ok": true})))
    });
    let corpus_path = workspace.0.join("lines.txt");
    let mut lines: Vec<String> = (1..=30).map(|index| format!("Line {index}")).collect();
    lines[1] = String::new();
    lines[2] = "  Line 3  ".into();
    let contents = lines.join("\r\n") + "\r\n";
    fs::write(&corpus_path, &contents).unwrap();
    let experiment = workspace.prepare(&service, 101, json!([{
        "id":"preview", "protocol":"http", "operation_id":"preview",
        "cases":{"mutators":[{"use":"file", "fields":["title"], "path":"lines.txt", "repetitions":100}]}
    }]), json!({"/preview":operation("post", "preview", json!({"200":{"description":"OK"}}))}));
    stderr(call("validate", &experiment, None), 0);
    let output = stderr(call("run", &experiment, None), 0);
    assert!(output.contains("Cases: 101/101"), "{output}");
    let path = record_path(&output, "Run record: ");
    let case_path = path.parent().unwrap().join("cases/0100.json");
    let case = read_json(&case_path);
    assert_eq!(case["artifact_version"], 3);
    assert_eq!(case["regression_plan"]["corpus"]["line"], 10);
    assert_eq!(case["regression_plan"]["corpus"]["iteration"], 99);
    assert_eq!(received.lock().unwrap()[1..], lines.iter().cycle().take(100).cloned().collect::<Vec<_>>());
    stderr(call("replay", &experiment, Some(&case_path)), 0);
    assert_eq!(received.lock().unwrap().last(), Some(&lines[9]));

    fs::write(&corpus_path, "Changed\n").unwrap();
    let output = stderr(call("replay", &experiment, Some(&case_path)), 2);
    assert!(output.contains("corpus fingerprint differs"), "{output}");
    assert_eq!(received.lock().unwrap().len(), 102);
    fs::write(&corpus_path, "").unwrap();
    let output = stderr(call("validate", &experiment, None), 2);
    assert!(output.contains("corpus has no lines"), "{output}");
    fs::write(&corpus_path, "Line.\n").unwrap();
    let output = stderr(call("validate", &experiment, None), 2);
    assert!(output.contains("requires letters, digits, or horizontal whitespace"), "{output}");
    fs::write(&corpus_path, &contents).unwrap();

    let mut limited = read_json(&experiment);
    limited["experiment"]["max_cases"] = json!(3);
    let limited = workspace.write("limited.yaml", &limited);
    let output = stderr(call("run", &limited, None), 0);
    assert!(output.contains("Cases: 3/3") && output.contains("MaxCasesReached"), "{output}");
}

#[test]
fn corpus_generated_text_preserves_the_line_order_and_replays() {
    use std::sync::Mutex;
    let workspace = Workspace::new();
    let received = Arc::new(Mutex::new(Vec::new()));
    let captured = received.clone();
    let service = Service::start(move |request| {
        captured.lock().unwrap().push(request.body["title"].as_str().unwrap().to_string());
        Some(Reply::json(200, json!({"ok": true})))
    });
    fs::write(workspace.0.join("lines.txt"), "First\nSecond\n").unwrap();
    let experiment = workspace.prepare(&service, 5, json!([{
        "id":"preview", "protocol":"http", "operation_id":"preview",
        "cases":{"mutators":[{"use":"file_fuzz", "fields":["title"], "path":"lines.txt", "repetitions":4,
                              "mode":"alpha", "seed":7, "length":{"reference":4, "max":12}}]}
    }]), json!({"/preview":operation("post", "preview", json!({"200":{"description":"OK"}}))}));
    let output = stderr(call("run", &experiment, None), 0);
    let path = record_path(&output, "Run record: ");
    let run = read_json(&path);
    for (case, line) in run["cases"].as_array().unwrap().iter().zip([1, 2, 1, 2]) {
        assert_eq!(case["regression_plan"]["corpus"]["line"], line);
        assert_eq!(case["regression_plan"]["corpus"]["seed"], 7);
    }
    let original = received.lock().unwrap().clone();
    assert!(original[1..].iter().all(|text| {
        text.len() != 4 && text.len() <= 12 && text.bytes().all(|byte| byte.is_ascii_alphabetic())
    }));
    let saved = path.parent().unwrap().join("cases/0003.json");
    stderr(call("replay", &experiment, Some(&saved)), 0);
    assert_eq!(received.lock().unwrap().last(), Some(&original[3]));
}

#[test]
fn protocol_names_and_json_format_preserve_legacy_experiments() {
    let workspace = Workspace::new();
    let service = Service::start(|request| {
        assert_eq!(request.path, "/preview");
        assert_eq!(request.body, json!({"title": "baseline"}));
        Some(Reply::json(200, json!({"ok": true})))
    });
    let experiment = workspace.prepare(&service, 1, json!([{
        "id":"preview", "adapter":"http", "operation_id":"preview",
        "oracles":[{"id":"json-body","use":"assert","select":"response.body.ok","expect":{"equals":true}}]
    }]), json!({"/preview":operation("post", "preview", json!({"200":{"description":"OK"}}))}));
    let old = read_json(&experiment);
    let mut current = old.clone();
    let block = current["experiment"].as_object_mut().unwrap();
    let protocols = block.remove("adapters").unwrap();
    block.insert("protocols".into(), protocols);
    let step = block["steps"][0].as_object_mut().unwrap();
    let protocol = step.remove("adapter").unwrap();
    step.insert("protocol".into(), protocol);
    step.insert("format".into(), json!("json"));
    let explicit = workspace.write("protocol.yaml", &current);

    for path in [&experiment, &explicit] {
        stderr(call("validate", path, None), 0);
        let report = stderr(call("run", path, None), 0);
        let record = read_json(&record_path(&report, "Run record: "));
        assert_eq!(record["baseline_case"]["step_results"][0]["status"], 200);
        assert_eq!(record["baseline_case"]["step_results"][0]["oracle_verdicts"][0]["verdict"], "pass");
    }

    let mut invalid = current.clone();
    invalid["experiment"]["adapters"] = old["experiment"]["adapters"].clone();
    let file = workspace.write("duplicate-protocols.yaml", &invalid);
    let text = stderr(call("validate", &file, None), 2);
    assert!(text.contains("duplicate field `protocols`"), "{text}");

    let mut invalid = current.clone();
    invalid["experiment"]["steps"][0]["adapter"] = json!("http");
    let file = workspace.write("duplicate-protocol.yaml", &invalid);
    let text = stderr(call("validate", &file, None), 2);
    assert!(text.contains("duplicate field `protocol`"), "{text}");

    current["experiment"]["steps"][0]["format"] = json!("yaml");
    let file = workspace.write("unknown-format.yaml", &current);
    let text = stderr(call("validate", &file, None), 2);
    assert!(text.contains("step 'preview'") && text.contains("unknown format 'yaml'"), "{text}");
}

#[test]
fn operation_path_runs_and_replays_a_case_with_a_body_example() {
    let workspace = Workspace::new();
    let service = Service::start(|request| {
        assert_eq!(request.path, "/v1.0/report");
        let status = match (request.body["title"].as_str(), request.body["fixed"].as_str()) {
            (Some("initial"), Some("bound")) => 200,
            (Some("variant"), Some("bound")) => 400,
            _ => 500,
        };
        Some(Reply::json(status, json!({"status": status})))
    });
    let experiment = workspace.prepare(&service, 2, json!([
        {"id":"post", "adapter":"http", "operation_path":"/v1.0/report.pOsT",
         "body_example":{"title":"initial", "fixed":"before binding"},
         "bind":{"body.fixed":"bound"},
         "cases":{"examples":[{"id":"changed","field":"title","value":"variant","expect_status":201}]}}
    ]), json!({
        "/v1.0/report": {
            "get":{"operationId":"getReport", "responses":{"200":{"description":"Read"}}},
            "post":{"requestBody":{"content":{"application/json":{"schema":{"type":"object"}}}},
                    "responses":{"200":{"description":"OK"}, "400":{"description":"Rejected"}}}
        }
    }));
    stderr(call("validate", &experiment, None), 0);
    let text = stderr(call("run", &experiment, None), 1);
    assert!(text.contains("Endpoints: 1"), "{text}");
    let run = read_json(&record_path(&text, "Run record: "));
    assert_eq!(run["baseline_case"]["step_results"][0]["status"], 200);
    assert_eq!(run["cases"][0]["step_results"][0]["status"], 400);
    let case = record_path(&text, "case record: ");
    let replay = stderr(call("replay", &experiment, Some(&case)), 1);
    assert!(replay.contains("example:changed"), "{replay}");
    assert!(replay.contains("400"), "{replay}");

    let original = read_json(&experiment);
    for (selector, message) in [
        (json!({}), "specify exactly one"),
        (json!({"operation_id":"getReport", "operation_path":"/v1.0/report.get"}), "specify exactly one"),
        (json!({"operation_path":"/v1.0/report"}), "invalid operation_path"),
        (json!({"operation_path":"/v1.0/report.delete"}), "not found in contract"),
    ] {
        let mut document = original.clone();
        let step = document["experiment"]["steps"][0].as_object_mut().unwrap();
        step.remove("operation_path");
        step.extend(selector.as_object().unwrap().clone());
        let invalid = workspace.write("invalid-selector.yaml", &document);
        let output = stderr(call("validate", &invalid, None), 2);
        assert!(output.contains("step 'post'") && output.contains(message), "{output}");
    }
}

#[test]
fn expected_status_is_shared_by_run_replay_and_case_evidence() {
    let workspace = Workspace::new();
    let fixed = Arc::new(AtomicBool::new(false));
    let response_fixed = fixed.clone();
    let service = Service::start(move |request| {
        let status = if request.body["title"] == "example" && response_fixed.load(Ordering::Relaxed)
        {
            201
        } else {
            200
        };
        Some(Reply::json(status, json!({"note":"preview"})))
    });
    let experiment = workspace.prepare(&service, 2, json!([{
        "id":"preview", "adapter":"http", "operation_id":"preview",
        "cases":{"examples":[{"id":"created","field":"title","value":"example","expect_status":201}]}
    }]), json!({"/preview":operation("post", "preview", json!({"200":{"description":"Preview"}, "201":{"description":"Created"}}))}));
    let text = stderr(call("run", &experiment, None), 1);
    assert!(text.contains("example:created"), "{text}");
    let path = record_path(&text, "case record: ");
    let mut case = read_json(&path);
    let check = &case["step_results"][0]["oracle_verdicts"][0];
    assert_eq!(check["oracle_id"], "example:created");
    assert_eq!(check["expected"], "201");
    assert_eq!(check["observed"], "200");
    assert!(stderr(call("replay", &experiment, Some(&path)), 1).contains("example:created"));

    case["regression_plan"]
        .as_object_mut()
        .unwrap()
        .remove("example_step_id");
    let legacy = workspace.write("legacy-example.json", &case);
    assert!(stderr(call("replay", &experiment, Some(&legacy)), 1).contains("example:created"));
    fixed.store(true, Ordering::Relaxed);
    stderr(call("replay", &experiment, Some(&path)), 0);
    let text = stderr(call("run", &experiment, None), 0);
    let record = read_json(&record_path(&text, "Run record: "));
    let check = &record["cases"][0]["step_results"][0]["oracle_verdicts"][0];
    assert_eq!(check["expected"], "201");
    assert_eq!(check["observed"], "201");

    case["step_results"][0]["transport_reason"] = json!("connection_failed");
    for old_phase in ["beforeheaders", "duringbodyread"] {
        case["step_results"][0]["transport_phase"] = json!(old_phase);
        let legacy = workspace.write("legacy-example.json", &case);
        stderr(call("replay", &experiment, Some(&legacy)), 0);
    }
}

#[test]
fn replay_uses_the_step_and_rejects_ambiguous_legacy_example_ids() {
    let workspace = Workspace::new();
    let (requests, seen) = std::sync::mpsc::channel();
    let service = Service::start(move |request| {
        requests
            .send((request.path, request.body["title"].clone()))
            .unwrap();
        Some(Reply::empty(200))
    });
    let steps: Vec<_> = ["first", "second"]
        .into_iter()
        .map(|id| {
            json!({
                "id":id, "adapter":"http", "operation_id":id,
                "cases":{"examples":[{"id":"same","field":"title","value":id,"expect_status":201}]}
            })
        })
        .collect();
    let experiment = workspace.prepare(
        &service,
        3,
        json!(steps),
        json!({
            "/first":operation("post", "first", json!({"200":{"description":"OK"}})),
            "/second":operation("post", "second", json!({"200":{"description":"OK"}}))
        }),
    );
    let run = stderr(call("run", &experiment, None), 1);
    let records = record_path(&run, "Run record: ");
    for (case_number, step, other) in [("0001", "first", "second"), ("0002", "second", "first")] {
        while seen.try_recv().is_ok() {}
        let path = records
            .parent()
            .unwrap()
            .join("cases")
            .join(format!("{case_number}.json"));
        let mut case = read_json(&path);
        assert_eq!(case["regression_plan"]["example_step_id"], step);
        stderr(call("replay", &experiment, Some(&path)), 1);
        let requests: Vec<_> = seen.try_iter().collect();
        assert_eq!(requests.len(), 2);
        assert!(requests.contains(&(format!("/{step}"), json!(step))));
        assert!(requests.contains(&(format!("/{other}"), json!("baseline"))));

        case["regression_plan"]
            .as_object_mut()
            .unwrap()
            .remove("example_step_id");
        let legacy = workspace.write("old.json", &case);
        let text = stderr(call("replay", &experiment, Some(&legacy)), 2);
        assert!(text.contains("ambiguous"), "{text}");
        assert!(seen.try_recv().is_err());
    }
}

#[test]
fn validates_schema_preparation_and_exact_response_contracts() {
    let workspace = Workspace::new();
    let response = Arc::new(std::sync::Mutex::new((200, Value::Null)));
    let reply = response.clone();
    let service = Service::start(move |_| {
        let (status, body) = reply.lock().unwrap().clone();
        let reply = if body.is_null() {
            Reply::empty(status)
        } else {
            Reply::json(status, body)
        };
        Some(reply)
    });
    let valid_schema =
        json!({"type":"object","required":["label"],"properties":{"label":{"type":"string"}}});
    let schemas = |schema: Value| {
        json!({
            "200":{"description":"Summary","content":{"application/json":{"schema":schema}}},
            "204":{"description":"No content"}
        })
    };
    let prepare = |schema| {
        workspace.prepare(&service, 1, json!([{
        "id":"read", "adapter":"http", "operation_id":"read", "oracles":[{"id":"schema","use":"openapi_schema"}]
    }]), json!({"/read":operation("get", "read", schemas(schema))}))
    };
    let bad = prepare(json!({"type":"not-a-type"}));
    let text = stderr(call("validate", &bad, None), 2);
    assert!(
        text.contains("read") && text.contains("200") && text.contains("invalid response schema"),
        "{text}"
    );

    let unsupported = workspace.prepare(&service, 1, json!([{
        "id":"read", "adapter":"http", "operation_id":"read", "oracles":[{"id":"schema","use":"openapi_schema"}]
    }]), json!({"/read":operation("get", "read", json!({
        "200":{"description":"Unsupported","content":{"text/plain":{"schema":{"type":"string"}}}}
    }))}));
    let text = stderr(call("validate", &unsupported, None), 2);
    assert!(text.contains("application/json"), "{text}");
    let experiment = prepare(valid_schema);
    let text = stderr(call("run", &experiment, None), 1);
    assert!(text.contains("requires a JSON body"), "{text}");
    *response.lock().unwrap() = (204, Value::Null);
    stderr(call("run", &experiment, None), 0);
    *response.lock().unwrap() = (203, json!({"label":"OK"}));
    assert!(stderr(call("run", &experiment, None), 1).contains("status is not declared"));
    *response.lock().unwrap() = (200, json!({"label":["fixture-instance-value"]}));
    let text = stderr(call("run", &experiment, None), 1);
    let case = record_path(&text, "case record: ");
    let json_record = fs::read_to_string(&case).unwrap();
    assert!(!text.contains("fixture-instance-value"));
    assert!(!json_record.contains("fixture-instance-value"));
    let check = &serde_json::from_str::<Value>(&json_record).unwrap()["step_results"][0]
        ["oracle_verdicts"][0];
    assert!(check["schema_location"]
        .as_str()
        .unwrap()
        .contains("/properties/label/type"));
    stderr(call("replay", &experiment, Some(&case)), 1);
    *response.lock().unwrap() = (200, json!({"label":"OK"}));
    stderr(call("replay", &experiment, Some(&case)), 0);

    *response.lock().unwrap() = (200, json!({"label":"a".repeat(256 * 1024)}));
    let text = stderr(call("run", &experiment, None), 2);
    let record = read_json(&record_path(&text, "Run record: "));
    let step = &record["baseline_case"]["step_results"][0];
    assert_eq!(step["outcome"], "response_limit");
    assert_eq!(step["oracle_verdicts"][0]["verdict"], "inconclusive");
}

#[test]
fn replays_array_and_header_bindings_and_redacts_derived_values() {
    let workspace = Workspace::new();
    let (forwarded, captured) = std::sync::mpsc::channel();
    let mut next = 0;
    let service = Service::start(move |request| match request.path.as_str() {
        "/source" => {
            next += 1;
            let mut reply = Reply::json(
                200,
                json!({
                    "items":[{"id": next, "note": null}],
                    "private": "fixture-source-secret"
                }),
            );
            reply.headers.push(("X-Preview", format!("preview-{next}")));
            Some(reply)
        }
        "/intermediate" => {
            forwarded.send(request.body).unwrap();
            Some(Reply::json(200, json!({"label": "fixture-derived-label"})))
        }
        "/summary" => {
            assert_eq!(request.body["incoming"], "fixture-derived-label");
            Some(Reply::json(
                200,
                json!({"label": "fixture-transitive-label"}),
            ))
        }
        _ => unreachable!(),
    });
    let mut steps = json!([
        {"id":"source", "adapter":"http", "operation_id":"source", "outputs":{
            "next_id":{"from":"response.body.items[0].id"},
            "note":{"from":"response.body.items[0].note"},
            "header":{"from":"response.header.x-preview", "when_status":200},
            "private":{"from":"response.body.private", "secret":true}
        }},
        {"id":"intermediate", "adapter":"http", "operation_id":"intermediate",
            "bind":{"body.id":"${steps.source.outputs.next_id}", "body.note":"${steps.source.outputs.note}",
                "body.preview":"${steps.source.outputs.header}", "body.source":"example-${steps.source.outputs.private}"},
            "outputs":{"label":{"from":"response.body.label"}},
            "oracles":[{"id":"expected-label","use":"assert","select":"response.body.label","expect":{"equals":"expected"}}]
        },
        {"id":"summary", "adapter":"http", "operation_id":"summary",
            "bind":{"body.incoming":"${steps.intermediate.outputs.label}"},
            "oracles":[{"id":"summary-label","use":"assert","select":"response.body.label","expect":{"equals":"expected"}},
                {"id":"summary-status","use":"assert","select":"response.status","expect":{"equals":201}}]
        }
    ]);
    let paths = json!({
        "/source": operation("get", "source", json!({"200":{"description":"OK"}})),
        "/intermediate": operation("post", "intermediate", json!({"200":{"description":"OK"}})),
        "/summary": operation("post", "summary", json!({"200":{"description":"OK"}}))
    });
    let experiment = workspace.prepare(&service, 1, steps.clone(), paths.clone());
    let text = stderr(call("run", &experiment, None), 1);
    let path = record_path(&text, "case record: ");
    let persisted = fs::read_to_string(&path).unwrap();
    let replay = stderr(call("replay", &experiment, Some(&path)), 1);
    for surface in [&text, &persisted, &replay] {
        for value in [
            "fixture-source-secret",
            "fixture-derived-label",
            "fixture-transitive-label",
        ] {
            assert!(
                !surface.contains(value),
                "private fixture value appeared in diagnostics"
            );
        }
        assert!(surface.contains("[hidden]"));
    }
    assert!(replay.contains("summary-status") && replay.contains("observed 200"));
    for index in 1..=2 {
        let body = captured.try_recv().unwrap();
        assert_eq!(body["id"], index);
        assert_eq!(body["preview"], format!("preview-{index}"));
        assert_eq!(body["note"], Value::Null);
        assert!(body.get("note").is_some());
    }

    for (output, declaration, exit, outcome) in [
        ("next_id", json!({"from":"response.body.items[9].id"}), 2, "skipped (required output unavailable)"),
        (
            "header",
            json!({"from":"response.header.x-preview", "when_status":201}),
            2,
            "skipped (required output unavailable)",
        ),
    ] {
        let original = steps[0]["outputs"][output].clone();
        steps[0]["outputs"][output] = declaration;
        let experiment = workspace.prepare(&service, 1, steps.clone(), paths.clone());
        let text = stderr(call("run", &experiment, None), exit);
        let run = read_json(&record_path(&text, "Run record: "));
        for (index, step_id) in [(1, "intermediate"), (2, "summary")] {
            let step = &run["baseline_case"]["step_results"][index];
            assert_eq!(step["step_id"], step_id);
            assert!(step["outcome"].as_str().unwrap().starts_with("skipped"), "{step}");
        }
        let intermediate = &run["baseline_case"]["step_results"][1];
        assert_eq!(intermediate["outcome"], outcome);
        let expected_verdict = if exit == 0 { "skipped" } else { "inconclusive" };
        assert!(intermediate["oracle_verdicts"].as_array().unwrap().iter().all(|check| check["verdict"] == expected_verdict), "{intermediate}");
        assert!(captured.try_recv().is_err());
        steps[0]["outputs"][output] = original;
    }
}

#[test]
fn reports_transport_reason_and_phase_in_terminal_and_json() {
    let workspace = Workspace::new();
    for (scenario, exit, reason, phase) in [
        ("header-timeout", 2, Some("timeout"), Some("before_headers")),
        ("body-timeout", 2, Some("timeout"), Some("during_body_read")),
        (
            "closed",
            2,
            Some("connection_closed"),
            Some("before_headers"),
        ),
        ("normal", 0, None, None),
    ] {
        let service = Service::start(move |_| {
            let delay = Duration::from_millis(400);
            let mut reply = Reply::json(200, json!({"label":"preview"}));
            match scenario {
                "header-timeout" => reply.delay_before_headers = delay,
                "body-timeout" => reply.delay_during_body = delay,
                "closed" => return None,
                _ => {}
            }
            Some(reply)
        });
        let experiment = workspace.prepare(
            &service,
            1,
            json!([{
                "id":"read", "adapter":"http", "operation_id":"read", "oracles":[{"use":"openapi"}]
            }]),
            json!({"/read":operation("post", "read", json!({"200":{"description":"OK"}}))}),
        );
        let text = stderr(call("run", &experiment, None), exit);
        let run = read_json(&record_path(&text, "Run record: "));
        let step = &run["baseline_case"]["step_results"][0];
        assert_eq!(
            step["transport_reason"].as_str(),
            reason,
            "{scenario}: {text}"
        );
        assert_eq!(
            step["transport_phase"].as_str(),
            phase,
            "{scenario}: {text}"
        );
        if let (Some(reason), Some(phase)) = (reason, phase) {
            assert!(text.contains(&format!("({reason}, {phase})")), "{text}");
            assert_eq!(step["oracle_verdicts"][0]["verdict"], "inconclusive");
        }
    }
}

#[test]
fn reports_confirmed_finding_alongside_inconclusive_transport() {
    let workspace = Workspace::new();
    let service = Service::start(|request| {
        (request.path == "/check").then(|| Reply::json(200, json!({"label":"preview"})))
    });
    let experiment = workspace.prepare(&service, 1, json!([
        {"id":"check","adapter":"http","operation_id":"check",
            "oracles":[{"id":"ordinary-status","use":"assert","select":"response.status","expect":{"equals":201}}]},
        {"id":"later","adapter":"http","operation_id":"later","oracles":[{"use":"openapi"}]}
    ]), json!({
        "/check":operation("post", "check", json!({"200":{"description":"OK"}})),
        "/later":operation("post", "later", json!({"200":{"description":"OK"}}))
    }));
    let text = stderr(call("run", &experiment, None), 1);
    assert!(
        text.contains("ordinary-status") && text.contains("connection_closed"),
        "{text}"
    );
    let run = read_json(&record_path(&text, "Run record: "));
    assert_eq!(run["findings"][0]["oracle_id"], "ordinary-status");
    assert_eq!(
        run["baseline_case"]["step_results"][1]["oracle_verdicts"][0]["verdict"],
        "inconclusive"
    );
    assert_eq!(
        run["baseline_case"]["step_results"][1]["transport_reason"],
        "connection_closed"
    );
}

fn preview_operation() -> Value {
    json!({"/preview": {"post": {
        "operationId": "preview",
        "parameters": [{"name": "X-Token", "in": "header", "schema": {"type": "string"}}],
        "requestBody": {"content": {"application/json": {"schema": {"type": "object"}}}},
        "responses": {"200": {"description": "OK"}}
    }}})
}

#[test]
fn print_shows_the_template_and_debug_samples_without_slowing_the_run() {
    let workspace = Workspace::new();
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = requests.clone();
    let service = Service::start(move |request| {
        captured.lock().unwrap().push(request.content_type_count);
        Some(Reply::json(200, json!({"ok": true})))
    });
    let experiment = workspace.prepare(&service, 1, json!([{
        "id":"preview", "protocol":"http", "operation_id":"preview",
        "print": true, "debug": {"auto": 60},
        "body_example":{"hash":{"alg":"SHA-256", "hex":"demo"}, "ref":"x"},
        "bind":{"body.ref":"${case.id}", "header.X-Token":"${env.NADIR_PRINT_TEST_TOKEN:-token-value-1}"},
        "cases":{"mutators":[
            {"use":"json", "fields":["hash.hex"], "mode":"raw", "length":{"reference":4, "max":12}},
            {"use":"json", "keys":["hash.alg"], "mode":"raw", "expect_status":400}
        ]}
    }]), preview_operation());
    let mut document = read_json(&experiment);
    document["experiment"]["exploration"] = json!({"strategy":"fuzz","duration_s":30,"max_execs":30,"seed":5});
    document["experiment"]["hidden"] = json!(["NADIR_PRINT_TEST_TOKEN"]);
    fs::write(&experiment, document.to_string()).unwrap();

    let started = std::time::Instant::now();
    let output = call("run", &experiment, None);
    let elapsed = started.elapsed();
    let text = String::from_utf8(output.stderr).unwrap();
    assert!(matches!(output.status.code(), Some(0 | 1)), "{text}");
    let port = service.origin.rsplit(':').next().unwrap();
    let template = format!("POST /preview HTTP/1.1
Host: 127.0.0.1:{port}
X-Token: {{{{env.NADIR_PRINT_TEST_TOKEN}}}}
Content-Type: application/json
Content-Length: {{{{len}}}}

{{\"hash\":{{\"{{{{raw}}}}\":\"SHA-256\",\"hex\":\"{{{{raw}}}}\"}},\"ref\":\"{{{{case.id}}}}\"}}
  hash.hex: raw, length 0-3 or 5-12
  keys hash.alg: raw, one rename per case, expect 400
");
    assert!(text.contains("── print: preview ─"), "{text}");
    assert!(text.contains(&template), "{text}");
    assert_eq!(text.matches("── debug: preview · ").count(), 1, "{text}");
    assert!(text.contains("── debug: preview · case 1 "), "{text}");
    assert_eq!(text.matches("X-Token: [hidden]").count(), 1, "{text}");
    assert!(!text.contains("token-value-1"), "{text}");
    assert_eq!(text.matches("response: 200 {\"ok\":true}").count(), 1, "{text}");
    assert!(!text.contains("previous response"), "{text}");
    assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
    assert!(text.contains("Random cases: 30 "), "{text}");
    let counts = requests.lock().unwrap().clone();
    assert_eq!(counts.len(), 31);
    assert!(counts.iter().all(|count| *count == 1), "{counts:?}");
}

#[test]
fn debug_true_runs_without_a_terminal_and_bad_forms_are_rejected() {
    let workspace = Workspace::new();
    let service = Service::start(move |_| Some(Reply::json(200, json!({}))));
    let step = |debug: Value| json!([{
        "id":"preview", "protocol":"http", "operation_id":"preview",
        "body_example":{"title":"x"}, "debug": debug
    }]);
    let experiment = workspace.prepare(&service, 1, step(json!(true)), preview_operation());
    stderr(call("validate", &experiment, None), 0);
    let output = stderr(call("run", &experiment, None), 0);
    assert_eq!(output.matches("── debug: preview · case 1 ").count(), 1, "{output}");
    assert!(output.contains("response: 200 {}"), "{output}");

    let experiment = workspace.prepare(&service, 1, step(json!("yes")), preview_operation());
    let output = stderr(call("validate", &experiment, None), 2);
    assert!(output.contains("debug must be true, false or {auto: N}"), "{output}");
    let experiment = workspace.prepare(&service, 1, step(json!({"auto": 0})), preview_operation());
    let output = stderr(call("validate", &experiment, None), 2);
    assert!(output.contains("debug.auto must be between 1 and 3600"), "{output}");
    let experiment = workspace.prepare(&service, 1, step(json!({"auto": 2, "every": 1})), preview_operation());
    stderr(call("validate", &experiment, None), 2);
    let experiment = workspace.prepare(&service, 1, step(json!(false)), preview_operation());
    let output = stderr(call("run", &experiment, None), 0);
    assert!(!output.contains("── debug"), "{output}");
}

#[test]
fn crashes_are_written_next_to_the_experiment_as_they_happen_and_replay() {
    let workspace = Workspace::new();
    let service = Service::start(move |request| {
        let status = if request.body["title"] == "RESERVED" { 500 } else { 200 };
        Some(Reply::json(status, json!({"status": status})))
    });
    let experiment = workspace.prepare(&service, 20, json!([{
        "id":"preview", "protocol":"http", "operation_id":"preview",
        "body_example":{"title":"x"},
        "cases":{"mutators":[{"use":"json", "fields":["title"]}]},
        "oracles":[{"use":"openapi"}]
    }]), preview_operation());
    let elsewhere = workspace.0.join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_nadir"))
        .current_dir(&elsewhere)
        .arg("run")
        .arg(&experiment)
        .output()
        .unwrap();
    let text = stderr(output, 1);
    let crashes: Vec<PathBuf> = fs::read_dir(workspace.0.join("artifacts/crashes"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(crashes.len(), 1, "{crashes:?}");
    assert!(!elsewhere.join("artifacts").exists());
    let crash = &crashes[0];
    let name = crash.file_name().unwrap().to_str().unwrap();
    assert_eq!(name.len(), "27-11-2026-184512-a3f9c1.json".len(), "{name}");
    let duration = text.lines().find_map(|line| line.strip_prefix("Duration: ")).expect(&text);
    let seconds = duration.strip_suffix('s').unwrap();
    assert!(seconds.parse::<f64>().is_ok() && seconds.contains('.'), "{duration}");
    assert!(text.find("Findings: ").unwrap() < text.find("Duration: ").unwrap());
    assert!(text.find("Duration: ").unwrap() < text.find("Stop reason: ").unwrap());
    let line = format!("crash: openapi · preview · body.title = \"RESERVED\"   (was: \"x\") · HTTP 500 → {}", crash.display());
    assert!(text.contains(&line), "{text}");
    assert!(text.contains("── crashes "), "{text}");
    let record = read_json(crash);
    assert!(record["regression_plan"]["variant"].is_object(), "{record}");
    let replayed = stderr(call("replay", &experiment, Some(crash)), 1);
    assert!(replayed.contains("HTTP 500"), "{replayed}");
}

#[test]
fn stopping_from_debug_discards_the_pending_case_and_keeps_the_rest() {
    use nadir::execution::WorkflowRunner;
    use nadir::exploration::{run_enumeration, RunBudget, RunStopReason};
    use nadir::inspect::{Control, RequestInspector, RequestView, ResponseView};

    struct StopAtThird(usize);
    impl RequestInspector for StopAtThird {
        fn before_send(&mut self, _: &nadir::experiment::types::Step, _: &RequestView, _: &[String]) -> Control {
            self.0 += 1;
            if self.0 == 3 { Control::Stop } else { Control::Send }
        }
        fn after_send(&mut self, _: &nadir::experiment::types::Step, _: &ResponseView, _: &[String]) {}
    }

    let workspace = Workspace::new();
    let requests = Arc::new(std::sync::Mutex::new(0));
    let counted = requests.clone();
    let service = Service::start(move |_| {
        *counted.lock().unwrap() += 1;
        Some(Reply::json(200, json!({})))
    });
    let experiment = workspace.prepare(&service, 20, json!([{
        "id":"preview", "protocol":"http", "operation_id":"preview",
        "body_example":{"title":"x"}, "debug": {"auto": 1},
        "cases":{
            "mutators":[{"use":"json", "fields":["title"]}],
            "examples":[{"id":"later-example", "field":"title", "value":"later", "expect_status":200}]
        }
    }]), preview_operation());
    let configuration = nadir::config::load_resolved(&experiment).unwrap();
    let mut runner = WorkflowRunner::new(configuration.experiment.clone(), configuration.contracts).unwrap();
    runner.set_inspector(Some(Box::new(StopAtThird(0))));
    let mut budget = RunBudget::new(20, None, None);
    let result = run_enumeration(&mut runner, &configuration.experiment, &mut budget).unwrap();
    assert_eq!(result.stop_reason, RunStopReason::StoppedByUser);
    assert!(!result.phase_completed);
    assert_eq!(budget.cases_executed(), 2);
    assert_eq!(result.cases.len(), 1);
    assert_eq!(*requests.lock().unwrap(), 2);
    assert_eq!(result.totals.cases_executed, 2);
    assert_eq!(result.totals.requests_sent, 2);
}

#[test]
fn debug_stop_counts_partial_activity_and_each_run_starts_fresh() {
    use nadir::execution::WorkflowRunner;
    use nadir::exploration::{run_enumeration, RunBudget, RunStopReason};
    use nadir::experiment::types::Step;
    use nadir::inspect::{Control, RequestInspector, RequestView, ResponseView};

    struct StopAt { seen: usize, limit: usize }
    impl RequestInspector for StopAt {
        fn before_send(&mut self, _: &Step, _: &RequestView, _: &[String]) -> Control {
            self.seen += 1;
            if self.seen == self.limit { Control::Stop } else { Control::Send }
        }
        fn after_send(&mut self, _: &Step, _: &ResponseView, _: &[String]) {}
    }

    let workspace = Workspace::new();
    let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = requests.clone();
    let service = Service::start(move |_| {
        counted.fetch_add(1, Ordering::Relaxed);
        Some(Reply::json(200, json!({})))
    });
    let experiment = workspace.prepare(&service, 2, json!([
        {
            "id":"first", "protocol":"http", "operation_id":"preview",
            "body_example":{"title":"x"}, "debug":true,
            "cases":{"examples":[{"id":"later","field":"title","value":"y","expect_status":200}]}
        },
        {"id":"second","protocol":"http","operation_id":"preview","body_example":{"title":"x"},"debug":true}
    ]), preview_operation());
    let configuration = nadir::config::load_resolved(&experiment).unwrap();
    let mut runner = WorkflowRunner::new(configuration.experiment.clone(), configuration.contracts).unwrap();

    for (limit, cases, attempts) in [(2, 1, 1), (3, 1, 2), (4, 2, 3)] {
        runner.set_inspector(Some(Box::new(StopAt { seen: 0, limit })));
        let mut budget = RunBudget::new(2, None, None);
        let before = requests.load(Ordering::Relaxed);
        let result = run_enumeration(&mut runner, &configuration.experiment, &mut budget).unwrap();
        assert_eq!(result.stop_reason, RunStopReason::StoppedByUser);
        assert!(result.cases.is_empty());
        assert_eq!(result.baseline_case.execution.was_executed, limit > 2);
        assert_eq!(result.totals.cases_executed, cases);
        assert_eq!(result.totals.requests_sent, attempts);
        assert_eq!(requests.load(Ordering::Relaxed) - before, attempts as usize);
    }
}

fn items_operation() -> Value {
    json!({"/items/{id}": {"get": {
        "operationId": "getItem",
        "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
        "responses": {"200": {"description": "OK"}, "401": {"description": "Unauthorized"}}
    }}})
}

#[test]
fn http_mutator_replaces_bound_headers_removes_them_and_encodes_path_values() {
    let workspace = Workspace::new();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = seen.clone();
    let service = Service::start(move |request| {
        let keys: Vec<String> = request.headers.iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("x-key"))
            .map(|(_, value)| value.clone())
            .collect();
        let status = if keys == ["good-key"] { 200 } else { 401 };
        captured.lock().unwrap().push((request.path, keys));
        Some(Reply::json(status, json!({"status": status})))
    });
    let experiment = workspace.prepare(&service, 50, json!([{
        "id":"item", "protocol":"http", "operation_id":"getItem", "print": true,
        "bind":{"path.id":"abc", "header.X-Key":"good-key"},
        "cases":{"mutators":[
            {"use":"http", "fields":["header.X-Key"], "mode":"raw", "length":{"reference":8, "max":20}},
            {"use":"http", "fields":["header.X-Key"], "mode":"absent"},
            {"use":"http", "fields":["path.id"], "mode":"unconstrained"}
        ]},
        "oracles":[{"id":"accepted", "use":"assert", "select":"response.status", "expect":{"equals":200}}]
    }]), items_operation());
    let mut document = read_json(&experiment);
    document["experiment"]["exploration"] = json!({"strategy":"fuzz","duration_s":10,"max_execs":20,"seed":3});
    fs::write(&experiment, document.to_string()).unwrap();
    stderr(call("validate", &experiment, None), 0);
    let text = stderr(call("run", &experiment, None), 1);

    assert!(text.contains("GET /items/{{unconstrained}} HTTP/1.1"), "{text}");
    assert!(text.contains("X-Key: {{raw|absent}}"), "{text}");
    assert!(text.contains("  header.X-Key: raw, length 0-7 or 9-20"), "{text}");

    let requests = seen.lock().unwrap().clone();
    assert_eq!(requests[0], ("/items/abc".to_owned(), vec!["good-key".to_owned()]));
    assert!(requests.iter().all(|(_, keys)| keys.len() <= 1), "{requests:?}");
    assert!(requests.iter().any(|(_, keys)| keys.is_empty()), "absent case missing");
    assert!(requests.iter().any(|(_, keys)| keys.len() == 1 && keys[0] != "good-key"), "raw case missing");
    assert!(requests.iter().any(|(path, keys)| path == "/items/%3C%2Fscript%3E" && keys == &["good-key"]), "{requests:?}");
    assert!(requests.iter().any(|(path, _)| path == "/items/%00"), "{requests:?}");
    assert!(text.contains("transport_error (unsendable)") && !text.contains("connection_failed"), "{text}");

    let crashes: Vec<PathBuf> = fs::read_dir(workspace.0.join("artifacts/crashes"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert!(!crashes.is_empty());
    for crash in &crashes {
        stderr(call("replay", &experiment, Some(crash)), 1);
    }
}

#[test]
fn json_and_http_take_num_and_value_files() {
    let workspace = Workspace::new();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = seen.clone();
    let service = Service::start(move |request| {
        let key = request.headers.iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("x-key"))
            .map(|(_, value)| value.clone());
        let ok = request.path == "/items/abc" && key.as_deref() == Some("good-key");
        captured.lock().unwrap().push((request.path, key));
        Some(Reply::json(if ok { 200 } else { 401 }, json!({})))
    });
    fs::write(workspace.0.join("payloads.txt"), "../etc\n\nctl\u{1}x\n").unwrap();
    let experiment = workspace.prepare(&service, 50, json!([{
        "id":"item", "protocol":"http", "operation_id":"getItem", "print": true,
        "bind":{"path.id":"abc", "header.X-Key":"good-key"},
        "cases":{"mutators":[
            {"use":"http", "fields":["header.X-Key", "path.id"], "path":"./payloads.txt"},
            {"use":"http", "fields":["path.id"], "mode":"num", "length":{"reference":3, "max":12}}
        ]},
        "oracles":[{"id":"accepted", "use":"assert", "select":"response.status", "expect":{"equals":200}}]
    }]), items_operation());
    let mut document = read_json(&experiment);
    document["experiment"]["exploration"] = json!({"strategy":"fuzz","duration_s":10,"max_execs":20,"seed":5});
    fs::write(&experiment, document.to_string()).unwrap();
    stderr(call("validate", &experiment, None), 0);
    let text = stderr(call("run", &experiment, None), 1);

    assert!(text.contains("GET /items/{{file|num}} HTTP/1.1") && text.contains("X-Key: {{file}}"), "{text}");
    assert!(text.contains("header.X-Key, path.id: file, 3 lines from ./payloads.txt"), "{text}");
    assert!(text.contains("path.id: num, length 0-2 or 4-12"), "{text}");
    let requests = seen.lock().unwrap().clone();
    let key = |value: &str| Some(value.to_owned());
    assert!(requests.contains(&("/items/..%2Fetc".to_owned(), key("good-key"))), "{requests:?}");
    assert!(requests.contains(&("/items/ctl%01x".to_owned(), key("good-key"))), "{requests:?}");
    assert!(requests.contains(&("/items/abc".to_owned(), key("../etc"))), "{requests:?}");
    assert!(!requests.iter().any(|(_, value)| value.as_deref().is_some_and(|v| v.contains('\u{1}'))), "{requests:?}");
    let digits: Vec<&str> = requests.iter()
        .filter_map(|(path, _)| path.strip_prefix("/items/"))
        .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
        .collect();
    assert!(!digits.is_empty() && digits.iter().all(|id| id.len() <= 12), "{digits:?}");
    assert!(digits.iter().any(|id| id.len() <= 2 || (4..=12).contains(&id.len())), "{digits:?}");

    let crashes: Vec<PathBuf> = fs::read_dir(workspace.0.join("artifacts/crashes")).unwrap().map(|entry| entry.unwrap().path()).collect();
    let line_case = crashes.iter()
        .find(|path| read_json(path).to_string().contains("\"kind\":\"line\""))
        .expect("a saved line case");
    stderr(call("replay", &experiment, Some(line_case)), 1);
    fs::write(workspace.0.join("payloads.txt"), "other\n").unwrap();
    let refused = stderr(call("replay", &experiment, Some(line_case)), 2);
    assert!(refused.contains("changed since line"), "{refused}");

    fs::write(workspace.0.join("payloads.txt"), "a\u{0}b\n'\n").unwrap();
    let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = bodies.clone();
    let service = Service::start(move |request| {
        captured.lock().unwrap().push(request.body.clone());
        Some(Reply::json(200, json!({"ok": true})))
    });
    let experiment = workspace.prepare(&service, 50, json!([{
        "id":"preview", "protocol":"http", "operation_id":"preview",
        "cases":{"mutators":[
            {"use":"json", "fields":["title"], "path":"./payloads.txt"},
            {"use":"json", "fields":["count"], "mode":"num", "length":{"reference":2, "max":8}},
            {"use":"json", "fields":["title"], "mode":"edge_cases"}
        ]},
        "print": true
    }]), json!({"/preview":operation("post", "preview", json!({"200":{"description":"OK"}}))}));
    let mut document = read_json(&experiment);
    document["experiment"]["exploration"] = json!({"strategy":"fuzz","duration_s":10,"max_execs":10,"seed":5});
    fs::write(&experiment, document.to_string()).unwrap();
    let text = stderr(call("run", &experiment, None), 0);
    assert!(text.contains(r#""title":"{{file|edge_cases}}""#), "{text}");
    let bodies = bodies.lock().unwrap().clone();
    let titles: Vec<&Value> = bodies.iter().map(|body| &body["title"]).collect();
    assert!(titles.contains(&&json!("a\u{0}b")) && titles.contains(&&json!("'")), "{bodies:?}");
    let counts: Vec<&str> = bodies.iter().filter_map(|body| body["count"].as_str()).collect();
    assert!(!counts.is_empty() && counts.iter().all(|count| count.bytes().all(|byte| byte.is_ascii_digit())), "{bodies:?}");
}

#[test]
fn body_mutator_breaks_the_serialized_json_and_judges_the_answer() {
    let workspace = Workspace::new();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = seen.clone();
    let service = Service::start(move |request| {
        captured.lock().unwrap().push((request.raw_body.clone(), request.content_type.clone()));
        let status = if request.raw_body.contains(&b'\\') {
            500
        } else if request.body.is_object() {
            200
        } else {
            400
        };
        Some(Reply::json(status, json!({})))
    });
    let experiment = workspace.prepare(&service, 10, json!([{
        "id":"preview", "protocol":"http", "operation_id":"preview", "print": true,
        "cases":{"mutators":[{"use":"body", "mode":"alpha", "edits":{"max":3}}]},
        "oracles":[{"id":"accepted", "use":"assert", "select":"response.status", "expect":{"equals":200}}]
    }]), json!({"/preview":operation("post", "preview", json!({"200":{"description":"OK"}}))}));
    let mut document = read_json(&experiment);
    document["experiment"]["exploration"] = json!({"strategy":"fuzz","duration_s":10,"max_execs":80,"seed":9});
    fs::write(&experiment, document.to_string()).unwrap();
    stderr(call("validate", &experiment, None), 0);
    let text = stderr(call("run", &experiment, None), 1);

    assert!(text.contains("body: random edits (alpha, 1 to 3 per case: insert, delete, replace, duplicate)"), "{text}");
    let requests = seen.lock().unwrap().clone();
    let baseline = br#"{"title":"baseline"}"#.to_vec();
    assert_eq!(requests[0].0, baseline);
    let edited: Vec<&Vec<u8>> = requests.iter().skip(1).map(|(body, _)| body).filter(|body| **body != baseline).collect();
    assert!(edited.len() > 40, "{}", edited.len());
    assert!(edited.iter().filter(|body| serde_json::from_slice::<Value>(body).is_err()).count() > 20);
    assert!(requests.iter().all(|(_, content_type)| content_type.as_deref() == Some("application/json")));
    assert!(text.contains("rule body:handled: fail") && text.contains("observed \"HTTP 500\""), "{text}");
    assert!(!text.contains("rule accepted: fail"), "{text}");
    let crashes: Vec<PathBuf> = fs::read_dir(workspace.0.join("artifacts/crashes")).unwrap().map(|entry| entry.unwrap().path()).collect();
    assert!(!crashes.is_empty());
    let before = seen.lock().unwrap().len();
    stderr(call("replay", &experiment, Some(&crashes[0])), 1);
    let requests = seen.lock().unwrap().clone();
    assert!(requests[before..].iter().any(|(body, _)| body.contains(&b'\\')), "{:?}", &requests[before..]);

    document["experiment"]["exploration"] = json!({"strategy":"enumerate"});
    fs::write(&experiment, document.to_string()).unwrap();
    assert!(stderr(call("validate", &experiment, None), 2).contains("requires strategy: fuzz"));
}

#[test]
fn random_path_values_respect_max_path_chars() {
    let workspace = Workspace::new();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = seen.clone();
    let service = Service::start(move |request| {
        captured.lock().unwrap().push(request.path);
        Some(Reply::json(200, json!({})))
    });
    let experiment = workspace.prepare(&service, 10, json!([{
        "id":"item", "protocol":"http", "operation_id":"getItem",
        "bind":{"path.id":"abc"},
        "cases":{"mutators":[{"use":"http", "fields":["path.id"], "mode":"alphanum", "length":{"reference":6,"max":20}, "values":["abcdef"]}]}
    }]), items_operation());
    let mut document = read_json(&experiment);
    document["experiment"]["adapters"]["http"]["max_path_chars"] = json!(8);
    document["experiment"]["exploration"] = json!({"strategy":"fuzz","duration_s":10,"max_execs":80,"seed":2});
    fs::write(&experiment, document.to_string()).unwrap();
    stderr(call("run", &experiment, None), 0);
    let decode = |segment: &str| {
        let bytes = segment.as_bytes();
        let mut out = Vec::new();
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'%' && index + 2 < bytes.len() {
                out.push(u8::from_str_radix(&segment[index + 1..index + 3], 16).unwrap());
                index += 3;
            } else {
                out.push(bytes[index]);
                index += 1;
            }
        }
        String::from_utf8_lossy(&out).chars().count()
    };
    let paths = seen.lock().unwrap().clone();
    let lengths: Vec<usize> = paths.iter().filter_map(|path| path.strip_prefix("/items/")).map(decode).collect();
    assert!(lengths.len() > 40 && lengths.iter().all(|length| *length <= 8), "{lengths:?}");
    assert!(lengths.iter().any(|length| *length != 3 && *length != 6), "random cases changed the value: {lengths:?}");

    document["experiment"]["adapters"]["http"]["max_path_chars"] = json!(0);
    fs::write(&experiment, document.to_string()).unwrap();
    assert!(stderr(call("validate", &experiment, None), 2).contains("max_path_chars must be between 1 and 65534"));
}

#[test]
fn a_max_cases_cut_is_reported_even_when_the_random_phase_follows() {
    let workspace = Workspace::new();
    let service = Service::start(move |_| Some(Reply::json(200, json!({"ok": true}))));
    let experiment = workspace.prepare(&service, 3, json!([{
        "id":"preview", "protocol":"http", "operation_id":"preview",
        "cases":{"mutators":[{"use":"json", "fields":["title"], "mode":"edge_cases"}]}
    }]), json!({"/preview":operation("post", "preview", json!({"200":{"description":"OK"}}))}));
    let mut document = read_json(&experiment);
    document["experiment"]["exploration"] = json!({"strategy":"fuzz","duration_s":10,"max_execs":5,"seed":1});
    fs::write(&experiment, document.to_string()).unwrap();
    let text = stderr(call("run", &experiment, None), 0);
    assert!(
        text.contains("Enumeration cases: 2 of 5 (max_cases reached: 3 enumerated cases did not run; raise max_cases)"),
        "{text}"
    );
    assert!(text.contains("Stop reason: MaxExecsReached"), "{text}");

    document["experiment"]["max_cases"] = json!(20);
    fs::write(&experiment, document.to_string()).unwrap();
    let text = stderr(call("run", &experiment, None), 0);
    assert!(text.contains("Enumeration cases: 5\n"), "{text}");
}

#[test]
fn a_host_outside_loopback_needs_remote_and_target_stays_local() {
    let workspace = Workspace::new();
    let service = Service::start(move |_| Some(Reply::json(200, json!({}))));
    let experiment = workspace.prepare(&service, 1, json!([{
        "id": "item", "protocol": "http", "operation_id": "getItem", "bind": {"path.id": "abc"}
    }]), items_operation());
    let port = service.origin().rsplit(':').next().unwrap().to_owned();
    let set_http = |base_url: String, remote: Option<bool>, target: bool| {
        let mut document = read_json(&experiment);
        document["experiment"]["adapters"]["http"]["base_url"] = json!(base_url);
        if let Some(remote) = remote {
            document["experiment"]["adapters"]["http"]["remote"] = json!(remote);
        }
        if target {
            document["experiment"]["target"] = json!({"command": ["/bin/true"], "ready": {"path": "/"}});
        }
        fs::write(&experiment, document.to_string()).unwrap();
    };

    set_http(format!("http://localhost:{port}"), None, false);
    let refused = stderr(call("validate", &experiment, None), 2);
    assert!(refused.contains("set protocols.http.remote: true"), "{refused}");

    set_http(format!("http://localhost:{port}"), Some(true), false);
    stderr(call("validate", &experiment, None), 0);
    let text = stderr(call("run", &experiment, None), 0);
    assert!(text.contains("Findings: 0"), "{text}");

    set_http("http://10.0.0.5:8080".into(), Some(true), true);
    let local = stderr(call("validate", &experiment, None), 2);
    assert!(local.contains("target starts a local process; base_url must be a loopback address"), "{local}");
}

const HTTPS_APP: &str = r##"
import http.server, ssl, sys
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", "2")
        self.end_headers()
        self.wfile.write(b"{}")
    def log_message(self, *args):
        pass
server = http.server.HTTPServer(("127.0.0.1", int(sys.argv[1])), Handler)
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain(sys.argv[2], sys.argv[3])
server.socket = context.wrap_socket(server.socket, server_side=True)
server.serve_forever()
"##;

#[test]
fn readiness_requires_an_explicit_path_and_uses_it_from_the_origin_root() {
    let workspace = Workspace::new();
    let port = target_port();
    let marker = workspace.0.join("ready-paths");
    let script = r#"
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer

class Ready(BaseHTTPRequestHandler):
    def do_GET(self):
        with open(sys.argv[2], 'a') as requests:
            requests.write(self.path + '\n')
        self.send_response(200)
        self.end_headers()
    def log_message(self, *_):
        pass

HTTPServer(('127.0.0.1', int(sys.argv[1])), Ready).serve_forever()
"#;
    workspace.write("openapi.json", &json!({"openapi":"3.1.0","paths":{}}));
    let mut document = json!({"version":1,"experiment":{
        "name":"ready","max_cases":1,
        "protocols":{"http":{"base_url":format!("http://127.0.0.1:{port}/api?base_marker=1#base_fragment"),"openapi":"openapi.json"}},
        "target":{"command":["python3","-I","-c",script,"${target.port}",marker]},
        "steps":[{"id":"local","protocol":"cli","command":["/bin/true"]}]
    }});
    for (ready, field) in [
        (None, "ready"),
        (Some(json!({})), "path"),
        (Some(json!({"timeout_ms":500})), "path"),
        (Some(json!({"path":"health?invalid_marker=1"})), "target.ready.path"),
    ] {
        if let Some(ready) = ready {
            document["experiment"]["target"]["ready"] = ready;
        }
        let path = workspace.write("experiment.json", &document);
        for command in ["validate", "run"] {
            let output = stderr(call(command, &path, None), 2);
            assert!(output.contains(field), "{output}");
            assert!(!output.contains("invalid_marker"), "{output}");
        }
        assert!(!marker.exists());
        assert!(!workspace.0.join(".nadir").exists());
    }
    for value in ["/health", "/api/health?explicit_marker=1", "/"] {
        document["experiment"]["target"]["ready"] = json!({"path":value});
        let path = workspace.write("experiment.json", &document);
        let output = stderr(call("run", &path, None), 0);
        assert!(output.contains(&format!("at http://127.0.0.1:{port}")), "{output}");
        for marker in ["base_marker", "base_fragment", "explicit_marker"] {
            assert!(!output.contains(marker), "{output}");
        }
    }
    assert_eq!(fs::read_to_string(&marker).unwrap(), "/health\n/api/health?explicit_marker=1\n/\n");
}

#[test]
fn output_status_filters_are_validated_before_execution() {
    let workspace = Workspace::new();
    let document = static_validation_fixture(&workspace);
    for status in [
        json!(null),
        json!("200"),
        json!(200.0),
        json!(99),
        json!(600),
        json!(65636),
        json!([]),
        json!([200, "201"]),
        json!([200, 600]),
    ] {
        let mut invalid = document.clone();
        invalid["experiment"]["steps"][0]["outputs"]["token"]["when_status"] = status;
        assert_static_rejection(
            &workspace,
            &invalid,
            &["step 'preview'", "outputs.token.when_status", "100 to 599"],
        );
    }

    let mut invalid = document.clone();
    invalid["experiment"]["steps"][1]["outputs"] =
        json!({"token":{"from":"process.stdout","when_status":200}});
    assert_static_rejection(
        &workspace,
        &invalid,
        &["step 'worker'", "outputs.token.when_status", "requires protocol: http"],
    );

    for (status, expected) in [
        (Some(json!(100)), Some(vec![100])),
        (Some(json!(599)), Some(vec![599])),
        (Some(json!([100, 599])), Some(vec![100, 599])),
        (None, None),
    ] {
        let mut valid = document.clone();
        if let Some(status) = status {
            valid["experiment"]["steps"][0]["outputs"]["token"]["when_status"] = status;
        }
        let path = workspace.write("experiment.json", &valid);
        let resolved = nadir::config::load_resolved(&path).unwrap();
        assert_eq!(resolved.experiment.steps[0].outputs[0].when_status, expected);
    }
}

#[test]
fn body_mutators_are_unique_per_step() {
    let workspace = Workspace::new();
    let document = static_validation_fixture(&workspace);
    fs::write(workspace.0.join("input.json"), b"{}").unwrap();
    fs::write(workspace.0.join("other.json"), b"{}").unwrap();

    let mut http = document.clone();
    http["experiment"]["steps"][0]["cases"]["mutators"] = json!([
        {"use":"body","byte_sizes":[1]},
        {"use":"http","fields":["method"],"mode":"methods"},
        {"use":"body","byte_sizes":[2]},
    ]);
    assert_static_rejection(
        &workspace,
        &http,
        &["step 'preview'", "at most one 'use: body'", "positions 1 and 3"],
    );

    let mut cli = document.clone();
    cli["experiment"]["steps"][1]["workdir"] = json!({"copy":["input.json","other.json"]});
    cli["experiment"]["steps"][1]["cases"]["mutators"] = json!([
        {"use":"body","file":"input.json","byte_sizes":[1]},
        {"use":"body","file":"other.json","byte_sizes":[2]},
    ]);
    assert_static_rejection(
        &workspace,
        &cli,
        &["step 'worker'", "at most one 'use: body'", "positions 1 and 2"],
    );

    cli["experiment"]["exploration"] = json!({"strategy":"fuzz","duration_s":1});
    cli["experiment"]["steps"][0]["cases"]["mutators"] =
        json!([{"use":"body","byte_sizes":[1],"mode":"alpha","edits":{"max":2}}]);
    cli["experiment"]["steps"][1]["cases"]["mutators"] =
        json!([{"use":"body","file":"input.json","byte_sizes":[1],"mode":"alpha","edits":{"max":2}}]);
    let path = workspace.write("experiment.json", &cli);
    stderr(call("validate", &path, None), 0);
}

#[test]
fn timeouts_require_positive_integers_and_keep_their_defaults() {
    let workspace = Workspace::new();
    let document = static_validation_fixture(&workspace);
    let timeouts = [
        ("/experiment/protocols/http", "protocols.http.timeout_ms"),
        ("/experiment/protocols/cli", "protocols.cli.timeout_ms"),
        ("/experiment/target/ready", "target.ready.timeout_ms"),
        ("/experiment/steps/1/service/ready", "service.ready.timeout_ms"),
    ];
    for (pointer, field) in timeouts {
        for value in [json!(0), json!(-1), json!(1.5), json!("1"), json!(null)] {
            let mut invalid = document.clone();
            let mut expected = vec![field];
            if value == 0 {
                expected.push("must be at least 1");
                if field == "service.ready.timeout_ms" {
                    expected.push("step 'worker'");
                }
            }
            invalid.pointer_mut(pointer).unwrap()["timeout_ms"] = value;
            assert_static_rejection(&workspace, &invalid, &expected);
        }
    }

    let mut explicit_minimum = document.clone();
    for (pointer, _) in timeouts {
        explicit_minimum.pointer_mut(pointer).unwrap()["timeout_ms"] = json!(1);
    }
    for (valid, expected) in [(document, [2000, 5000, 10000, 3000]), (explicit_minimum, [1; 4])] {
        let path = workspace.write("experiment.json", &valid);
        stderr(call("validate", &path, None), 0);
        let resolved = nadir::config::load_resolved(&path).unwrap();
        let experiment = &resolved.experiment;
        let service = experiment.steps[1].cli().unwrap().setup.service.as_ref().unwrap();
        assert_eq!(
            [
                experiment.protocols.http.as_ref().unwrap().timeout_ms,
                experiment.protocols.cli.as_ref().unwrap().timeout_ms,
                experiment.target.as_ref().unwrap().ready.timeout_ms,
                service.ready_timeout.as_millis() as u64,
            ],
            expected,
        );
    }
}

fn static_validation_fixture(workspace: &Workspace) -> Value {
    workspace.write("openapi.json", &json!({"openapi":"3.1.0","paths":preview_operation()}));
    json!({"version":1,"experiment":{
        "name":"static-validation","max_cases":3,
        "protocols":{"http":{"base_url":"http://127.0.0.1:9","openapi":"openapi.json"},"cli":{}},
        "target":{
            "command":["/bin/sh","-c","touch target-started"],
            "ready":{"path":"/health"}
        },
        "steps":[
            {"id":"preview","protocol":"http","operation_id":"preview","body_example":{"token":"x"},
             "outputs":{"token":{"from":"response.body.token"}}},
            {"id":"worker","protocol":"cli","command":["/bin/true"],
             "service":{"ready":{"url":"http://127.0.0.1:9/health"}}}
        ]
    }})
}

fn assert_static_rejection(workspace: &Workspace, document: &Value, expected: &[&str]) {
    let path = workspace.write("experiment.json", document);
    for command in ["validate", "run"] {
        let output = stderr(call(command, &path, None), 2);
        for fragment in expected {
            assert!(output.contains(fragment), "missing {fragment:?}: {output}");
        }
    }
    assert!(!workspace.0.join("target-started").exists());
    assert!(!workspace.0.join(".nadir").exists());
    assert!(!workspace.0.join("artifacts").exists());
}

#[test]
fn environment_defaults_belong_to_the_reference() {
    let workspace = Workspace::new();
    let name = "NADIR_TEST_PER_REFERENCE_DEFAULT";
    let step = |id: &str, expression: String, expected: &str| {
        json!({
            "id":id,"protocol":"cli","command":["/bin/sh","-c","printf %s \"$CHOICE\""],
            "env":{"CHOICE":expression},
            "oracles":[{"id":"expected","use":"assert","select":"process.stdout","expect":{"equals":expected}}]
        })
    };
    let document = |steps| json!({"version":1,"experiment":{
        "name":"env-defaults","max_cases":1,"protocols":{},"steps":steps
    }});
    for configured in [None, Some(""), Some("configured")] {
        let expected = configured.filter(|value| !value.is_empty());
        let path = workspace.write("experiment.json", &document(vec![
            step("first", format!("${{env.{name}:-first-value}}"), expected.unwrap_or("first-value")),
            step("second", format!("${{env.{name}:-second-value}}"), expected.unwrap_or("second-value")),
        ]));
        let mut command = Command::new(env!("CARGO_BIN_EXE_nadir"));
        command.arg("run").arg(&path).env_remove(name);
        if let Some(value) = configured {
            command.env(name, value);
        }
        let output = stderr(command.output().unwrap(), 0);
        let run = read_json(&record_path(&output, "Run record: "));
        assert_eq!(run["status"], "passed");
    }

    let mut hidden = document(vec![
        step("first", format!("${{env.{name}:-first-value}}"), "other"),
        step("second", format!("${{env.{name}:-second-value}}"), "other"),
    ]);
    hidden["experiment"]["hidden"] = json!([name]);
    let path = workspace.write("hidden.json", &hidden);
    let output = stderr(Command::new(env!("CARGO_BIN_EXE_nadir"))
        .arg("run").arg(&path).env_remove(name).output().unwrap(), 1);
    let saved = fs::read_to_string(record_path(&output, "Run record: ")).unwrap();
    for evidence in [&output, &saved] {
        assert!(evidence.contains("[hidden]"));
        assert!(!evidence.contains("first-value") && !evidence.contains("second-value"));
    }

    let workspace = Workspace::new();
    let path = workspace.write("experiment.json", &document(vec![
        step("first", format!("${{env.{name}:-first-value}}"), "first-value"),
        step("second", format!("${{env.{name}}}"), ""),
    ]));
    for args in [&["validate", "--runtime"][..], &["run"][..]] {
        let output = stderr(Command::new(env!("CARGO_BIN_EXE_nadir"))
            .args(args).arg(&path).env_remove(name).output().unwrap(), 2);
        assert!(output.contains("step 'second'") && output.contains(name), "{output}");
    }
    assert!(!workspace.0.join(".nadir").exists());
}

#[test]
fn runtime_checks_copy_overrides_before_sending_any_request() {
    let workspace = Workspace::new();
    let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let requests = observed.clone();
    let service = Service::start(move |request| {
        let header = request.headers.iter().find(|(name, _)| name.eq_ignore_ascii_case("X-Probe")).unwrap();
        requests.lock().unwrap().push((request.path, header.1.clone()));
        Some(Reply::empty(200))
    });
    let path = workspace.prepare(&service, 1, json!([{
        "id":"parallel","protocol":"http","operation_id":"getItem",
        "bind":{"path.id":"base","header.X-Probe":"${env.NADIR_TEST_UNUSED_OVERRIDE_BASE}"},
        "concurrent":{"variants":[
            {"path.id":"first","header.x-probe":"first-value"},
            {"path.id":"${env.NADIR_TEST_REQUIRED_COPY}","header.x-probe":"second-value"}
        ]}
    }]), items_operation());
    let execute = |args: &[&str], code| {
        stderr(Command::new(env!("CARGO_BIN_EXE_nadir"))
            .args(args).arg(&path)
            .env_remove("NADIR_TEST_REQUIRED_COPY")
            .env_remove("NADIR_TEST_UNUSED_OVERRIDE_BASE")
            .output().unwrap(), code)
    };
    for args in [&["validate", "--runtime"][..], &["run"][..]] {
        let output = execute(args, 2);
        for fragment in ["step 'parallel'", "concurrent copy 2", "NADIR_TEST_REQUIRED_COPY"] {
            assert!(output.contains(fragment), "{output}");
        }
    }
    assert!(observed.lock().unwrap().is_empty());
    assert!(!workspace.0.join(".nadir").exists());

    let mut document = read_json(&path);
    document["experiment"]["steps"][0]["concurrent"]["variants"][1]["path.id"] =
        json!("${env.NADIR_TEST_REQUIRED_COPY:-second}");
    fs::write(&path, document.to_string()).unwrap();
    execute(&["validate", "--runtime"], 0);
    execute(&["run"], 0);
    let mut observed = observed.lock().unwrap().clone();
    observed.sort_unstable();
    assert_eq!(observed, [
        ("/items/first".into(), "first-value".into()),
        ("/items/second".into(), "second-value".into()),
    ]);
}

#[test]
fn workdir_destination_collisions_are_rejected_for_target_and_cli() {
    let workspace = Workspace::new();
    let document = static_validation_fixture(&workspace);
    fs::write(workspace.0.join("first.txt"), "first").unwrap();
    fs::write(workspace.0.join("second.txt"), "second").unwrap();
    for (first, second, error) in [
        ("data", "data", "refer to the same file"),
        ("./nested//data", "nested/data", "refer to the same file"),
        ("data", "data/child", "cannot contain destination"),
        ("data/child", "data", "cannot contain destination"),
    ] {
        let workdir = json!({"copy":[
            {"from":"first.txt","to":first},
            {"from":"second.txt","to":second}
        ]});
        let mut target = document.clone();
        target["experiment"]["target"]["workdir"] = workdir.clone();
        assert_static_rejection(&workspace, &target, &["target.workdir.copy", error, first, second]);
        let mut cli = document.clone();
        cli["experiment"]["steps"][1]["workdir"] = workdir;
        assert_static_rejection(&workspace, &cli, &["step 'worker'", "workdir.copy", error, first, second]);
    }
    let mut valid = document;
    valid["experiment"]["target"]["workdir"] = json!({"copy":[
        {"from":"first.txt","to":"data/a"},
        {"from":"second.txt","to":"data/b"}
    ]});
    let path = workspace.write("valid.json", &valid);
    stderr(call("validate", &path, None), 0);
}

#[test]
fn url_diagnostics_omit_credential_and_location_markers() {
    let workspace = Workspace::new();
    let fixture = RawOrigin("http://127.0.0.1:9");
    let path = workspace.prepare(&fixture, 1, json!([{
        "id":"local","protocol":"cli","command":["/bin/true"]
    }]), json!({}));
    let mut doc = read_json(&path);
    let secret_url = "https://synthetic-user:synthetic-password@127.0.0.1:9/synthetic-path?synthetic-query#synthetic-fragment";
    for (base_url, service_url) in [(secret_url, None), ("https://127.0.0.1:9", Some(secret_url))] {
        doc["experiment"]["adapters"]["http"]["base_url"] = json!(base_url);
        if let Some(url) = service_url {
            doc["experiment"]["steps"][0]["service"] = json!({"ready":{"url":url}});
        }
        let path = workspace.write("invalid.json", &doc);
        let output = stderr(call("validate", &path, None), 2);
        assert!(output.contains("credentials in URLs are not allowed"), "{output}");
        assert!(!output.contains("synthetic-"), "{output}");
    }
    for invalid in ["ftp://127.0.0.1/synthetic-path?synthetic-query", "invalid synthetic-url"] {
        doc["experiment"]["adapters"]["http"]["base_url"] = json!(invalid);
        let path = workspace.write("invalid.json", &doc);
        let output = stderr(call("validate", &path, None), 2);
        assert!(output.contains("protocols.http.base_url"), "{output}");
        assert!(!output.contains("synthetic-"), "{output}");
    }
    doc["experiment"]["steps"][0].as_object_mut().unwrap().remove("service");
    doc["experiment"]["adapters"]["http"]["base_url"] = json!("https://127.0.0.1:9/synthetic-path?synthetic-query#synthetic-fragment");
    doc["experiment"]["adapters"]["http"]["tls_skip_verify"] = json!(true);
    let path = workspace.write("tls.json", &doc);
    let output = stderr(Command::new(env!("CARGO_BIN_EXE_nadir"))
        .args(["validate", "--runtime"]).arg(&path).output().unwrap(), 0);
    assert!(output.contains("warning: TLS verification is off for https://127.0.0.1:9"), "{output}");
    assert!(!output.contains("synthetic-"), "{output}");
}

fn tls_fixture(name: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tls").join(name).display().to_string()
}

fn https_experiment(workspace: &Workspace, port: u16, http: Value, target: bool) -> PathBuf {
    fs::write(workspace.0.join("https.py"), HTTPS_APP).unwrap();
    workspace.write("openapi.yaml", &json!({"openapi": "3.1.0", "paths": items_operation()}));
    let mut experiment = json!({
        "version": 1,
        "experiment": {
            "name": "https", "max_cases": 1,
            "protocols": {"http": http},
            "steps": [{"id": "item", "protocol": "http", "operation_id": "getItem", "bind": {"path.id": "abc"}}]
        }
    });
    experiment["experiment"]["protocols"]["http"]["base_url"] = json!(format!("https://127.0.0.1:{port}"));
    experiment["experiment"]["protocols"]["http"]["openapi"] = json!("openapi.yaml");
    if target {
        experiment["experiment"]["target"] = json!({
            "command": ["/usr/bin/env", "python3", "-I", "https.py", "${target.port}", tls_fixture("server.pem"), tls_fixture("server.key")],
            "ready": {"path": "/items/abc"}
        });
    }
    workspace.write("experiment.yaml", &experiment)
}

#[test]
fn service_readiness_reports_last_failure_and_replays_it() {
    let workspace = Workspace::new();
    let unavailable = Service::start(|_| Some(Reply::empty(503)));
    let slow = Service::start(|_| {
        let mut reply = Reply::empty(200);
        reply.delay_before_headers = Duration::from_millis(500);
        Some(reply)
    });
    let unused = TcpListener::bind("127.0.0.1:0").unwrap();
    let refused = format!("http://{}", unused.local_addr().unwrap());
    drop(unused);

    let experiment = |origin: &str, timeout_ms| {
        workspace.write("service.json", &json!({"version":1,"experiment":{
            "name":"readiness-diagnostics","max_cases":1,"protocols":{},
            "steps":[{
                "id":"serve","protocol":"cli","command":["/bin/sleep","10"],
                "service":{"ready":{
                    "url":format!("{origin}/private-path?query=private-marker"),
                    "timeout_ms":timeout_ms
                }}
            }]
        }}))
    };
    for (origin, message, failure) in [
        (&unavailable.origin, "HTTP 503", json!({"kind":"http_status","status":503})),
        (&refused, "connection_failed", json!({"kind":"transport","reason":"connection_failed"})),
        (&slow.origin, "timeout", json!({"kind":"transport","reason":"timeout"})),
    ] {
        let path = experiment(origin, 250);
        let output = stderr(call("run", &path, None), 2);
        let diagnostic = format!("step serve: last readiness probe: {message}");
        assert!(output.contains(&diagnostic), "{output}");
        assert!(!output.contains("private-"), "{output}");
        let run_file = record_path(&output, "Run record: ");
        let case_file = run_file.with_file_name("cases").join("0000.json");
        let saved = read_json(&case_file);
        assert_eq!(saved["step_results"][0]["readiness_failure"], failure);
        if origin == &unavailable.origin {
            let replay = stderr(call("replay", &path, Some(&case_file)), 2);
            assert!(replay.contains(&diagnostic), "{replay}");
            assert!(!replay.contains("private-"), "{replay}");
        }
    }

    let mut first_request = true;
    let recovers = Service::start(move |_| {
        let status = if first_request { 503 } else { 204 };
        first_request = false;
        Some(Reply::empty(status))
    });
    let path = experiment(&recovers.origin, 1500);
    let output = stderr(call("run", &path, None), 0);
    assert!(!output.contains("last readiness probe"), "{output}");
    let run_file = record_path(&output, "Run record: ");
    let run = read_json(&run_file);
    assert!(run["baseline_case"]["step_results"][0].get("readiness_failure").is_none());
}

#[test]
fn target_readiness_reports_tls_failure_without_the_probe_url() {
    let workspace = Workspace::new();
    let port = target_port();
    let experiment = https_experiment(&workspace, port, json!({}), true);
    let mut config = read_json(&experiment);
    config["experiment"]["target"]["ready"] =
        json!({"path":"/private-path?query=private-marker","timeout_ms":1000});
    let path = workspace.write("experiment.yaml", &config);
    let output = stderr(call("run", &path, None), 2);
    assert!(output.contains("target not ready"), "{output}");
    assert!(output.contains("last readiness probe: tls_failed"), "{output}");
    assert!(!output.contains("private-"), "{output}");
    assert_eq!(fs::read_dir(workspace.0.join(".nadir/runs")).unwrap().count(), 0);
}

#[test]
fn https_targets_and_services_are_reached_when_verification_is_skipped() {
    let workspace = Workspace::new();
    let port = target_port();
    let experiment = https_experiment(&workspace, port, json!({"tls_skip_verify": true}), true);
    stderr(call("validate", &experiment, None), 0);
    let text = stderr(call("run", &experiment, None), 0);
    assert!(text.contains(&format!("warning: TLS verification is off for https://127.0.0.1:{port}")), "{text}");
    assert!(text.contains("Findings: 0"), "{text}");

    let mut server = Command::new("python3")
        .args(["-I", workspace.0.join("https.py").to_str().unwrap(), &port.to_string(), &tls_fixture("server.pem"), &tls_fixture("server.key")])
        .spawn()
        .unwrap();
    for _ in 0..100 {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let verified = https_experiment(&workspace, port, json!({}), false);
    let refused = stderr(call("run", &verified, None), 2);
    assert!(refused.contains("Stop reason: BaselineIncomplete"), "{refused}");
    assert!(refused.contains("tls_failed"), "{refused}");
    let skipped = https_experiment(&workspace, port, json!({"tls_skip_verify": true}), false);
    assert!(stderr(call("run", &skipped, None), 0).contains("Findings: 0"));
    server.kill().unwrap();
    server.wait().unwrap();

    let service = workspace.write("service.yaml", &json!({
        "version": 1,
        "experiment": {
            "name": "https-service", "max_cases": 1, "protocols": {},
            "steps": [{
                "id": "serve", "protocol": "cli",
                "command": ["/usr/bin/env", "python3", "-I", "https.py", port.to_string(), tls_fixture("server.pem"), tls_fixture("server.key")],
                "env": {"PATH": "/usr/bin:/bin"},
                "service": {"ready": {"url": format!("https://127.0.0.1:{port}/"), "tls_skip_verify": true, "timeout_ms": 5000}},
                "oracles": [{"id": "ready", "use": "assert", "select": "process.ready", "expect": {"equals": true}}]
            }]
        }
    }));
    let text = stderr(call("run", &service, None), 0);
    assert!(text.contains("Findings: 0"), "{text}");

    let plain = workspace.write("plain.yaml", &json!({
        "version": 1,
        "experiment": {
            "name": "plain", "max_cases": 1,
            "protocols": {"http": {"base_url": "http://127.0.0.1:8080", "openapi": "openapi.yaml", "tls_skip_verify": true}},
            "steps": [{"id": "item", "protocol": "http", "operation_id": "getItem", "bind": {"path.id": "abc"}}]
        }
    }));
    assert!(stderr(call("validate", &plain, None), 2).contains("tls_skip_verify only applies to an https base_url"));
}

fn records_operations() -> Value {
    json!({"/records": {
        "post": {
            "operationId": "createRecord",
            "requestBody": {"content": {"application/json": {"schema": {
                "type": "object", "properties": {"title": {"type": "string"}}
            }}}},
            "responses": {"200": {"description": "OK"}, "405": {"description": "Method"}, "415": {"description": "Type"}}
        },
        "get": {"operationId": "listRecords", "responses": {"200": {"description": "OK"}}}
    }})
}

#[test]
fn methods_content_type_and_exact_body_sizes_are_enumerated_cases() {
    let workspace = Workspace::new();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = seen.clone();
    let service = Service::start(move |request| {
        let status = if request.method == "PUT" {
            500
        } else if request.method != "POST" {
            405
        } else if request.content_type.as_deref() != Some("application/json") {
            415
        } else {
            200
        };
        captured.lock().unwrap().push((request.method, request.content_type, request.content_type_count, request.raw_body.len()));
        Some(Reply::json(status, json!({})))
    });
    let experiment = workspace.prepare(&service, 20, json!([{
        "id": "create", "protocol": "http", "operation_id": "createRecord", "print": true,
        "body_example": {"title": "x"},
        "cases": {"mutators": [
            {"use": "http", "fields": ["method"], "mode": "methods"},
            {"use": "http", "fields": ["header.Content-Type"], "mode": "absent"},
            {"use": "http", "fields": ["header.Content-Type"], "values": ["text/plain"]},
            {"use": "body", "byte_sizes": [0, 100, 101]}
        ]},
        "oracles": [{"id": "status", "use": "assert", "select": "response.status", "expect": {"one_of": [200, 405, 415]}}]
    }]), records_operations());
    stderr(call("validate", &experiment, None), 0);
    let text = stderr(call("run", &experiment, None), 1);
    assert!(text.contains("{{methods}} /records"), "{text}");
    assert!(text.contains("body: sizes 0, 100, 101 bytes"), "{text}");
    assert!(text.contains(r#"status · create · method = "PUT"   (was: "POST") · HTTP 500"#), "{text}");

    let requests = seen.lock().unwrap().clone();
    let methods: std::collections::BTreeSet<&str> = requests.iter().map(|(method, ..)| method.as_str()).collect();
    assert_eq!(methods.into_iter().collect::<Vec<_>>(), ["DELETE", "HEAD", "OPTIONS", "PATCH", "POST", "PUT"]);
    assert!(requests.iter().any(|(method, content_type, count, _)| method == "POST" && content_type.is_none() && *count == 0), "{requests:?}");
    assert!(requests.iter().any(|(_, content_type, count, _)| content_type.as_deref() == Some("text/plain") && *count == 1), "{requests:?}");
    assert!(requests.iter().all(|(_, _, count, _)| *count <= 1), "{requests:?}");
    for size in [0, 100, 101] {
        assert!(requests.iter().any(|(method, _, _, length)| method == "POST" && *length == size), "{size}: {requests:?}");
    }

    let crashes: Vec<PathBuf> = fs::read_dir(workspace.0.join("artifacts/crashes")).unwrap().map(|entry| entry.unwrap().path()).collect();
    assert_eq!(crashes.len(), 1, "{crashes:?}");
    assert!(stderr(call("replay", &experiment, Some(&crashes[0])), 1).contains(r#"change: method = "PUT"   (was: "POST")"#));

    let empty = workspace.prepare(&service, 5, json!([{
        "id": "create", "protocol": "http", "operation_id": "createRecord",
        "cases": {"mutators": [{"use": "body", "byte_sizes": [64]}]}
    }]), records_operations());
    seen.lock().unwrap().clear();
    stderr(call("run", &empty, None), 0);
    assert!(seen.lock().unwrap().iter().any(|(_, _, _, length)| *length == 64), "an empty example body still gets its size");

    for mutator in [
        json!({"use": "http", "fields": ["method"], "values": ["PATCH"]}),
        json!({"use": "http", "fields": ["method"], "mode": "values", "values": ["PATCH"]}),
    ] {
        let listed = workspace.prepare(&service, 5, json!([{
            "id": "create", "protocol": "http", "operation_id": "createRecord", "body_example": {"title": "x"},
            "cases": {"mutators": [mutator]}
        }]), records_operations());
        seen.lock().unwrap().clear();
        stderr(call("run", &listed, None), 0);
        let methods: Vec<String> = seen.lock().unwrap().iter().map(|(method, ..)| method.clone()).collect();
        assert_eq!(methods, ["POST", "PATCH"], "only the listed methods, without edge cases");
    }
}

#[test]
fn http_method_and_byte_size_options_are_checked() {
    let workspace = Workspace::new();
    let service = Service::start(move |_| Some(Reply::json(200, json!({}))));
    let check = |mutator: Value, expected: &str| {
        let experiment = workspace.prepare(&service, 5, json!([{
            "id": "create", "protocol": "http", "operation_id": "createRecord", "body_example": {"title": "x"},
            "cases": {"mutators": [mutator]}
        }]), records_operations());
        let output = stderr(call("validate", &experiment, None), 2);
        assert!(output.contains(expected), "{expected}: {output}");
    };
    check(json!({"use": "http", "fields": ["method"], "mode": "raw"}), "the http field method takes mode: methods or values");
    check(json!({"use": "http", "fields": ["method"]}), "the http field method takes mode: methods or values");
    check(json!({"use": "http", "fields": ["method"], "mode": "values"}), "the http field method takes mode: methods or values");
    check(json!({"use": "http", "fields": ["method"], "values": ["TRACE"]}), "malformed methods belong to use: malform");
    check(json!({"use": "http", "fields": ["method", "header.X"], "mode": "methods"}), "the http field method goes in a mutator of its own");
    check(json!({"use": "http", "fields": ["header.X"], "mode": "methods"}), "mode: methods only applies to the http field method");
    check(json!({"use": "body", "byte_sizes": []}), "byte_sizes must list at least one size");
    check(json!({"use": "body", "byte_sizes": [10, 10]}), "byte_sizes lists a size twice");
    check(json!({"use": "body", "byte_sizes": [67108865]}), "over the limit");
    check(json!({"use": "json", "fields": ["title"], "byte_sizes": [10]}), "byte_sizes is an option of use: body");
}

#[test]
fn a_mutator_expectation_judges_only_its_own_http_cases() {
    let workspace = Workspace::new();
    let service = Service::start(move |request| {
        let status = if request.method == "PUT" {
            500
        } else if request.method != "POST" {
            405
        } else if request.content_type.as_deref() != Some("application/json") {
            415
        } else if request.raw_body.len() > 100 {
            413
        } else if request.raw_body.is_empty() || request.body.get("title") == Some(&json!("x")) {
            200
        } else {
            400
        };
        Some(Reply::json(status, json!({})))
    });
    let experiment = workspace.prepare(&service, 80, json!([{
        "id": "create", "protocol": "http", "operation_id": "createRecord", "print": true,
        "body_example": {"title": "x"},
        "cases": {"mutators": [
            {"use": "http", "fields": ["method"], "mode": "methods", "expect": {"select": "response.status", "equals": 405}},
            {"use": "http", "fields": ["header.Content-Type"], "mode": "absent", "expect": {"select": "response.status", "equals": 415}},
            {"use": "body", "byte_sizes": [0, 101], "expect": "refuses"},
            {"use": "json", "fields": ["title"], "expect": "refuses"}
        ]},
        "oracles": [{"id": "base-ok", "use": "assert", "select": "response.status", "expect": {"equals": 200}}]
    }]), records_operations());
    stderr(call("validate", &experiment, None), 0);
    let text = stderr(call("run", &experiment, None), 1);

    assert!(text.contains(r#"http:expect · create · method = "PUT"   (was: "POST") · HTTP 500"#), "{text}");
    assert!(text.contains("http:refuses · create · body size 0 · HTTP 200"), "{text}");
    assert!(!text.contains("body size 101 ·") && !text.contains("title ="), "{text}");
    assert!(text.contains("expected a refusal: an HTTP 4xx"), "{text}");
    assert!(!text.contains("rule base-ok: fail"), "{text}");
    assert!(text.contains("Findings: 2"), "{text}");

    let crashes: Vec<PathBuf> = fs::read_dir(workspace.0.join("artifacts/crashes")).unwrap().map(|entry| entry.unwrap().path()).collect();
    assert_eq!(crashes.len(), 2, "{crashes:?}");
    let method = crashes.iter().find(|crash| read_json(crash).to_string().contains("http:expect")).expect("an http:expect crash");
    assert!(stderr(call("replay", &experiment, Some(method)), 1).contains(r#"change: method = "PUT"   (was: "POST")"#));
}

#[test]
fn http_mutator_expectations_are_checked() {
    let workspace = Workspace::new();
    let service = Service::start(move |_| Some(Reply::json(200, json!({}))));
    let prepare = |mutators: Value| workspace.prepare(&service, 5, json!([{
        "id": "create", "protocol": "http", "operation_id": "createRecord", "body_example": {"title": "x"},
        "cases": {"mutators": mutators}
    }]), records_operations());
    let header = |expect: Value| json!({"use": "http", "fields": ["header.X"], "values": ["a"], "expect": expect});
    let cases = [
        (json!([header(json!({"select": "process.exit_code", "equals": 1}))]), "incompatible with protocol 'http'"),
        (json!([header(json!({"select": "response.status", "equals": "${steps.later.outputs.status}"}))]),
            "unknown step 'later'"),
        (json!([{"use": "json", "fields": ["title"], "mode": "values"}]), "json mode: values needs a non-empty values list"),
        (json!([{"use": "headers", "fields": ["X"], "values": ["a"], "expect": "refuses"}]), "expect is an option of use: json, http and body"),
        (json!([{"use": "json", "keys": ["title"], "rename_to": ["t"], "expect": "refuses"}]), "use expect_status for key renames"),
    ];
    for (mutators, expected) in cases {
        let output = stderr(call("validate", &prepare(mutators), None), 2);
        assert!(output.contains(expected), "{expected}: {output}");
    }
    stderr(call("validate", &prepare(json!([header(json!("refuses")), header(json!("refuses"))])), None), 0);
}

#[test]
fn each_mutator_expect_judges_only_the_cases_of_its_mutator() {
    let workspace = Workspace::new();
    let titles = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = titles.clone();
    let service = Service::start(move |request| {
        let title = request.body.get("title").and_then(Value::as_str).unwrap_or_default().to_owned();
        seen.lock().unwrap().push(title.clone());
        let status = if title.starts_with("bad") { 400 } else { 200 };
        Some(Reply::json(status, json!({"title": title})))
    });
    let prepare = |refused: &str| workspace.prepare(&service, 10, json!([{
        "id": "create", "protocol": "http", "operation_id": "createRecord", "body_example": {"title": "base"},
        "cases": {"mutators": [
            {"use": "json", "fields": ["title"], "mode": "values", "values": ["ok-1", "ok-2"], "expect": {"select": "response.status", "equals": 200}},
            {"use": "json", "fields": ["title"], "mode": "values", "values": [refused], "expect": "refuses"},
            {"use": "json", "fields": ["title"], "mode": "edge_cases"}
        ]}
    }]), records_operations());
    stderr(call("run", &prepare("bad-1"), None), 0);
    let sent = titles.lock().unwrap().clone();
    for title in ["base", "ok-1", "ok-2", "bad-1"] {
        assert_eq!(sent.iter().filter(|seen| *seen == title).count(), 1, "{title}: {sent:?}");
    }
    assert!(sent.len() > 4, "the edge cases ran too, judged by no expect: {sent:?}");
    let text = stderr(call("run", &prepare("ok-3"), None), 1);
    assert!(text.contains("http:refuses"), "{text}");
    assert!(!text.contains("http:expect"), "the 200 list and the edge cases still pass: {text}");
}

#[test]
fn a_mutator_expect_compares_with_an_earlier_output() {
    let workspace = Workspace::new();
    let service = Service::start(move |request| {
        let title = request.body.get("title").and_then(Value::as_str).unwrap_or_default().to_owned();
        Some(Reply::json(200, json!({"title": title})))
    });
    let prepare = |expect: Value| workspace.prepare(&service, 5, json!([
        {"id": "first", "protocol": "http", "operation_id": "createRecord", "body_example": {"title": "seed"},
         "outputs": {"title": {"from": "response.body.title", "when_status": 200}}},
        {"id": "second", "protocol": "http", "operation_id": "createRecord", "body_example": {"title": "base"},
         "cases": {"mutators": [{"use": "json", "fields": ["title"], "mode": "values", "values": ["changed"], "expect": expect}]}}
    ]), records_operations());
    let reference = "${steps.first.outputs.title}";
    stderr(call("run", &prepare(json!({"select": "response.body.title", "not_contains": reference})), None), 0);
    stderr(call("run", &prepare(json!({"select": "response.body.title", "not_equals": reference})), None), 0);
    let text = stderr(call("run", &prepare(json!({"select": "response.body.title", "equals": reference})), None), 1);
    assert!(text.contains("http:expect"), "{text}");
    let later = workspace.prepare(&service, 5, json!([
        {"id": "first", "protocol": "http", "operation_id": "createRecord", "body_example": {"title": "seed"},
         "cases": {"mutators": [{"use": "json", "fields": ["title"], "mode": "values", "values": ["changed"],
                                 "expect": {"select": "response.body.title", "equals": "${steps.second.outputs.title}"}}]}},
        {"id": "second", "protocol": "http", "operation_id": "createRecord", "body_example": {"title": "base"},
         "outputs": {"title": {"from": "response.body.title", "when_status": 200}}}
    ]), records_operations());
    assert!(stderr(call("validate", &later, None), 2).contains("forward reference to later step 'second'"));
}

fn signing_operations() -> Value {
    json!({
        "/sign": {"post": {
            "operationId": "sign",
            "responses": {"200": {"description": "OK"}}
        }},
        "/verify": {"post": {
            "operationId": "verify",
            "requestBody": {"content": {"application/json": {"schema": {
                "type": "object", "properties": {"kid": {"type": "string"}, "signature": {"type": "string"}}
            }}}},
            "responses": {"200": {"description": "OK"}, "400": {"description": "Bad"}}
        }}
    })
}

type SigningEvents = Arc<std::sync::Mutex<Vec<(String, String)>>>;

fn signing_service(length_only: bool) -> (Service, SigningEvents) {
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = events.clone();
    let service = Service::start(move |request| {
        let mut events = log.lock().unwrap();
        if request.path == "/sign" {
            let signature = format!("sig-{:04}.payload.c2lnbmF0dXJl", events.len());
            events.push(("sign".into(), signature.clone()));
            return Some(Reply::json(200, json!({"kid": "k1", "signature": signature})));
        }
        let Some(signature) = request.body.get("signature").and_then(Value::as_str).map(str::to_owned) else {
            return Some(Reply::json(400, json!({"error": "signature"})));
        };
        let issued = events.iter().any(|(kind, issued)| {
            kind == "sign" && if length_only { issued.len() == signature.len() } else { *issued == signature }
        });
        let kid = request.body.get("kid").and_then(Value::as_str).unwrap_or_default().to_owned();
        events.push((format!("verify {kid}"), signature));
        Some(Reply::json(200, json!({"valid": if issued { "ok" } else { "fail" }})))
    });
    (service, events)
}

fn signing_steps(mutators: Value) -> Value {
    json!([
        {"id": "sign", "protocol": "http", "operation_id": "sign",
         "outputs": {"kid": {"from": "response.body.kid"}, "signature": {"from": "response.body.signature"}}},
        {"id": "verify", "protocol": "http", "operation_id": "verify", "print": true,
         "bind": {"body.kid": "${steps.sign.outputs.kid}", "body.signature": "${steps.sign.outputs.signature}"},
         "cases": {"mutators": mutators},
         "oracles": [{"id": "base-valid", "use": "assert", "select": "response.body.valid", "expect": {"equals": "ok"}}]}
    ])
}

fn never_valid() -> Value {
    json!({"when": {"select": "response.status", "equals": 200}, "select": "response.body.valid", "equals": "fail", "kind": "security"})
}

#[test]
fn flips_corrupt_the_value_each_case_receives_from_the_previous_step() {
    let workspace = Workspace::new();
    let (service, events) = signing_service(false);
    let experiment = workspace.prepare(&service, 40, signing_steps(json!([
        {"use": "json", "fields": ["signature"], "mode": "base64url", "flips": {"min": 1, "max": 3, "each": 2}, "expect": never_valid()},
        {"use": "json", "fields": ["signature"], "mode": "schema", "expect": never_valid()}
    ])), signing_operations());
    stderr(call("validate", &experiment, None), 0);
    let text = stderr(call("run", &experiment, None), 0);
    assert!(text.contains("Findings: 0"), "{text}");
    assert!(text.contains("signature: base64url, replaces 1 to 3 characters of the value from ${steps.sign.outputs.signature}, 2 cases each"), "{text}");

    let events = events.lock().unwrap().clone();
    let mut distances = Vec::new();
    for pair in events.windows(2) {
        let [(first, issued), (second, sent)] = pair else { continue };
        if first != "sign" || second != "verify k1" || sent.len() != issued.len() {
            continue;
        }
        distances.push(issued.chars().zip(sent.chars()).filter(|(left, right)| left != right).count());
    }
    distances.sort_unstable();
    assert_eq!(distances, [0, 1, 1, 2, 2, 3, 3], "{events:?}");
}

#[test]
fn a_flipped_value_from_a_previous_step_replays_on_a_new_value() {
    let workspace = Workspace::new();
    let (service, events) = signing_service(true);
    let experiment = workspace.prepare(&service, 20, signing_steps(json!([
        {"use": "json", "fields": ["signature"], "mode": "base64url", "flips": {"min": 1, "max": 1, "each": 1}, "expect": never_valid()}
    ])), signing_operations());
    let text = stderr(call("run", &experiment, None), 1);
    assert!(text.contains("http:expect · verify · body.signature: 1 character flipped (value from ${steps.sign.outputs.signature})"), "{text}");
    assert!(!text.contains("payload.c2ln"), "the change line shows no value: {text}");

    let crashes: Vec<PathBuf> = fs::read_dir(workspace.0.join("artifacts/crashes")).unwrap().map(|entry| entry.unwrap().path()).collect();
    assert_eq!(crashes.len(), 1, "{crashes:?}");
    let issued_before = events.lock().unwrap().iter().filter(|(kind, _)| kind == "sign").count();
    let replay = stderr(call("replay", &experiment, Some(&crashes[0])), 1);
    assert!(replay.contains("change: body.signature: 1 character flipped"), "{replay}");
    let events = events.lock().unwrap().clone();
    let (_, fresh) = events.iter().rev().find(|(kind, _)| kind == "sign").unwrap();
    let (_, sent) = events.last().unwrap();
    assert!(events.iter().filter(|(kind, _)| kind == "sign").count() > issued_before, "replay signs again");
    assert_eq!(fresh.chars().zip(sent.chars()).filter(|(left, right)| left != right).count(), 1, "{events:?}");
}

#[test]
fn only_a_bind_to_a_previous_output_can_be_mutated() {
    let workspace = Workspace::new();
    let service = Service::start(move |_| Some(Reply::json(200, json!({}))));
    let check = |steps: Value, expected: Option<&str>| {
        let experiment = workspace.prepare(&service, 5, steps, signing_operations());
        match expected {
            Some(expected) => {
                let output = stderr(call("validate", &experiment, None), 2);
                assert!(output.contains(expected), "{expected}: {output}");
            }
            None => {
                stderr(call("validate", &experiment, None), 0);
            }
        }
    };
    let flips = json!([{"use": "json", "fields": ["signature"], "mode": "base64url", "flips": 2}]);
    let mut literal = signing_steps(flips.clone());
    literal[1]["bind"]["body.signature"] = json!("fixed");
    check(literal, Some("which is also bound (only a bind to a previous step's output"));
    let mut env = signing_steps(flips.clone());
    env[1]["bind"]["body.signature"] = json!("${env.HOME}");
    check(env, Some("which is also bound"));
    let mut secret = signing_steps(flips.clone());
    secret[0]["outputs"]["signature"]["secret"] = json!(true);
    check(secret.clone(), Some("field 'signature' comes from a secret output; flips would reveal most of it"));
    secret[1]["cases"]["mutators"] = json!([{"use": "json", "fields": ["signature"], "mode": "edge_cases"}]);
    check(secret, None);
    let mut header = signing_steps(json!([{"use": "http", "fields": ["header.X-Sig"], "mode": "raw", "flips": 2}]));
    header[1]["bind"]["header.X-Sig"] = json!("${steps.sign.outputs.signature}");
    check(header, None);
}

#[test]
fn http_mutator_fields_are_checked() {
    let workspace = Workspace::new();
    let service = Service::start(move |_| Some(Reply::json(200, json!({}))));
    let check = |mutator: Value, expected: &str| {
        let experiment = workspace.prepare(&service, 5, json!([{
            "id":"item", "protocol":"http", "operation_id":"getItem",
            "bind":{"path.id":"abc"}, "cases":{"mutators":[mutator]}
        }]), items_operation());
        let output = stderr(call("validate", &experiment, None), 2);
        assert!(output.contains(expected), "{expected}: {output}");
    };
    check(json!({"use":"http", "fields":["X-Key"]}), "must be method or start with header. or path.");
    check(json!({"use":"http", "fields":["query.q"]}), "must be method or start with header. or path.");
    check(json!({"use":"http", "fields":["path.nope"]}), "path parameter 'nope' is not in the path");
    check(json!({"use":"http", "fields":["header.Bad Name"]}), "invalid header name 'Bad Name'");
    check(json!({"use":"http", "fields":["header.X-Key"], "values":[1]}), "values must be strings");
    check(json!({"use":"http", "fields":["header.A", "header.B"], "mode":"raw", "length":{"reference":4}}),
        "require exactly one field");
    check(json!({"use":"http", "fields":["header.X-Key"], "mode":"schema"}),
        "mode: schema needs 'header.X-Key' declared as a parameter");
    check(json!({"use":"headers", "fields":["X-Key"], "mode":"raw"}), "use: headers only takes fields and values");
    check(json!({"use":"json", "fields":["title"], "mode":"absent"}), "unknown mutator mode 'absent'");
    check(json!({"use":"http", "fields":["header.X-Key"], "mode":"nope"}), "unknown mutator mode 'nope'");
    check(json!({"use":"http", "fields":["header.X-Key"], "path":"./missing.txt"}), "path './missing.txt'");
    check(json!({"use":"http", "fields":["header.X-Key"], "path":"./x.txt", "mode":"raw"}), "path takes no mode or length");
    check(json!({"use":"headers", "fields":["X-Key"], "path":"./x.txt"}), "path is not an option of use: headers");
    check(json!({"use":"body", "fields":["title"]}), "'fields' does not apply to 'use: body'");
    check(json!({"use":"body", "mode":"edge_cases"}), "use: body takes mode: alpha, alphanum, num, raw, hex or base64url");
    check(json!({"use":"body", "edits":{"max":0}}), "edits.max must be between 1 and 64");
    check(json!({"use":"json", "fields":["title"], "edits":{"max":2}}), "edits is an option of use: body");
}

#[test]
fn only_variables_listed_in_hidden_are_hidden() {
    let workspace = Workspace::new();
    let service = Service::start(move |request| {
        let key = request.headers.iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("x-key"))
            .map(|(_, value)| value.clone())
            .unwrap_or_default();
        Some(Reply::json(200, json!({"echo": key})))
    });
    let steps = json!([{
        "id":"item", "protocol":"http", "operation_id":"getItem", "debug": true,
        "bind":{"path.id":"abc", "header.X-Key":"${env.NADIR_HIDDEN_TEST_KEY:-hidden-key-value}"},
        "cases":{"mutators":[{"use":"http", "fields":["header.X-Key"], "mode":"values", "values":["fuzzed-key-value"]}]},
        "oracles":[{"id":"echo", "use":"assert", "select":"response.body.echo", "expect":{"equals":"never"}}]
    }]);
    let experiment = workspace.prepare(&service, 5, steps, items_operation());

    let text = stderr(call("run", &experiment, None), 1);
    assert!(text.contains("X-Key: hidden-key-value"), "{text}");
    assert!(!text.contains("[hidden]"), "{text}");

    fs::remove_dir_all(workspace.0.join("artifacts")).unwrap();
    let mut document = read_json(&experiment);
    document["experiment"]["hidden"] = json!(["NADIR_HIDDEN_TEST_KEY"]);
    fs::write(&experiment, document.to_string()).unwrap();
    let text = stderr(call("run", &experiment, None), 1);
    assert!(text.contains("X-Key: [hidden]"), "{text}");
    assert!(text.contains("response: 200 {\"echo\":\"[hidden]\"}"), "{text}");
    let run = record_path(&text, "Run record: ");
    let mut evidence = fs::read_to_string(&run).unwrap();
    for entry in fs::read_dir(run.parent().unwrap().join("cases")).unwrap() {
        evidence.push_str(&fs::read_to_string(entry.unwrap().path()).unwrap());
    }
    for entry in fs::read_dir(workspace.0.join("artifacts/crashes")).unwrap() {
        evidence.push_str(&fs::read_to_string(entry.unwrap().path()).unwrap());
    }
    for surface in [&text, &evidence] {
        assert!(!surface.contains("hidden-key-value"), "{surface}");
    }
    assert!(evidence.contains("fuzzed-key-value"), "{evidence}");
    assert!(evidence.contains("[hidden]"), "{evidence}");

    for (hidden, expected) in [
        (json!(["NADIR_NOT_USED"]), "hidden variable 'NADIR_NOT_USED' is not used in any ${env.NADIR_NOT_USED} reference"),
        (json!(["NADIR_HIDDEN_TEST_KEY", "NADIR_HIDDEN_TEST_KEY"]), "hidden variable 'NADIR_HIDDEN_TEST_KEY' is listed twice"),
    ] {
        document["experiment"]["hidden"] = hidden;
        fs::write(&experiment, document.to_string()).unwrap();
        let output = stderr(call("validate", &experiment, None), 2);
        assert!(output.contains(expected), "{output}");
    }
    document["experiment"]["hidden"] = json!(["NADIR_HIDDEN_TEST_KEY"]);
    document["experiment"]["steps"][0]["bind"]["header.X-Key"] = json!("${env.NADIR_HIDDEN_TEST_KEY:-abc}");
    fs::write(&experiment, document.to_string()).unwrap();
    let output = stderr(call("run", &experiment, None), 1);
    assert!(output.contains("warning: hidden variable 'NADIR_HIDDEN_TEST_KEY' has fewer than 4 characters"), "{output}");
}

struct RawService {
    origin: String,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    seen: Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
}

impl RawService {
    fn start(reply: fn(&[u8]) -> Option<Vec<u8>>) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (signal, log) = (stop.clone(), seen.clone());
        let worker = thread::spawn(move || {
            while !signal.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let log = log.clone();
                        thread::spawn(move || {
                            stream.set_nonblocking(false).unwrap();
                            stream.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
                            let mut request = Vec::new();
                            let mut chunk = [0u8; 4096];
                            loop {
                                if complete(&request) {
                                    break;
                                }
                                match stream.read(&mut chunk) {
                                    Ok(0) | Err(_) => break,
                                    Ok(read) => request.extend_from_slice(&chunk[..read]),
                                }
                            }
                            log.lock().unwrap().push(request.clone());
                            match reply(&request) {
                                Some(response) => {
                                    let _ = stream.write_all(&response);
                                }
                                None => thread::sleep(Duration::from_millis(600)),
                            }
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) => panic!("raw fixture could not accept: {error}"),
                }
            }
        });
        Self { origin, stop, worker: Some(worker), seen }
    }
}

fn complete(request: &[u8]) -> bool {
    let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
        return false;
    };
    let head = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
    let length = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    request.len() >= end + 4 + length
}

impl Drop for RawService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.worker.take().unwrap().join();
    }
}

#[test]
fn incomplete_http_raw_response_cannot_pass_an_assertion() {
    let service = RawService::start(|_| {
        Some(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 3\r\n\r\n{}".to_vec())
    });
    let workspace = Workspace::new();
    let mut steps = vec![json!({
        "id":"read","protocol":"http_raw","operation_id":"probe",
        "oracles":[{"id":"ok","use":"assert","select":"response.status","expect":{"equals":200}}]
    })];
    for expected_exit in [2, 1] {
        let experiment = workspace.prepare(&RawOrigin(&service.origin), 1, json!(steps),
            json!({"/probe":operation("get", "probe", json!({"200":{"description":"OK"}}))}));
        let output = stderr(call("run", &experiment, None), expected_exit);
        let run = read_json(&record_path(&output, "Run record: "));
        let response = run["baseline_case"]["step_results"].as_array().unwrap().last().unwrap();
        assert_eq!(response["outcome"], "transport_error");
        assert_eq!(response["transport_reason"], "body_read_failed");
        assert_eq!(response["transport_phase"], "during_body_read");
        assert_eq!(response["oracle_verdicts"], json!([]));
        assert_eq!(response["extracted_outputs"], json!({}));
        steps.insert(0, json!({
            "id":"first","protocol":"cli","command":["/bin/true"],
            "oracles":[{"id":"confirmed","use":"assert","select":"process.exit_code","expect":{"equals":1}}]
        }));
    }
}

fn wire_operation() -> Value {
    json!({"/sign/{kid}": {"post": {
        "operationId": "sign",
        "parameters": [{"name": "kid", "in": "path", "required": true, "schema": {"type": "string"}}],
        "requestBody": {"content": {"application/json": {"schema": {"type": "object"}}}},
        "responses": {"200": {"description": "OK"}, "400": {"description": "Bad"}}
    }}})
}

#[test]
fn http_raw_steps_send_malformed_requests_and_judge_how_they_are_handled() {
    let workspace = Workspace::new();
    let service = RawService::start(|request| {
        let text = String::from_utf8_lossy(request);
        let json = |status: u16| {
            let body = format!("{{\"status\":{status}}}");
            Some(format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).into_bytes())
        };
        if text.contains("Transfer-Encoding: chunked") {
            json(500)
        } else if text.contains("Content-Length: 7\r\n") {
            None
        } else if !text.contains("\r\n") {
            json(400)
        } else {
            json(200)
        }
    });
    let experiment = workspace.prepare(&RawOrigin(&service.origin), 20, json!([
        {"id":"sign", "protocol":"http", "operation_path":"/sign/{kid}.post",
         "body_example":{"hex":"abcd"}, "bind":{"path.kid":"k1"}},
        {"id":"axum", "protocol":"http_raw", "operation_path":"/sign/{kid}.post", "print": true,
         "body_example":{"hex":"abcd"}, "bind":{"path.kid":"k1"},
         "cases":{"mutators":[{"use":"malform", "only":["short_length","length_and_chunked","bare_lf"]}]},
         "oracles":[{"id":"base-ok", "use":"assert", "select":"response.status", "expect":{"equals":200}}]}
    ]), wire_operation());
    stderr(call("validate", &experiment, None), 0);
    let text = stderr(call("run", &experiment, None), 1);
    assert!(text.contains("Endpoints: 1"), "{text}");
    assert!(text.contains("  malform: catalog, 3 cases: short_length, length_and_chunked, bare_lf"), "{text}");
    assert!(text.contains("Connection: close"), "{text}");
    assert!(text.contains("Findings: 2"), "{text}");
    assert!(text.contains("wire:handled · axum · length_and_chunked · HTTP 500 → "), "{text}");
    assert!(text.contains("wire:handled · axum · short_length · no answer and no close before the timeout → "), "{text}");
    assert!(!text.contains("bare_lf ·"), "{text}");

    let requests = service.seen.lock().unwrap().clone();
    assert_eq!(requests.len(), 8, "{requests:?}");
    for pair in requests.chunks(2) {
        let (sign, axum) = (String::from_utf8_lossy(&pair[0]), String::from_utf8_lossy(&pair[1]));
        assert!(sign.starts_with("POST /sign/k1 HTTP/1.1\r\n") && !sign.contains("Connection: close"), "{sign}");
        assert!(axum.contains("Connection: close") || !axum.contains("\r\n"), "{axum}");
    }
    let baseline = String::from_utf8_lossy(&requests[1]);
    assert!(baseline.starts_with("POST /sign/k1 HTTP/1.1\r\nHost: 127.0.0.1:"), "{baseline}");
    assert!(baseline.ends_with("Content-Length: 14\r\nConnection: close\r\n\r\n{\"hex\":\"abcd\"}"), "{baseline}");

    let crashes: Vec<PathBuf> = fs::read_dir(workspace.0.join("artifacts/crashes"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(crashes.len(), 2);
    for crash in &crashes {
        let record = read_json(crash);
        assert_eq!(record["artifact_version"], 5);
        assert_eq!(record["regression_plan"]["malform"]["step_id"], "axum");
        let replayed = stderr(call("replay", &experiment, Some(crash)), 1);
        assert!(replayed.contains("wire:handled"), "{replayed}");
    }
}

struct RawOrigin<'a>(&'a str);

impl HasOrigin for RawOrigin<'_> {
    fn origin(&self) -> &str {
        self.0
    }
}

#[test]
fn http_raw_and_malform_only_go_together() {
    let workspace = Workspace::new();
    let service = Service::start(move |_| Some(Reply::json(200, json!({}))));
    let check = |step: Value, expected: &str| {
        let experiment = workspace.prepare(&service, 5, json!([step]), wire_operation());
        let output = stderr(call("validate", &experiment, None), 2);
        assert!(output.contains(expected), "{expected}: {output}");
    };
    let base = |protocol: &str, extra: Value| {
        let mut step = json!({"id":"s", "protocol":protocol, "operation_path":"/sign/{kid}.post",
            "body_example":{"hex":"abcd"}, "bind":{"path.kid":"k1"}});
        for (key, value) in extra.as_object().unwrap() {
            step[key] = value.clone();
        }
        step
    };
    check(base("http", json!({"cases":{"mutators":[{"use":"malform"}]}})), "use: malform requires protocol: http_raw");
    check(base("http_raw", json!({"cases":{"mutators":[{"use":"json", "fields":["hex"]}]}})),
        "protocol: http_raw only takes use: malform, found use: json");
    check(base("http_raw", json!({"outputs":{"x":{"from":"response.body.x"}}})), "protocol: http_raw does not take outputs");
    check(base("http_raw", json!({"cases":{"mutators":[{"use":"malform", "only":["nope"]}]}})),
        "unknown malformation 'nope' (expected one of: bad_method,");
    check(base("http_raw", json!({"cases":{"mutators":[{"use":"malform", "mode":"random"}]}})),
        "malform mode: random is available in a later phase");
    check(base("http_raw", json!({"cases":{"mutators":[{"use":"malform", "sizes":{"uri":0}}]}})),
        "malform sizes.uri must be between 1 and");
    check(base("http", json!({"cases":{"mutators":[{"use":"json", "fields":["hex"], "sizes":{"uri":10}}]}})),
        "sizes is an option of use: malform");
}

#[test]
fn malform_sizes_aim_the_big_cases_at_a_chosen_limit() {
    let workspace = Workspace::new();
    let service = RawService::start(|_| {
        Some(b"HTTP/1.1 414 X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec())
    });
    let experiment = workspace.prepare(&RawOrigin(&service.origin), 10, json!([
        {"id":"axum", "protocol":"http_raw", "operation_path":"/sign/{kid}.post", "print": true,
         "body_example":{"hex":"abcd"}, "bind":{"path.kid":"k1"},
         "cases":{"mutators":[{"use":"malform", "only":["huge_uri","huge_header","many_headers"],
                               "sizes":{"uri":300, "header":500, "headers":7}}]}}
    ]), wire_operation());
    let text = stderr(call("run", &experiment, None), 0);
    assert!(text.contains("malform sizes: uri 300 bytes, header 500 bytes, 7 headers"), "{text}");
    let requests: Vec<String> = service.seen.lock().unwrap().iter().map(|r| String::from_utf8_lossy(r).into_owned()).collect();
    assert_eq!(requests.len(), 4, "baseline plus three");
    let target = |request: &String| request.lines().next().unwrap().split(' ').nth(1).unwrap().to_owned();
    assert!(requests.iter().any(|request| target(request).len() == 300), "{:?}", requests.iter().map(target).collect::<Vec<_>>());
    assert!(requests.iter().any(|request| request.contains(&format!("X-Nadir: {}\r\n", "A".repeat(500)))));
    assert!(requests.iter().any(|request| request.matches("\r\nX-Nadir-").count() == 7));
}

fn cli_command_experiment(step: Value) -> Value {
    json!({
        "version": 1,
        "experiment": {
            "name": "cli-command",
            "max_cases": 1,
            "protocols": {},
            "steps": [step],
        },
    })
}

#[test]
fn cli_signal_keeps_numeric_exit_code_and_records_the_signal() {
    let workspace = Workspace::new();
    let document = cli_command_experiment(json!({
        "id": "app",
        "protocol": "cli",
        "command": ["/bin/sh", "-c", "kill -s TERM \"$$\""],
        "debug": true,
        "oracles": [{
            "id": "legacy-exit-code", "use": "assert",
            "select": "process.exit_code", "expect": {"equals": -1},
        }],
    }));
    let experiment = workspace.write("experiment.yaml", &document);
    let output = stderr(call("run", &experiment, None), 0);
    assert!(output.contains("result: terminated by signal 15"), "{output}");
    let run = read_json(&record_path(&output, "Run record: "));
    let step = &run["baseline_case"]["step_results"][0];
    assert_eq!(step["process_diagnostic"], json!({"kind": "signaled", "signal": 15}));
    assert_eq!(step["oracle_verdicts"][0]["verdict"], "pass");
}

#[test]
fn cli_spawn_failure_is_incomplete_and_redacted() {
    let workspace = Workspace::new();
    let document = cli_command_experiment(json!({
        "id": "app",
        "protocol": "cli",
        "command": ["./missing-hidden-value"],
        "env": {"PRIVATE": "hidden-value"},
        "debug": true,
    }));
    let mut document = document;
    document["experiment"]["hidden"] = json!(["PRIVATE"]);
    let experiment = workspace.write("experiment.yaml", &document);
    let output = stderr(call("run", &experiment, None), 2);
    assert!(output.contains("could not start") && output.contains("[hidden]"), "{output}");
    assert!(!output.contains("hidden-value"), "{output}");
    let record = read_json(&record_path(&output, "Run record: "));
    assert_eq!(record["status"], "incomplete");
    let step = &record["baseline_case"]["step_results"][0];
    assert_eq!(step["outcome"], "process_spawn_error");
    assert_eq!(record["counters"]["requests_sent"], 1);
    assert_eq!(step["process_diagnostic"]["kind"], "spawn_error");
    assert!(step["process_diagnostic"]["message"].as_str().unwrap().contains("[hidden]"));
    assert!(!step.to_string().contains("hidden-value"), "{step}");
}

#[test]
fn cli_timeout_cannot_pass_and_a_confirmed_failure_remains_failed() {
    let workspace = Workspace::new();
    for (expect_timeout, exit, status, verdict) in [
        (None, 2, "incomplete", None),
        (Some(true), 2, "incomplete", Some("pass")),
        (Some(false), 1, "failed", Some("fail")),
    ] {
        let mut step = json!({
            "id": "app", "protocol": "cli", "command": ["/bin/sleep", "1"],
        });
        if let Some(expected) = expect_timeout {
            step["oracles"] = json!([{
                "id": "timeout-check", "use": "assert",
                "select": "process.timed_out", "expect": {"equals": expected},
            }]);
        }
        let mut document = cli_command_experiment(step);
        document["experiment"]["protocols"]["cli"] = json!({"timeout_ms": 40});
        let experiment = workspace.write("experiment.yaml", &document);
        let output = stderr(call("run", &experiment, None), exit);
        let record = read_json(&record_path(&output, "Run record: "));
        assert_eq!(record["status"], status);
        let step = &record["baseline_case"]["step_results"][0];
        assert_eq!(step["outcome"], "process_timeout");
        assert_eq!(step["oracle_verdicts"][0]["verdict"].as_str(), verdict);
    }
}

#[test]
fn unretained_incomplete_random_cases_affect_run_status() {
    let workspace = Workspace::new();
    for (confirmed_failure, exit, status, kept, incomplete) in [
        (false, 2, "incomplete", 0, 2),
        (true, 1, "failed", 1, 1),
    ] {
        let script = if confirmed_failure {
            r#"if [ "$LABEL" = baseline ]; then exit 0; fi
if [ -e first-random-case ]; then exit 1; fi
: > first-random-case
exec /bin/sleep 1"#
        } else {
            r#"if [ "$LABEL" = baseline ]; then exit 0; fi
exec /bin/sleep 1"#
        };
        let document = cli_command_experiment(json!({
            "id": "app", "protocol": "cli", "command": ["/bin/sh", "-c", script],
            "env": {"LABEL": "baseline"},
            "cases": {"mutators": [{"use": "envar", "variables": ["LABEL"], "mode": "num"}]},
            "oracles": [{
                "id": "normal-exit", "use": "assert",
                "when": {"select": "process.timed_out", "equals": false},
                "select": "process.exit_code", "expect": {"equals": 0},
            }],
        }));
        let mut document = document;
        document["experiment"]["protocols"]["cli"] = json!({"timeout_ms": 80});
        document["experiment"]["exploration"] = json!({
            "strategy": "fuzz", "seed": 7, "max_execs": 2, "duration_s": 5,
        });
        let experiment = workspace.write("experiment.yaml", &document);
        let output = stderr(call("run", &experiment, None), exit);
        assert!(output.contains("Stop reason: MaxExecsReached"), "{output}");
        let record = read_json(&record_path(&output, "Run record: "));
        assert_eq!(record["status"], status);
        assert_eq!(record["fuzz"]["executed"], 2);
        assert_eq!(record["fuzz"]["incomplete"], incomplete);
        assert_eq!(record["fuzz"]["kept"], kept);
        assert_eq!(record["cases"].as_array().unwrap().len(), kept);
        assert_eq!(record["counters"]["cases_executed"], 3);
        assert_eq!(record["counters"]["requests_sent"], 3);
        assert_eq!(record["counters"]["cases_saved"], kept + 1);
    }
}

#[test]
fn mixed_workflow_counts_all_attempts_when_random_cases_are_not_saved() {
    let workspace = Workspace::new();
    let marker = workspace.0.join("cli-attempts.txt");
    let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = requests.clone();
    let service = Service::start(move |_| {
        counted.fetch_add(1, Ordering::Relaxed);
        Some(Reply::json(200, json!({})))
    });
    let path = workspace.prepare(&service, 2, json!([
        {"id":"typed","protocol":"http","operation_id":"probe"},
        {"id":"raw","protocol":"http_raw","operation_id":"probe"},
        {
            "id":"local", "protocol":"cli",
            "command":["/bin/sh", "-c", "printf x >> \"$1\"", "sh", marker],
            "env":{"LABEL":"base","CHOICE":"base"},
            "cases":{"mutators":[
                {"use":"envar","variables":["LABEL"],"mode":"num"},
                {"use":"envar","variables":["CHOICE"],"values":["first","second"]}
            ]}
        }
    ]), json!({"/probe":operation("get", "probe", json!({"200":{"description":"OK"}}))}));
    let mut document = read_json(&path);
    document["experiment"]["exploration"] =
        json!({"strategy":"fuzz","seed":7,"max_execs":3,"duration_s":5});
    let experiment = workspace.write("experiment.yaml", &document);
    let output = stderr(call("run", &experiment, None), 0);
    assert!(output.contains("Stop reason: MaxExecsReached"), "{output}");
    assert!(output.lines().any(|line| line == "Cases: 5/5"), "{output}");
    assert!(output.lines().any(|line| line == "Cases saved: 2"), "{output}");
    let path = record_path(&output, "Run record: ");
    let run = read_json(&path);
    let files = fs::read_dir(path.parent().unwrap().join("cases")).unwrap().count();
    let cli_attempts = fs::read(&marker).unwrap().len();
    let http_attempts = requests.load(Ordering::Relaxed);
    assert_eq!((cli_attempts, http_attempts), (5, 10));
    assert_eq!(run["counters"]["cases_executed"], cli_attempts);
    assert_eq!(run["counters"]["requests_sent"], http_attempts + cli_attempts);
    assert_eq!(run["counters"]["cases_saved"], files);
    assert_eq!(files, 2);
    assert_eq!(run["fuzz"]["executed"], 3);
    assert_eq!(run["fuzz"]["kept"], 0);
}

#[test]
fn invalid_assertions_are_rejected_before_running_a_step() {
    let workspace = Workspace::new();
    for (select, expect, expected_field) in [
        (None, Some(json!({"equals": 0})), "select"),
        (Some("process.exit_code"), None, "expect"),
        (Some("process.exit_code"), Some(json!({})), "expect"),
        (Some("process.exit_code"), Some(json!({"equals": 0, "exists": true})), "expect"),
        (Some("process.exit_code"), Some(json!({"one_of": []})), "expect"),
        (Some("process.exit_code"), Some(json!({"exists": false})), "expect"),
        (Some("process.exit_code"), Some(json!({"absent": false})), "expect"),
        (Some("response.status"), Some(json!({"equals": 200})), "select"),
    ] {
        let mut oracle = json!({"id": "bad-assertion", "use": "assert"});
        if let Some(select) = select {
            oracle["select"] = json!(select);
        }
        if let Some(expect) = expect {
            oracle["expect"] = expect;
        }
        let document = cli_command_experiment(json!({
            "id": "app", "protocol": "cli",
            "command": ["/bin/sh", "-c", ": > executed"],
            "oracles": [oracle],
        }));
        let experiment = workspace.write("experiment.yaml", &document);
        for command in ["validate", "run"] {
            let output = stderr(call(command, &experiment, None), 2);
            assert!(output.contains("step 'app'") && output.contains("oracle 'bad-assertion'"), "{output}");
            assert!(output.contains(&format!("{expected_field}:")), "{output}");
        }
        let raw = serde_yaml::from_str(&document.to_string()).unwrap();
        assert!(nadir::experiment::resolve_experiment(raw, &Default::default(), &workspace.0).is_err());
        assert!(!workspace.0.join("executed").exists());
    }
}

#[test]
fn selectors_are_checked_against_the_observed_step_and_equals_null_is_literal() {
    let workspace = Workspace::new();
    let service = Service::start(|_| Some(Reply::json(200, json!({"value": null}))));
    let steps = json!([
        {"id": "app", "protocol": "cli", "command": ["/bin/true"]},
        {
            "id": "web", "protocol": "http", "operation_id": "preview",
            "oracles": [{
                "id": "null-check", "use": "assert", "select": "response.body.value",
                "expect": {"equals": null},
                "when": {"select": "steps.app.response.process.exit_code", "equals": 0},
            }],
        },
        {
            "id": "last", "protocol": "cli", "command": ["/bin/true"],
            "oracles": [{
                "id": "cross-check", "use": "assert", "select": "steps.web.response.status",
                "expect": {"equals": 200},
            }],
        },
    ]);
    let experiment = workspace.prepare(&service, 1, steps, preview_operation());
    let valid = read_json(&experiment);
    let output = stderr(call("run", &experiment, None), 0);
    let record = read_json(&record_path(&output, "Run record: "));
    let results = &record["baseline_case"]["step_results"];
    assert_eq!(results[1]["oracle_verdicts"][0]["verdict"], "pass");
    assert_eq!(results[2]["oracle_verdicts"][0]["verdict"], "pass");

    for (path, replacement, expected) in [
        ("/1/oracles/0/when/select", json!("steps.app.response.status"), "oracle 'null-check' when.select"),
        ("/2/oracles/0/select", json!("steps.web.response.process.exit_code"), "oracle 'cross-check' select"),
        ("/0", json!({
            "id": "app", "protocol": "cli", "command": ["/bin/true"],
            "outputs": {"result": {"from": "response.body.value"}},
        }), "outputs.result.from"),
        ("/1/oracles/0", json!({
            "id": "record-check", "use": "record_absent", "record_reference": "process.stdout",
        }), "oracle 'record-check' record_reference"),
        ("/2/oracles/0", json!({"id": "schema-check", "use": "openapi_schema"}), "oracle 'schema-check' use"),
    ] {
        let mut bad = valid.clone();
        *bad["experiment"]["steps"].pointer_mut(path).unwrap() = replacement;
        let path = workspace.write("invalid.yaml", &bad);
        let output = stderr(call("validate", &path, None), 2);
        assert!(output.contains(expected), "{output}");
    }
}

#[test]
fn deterministic_limits_report_stop_reason_and_keep_case_numbers() {
    let workspace = Workspace::new();
    let mut document = cli_command_experiment(json!({
        "id": "app",
        "protocol": "cli",
        "command": ["/bin/true"],
        "env": {"LABEL": "baseline"},
        "cases": {"mutators": [{"use": "envar", "variables": ["LABEL"], "values": ["one", "two"]}]},
    }));

    for (limit, expected) in [(3, "EnumerationComplete"), (2, "MaxCasesReached")] {
        document["experiment"]["max_cases"] = json!(limit);
        let path = workspace.write("experiment.yaml", &document);
        let output = stderr(call("run", &path, None), 0);
        assert!(output.contains(&format!("Stop reason: {expected}")), "{output}");
        assert!(output.contains(&format!("Cases: {limit}/{limit}")), "{output}");
        let run_file = record_path(&output, "Run record: ");
        let cases = run_file.parent().unwrap().join("cases");
        assert_eq!(fs::read_dir(&cases).unwrap().count(), limit);
        for number in 0..limit {
            let record = read_json(&cases.join(format!("{number:04}.json")));
            assert_eq!(record["case_number"], json!(number));
            if number > 0 {
                assert_eq!(record["regression_plan"]["envar"]["case"]["value"], json!(number - 1));
            }
        }
    }
}

#[test]
fn expired_deadline_prevents_the_baseline() {
    use nadir::execution::{RunError, WorkflowRunner};
    use nadir::exploration::{run_enumeration, RunBudget, RunStopReason};

    let workspace = Workspace::new();
    let mut document = cli_command_experiment(json!({
        "id": "app",
        "protocol": "cli",
        "command": ["/bin/true"],
        "env": {"LABEL": "baseline"},
        "cases": {"mutators": [{"use": "envar", "variables": ["LABEL"], "values": ["next"]}]},
    }));
    document["experiment"]["max_cases"] = json!(2);
    let path = workspace.write("experiment.yaml", &document);
    let configuration = nadir::config::load_resolved(&path).unwrap();
    let mut runner = WorkflowRunner::new(configuration.experiment.clone(), configuration.contracts)
        .unwrap();
    let mut budget = RunBudget::new(2, None, Some(Duration::ZERO));
    let result = run_enumeration(&mut runner, &configuration.experiment, &mut budget);
    assert!(matches!(result, Err(RunError::DeadlineExpired)));
    assert_eq!(budget.stop_reason, Some(RunStopReason::DeadlineExpired));
    assert_eq!(budget.cases_executed(), 0);
    assert!(runner.execute_baseline().unwrap().was_executed);
}

#[test]
fn deadline_interrupts_deterministic_and_random_cases_without_losing_prior_results() {
    for (max_cases, exit_code) in [(2, 1), (1, 2)] {
        let workspace = Workspace::new();
        let marker = workspace.0.join("completed");
        let mut first = json!({"id": "first", "protocol": "cli", "command": ["/bin/true"]});
        if exit_code == 1 {
            first["oracles"] = json!([{
                "id":"observed-failure", "use":"assert", "select":"process.exit_code",
                "expect":{"equals":1}
            }]);
        }
        let mutator = if max_cases == 2 {
            json!({"use":"envar", "variables":["LABEL"], "values":["slow"]})
        } else {
            json!({"use":"envar", "variables":["LABEL"], "mode":"num"})
        };
        let path = workspace.write("experiment.yaml", &json!({
            "version": 1,
            "experiment": {
                "name": "deadline", "max_cases": max_cases,
                "exploration": {"strategy": "fuzz", "duration_s": 1, "max_execs": 2, "seed": 7},
                "protocols": {"cli":{"timeout_ms": 5000}},
                "steps": [
                    first,
                    {
                        "id":"candidate", "protocol":"cli",
                        "command":["/bin/sh", "-c", "[ \"$LABEL\" = base ] || exec /bin/sleep 5"],
                        "env":{"LABEL":"base"},
                        "cases":{"mutators":[mutator]},
                        "oracles":[{"id":"candidate-passed", "use":"assert", "select":"process.exit_code", "expect":{"equals":0}}]
                    },
                    {
                        "id":"last", "protocol":"cli",
                        "command":["/bin/sh", "-c", "printf x >> \"$1\"", "sh", marker]
                    }
                ]
            }
        }));
        let start = std::time::Instant::now();
        let output = stderr(call("run", &path, None), exit_code);
        assert!(start.elapsed() < Duration::from_secs(3), "{output}");
        assert!(output.contains("Stop reason: DeadlineExpired"), "{output}");
        assert_eq!(fs::read(&marker).unwrap(), b"x");
        let file = record_path(&output, "Run record: ");
        let record = read_json(&file);
        let interrupted = read_json(&file.parent().unwrap().join("cases/0001.json"));
        assert_eq!(record["counters"]["cases_executed"], 2);
        assert_eq!(record["counters"]["cases_saved"], 2);
        assert_eq!(record["counters"]["requests_sent"], 5);
        let steps = interrupted["step_results"].as_array().unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0]["outcome"], "completed");
        assert_eq!(steps[1]["outcome"], "deadline_expired");
        assert_eq!(steps[1]["oracle_verdicts"], json!([]));
        if max_cases == 1 {
            assert_eq!(record["fuzz"]["incomplete"], 1);
            assert_eq!(record["status"], "incomplete");
            assert!(interrupted["regression_plan"]["fuzz"].is_object());
        } else {
            assert_eq!(record["status"], "failed");
            assert!(interrupted["regression_plan"]["envar"].is_object());
        }
    }
}

#[test]
fn http_and_raw_body_reads_respect_the_shorter_deadline() {
    use nadir::execution::{StepOutcome, WorkflowRunner};
    use nadir::exploration::{run_enumeration, RunBudget, RunStopReason};

    for protocol in ["http", "http_raw"] {
        for (timeout_ms, duration_ms) in [(900, 150), (50, 400)] {
            let workspace = Workspace::new();
            let service = Service::start(|_| {
                let mut response = Reply::json(200, json!({"answer": "ready"}));
                response.delay_during_body = Duration::from_millis(600);
                Some(response)
            });
            let path = workspace.prepare(&service, 1, json!([{
                "id":"probe", "protocol":protocol, "operation_id":"probe"
            }]), json!({"/probe":operation("get", "probe", json!({"200":{"description":"OK"}}))}));
            let mut experiment = read_json(&path);
            experiment["experiment"]["adapters"]["http"]["timeout_ms"] = json!(timeout_ms);
            let path = workspace.write("experiment.yaml", &experiment);
            let configuration = nadir::config::load_resolved(&path).unwrap();
            let mut runner = WorkflowRunner::new(configuration.experiment.clone(), configuration.contracts).unwrap();
            let mut budget = RunBudget::new(1, None, Some(Duration::from_millis(duration_ms)));
            let result = run_enumeration(&mut runner, &configuration.experiment, &mut budget).unwrap();
            let outcome = &result.baseline_case.execution.step_results[0].outcome;
            if timeout_ms > duration_ms {
                assert_eq!(outcome, &StepOutcome::DeadlineExpired, "{protocol}");
                assert_eq!(result.stop_reason, RunStopReason::DeadlineExpired);
            } else {
                assert!(matches!(outcome, StepOutcome::TransportError {
                    transport_phase: Some(nadir::adapters::http::transport::FailurePhase::DuringBodyRead),
                    ..
                }), "{protocol}: {outcome:?}");
                assert_eq!(result.stop_reason, RunStopReason::BaselineIncomplete);
            }
        }
    }
}

#[test]
fn cli_validators_reject_missing_and_empty_commands() {
    let workspace = Workspace::new();
    for (command, expected) in [
        (None, "requires a non-empty 'command' list"),
        (Some(json!([])), "requires a non-empty 'command' list"),
        (Some(json!([""])), "requires a non-empty executable"),
    ] {
        let mut step = json!({"id": "app", "protocol": "cli"});
        if let Some(command) = command {
            step["command"] = command;
        }
        let document = cli_command_experiment(step);
        let experiment = workspace.write("experiment.yaml", &document);
        let output = stderr(call("validate", &experiment, None), 2);
        assert!(output.contains("step 'app'") && output.contains(expected), "{output}");

        let raw = serde_yaml::from_slice(&fs::read(&experiment).unwrap()).unwrap();
        let error = nadir::experiment::resolve_experiment(raw, &Default::default(), &workspace.0)
            .unwrap_err()
            .to_string();
        assert!(error.contains("step 'app'") && error.contains(expected), "{error}");
    }
}

#[test]
fn cli_rejects_invalid_commands_in_steps_constructed_through_rust() {
    use nadir::execution::runner::{RunError, WorkflowRunner};

    let workspace = Workspace::new();
    let document = cli_command_experiment(json!({
        "id": "rust-step", "protocol": "cli", "command": ["/bin/true"],
    }));
    let path = workspace.write("experiment.yaml", &document);
    for (command, expected) in [
        (None, "requires a non-empty 'command' list"),
        (Some(vec![]), "requires a non-empty 'command' list"),
        (Some(vec!["".into()]), "requires a non-empty executable"),
    ] {
        let mut configuration = nadir::config::load_resolved(&path).unwrap();
        let nadir::experiment::StepTarget::Cli(cli) = &mut Arc::make_mut(&mut configuration.experiment).steps[0].target else {
            panic!("the first step is a cli step");
        };
        cli.command = command;
        let mut runner = WorkflowRunner::new(configuration.experiment, configuration.contracts)
            .expect("the public constructor accepts the experiment");
        let result = runner.execute_baseline();
        assert!(matches!(
            result,
            Err(RunError::Infrastructure(ref message))
                if message.contains("step 'rust-step'") && message.contains(expected)
        ), "{result:?}");
    }
}

#[test]
fn cli_runs_relative_executable_in_workdir_and_preserves_empty_argument() {
    use std::os::unix::fs::PermissionsExt;

    let workspace = Workspace::new();
    let executable = workspace.0.join("relative-cli");
    fs::write(
        &executable,
        r#"#!/bin/sh
test "$#" -eq 2 && test -z "$1" && test "$2" = marker || exit 1
test ! -e relative-cli || exit 2
IFS= read -r copied < fixture.txt && test "$copied" = ready
"#,
    )
    .unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(workspace.0.join("fixture.txt"), "ready\n").unwrap();
    let document = cli_command_experiment(json!({
        "id": "app",
        "protocol": "cli",
        "command": ["./relative-cli", "", "marker"],
        "workdir": {"copy": ["fixture.txt"]},
        "print": true,
        "debug": true,
        "oracles": [{
            "id": "received-arguments", "use": "assert",
            "select": "process.exit_code", "expect": {"equals": 0},
        }],
    }));
    let experiment = workspace.write("experiment.yaml", &document);
    let output = stderr(call("run", &experiment, None), 0);
    let (printed, debug) = output.split_once("── debug: app").unwrap_or_else(|| panic!("{output}"));
    assert!(printed.contains("./relative-cli  marker"), "{output}");
    assert!(debug.contains("./relative-cli  marker"), "{output}");
}

#[test]
fn cli_env_expands_references_and_hides_listed_variables() {
    let workspace = Workspace::new();
    let step = json!({
        "id":"echo", "protocol":"cli",
        "command":["/bin/sh", "-c", "printf '%s|%s' \"$KEY\" \"$CASE\""],
        "env":{"KEY":"${env.NADIR_CLI_TEST_KEY:-cli-secret-value}", "CASE":"case-${case.id}"},
        "oracles":[{"id":"shows-output", "use":"assert", "select":"process.stdout", "expect":{"equals":"never"}}]
    });
    let experiment = workspace.prepare(&RawOrigin("http://127.0.0.1:9"), 3, json!([step.clone()]), json!({}));
    let text = stderr(call("run", &experiment, None), 1);
    assert!(text.contains("cli-secret-value|case-"), "{text}");
    assert!(!text.contains("${env.") && !text.contains("${case.id}"), "{text}");

    let mut document = read_json(&experiment);
    document["experiment"]["hidden"] = json!(["NADIR_CLI_TEST_KEY"]);
    fs::write(&experiment, document.to_string()).unwrap();
    let text = stderr(call("run", &experiment, None), 1);
    assert!(text.contains(r#"expected "never", observed [hidden]"#), "{text}");
    assert!(!text.contains("cli-secret-value"), "{text}");

    let mut bad = step;
    bad["env"]["KEY"] = json!("${steps.other.outputs.token}");
    let experiment = workspace.prepare(&RawOrigin("http://127.0.0.1:9"), 3, json!([bad]), json!({}));
    let output = stderr(call("validate", &experiment, None), 2);
    assert!(output.contains("is not available in a cli step"), "{output}");
}

#[test]
fn envar_modes_generate_random_cases_that_replay() {
    let workspace = Workspace::new();
    let experiment = workspace.prepare(&RawOrigin("http://127.0.0.1:9"), 3, json!([{
        "id":"echo", "protocol":"cli",
        "command":["/bin/sh", "-c", "printf '%s' \"$NUMBER\""],
        "env":{"NUMBER":"7"},
        "cases":{"mutators":[{"use":"envar", "variables":["NUMBER"], "mode":"num"}]},
        "oracles":[{"id":"stays-seven", "use":"assert", "select":"process.stdout", "expect":{"equals":"7"}}]
    }]), json!({}));
    let mut document = read_json(&experiment);
    document["experiment"]["exploration"] = json!({"strategy":"fuzz","duration_s":10,"max_execs":20,"seed":4});
    fs::write(&experiment, document.to_string()).unwrap();
    let text = stderr(call("run", &experiment, None), 1);
    assert!(text.contains("Random cases: 20 "), "{text}");
    let run = read_json(&record_path(&text, "Run record: "));
    let kept = run["cases"].as_array().unwrap();
    assert!(!kept.is_empty(), "{run}");
    for case in kept {
        let observed = case["step_results"][0]["oracle_verdicts"][0]["observed"].as_str().unwrap().trim_matches('"').to_owned();
        assert!((1..=64).contains(&observed.len()) && observed.bytes().all(|byte| byte.is_ascii_digit()), "{observed}");
    }
    let path = record_path(&text, "Run record: ");
    let first = path.parent().unwrap().join("cases/0001.json");
    let replay = stderr(call("replay", &experiment, Some(&first)), 1);
    assert!(replay.contains("stays-seven"), "{replay}");
}

#[test]
fn envar_raw_length_and_value_files_generate_cases_that_replay() {
    let workspace = Workspace::new();
    fs::write(workspace.0.join("values.txt"), "a\n\nx;y $(id)\n").unwrap();
    let experiment = workspace.prepare(&RawOrigin("http://127.0.0.1:9"), 40, json!([
        {
            "id":"lengths", "protocol":"cli", "print": true,
            "command":["/usr/bin/env", "python3", "-I", "-c",
                "import os; v = os.environ['V']; print(len(v), int(any(c < ' ' or c == '\\x7f' for c in v)))"],
            "env":{"V":"base", "PATH":"/usr/bin:/bin"},
            "cases":{"mutators":[{"use":"envar", "variables":["V"], "mode":"raw", "length":{"reference":8, "max":20}}]},
            "oracles":[{"id":"never", "use":"assert", "select":"process.stdout", "expect":{"equals":"never"}}]
        },
        {
            "id":"lines", "protocol":"cli", "print": true,
            "command":["/bin/sh", "-c", "printf '[%s]' \"$PICK\""],
            "env":{"PICK":"base"},
            "cases":{"mutators":[{"use":"envar", "variables":{"PICK":{"path":"./values.txt"}}}]},
            "oracles":[{"id":"stays-base", "use":"assert", "select":"process.stdout", "expect":{"equals":"[base]"}}]
        }
    ]), json!({}));
    let mut document = read_json(&experiment);
    document["experiment"].as_object_mut().unwrap().remove("adapters");
    document["experiment"]["protocols"] = json!({});
    document["experiment"]["exploration"] = json!({"strategy":"fuzz","duration_s":10,"max_execs":30,"seed":11});
    fs::write(&experiment, document.to_string()).unwrap();
    stderr(call("validate", &experiment, None), 0);
    let text = stderr(call("run", &experiment, None), 1);

    assert!(text.contains("V={{raw}}   (random values, length ~8, max 20)"), "{text}");
    assert!(text.contains("PICK={{file}}   (3 cases, from ./values.txt)"), "{text}");

    let run = read_json(&record_path(&text, "Run record: "));
    let mut lengths = Vec::new();
    let mut controls = 0;
    for case in run["cases"].as_array().unwrap() {
        let result = &case["step_results"][0];
        let Some(observed) = result["oracle_verdicts"][0]["observed"].as_str() else { continue };
        let observed = observed.trim_matches('"').replace("\\n", "");
        let Some((length, control)) = observed.split_once(' ') else { continue };
        let length: usize = length.parse().unwrap();
        assert!(length <= 7 || (9..=20).contains(&length), "{observed}");
        lengths.push(length);
        controls += usize::from(control == "1");
    }
    assert!(lengths.iter().filter(|length| **length != 4).count() >= 3 && controls > 0, "{lengths:?} {controls}");

    assert!(text.contains(r#"observed "[a]""#), "{text}");
    let crashes: Vec<PathBuf> = fs::read_dir(workspace.0.join("artifacts/crashes"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    let mut lines: Vec<u64> = crashes
        .iter()
        .filter_map(|path| read_json(path)["regression_plan"]["envar"]["case"]["line"]["line"].as_u64())
        .collect();
    lines.sort();
    assert_eq!(lines, [1, 2, 3], "{crashes:?}");
    let line_case = crashes
        .iter()
        .find(|path| read_json(path)["regression_plan"]["envar"]["case"]["line"]["line"] == 3)
        .expect("a crash record for line 3");
    assert_eq!(read_json(line_case)["artifact_version"], 6);
    let replay = stderr(call("replay", &experiment, Some(line_case)), 1);
    assert!(replay.contains("stays-base"), "{replay}");

    fs::write(workspace.0.join("values.txt"), "a\n\nother\n").unwrap();
    let refused = stderr(call("replay", &experiment, Some(line_case)), 2);
    assert!(refused.contains("the file of PICK in step 'lines' changed since line 3 was saved"), "{refused}");
}

#[test]
fn envar_absent_mode_starts_the_command_without_the_variable() {
    let workspace = Workspace::new();
    let experiment = workspace.prepare(&RawOrigin("http://127.0.0.1:9"), 5, json!([{
        "id":"show", "protocol":"cli", "print": true,
        "command":["/bin/sh", "-c", "printf '%s' \"${GONE-unset}\""],
        "env":{"GONE":"here"},
        "cases":{"mutators":[{"use":"envar", "variables":["GONE"], "mode":"absent"}]},
        "oracles":[{"id":"stays-here", "use":"assert", "select":"process.stdout", "expect":{"equals":"here"}}]
    }]), json!({}));
    let text = stderr(call("run", &experiment, None), 1);
    assert!(text.contains("GONE={{absent}}   (1 case)"), "{text}");
    assert!(text.contains(r#"expected "here", observed "unset""#), "{text}");
    let crash = fs::read_dir(workspace.0.join("artifacts/crashes")).unwrap().next().unwrap().unwrap().path();
    assert_eq!(read_json(&crash)["regression_plan"]["envar"]["case"], "unset");
    let replay = stderr(call("replay", &experiment, Some(&crash)), 1);
    assert!(replay.contains("stays-here"), "{replay}");
}

#[test]
fn envar_catalogs_and_list_values_enumerate_named_cases_that_replay() {
    let workspace = Workspace::new();
    let experiment = workspace.prepare(&RawOrigin("http://127.0.0.1:9"), 40, json!([{
        "id":"show", "protocol":"cli", "print": true,
        "command":["/bin/sh", "-c", "printf '%s|%s|%s' \"${#EDGE}\" \"$WILD\" \"$SAME_A$SAME_B\""],
        "env":{"EDGE":"e", "WILD":"w", "SAME_A":"a", "SAME_B":"b"},
        "cases":{"mutators":[
            {"use":"envar", "variables":["EDGE"], "mode":"edge_cases"},
            {"use":"envar", "variables":["WILD"], "mode":"unconstrained"},
            {"use":"envar", "variables":["SAME_A", "SAME_B"], "values":["x", "y"]}
        ]},
        "oracles":[{"id":"unchanged", "use":"assert", "select":"process.stdout", "expect":{"equals":"1|w|ab"}}]
    }]), json!({}));
    stderr(call("validate", &experiment, None), 0);
    let text = stderr(call("run", &experiment, None), 1);
    assert!(text.contains("EDGE={{edge_cases}}   (5 cases)"), "{text}");
    assert!(text.contains("WILD={{unconstrained}}   (8 cases)"), "{text}");
    assert!(text.contains("for VAR in 2 variables, one per case (4 cases):\n  VAR={{values}}"), "{text}");
    assert!(text.contains("Enumeration cases: 17"), "{text}");
    let crashes: Vec<PathBuf> = fs::read_dir(workspace.0.join("artifacts/crashes"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(crashes.len(), 17, "{crashes:?}");
    let script = crashes
        .iter()
        .find(|path| read_json(path)["regression_plan"]["envar"]["case"]["catalog"] == "script_tag")
        .expect("a saved script_tag case");
    let replay = stderr(call("replay", &experiment, Some(script)), 1);
    assert!(replay.contains("</script>"), "{replay}");
}

#[test]
fn envar_all_and_spec_vary_the_variables_no_other_mutator_takes() {
    let workspace = Workspace::new();
    fs::write(workspace.0.join("app.spec.yaml"), "B: { bool: {} }\nD: { bool: {} }\nE: { bool: {}, used_when: { C: prod } }\n").unwrap();
    let step = |mutators: Value| json!([{
        "id":"show", "protocol":"cli", "print": true,
        "command":["/bin/sh", "-c", "printf '%s|%s|%s|%s' \"${A-}\" \"${B-}\" \"${C-}\" \"${D-}\""],
        "env":{"A":"a", "B":"b", "C":"c"},
        "cases":{"mutators": mutators},
        "oracles":[{"id":"unchanged", "use":"assert", "select":"process.stdout", "expect":{"equals":"a|b|c|"}}]
    }]);

    let experiment = workspace.prepare(&RawOrigin("http://127.0.0.1:9"), 20, step(json!([
        {"use":"envar", "variables":["A"], "values":["x"]},
        {"use":"envar", "variables":"all", "mode":"absent"}
    ])), json!({}));
    let text = stderr(call("run", &experiment, None), 1);
    assert!(text.contains("for VAR in 2 variables, one per case (2 cases):\n  VAR={{absent}}"), "{text}");
    assert!(text.contains("Enumeration cases: 3"), "{text}");

    let experiment = workspace.prepare(&RawOrigin("http://127.0.0.1:9"), 20, step(json!([
        {"use":"envar", "variables":"spec", "spec":"./app.spec.yaml", "mode":"edge_cases"}
    ])), json!({}));
    let text = stderr(call("run", &experiment, None), 1);
    assert!(text.contains("for VAR in 2 variables, one per case (10 cases):\n  VAR={{edge_cases}}"), "{text}");
    assert!(text.contains("skipped: E (used when C=prod)"), "{text}");
    let crashes: Vec<PathBuf> = fs::read_dir(workspace.0.join("artifacts/crashes")).unwrap().map(|entry| entry.unwrap().path()).collect();
    let injected = crashes
        .iter()
        .find(|path| read_json(path)["regression_plan"]["envar"]["variable"] == "D")
        .expect("a case for D");
    stderr(call("replay", &experiment, Some(injected)), 1);

    let experiment = workspace.prepare(&RawOrigin("http://127.0.0.1:9"), 20, step(json!([
        {"use":"envar", "variables":"spec", "spec":"./app.spec.yaml", "only":["D"], "mode":"absent"}
    ])), json!({}));
    let text = stderr(call("run", &experiment, None), 0);
    assert!(text.contains("D={{absent}}   (1 case)"), "{text}");
    let experiment = workspace.prepare(&RawOrigin("http://127.0.0.1:9"), 20, step(json!([
        {"use":"envar", "variables":["A"], "values":["x"]},
        {"use":"envar", "variables":["A"], "mode":"absent"}
    ])), json!({}));
    assert!(stderr(call("validate", &experiment, None), 2).contains("'A' appears in more than one mutator"));
}

#[test]
fn envar_rejects_fields_it_would_ignore() {
    let workspace = Workspace::new();
    fs::write(workspace.0.join("values.txt"), "a\n").unwrap();
    let cases = [
        (json!({"use":"envar", "variables":["V"], "mode":"alpha", "length":{"max":20}}), "requires 'reference'"),
        (json!({"use":"envar", "variables":["V"], "path":"./values.txt", "length":{"reference":4}}), "'length' requires 'mode'"),
        (json!({"use":"envar", "variables":["V"], "mode":"num", "path":"./values.txt"}), "only one of 'mode', 'path' or 'values'"),
        (json!({"use":"envar", "variables":["V"], "values":["a"], "mode":"num"}), "only one of 'mode', 'path' or 'values'"),
        (json!({"use":"envar", "variables":["V"], "values":[]}), "'values' must contain at least one entry"),
        (json!({"use":"envar", "variables":["V"], "mode":"edge_cases", "length":{"reference":4}}), "edge_cases takes no 'length'"),
        (json!({"use":"envar", "variables":{"V":{"value":"x"}}, "values":["a"]}), "per variable"),
        (json!({"use":"envar", "variables":["V"], "mode":"num", "fields":["V"]}), "'fields' does not apply"),
        (json!({"use":"envar", "variables":["V"], "mode":"num", "seed":3}), "'seed' does not apply"),
        (json!({"use":"envar", "variables":{"V":{"value":"x"}}, "mode":"num"}), "per variable"),
        (json!({"use":"envar", "variables":{"V":{"value":"x", "path":"./values.txt"}}}), "only one of"),
        (json!({"use":"envar", "variables":["V"], "mode":"alpha", "only":["V"]}), "'only' requires mode: spec"),
        (json!({"use":"envar", "variables":"spec", "mode":"absent"}), "variables: spec requires 'spec'"),
        (json!({"use":"envar", "variables":"some", "mode":"absent"}), "expected a list, a map, 'all' or 'spec'"),
        (json!({"use":"envfile"}), "use: envfile requires 'file'"),
        (json!({"use":"envfile", "file":".env"}), "must be a destination of workdir.copy"),
        (json!({"use":"envfile", "file":".env", "fields":["x"]}), "'fields' does not apply to 'use: envfile'"),
        (json!({"use":"envar", "variables":["V"], "mode":"absent", "file":".env"}), "file is an option of use: envfile"),
        (json!({"use":"envar", "variables":["V"], "mode":"absent", "length":{"reference":4}}), "absent takes no 'length'"),
    ];
    for (mutator, expected) in cases {
        let experiment = workspace.prepare(&RawOrigin("http://127.0.0.1:9"), 5, json!([{
            "id":"s", "protocol":"cli", "command":["/bin/true"], "env":{"V":"x"},
            "cases":{"mutators":[mutator]}
        }]), json!({}));
        let output = stderr(call("validate", &experiment, None), 2);
        assert!(output.contains(expected), "{expected}: {output}");
    }
}

const KEY_FILE_APP: &str = r##"
import os, stat, sys
path = os.environ.get("KEY_FILE", "key.txt")
if not path:
    print("KEY_FILE (process): must not be empty", file=sys.stderr); sys.exit(1)
try:
    info = os.stat(path)
except OSError:
    print("KEY_FILE (process): missing", file=sys.stderr); sys.exit(1)
if not stat.S_ISREG(info.st_mode):
    print("KEY_FILE (process): not a regular file", file=sys.stderr); sys.exit(1)
if info.st_mode & 0o037:                       # 0o077 would be right
    print("KEY_FILE (process): permissions too open", file=sys.stderr); sys.exit(1)
if info.st_size > 16:
    print("KEY_FILE (process): too large", file=sys.stderr); sys.exit(1)
try:
    open(path).read()
except OSError:
    print("KEY_FILE (process): unreadable", file=sys.stderr); sys.exit(1)
"##;

#[test]
fn file_specs_check_permissions_and_size_from_the_variable_file() {
    use std::os::unix::fs::PermissionsExt;
    let workspace = Workspace::new();
    fs::write(workspace.0.join("app.py"), KEY_FILE_APP).unwrap();
    fs::write(workspace.0.join("key.txt"), "abc\n").unwrap();
    fs::set_permissions(workspace.0.join("key.txt"), fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(workspace.0.join("app.spec.yaml"), "KEY_FILE: { file: { readable: true, max_mode: \"0600\", max_size: 16 } }\n").unwrap();
    let experiment = workspace.prepare(&RawOrigin("http://127.0.0.1:9"), 40, json!([{
        "id":"app", "protocol":"cli", "print": true,
        "command":["/usr/bin/env", "python3", "-I", "app.py"],
        "env":{"PATH":"/usr/bin:/bin", "KEY_FILE":"key.txt"},
        "workdir":{"copy":["app.py", "key.txt"]},
        "cases":{"mutators":[{"use":"envar", "mode":"spec", "spec":"./app.spec.yaml"}]},
        "oracles":[{"id":"base-runs", "use":"assert", "select":"process.exit_code", "expect":{"equals":0}}]
    }]), json!({}));
    let mut document = read_json(&experiment);
    document["experiment"].as_object_mut().unwrap().remove("adapters");
    document["experiment"]["protocols"] = json!({});
    fs::write(&experiment, document.to_string()).unwrap();
    let text = stderr(call("run", &experiment, None), 1);

    assert!(text.contains("KEY_FILE={{spec}}   (11 cases)"), "{text}");
    assert!(text.contains("startup:refuses · app · KEY_FILE=group_readable · exited 0"), "{text}");
    for refused in ["other_readable", "group_writable", "other_writable", "too_large", "missing", "unreadable"] {
        assert!(!text.contains(&format!("KEY_FILE={refused} ·")), "{refused}\n{text}");
    }
    let crashes: Vec<PathBuf> = fs::read_dir(workspace.0.join("artifacts/crashes")).unwrap().map(|entry| entry.unwrap().path()).collect();
    assert_eq!(crashes.len(), 1, "{crashes:?}");
    stderr(call("replay", &experiment, Some(&crashes[0])), 1);
}

const DOTENV_APP: &str = r##"
import sys
try:
    data = open(".env", "rb").read()
except IsADirectoryError:
    print(".env must be a file", file=sys.stderr); sys.exit(1)
except PermissionError:
    print(".env could not be read", file=sys.stderr); sys.exit(1)
if len(data) > 2000:
    print(".env is too large", file=sys.stderr); sys.exit(1)
try:
    text = data.decode()
except UnicodeDecodeError:
    print(".env is not UTF-8", file=sys.stderr); sys.exit(1)
seen = set()
for number, line in enumerate(text.split("\n"), 1):
    if not line or line.startswith("#"):
        continue
    if "\0" in line:
        sys.exit(101)                                              # a panic
    if "\r" in line:
        print("bad character", file=sys.stderr); sys.exit(1)       # no line
    if "=" not in line:
        print(f".env line {number}: expected NAME=value", file=sys.stderr); sys.exit(1)
    name, value = line.split("=", 1)
    if value.startswith('"') and not value.endswith('"'):
        print(f".env line {number}: bad quotes in {value}", file=sys.stderr); sys.exit(1)  # echoes
    if name in seen:
        print(f".env line {number}: duplicate", file=sys.stderr); sys.exit(1)
    if not name.startswith("APP_") or name != name.upper():
        print(f".env line {number}: invalid name", file=sys.stderr); sys.exit(1)
    seen.add(name)
# Unknown and prohibited names are accepted: wrong on purpose.
"##;

#[test]
fn envfile_breaks_the_copied_file_one_way_per_case_and_judges_the_refusal() {
    let workspace = Workspace::new();
    fs::write(workspace.0.join("app.py"), DOTENV_APP).unwrap();
    fs::write(workspace.0.join("base.env"), "APP_MODE=dev\nAPP_LEVEL=info\n").unwrap();
    let experiment = workspace.prepare(&RawOrigin("http://127.0.0.1:9"), 40, json!([{
        "id":"app", "protocol":"cli", "print": true,
        "command":["/usr/bin/env", "python3", "-I", "app.py"],
        "env":{"PATH":"/usr/bin:/bin"},
        "workdir":{"copy":["app.py", {"from":"base.env", "to":".env"}]},
        "cases":{"mutators":[{"use":"envfile", "file":".env", "limits":{"file_bytes":2000}, "prohibited":["APP_SECRET"]}]},
        "oracles":[{"id":"base-runs", "use":"assert", "select":"process.exit_code", "expect":{"equals":0}}]
    }]), json!({}));
    let mut document = read_json(&experiment);
    document["experiment"].as_object_mut().unwrap().remove("adapters");
    document["experiment"]["protocols"] = json!({});
    fs::write(&experiment, document.to_string()).unwrap();
    stderr(call("validate", &experiment, None), 0);
    let text = stderr(call("run", &experiment, None), 1);

    assert!(text.contains(".env: {{envfile}}   (16 cases)"), "{text}");
    for expected in [
        "envfile:refuses · app · unknown_name · exited 0",
        "envfile:refuses · app · prohibited:APP_SECRET · exited 0",
        "envfile:refuses · app · nul_byte · exited 101 (panic or signal)",
        "envfile:refuses · app · lone_cr · exited 1 without naming line 2",
        "envfile:refuses · app · unclosed_quote · exited 1, printing the value",
        "envfile:refuses · app · text_after_quote · exited 1, printing the value",
    ] {
        assert!(text.contains(expected), "{expected}\n{text}");
    }
    for passed in ["duplicate_same", "lowercase_name", "export_prefix", "invalid_utf8", "unreadable", "directory", "file_too_large"] {
        assert!(!text.contains(&format!("· app · {passed} ·")), "{passed}\n{text}");
    }
    let crashes: Vec<PathBuf> = fs::read_dir(workspace.0.join("artifacts/crashes")).unwrap().map(|entry| entry.unwrap().path()).collect();
    assert_eq!(crashes.len(), 6, "{crashes:?}");
    for crash in &crashes {
        let record = read_json(crash);
        assert_eq!(record["artifact_version"], 8, "{record}");
        stderr(call("replay", &experiment, Some(crash)), 1);
    }
    assert_eq!(fs::read_to_string(workspace.0.join("base.env")).unwrap(), "APP_MODE=dev\nAPP_LEVEL=info\n");
}

#[test]
fn envfile_replay_checks_the_saved_base_and_keeps_legacy_selection() {
    use sha2::{Digest, Sha256};

    let workspace = Workspace::new();
    let first_source = workspace.0.join("first-source.env");
    let second_source = workspace.0.join("second-source.env");
    fs::write(&first_source, "FIRST=base\n").unwrap();
    fs::write(&second_source, "SECOND=base\n").unwrap();
    let observations = workspace.0.join("observations.txt");
    let target_starts = workspace.0.join("target-starts.txt");
    let port = target_port();
    workspace.write("openapi.yaml", &json!({"openapi": "3.1.0", "paths": {}}));
    let target_script = r#"
from http.server import BaseHTTPRequestHandler, HTTPServer
import sys

class Ready(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()

with HTTPServer(("127.0.0.1", int(sys.argv[1])), Ready) as server:
    with open(sys.argv[2], "a") as starts:
        starts.write("started\n")
    server.serve_forever()
"#;
    let script = r#"
from pathlib import Path
import sys

first = Path("first.env").read_text() == "FIRST=base\n"
second = Path("second.env").read_text() == "SECOND=base\n"
with open(sys.argv[1], "a") as observations:
    print(int(first), int(second), file=observations)
"#;
    let experiment = workspace.write("experiment.yaml", &json!({
        "version": 1,
        "experiment": {
            "name": "envfile-order",
            "max_cases": 4,
            "protocols": {"http": {
                "base_url": format!("http://127.0.0.1:{port}"), "openapi": "openapi.yaml"
            }},
            "target": {
                "command": ["python3", "-I", "-c", target_script, "${target.port}", target_starts],
                "ready": {"path": "/", "timeout_ms": 3000}
            },
            "steps": [{
                "id": "app",
                "protocol": "cli",
                "command": ["/usr/bin/env", "python3", "-I", "-c", script, observations],
                "env": {"PATH": "/usr/bin:/bin"},
                "workdir": {"copy": [
                    {"from": "first-source.env", "to": "first.env"},
                    {"from": "second-source.env", "to": "second.env"}
                ]},
                "cases": {"mutators": [
                    {"use": "envfile", "file": "first.env", "only": ["no_equals", "duplicate_same"]},
                    {"use": "envfile", "file": "second.env", "only": ["duplicate_same"]}
                ]}
            }]
        }
    }));

    let output = stderr(call("run", &experiment, None), 1);
    let run_file = record_path(&output, "Run record: ");
    let cases = run_file.parent().unwrap().join("cases");
    let records = [
        read_json(&cases.join("0001.json")),
        read_json(&cases.join("0002.json")),
        read_json(&cases.join("0003.json")),
    ];
    for (record, (file, name, bytes)) in records.iter().zip([
        ("first.env", "duplicate_same", "FIRST=base\n"),
        ("first.env", "no_equals", "FIRST=base\n"),
        ("second.env", "duplicate_same", "SECOND=base\n"),
    ]) {
        assert_eq!(record["artifact_version"], 8);
        let reference = &record["regression_plan"]["envfile"];
        assert_eq!(reference["file"], file);
        assert_eq!(reference["name"], name);
        assert_eq!(reference["base_sha256"], format!("{:x}", Sha256::digest(bytes)));
    }
    assert_eq!(fs::read_to_string(&observations).unwrap(), "1 1\n0 1\n0 1\n1 0\n");

    let second_case = cases.join("0003.json");
    for path in [cases.join("0001.json"), second_case.clone()] {
        let output = stderr(call("replay", &experiment, Some(&path)), 1);
        assert!(!output.contains("unverified"), "{output}");
    }

    let mut legacy = records[2].clone();
    legacy["artifact_version"] = json!(7);
    let reference = legacy["regression_plan"]["envfile"].as_object_mut().unwrap();
    reference.remove("file");
    reference.remove("base_sha256");
    let legacy_record = workspace.write("legacy.json", &legacy);
    let legacy_output = stderr(call("replay", &experiment, Some(&legacy_record)), 1);
    let warning = legacy_output.find("Original envfile base is unverified").unwrap();
    assert!(warning < legacy_output.find("Target ready:").unwrap(), "{legacy_output}");
    let ran = fs::read_to_string(&observations).unwrap();
    assert_eq!(ran, "1 1\n0 1\n0 1\n1 0\n0 1\n1 0\n0 1\n");
    let starts = fs::read_to_string(&target_starts).unwrap();
    assert_eq!(starts.lines().count(), 4);

    let mut saved = records[0].clone();
    saved["regression_plan"]["envfile"]["name"] = json!("missing");
    let unknown = workspace.write("missing-case.json", &saved);
    let output = stderr(call("replay", &experiment, Some(&unknown)), 2);
    assert!(output.contains("step 'app' no longer runs envfile case 'missing' for file 'first.env'"), "{output}");

    fs::write(&second_source, "SECOND=base\n# changed\n").unwrap();
    let output = stderr(call("replay", &experiment, Some(&second_case)), 2);
    assert!(output.contains("envfile base for file 'second.env' in step 'app' changed"), "{output}");
    assert_eq!(fs::read_to_string(&observations).unwrap(), ran);
    assert_eq!(fs::read_to_string(&target_starts).unwrap(), starts);

    fs::write(&second_source, "SECOND=base\n").unwrap();
    stderr(call("replay", &experiment, Some(&second_case)), 1);
    assert_eq!(fs::read_to_string(&observations).unwrap(), format!("{ran}1 0\n"));
    assert_eq!(fs::read_to_string(&first_source).unwrap(), "FIRST=base\n");
    assert_eq!(fs::read_to_string(&second_source).unwrap(), "SECOND=base\n");
}

const ENV_SERVICE: &str = r#"
import os, sys, http.server
if os.path.exists(".env"):
    sys.exit(4)                      # the experiment's .env must not leak in
if not os.path.exists("data.txt"):
    sys.exit(3)                      # workdir.copy must be in place
open("touched", "w").close()
mode = os.environ.get("MODE", "")
if mode not in ("dev", "prod"):
    print("MODE (process): must be dev or prod", file=sys.stderr); sys.exit(1)
token = os.environ.get("TOKEN", "")
if token != "abcd":
    print("bad TOKEN " + token, file=sys.stderr); sys.exit(1)   # echoes the value
if os.environ.get("PORT_HINT", "") == "":
    sys.exit(101)                    # a panic
# LEVEL is never checked: invalid values start anyway.
class Ready(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200); self.end_headers(); self.wfile.write(b"ok")
    def log_message(self, *args):
        pass
http.server.HTTPServer(("127.0.0.1", int(os.environ["PORT"])), Ready).serve_forever()
"#;

#[test]
fn service_steps_start_with_spec_violations_and_judge_the_refusal() {
    let workspace = Workspace::new();
    let port = target_port();
    fs::write(workspace.0.join("service.py"), ENV_SERVICE).unwrap();
    fs::write(workspace.0.join("data-source.txt"), "data").unwrap();
    fs::write(workspace.0.join(".env"), "MODE=dev\nLEVEL=info\nTOKEN=abcd\nPORT_HINT=x\nSECRET=super-secret-value\n").unwrap();
    fs::write(workspace.0.join("app.spec.yaml"), "MODE: { enum: [dev, prod], required: true }\nLEVEL: { enum: [info, warn] }\nTOKEN: { enum: [abcd] }\nPORT_HINT: { nonempty: {} }\n").unwrap();
    let experiment = workspace.prepare(&RawOrigin("http://127.0.0.1:9"), 50, json!([{
        "id":"serve", "protocol":"cli", "print": true,
        "command":["/usr/bin/env", "python3", "-I", "service.py"],
        "env_file":"./.env",
        "env":{"PORT": port.to_string(), "PATH": "/usr/bin:/bin", "API_TOKEN": "literal-token-value"},
        "workdir":{"copy":["service.py", {"from":"data-source.txt", "to":"data.txt"}]},
        "service":{"ready":{"url": format!("http://127.0.0.1:{port}/ready"), "timeout_ms": 3000}},
        "cases":{"mutators":[{"use":"envar", "mode":"spec", "spec":"./app.spec.yaml"}]},
        "oracles":[{"id":"base-starts", "use":"assert", "select":"process.ready", "expect":{"equals":true}}]
    }]), json!({}));
    let mut document = read_json(&experiment);
    document["experiment"]["hidden"] = json!(["SECRET", "API_TOKEN"]);
    document["experiment"].as_object_mut().unwrap().remove("adapters");
    document["experiment"]["protocols"] = json!({});
    fs::write(&experiment, document.to_string()).unwrap();
    stderr(call("validate", &experiment, None), 0);
    let text = stderr(call("run", &experiment, None), 1);

    assert!(text.contains("for VAR in 4 variables, one per case (21 cases):\n  VAR={{spec}}"), "{text}");
    assert!(!text.contains("MODE={{spec}}"), "{text}");
    assert!(text.contains(&format!("PORT=\"{port}\"")) && text.contains("(+5 variables from ./.env)"), "{text}");
    assert!(text.contains("API_TOKEN=\"[hidden]\"") && !text.contains("literal-token-value"), "{text}");
    let run = read_json(&record_path(&text, "Run record: "));
    assert!(run["baseline_case"]["step_results"][0]["oracle_verdicts"][0]["verdict"] == "pass", "{run}");
    for expected in [
        "startup:refuses · serve · LEVEL=other_word · started (ready)",
        "startup:refuses · serve · TOKEN=other_word · exited 1, echoing the value",
        "startup:refuses · serve · PORT_HINT=empty · exited 101 (panic or signal)",
        "startup:defaults · serve · TOKEN unset · exited 1 without TOKEN, which has a default: bad TOKEN",
        "startup:defaults · serve · PORT_HINT unset · exited 101 (panic or signal) without PORT_HINT",
    ] {
        assert!(text.contains(expected), "{expected}\n{text}");
    }
    assert!(!text.contains("· MODE") && !text.contains("LEVEL unset"), "{text}");
    assert!(!text.contains("super-secret-value"), "{text}");
    assert!(!workspace.0.join("touched").exists());

    let crashes: Vec<PathBuf> = fs::read_dir(workspace.0.join("artifacts/crashes"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(crashes.len(), 11, "{crashes:?}");
    for expected in ["TOKEN=non_unicode · exited 1, echoing the value", "PORT_HINT=non_unicode · started (ready)"] {
        assert!(text.contains(expected), "{expected}\n{text}");
    }
    for crash in &crashes {
        let record = read_json(crash);
        assert_eq!(record["artifact_version"], 6, "{record}");
        assert_eq!(record["regression_plan"]["openapi_fingerprints"], json!({}), "{record}");
        let replay = stderr(call("replay", &experiment, Some(crash)), 1);
        assert!(replay.contains("Replayed case:"), "{replay}");
    }
}

const CONFIG_APP: &str = r##"
import json, sys, time
try:
    config = json.load(open("config.json"))
except ValueError:
    print("config.json: invalid JSON", file=sys.stderr); sys.exit(1)
with open(sys.argv[1], "a") as seen:
    print(json.dumps(config, sort_keys=True), file=seen)
limit, name = config.get("limit"), config.get("name")
if isinstance(name, list):
    time.sleep(30)                                   # hangs
if type(limit) is int and limit < 0:
    sys.exit(101)                                    # a panic
if type(limit) is not int or type(name) is not str:
    print("config.json: bad limit or name", file=sys.stderr); sys.exit(1)
"##;

fn json_file_experiment(workspace: &Workspace, mutators: Value, exploration: Value) -> (PathBuf, PathBuf) {
    fs::write(workspace.0.join("app.py"), CONFIG_APP).unwrap();
    fs::write(workspace.0.join("base.json"), "{\"name\": \"app\", \"limit\": 5, \"items\": [1, 2]}\n").unwrap();
    let seen = workspace.0.join("seen.txt");
    let experiment = workspace.write("experiment.yaml", &json!({
        "version": 1,
        "experiment": {
            "name": "json-file", "max_cases": 40, "exploration": exploration,
            "protocols": {"cli": {"timeout_ms": 1500}},
            "steps": [{
                "id": "app", "protocol": "cli", "print": true, "debug": {"auto": 1},
                "command": ["/usr/bin/env", "python3", "-I", "app.py", seen],
                "env": {"PATH": "/usr/bin:/bin"},
                "workdir": {"copy": ["app.py", {"from": "base.json", "to": "config.json"}]},
                "cases": {"mutators": mutators},
                "oracles": [{"id": "base-runs", "use": "assert", "select": "process.exit_code", "expect": {"one_of": [0, 1]}}]
            }]
        }
    }));
    (experiment, seen)
}

#[test]
fn capped_variants_keep_their_order_numbers_and_replay_identity() {
    let workspace = Workspace::new();
    workspace.write("config.json", &json!({"name":"baseline"}));
    fs::write(workspace.0.join("values.txt"), "baseline\nAlpha\nAlpha\nBeta\n").unwrap();

    for (limit, expected_variants, stop) in [
        (1, &[][..], "MaxCasesReached"),
        (2, &[(2, "Alpha")][..], "MaxCasesReached"),
        (4, &[(2, "Alpha"), (4, "Beta")][..], "EnumerationComplete"),
    ] {
        let path = workspace.write("experiment.json", &json!({"version":1,"experiment":{
            "name":"bounded-plan","max_cases":limit,"protocols":{},
            "steps":[{
                "id":"app","protocol":"cli","command":["/bin/true"],"env":{"LABEL":"base"},
                "workdir":{"copy":["config.json"]},
                "cases":{"mutators":[
                    {"use":"json","file":"config.json","fields":["name"],"path":"values.txt"},
                    {"use":"envar","variables":["LABEL"],"values":["variant"]}
                ]}
            }]
        }}));
        let output = stderr(call("run", &path, None), 0);
        if limit < 4 {
            assert!(output.contains(&format!("Enumeration cases: {} of 3", limit - 1)), "{output}");
        } else {
            assert!(output.contains("Enumeration cases: 3"), "{output}");
        }
        let run_file = record_path(&output, "Run record: ");
        let run = read_json(&run_file);
        assert_eq!(run["stop_reason"], stop);
        assert_eq!(run["counters"]["cases_executed"], limit);
        assert_eq!(run["baseline_case"]["case_number"], 0);
        assert_eq!(run["cases"].as_array().unwrap().len(), (limit - 1) as usize);
        for (index, &(line, value)) in expected_variants.iter().enumerate() {
            let number = index + 1;
            let case = &run["cases"][index];
            assert_eq!(case["case_number"], number);
            let variant_id = &case["regression_plan"]["variant"]["variant_id"];
            assert_eq!(variant_id["kind"], "line");
            assert_eq!(variant_id["option"]["line"], line);

            let saved = run_file.with_file_name("cases").join(format!("{number:04}.json"));
            let replay = stderr(call("replay", &path, Some(&saved)), 0);
            assert!(replay.contains(&format!("change: config.json:name = \"{value}\"")), "{replay}");
        }
        if limit == 4 {
            let envar = &run["cases"][2];
            assert_eq!(envar["case_number"], 3);
            assert_eq!(envar["regression_plan"]["envar"]["variable"], "LABEL");
        }
    }
}

#[test]
fn json_file_mutations_change_one_field_per_case_and_judge_how_the_program_ends() {
    let workspace = Workspace::new();
    let (experiment, seen) = json_file_experiment(&workspace, json!([
        {"use": "json", "file": "config.json", "fields": ["limit", "name"], "mode": "schema"},
        {"use": "json", "file": "config.json", "fields": ["items.1"], "values": [7]}
    ]), json!({"strategy": "enumerate"}));
    stderr(call("validate", &experiment, None), 0);
    let text = stderr(call("run", &experiment, None), 1);

    assert!(text.contains("config.json: {limit, name}={{schema}}   (one field per case)"), "{text}");
    assert!(text.contains("config.json: items.1={{edge_cases}}   (plus 1 custom values)"), "{text}");
    assert!(
        text.lines().any(|line| line.starts_with("config.json: ") && line.contains("   (was: ")),
        "{text}"
    );
    for expected in [
        "file:handled · app · config.json:limit=negative_one · exited 101 (panic or signal)",
        "file:handled · app · config.json:name=wrong_type_array · did not exit before the timeout",
    ] {
        assert!(text.contains(expected), "{expected}\n{text}");
    }
    assert!(text.contains("rule base-runs: fail; expected 0 or 1, observed 101"), "{text}");
    assert!(text.contains("rule file:handled: fail; expected a clean end, accepting or refusing the file"), "{text}");
    assert!(text.contains("Findings: 3"), "{text}");
    let lines: Vec<Value> = fs::read_to_string(&seen).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(lines[0], json!({"name": "app", "limit": 5, "items": [1, 2]}));
    assert!(lines.contains(&json!({"name": "app", "limit": 5, "items": [1, 7]})), "{lines:?}");
    assert!(lines.contains(&json!({"name": "app", "items": [1, 2]})), "{lines:?}");
    assert_eq!(lines.len(), 1 + 9 + 6 + 6, "{lines:?}");

    let crashes: Vec<PathBuf> = fs::read_dir(workspace.0.join("artifacts/crashes")).unwrap().map(|entry| entry.unwrap().path()).collect();
    assert_eq!(crashes.len(), 2, "{crashes:?}");
    for crash in &crashes {
        stderr(call("replay", &experiment, Some(crash)), 1);
    }
    assert_eq!(fs::read_to_string(workspace.0.join("base.json")).unwrap(), "{\"name\": \"app\", \"limit\": 5, \"items\": [1, 2]}\n");

    fs::write(workspace.0.join("base.json"), "{\"name\": \"app\", \"limit\": 6, \"items\": [1, 2]}\n").unwrap();
    let crash = crashes.iter().find(|crash| fs::read_to_string(crash).unwrap().contains("negative_one")).unwrap();
    assert!(stderr(call("replay", &experiment, Some(crash)), 2).contains("the source of config.json in step 'app' changed"));
}

#[test]
fn a_random_case_says_what_it_changed_in_the_crash_line_the_record_and_replay() {
    let workspace = Workspace::new();
    let (experiment, _) = json_file_experiment(&workspace, json!([
        {"use": "json", "file": "config.json", "fields": ["limit"], "mode": "schema"}
    ]), json!({"strategy": "fuzz", "duration_s": 60, "max_execs": 60, "seed": 4}));
    let mut document = read_json(&experiment);
    document["experiment"]["max_cases"] = json!(1);
    fs::write(&experiment, document.to_string()).unwrap();
    let text = stderr(call("run", &experiment, None), 1);

    let line = text.lines().find(|line| line.starts_with("crash: file:handled · app · random case (seed 4, iteration ")).expect(&text);
    assert!(line.contains("): config.json:limit = -"), "{line}");
    assert!(line.contains("(was: 5)"), "{line}");
    let summary = text.find("change: config.json:limit = -").expect(&text);
    assert!(text[summary..].contains("case record:"), "{text}");

    let crashes: Vec<PathBuf> = fs::read_dir(workspace.0.join("artifacts/crashes")).unwrap().map(|entry| entry.unwrap().path()).collect();
    let record = read_json(&crashes[0]);
    let changes = record["changes"].as_array().expect("changes");
    assert!(changes[0].as_str().unwrap().starts_with("config.json:limit = -"), "{record}");
    let replayed = stderr(call("replay", &experiment, Some(&crashes[0])), 1);
    assert!(replayed.contains(&format!("change: {}", changes[0].as_str().unwrap())), "{replayed}");
}

#[test]
fn replay_verifies_body_and_fuzz_sources_before_launch() {
    for (mutator, exploration, max_cases, case_kind, legacy_version) in [
        (
            json!([{"use":"body","file":"config.json","byte_sizes":[3],"expect":"refuses"}]),
            json!({"strategy":"enumerate"}),
            2,
            "body_case",
            9,
        ),
        (
            json!([
                {"use":"json","file":"config.json","fields":["token"],"path":"values.txt","expect":"refuses"},
                {"use":"json","file":"config.json","fields":["token"],"mode":"alpha","length":{"reference":7,"max":20},"expect":"refuses"}
            ]),
            json!({"strategy":"fuzz","duration_s":10,"max_execs":2,"seed":3}),
            1,
            "fuzz",
            2,
        ),
    ] {
        let workspace = Workspace::new();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let target_marker = workspace.0.join("target-started");
        let step_marker = workspace.0.join("step-started");
        let base = workspace.0.join("base.json");
        let values = workspace.0.join("values.txt");
        let original_base = br#"{"token":"fixture"}"#;
        let original_values = b"alternate\n";
        fs::write(&base, original_base).unwrap();
        fs::write(&values, original_values).unwrap();
        let script = r#"
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer

class Ready(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()

open(sys.argv[2], "a").close()
HTTPServer(("127.0.0.1", int(sys.argv[1])), Ready).serve_forever()
"#;
        workspace.write("openapi.json", &json!({"openapi":"3.1.0","paths":{}}));
        let experiment = workspace.write("experiment.json", &json!({"version":1,"experiment":{
            "name":"replay-sources","max_cases":max_cases,"exploration":exploration,
            "protocols":{"http":{"base_url":format!("http://{address}"),"openapi":"openapi.json"}},
            "target":{
                "command":["python3","-I","-c",script,"${target.port}",target_marker],
                "ready":{"path":"/health"}
            },
            "steps":[{
                "id":"app","protocol":"cli",
                "command":["/bin/sh","-c","touch \"$1\"","sh",step_marker],
                "workdir":{"copy":[{"from":"base.json","to":"config.json"}]},
                "cases":{"mutators":mutator}
            }]
        }}));
        stderr(call("run", &experiment, None), 1);
        let record_path = fs::read_dir(workspace.0.join("artifacts/crashes"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| read_json(path)["regression_plan"][case_kind].is_object())
            .expect("a saved mutation case");
        let record = read_json(&record_path);
        let sources = &record["regression_plan"]["source_fingerprints"]["app"];
        assert_eq!(record["artifact_version"], 10);
        assert_eq!(sources["base.json"].as_str().unwrap().len(), 64);
        assert_eq!(sources["values.txt"].is_string(), case_kind == "fuzz");
        let replayed = stderr(call("replay", &experiment, Some(&record_path)), 1);
        assert!(!replayed.contains("sources are unverified"));
        fs::remove_file(&target_marker).unwrap();
        fs::remove_file(&step_marker).unwrap();

        let reject = |path: &Path, fragments: &[&str]| {
            let output = stderr(call("replay", &experiment, Some(path)), 2);
            for fragment in fragments {
                assert!(output.contains(fragment), "missing {fragment:?} in {output}");
            }
            assert!(!target_marker.exists());
            assert!(!step_marker.exists());
        };

        fs::write(&base, br#"{"token":"changed"}"#).unwrap();
        reject(&record_path, &["source fingerprint", "base.json", "step 'app'"]);
        fs::remove_file(&base).unwrap();
        reject(&record_path, &["base.json", "step 'app'"]);
        fs::write(&base, original_base).unwrap();
        if case_kind == "fuzz" {
            fs::write(&values, b"other\n").unwrap();
            reject(&record_path, &["source fingerprint", "values.txt", "step 'app'"]);
            fs::write(&values, original_values).unwrap();
            workspace.write(
                "openapi.json",
                &json!({"openapi":"3.1.0","paths":{},"info":{"title":"changed","version":"1"}}),
            );
            reject(&record_path, &["contract has changed", "openapi.json"]);
            workspace.write("openapi.json", &json!({"openapi":"3.1.0","paths":{}}));
        }

        let mut malformed = record.clone();
        malformed["regression_plan"]["source_fingerprints"]["app"]["base.json"] = json!("bad");
        let malformed_path = workspace.write("malformed.json", &malformed);
        reject(&malformed_path, &["invalid source fingerprint", "base.json", "step 'app'"]);

        malformed["regression_plan"]["source_fingerprints"] = json!({});
        let omitted_source = workspace.write("omitted-source.json", &malformed);
        reject(&omitted_source, &["source fingerprint", "base.json", "step 'app'"]);

        let mut older = record;
        older["regression_plan"].as_object_mut().unwrap().remove("source_fingerprints");
        let missing = workspace.write("missing-fingerprints.json", &older);
        reject(&missing, &["version 10 requires source_fingerprints"]);

        older["artifact_version"] = json!(legacy_version);
        let older_path = workspace.write("legacy.json", &older);
        let output = stderr(call("replay", &experiment, Some(&older_path)), 1);
        assert!(output.contains("Original mutation sources are unverified"), "{output}");
        assert!(target_marker.exists());
        assert!(step_marker.exists());
    }
}

#[test]
fn body_edits_on_a_file_replay_from_the_seed_and_skip_the_step_oracles() {
    let workspace = Workspace::new();
    let (experiment, seen) = json_file_experiment(&workspace, json!([
        {"use": "body", "file": "config.json", "mode": "raw", "edits": {"max": 3}}
    ]), json!({"strategy": "fuzz", "duration_s": 60, "max_execs": 40, "seed": 3}));
    let app = CONFIG_APP.replace("try:\n    config", "if \"\\\\\" in open(\"config.json\").read():\n    sys.exit(101)\ntry:\n    config");
    fs::write(workspace.0.join("app.py"), app).unwrap();
    let mut document = read_json(&experiment);
    document["experiment"]["steps"][0]["oracles"] = json!([{"id": "base-runs", "use": "assert", "select": "process.exit_code", "expect": {"equals": 0}}]);
    fs::write(&experiment, document.to_string()).unwrap();
    stderr(call("validate", &experiment, None), 0);
    let text = stderr(call("run", &experiment, None), 1);

    assert!(text.contains("config.json: {{body raw}}   (random edits, 1 to 3 per case)"), "{text}");
    assert!(text.contains("file:handled · app · random case (seed 3, iteration"), "{text}");
    assert!(!text.contains("rule base-runs: fail"), "{text}");
    assert!(fs::read_to_string(&seen).unwrap().lines().count() < 41);
    let crashes: Vec<PathBuf> = fs::read_dir(workspace.0.join("artifacts/crashes")).unwrap().map(|entry| entry.unwrap().path()).collect();
    assert!(!crashes.is_empty());
    for crash in &crashes {
        stderr(call("replay", &experiment, Some(crash)), 1);
    }
}

const TOKEN_APP: &str = r##"
import json, sys
try:
    token = json.load(open("config.json"))["token"]
except (ValueError, KeyError, TypeError):
    sys.exit(1)
with open(sys.argv[1], "a") as seen:
    print(token, file=seen)
sys.exit(0 if token == "0123456789abcdef0123456789abcdef" else 1)
"##;

#[test]
fn flips_change_exactly_that_many_characters_of_a_file_field() {
    let workspace = Workspace::new();
    let token = "0123456789abcdef0123456789abcdef";
    fs::write(workspace.0.join("app.py"), TOKEN_APP).unwrap();
    fs::write(workspace.0.join("base.json"), format!("{{\"token\": \"{token}\"}}\n")).unwrap();
    let seen = workspace.0.join("seen.txt");
    let experiment = workspace.write("experiment.yaml", &json!({
        "version": 1,
        "experiment": {
            "name": "flips", "max_cases": 10,
            "exploration": {"strategy": "fuzz", "duration_s": 60, "max_execs": 30, "seed": 5},
            "protocols": {"cli": {"timeout_ms": 1500}},
            "steps": [{
                "id": "app", "protocol": "cli", "print": true,
                "command": ["/usr/bin/env", "python3", "-I", "app.py", seen],
                "env": {"PATH": "/usr/bin:/bin"},
                "workdir": {"copy": ["app.py", {"from": "base.json", "to": "config.json"}]},
                "cases": {"mutators": [
                    {"use": "json", "file": "config.json", "fields": ["token"], "mode": "hex", "flips": 2, "expect": "refuses"},
                    {"use": "body", "file": "config.json", "mode": "num", "flips": 1}
                ]},
                "oracles": [{"id": "base-accepts", "use": "assert", "select": "process.exit_code", "expect": {"equals": 0}}]
            }]
        }
    }));
    stderr(call("validate", &experiment, None), 0);
    let text = stderr(call("run", &experiment, None), 0);

    assert!(text.contains("config.json: token={{hex}}   (replaces 2 characters of the original)"), "{text}");
    assert!(text.contains("config.json: {{body num}}   (replaces 1 character per case)"), "{text}");
    assert!(text.contains("Findings: 0"), "{text}");
    let tokens: Vec<String> = fs::read_to_string(&seen).unwrap().lines().map(str::to_owned).collect();
    assert_eq!(tokens[0], token);
    let flipped: Vec<&String> = tokens.iter().filter(|seen| seen.as_str() != token).collect();
    assert!(flipped.len() >= 5, "{tokens:?}");
    for value in &flipped {
        let differences = value.chars().zip(token.chars()).filter(|(new, old)| new != old).count();
        assert_eq!(value.len(), token.len(), "{value}");
        assert!(differences == 2 || differences == 1, "{value}");
        assert!(value.chars().all(|character| character.is_ascii_digit() || ('a'..='f').contains(&character)), "{value}");
    }
    assert_eq!(fs::read_to_string(workspace.0.join("base.json")).unwrap(), format!("{{\"token\": \"{token}\"}}\n"));
}

const SWEEP_TOKEN: &str = "0123456789abcdef0123456789abcdef";

fn sweep_experiment(workspace: &Workspace, app: &str, mutators: Value, exploration: Value) -> (PathBuf, PathBuf) {
    fs::write(workspace.0.join("app.py"), app).unwrap();
    fs::write(workspace.0.join("base.json"), format!("{{\"token\": \"{SWEEP_TOKEN}\"}}\n")).unwrap();
    let seen = workspace.0.join("seen.txt");
    let _ = fs::remove_file(&seen);
    let experiment = workspace.write("experiment.yaml", &json!({
        "version": 1,
        "experiment": {
            "name": "flips-sweep", "max_cases": 40, "exploration": exploration,
            "protocols": {"cli": {"timeout_ms": 1500}},
            "steps": [{
                "id": "app", "protocol": "cli", "print": true,
                "command": ["/usr/bin/env", "python3", "-I", "app.py", seen],
                "env": {"PATH": "/usr/bin:/bin", "TOKEN": SWEEP_TOKEN},
                "workdir": {"copy": ["app.py", {"from": "base.json", "to": "config.json"}]},
                "cases": {"mutators": mutators},
                "oracles": [{"id": "base-accepts", "use": "assert", "select": "process.exit_code", "expect": {"equals": 0}}]
            }]
        }
    }));
    (experiment, seen)
}

fn changed_characters(value: &str) -> usize {
    value.chars().zip(SWEEP_TOKEN.chars()).filter(|(new, old)| new != old).count()
}

fn seen_tokens(seen: &Path) -> Vec<String> {
    fs::read_to_string(seen).unwrap().lines().map(str::to_owned).collect()
}

#[test]
fn a_flip_sweep_enumerates_each_count_in_order_and_replays_by_name() {
    let workspace = Workspace::new();
    let mutators = json!([{"use": "json", "file": "config.json", "fields": ["token"], "mode": "hex",
        "flips": {"min": 1, "max": 3, "each": 2}, "expect": "refuses"}]);
    let (experiment, seen) = sweep_experiment(&workspace, TOKEN_APP, mutators.clone(), json!({"strategy": "enumerate"}));
    stderr(call("validate", &experiment, None), 0);
    let text = stderr(call("run", &experiment, None), 0);
    assert!(text.contains("config.json: token={{hex}}   (replaces 1 to 3 characters of the original, 2 cases each)"), "{text}");
    assert!(text.contains("Cases: 7"), "{text}");
    let tokens = seen_tokens(&seen);
    assert_eq!(tokens[0], SWEEP_TOKEN);
    assert_eq!(tokens[1..].iter().map(|token| changed_characters(token)).collect::<Vec<_>>(), [1, 1, 2, 2, 3, 3]);

    let accepting = TOKEN_APP.replace("sys.exit(0 if token == \"0123456789abcdef0123456789abcdef\" else 1)", "sys.exit(0)");
    let (experiment, _) = sweep_experiment(&workspace, &accepting, mutators, json!({"strategy": "enumerate"}));
    let text = stderr(call("run", &experiment, None), 1);
    for expected in ["file:refuses · app · config.json:token=flips 1 #1 · exited 0", "file:refuses · app · config.json:token=flips 3 #2 · exited 0"] {
        assert!(text.contains(expected), "{expected}\n{text}");
    }
    let crashes: Vec<PathBuf> = fs::read_dir(workspace.0.join("artifacts/crashes")).unwrap().map(|entry| entry.unwrap().path()).collect();
    assert_eq!(crashes.len(), 6, "{crashes:?}");
    for crash in &crashes {
        stderr(call("replay", &experiment, Some(crash)), 1);
    }
}

#[test]
fn envar_and_body_sweeps_are_enumerated_cases_too() {
    let workspace = Workspace::new();
    let env_app = "import os, sys\nwith open(sys.argv[1], 'a') as seen:\n    print(os.environ['TOKEN'], file=seen)\n";
    let (experiment, seen) = sweep_experiment(&workspace, env_app, json!([
        {"use": "envar", "variables": ["TOKEN"], "mode": "hex", "flips": {"min": 1, "max": 2, "each": 1}}
    ]), json!({"strategy": "enumerate"}));
    let text = stderr(call("run", &experiment, None), 0);
    assert!(text.contains("Cases: 3"), "{text}");
    assert_eq!(seen_tokens(&seen)[1..].iter().map(|token| changed_characters(token)).collect::<Vec<_>>(), [1, 2]);

    let accepting = TOKEN_APP.replace("sys.exit(0 if token == \"0123456789abcdef0123456789abcdef\" else 1)", "sys.exit(0)");
    let (experiment, _) = sweep_experiment(&workspace, &accepting, json!([
        {"use": "body", "file": "config.json", "mode": "hex", "flips": {"min": 1, "max": 2, "each": 2}, "expect": "refuses"}
    ]), json!({"strategy": "enumerate"}));
    stderr(call("validate", &experiment, None), 0);
    let text = stderr(call("run", &experiment, None), 1);
    assert!(text.contains("config.json: {{body hex}}   (replaces 1 to 2 characters per case, 2 cases each)"), "{text}");
    assert!(text.contains("Cases: 5"), "{text}");
    assert!(text.contains("file:refuses · app · body flips 2 #2"), "{text}");
    let crashes: Vec<PathBuf> = fs::read_dir(workspace.0.join("artifacts/crashes")).unwrap().map(|entry| entry.unwrap().path()).collect();
    assert!(!crashes.is_empty());
    for crash in &crashes {
        assert_eq!(read_json(crash)["artifact_version"], 10);
        stderr(call("replay", &experiment, Some(crash)), 1);
    }
}

#[test]
fn a_flip_range_changes_between_min_and_max_characters_per_random_case() {
    let workspace = Workspace::new();
    let (experiment, seen) = sweep_experiment(&workspace, TOKEN_APP, json!([
        {"use": "json", "file": "config.json", "fields": ["token"], "mode": "hex", "flips": {"min": 1, "max": 3}, "expect": "refuses"}
    ]), json!({"strategy": "fuzz", "duration_s": 60, "max_execs": 40, "seed": 3}));
    let text = stderr(call("run", &experiment, None), 0);
    assert!(text.contains("config.json: token={{hex}}   (replaces 1 to 3 characters of the original)"), "{text}");
    let counts: std::collections::BTreeSet<usize> = seen_tokens(&seen)[1..].iter().map(|token| changed_characters(token)).collect();
    assert_eq!(counts.into_iter().collect::<Vec<_>>(), [1, 2, 3]);
}

#[test]
fn flips_are_checked() {
    let workspace = Workspace::new();
    fs::write(workspace.0.join("c.json"), "{\"a\": \"abc\"}").unwrap();
    let cases = [
        (json!({"use": "json", "file": "c.json", "fields": ["a"], "flips": 2}), "flips requires mode: alpha, alphanum, num, raw, hex or base64url"),
        (json!({"use": "json", "file": "c.json", "fields": ["a"], "mode": "edge_cases", "flips": 2}), "flips requires mode"),
        (json!({"use": "json", "file": "c.json", "fields": ["a"], "mode": "hex", "flips": 0}), "flips must be between 1 and 4096"),
        (json!({"use": "json", "file": "c.json", "fields": ["a"], "mode": "hex", "flips": 2, "length": {"reference": 4}}), "flips keeps the original length"),
        (json!({"use": "body", "file": "c.json", "flips": 2, "edits": {"max": 2}}), "use: body takes flips or edits, not both"),
        (json!({"use": "envfile", "file": "c.json", "flips": 2}), "flips is an option of use: json, http, envar and body"),
        (json!({"use": "envar", "variables": ["V"], "mode": "absent", "flips": 1}), "flips requires mode"),
        (json!({"use": "envar", "variables": ["R"], "mode": "hex", "flips": 1}), "flips needs the literal value of 'R'"),
        (json!({"use": "json", "file": "c.json", "fields": ["a"], "mode": "hex", "flips": {"min": 3, "max": 2}}), "flips min (3) must not exceed max (2)"),
        (json!({"use": "json", "file": "c.json", "fields": ["a"], "mode": "hex", "flips": {"min": 1, "max": 4097}}), "flips must be between 1 and 4096"),
        (json!({"use": "json", "file": "c.json", "fields": ["a"], "mode": "hex", "flips": {"min": 1, "max": 2, "each": 0}}), "flips each must be between 1 and 100"),
        (json!({"use": "json", "file": "c.json", "fields": ["a"], "mode": "hex", "flips": {"min": 1, "max": 2, "each": 101}}), "flips each must be between 1 and 100"),
    ];
    for (mutator, expected) in cases {
        let experiment = workspace.write("experiment.yaml", &json!({
            "version": 1,
            "experiment": {
                "name": "flips-checks", "max_cases": 5, "protocols": {},
                "exploration": {"strategy": "fuzz", "duration_s": 5, "max_execs": 5, "seed": 1},
                "steps": [{
                    "id": "s", "protocol": "cli", "command": ["/bin/true"], "env": {"V": "x", "R": "${env.HOME}"},
                    "workdir": {"copy": ["c.json"]},
                    "cases": {"mutators": [mutator]}
                }]
            }
        }));
        let output = stderr(call("validate", &experiment, None), 2);
        assert!(output.contains(expected), "{expected}: {output}");
    }
    fs::write(workspace.0.join("c.json"), "{\"a\": 5}").unwrap();
    let experiment = workspace.write("experiment.yaml", &json!({
        "version": 1,
        "experiment": {
            "name": "flips-checks", "max_cases": 5, "protocols": {},
            "exploration": {"strategy": "fuzz", "duration_s": 5, "max_execs": 5, "seed": 1},
            "steps": [{
                "id": "s", "protocol": "cli", "command": ["/bin/true"], "workdir": {"copy": ["c.json"]},
                "cases": {"mutators": [{"use": "json", "file": "c.json", "fields": ["a"], "mode": "num", "flips": 1}]}
            }]
        }
    }));
    assert!(stderr(call("validate", &experiment, None), 2).contains("field 'a' of c.json is not a string"));
}

#[test]
fn json_and_body_files_in_cli_steps_are_checked() {
    let workspace = Workspace::new();
    fs::write(workspace.0.join("c.json"), "{\"a\": {\"b\": [1]}}").unwrap();
    fs::write(workspace.0.join("bad.json"), "nope").unwrap();
    let cases = [
        (json!([{"use": "json", "fields": ["a"]}]), "requires 'file'"),
        (json!([{"use": "json", "file": "other.json", "fields": ["a"]}]), "'other.json' must be a destination of workdir.copy"),
        (json!([{"use": "json", "file": "a:b", "fields": ["a"]}]), "must not contain ':'"),
        (json!([{"use": "json", "file": "c.json"}]), "requires 'fields'"),
        (json!([{"use": "json", "file": "c.json", "fields": ["a.c"]}]), "field 'a.c' is not in c.json"),
        (json!([{"use": "json", "file": "c.json", "fields": ["a.b.1"]}]), "field 'a.b.1' is not in c.json"),
        (json!([{"use": "json", "file": "bad.json", "fields": ["a"]}]), "bad.json' is not JSON"),
        (json!([{"use": "json", "file": "c.json", "fields": ["a"], "variables": ["V"]}]), "'variables' does not apply"),
        (json!([{"use": "body"}]), "use: body in a cli step requires 'file'"),
        (json!([{"use": "body", "file": "c.json"}, {"use": "body", "file": "c.json"}]), "at most one 'use: body'"),
        (json!([{"use": "body", "file": "c.json"}]), "requires strategy: fuzz"),
    ];
    for (mutators, expected) in cases {
        let experiment = workspace.write("experiment.yaml", &json!({
            "version": 1,
            "experiment": {
                "name": "json-file-checks", "max_cases": 5, "protocols": {},
                "steps": [{
                    "id": "s", "protocol": "cli", "command": ["/bin/true"],
                    "workdir": {"copy": ["c.json", "bad.json"]},
                    "cases": {"mutators": mutators}
                }]
            }
        }));
        let output = stderr(call("validate", &experiment, None), 2);
        assert!(output.contains(expected), "{expected}: {output}");
    }
    let experiment = workspace.write("experiment.yaml", &json!({
        "version": 1,
        "experiment": {
            "name": "json-file-checks", "max_cases": 5, "protocols": {},
            "steps": [{
                "id": "s", "protocol": "cli", "command": ["/bin/true"],
                "workdir": {"copy": ["c.json"]},
                "cases": {"mutators": [{"use": "json", "file": "c.json", "fields": ["a.b.0"], "mode": "schema"}]}
            }]
        }
    }));
    stderr(call("validate", &experiment, None), 0);
}

const VERIFY_APP: &str = r##"
import hashlib, json, sys
try:
    data = json.load(open("data.json"))
    payload, sig = data["payload"], data["sig"]
    digest = hashlib.sha256(payload.strip().encode()).hexdigest()
except Exception as error:
    print(json.dumps({"error": type(error).__name__})); sys.exit(1)
print(json.dumps({"valid": "ok" if digest == sig else "fail"}, indent=2))
"##;

const STRICT_CONFIG_APP: &str = r##"
import json, sys
config = json.load(open("config.json"))
if config.get("workers") == 0:
    sys.exit(101)
mode = config.get("mode")
if not (isinstance(mode, str) and (mode.startswith("dev") or mode == "prod")):
    print("config.json: bad mode", file=sys.stderr); sys.exit(1)
if type(config.get("workers")) is not int:
    print("config.json: bad workers", file=sys.stderr); sys.exit(1)
"##;

fn file_expect_experiment(workspace: &Workspace, app: &str, source: &str, file: &str, mutators: Value) -> PathBuf {
    fs::write(workspace.0.join("app.py"), app).unwrap();
    fs::write(workspace.0.join("source.json"), source).unwrap();
    workspace.write("experiment.yaml", &json!({
        "version": 1,
        "experiment": {
            "name": "file-expect", "max_cases": 40, "protocols": {},
            "steps": [{
                "id": "app", "protocol": "cli", "print": true,
                "command": ["/usr/bin/env", "python3", "-I", "app.py"],
                "env": {"PATH": "/usr/bin:/bin"},
                "workdir": {"copy": ["app.py", {"from": "source.json", "to": file}]},
                "cases": {"mutators": mutators},
                "oracles": [{"id": "base-ok", "use": "assert", "select": "process.stdout_json.valid", "expect": {"equals": "ok"}}]
            }]
        }
    }))
}

#[test]
fn a_file_expectation_judges_the_changed_cases_from_stdout_json() {
    let workspace = Workspace::new();
    let sig = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
    let experiment = file_expect_experiment(&workspace, VERIFY_APP, &format!("{{\"payload\": \"hello\", \"sig\": \"{sig}\"}}"), "data.json", json!([
        {"use": "json", "file": "data.json", "fields": ["payload"], "values": ["hello ", "other", 5],
         "expect": {"when": {"select": "process.exit_code", "equals": 0}, "select": "process.stdout_json.valid", "equals": "fail", "kind": "security"}}
    ]));
    stderr(call("validate", &experiment, None), 0);
    let text = stderr(call("run", &experiment, None), 1);

    assert!(text.contains("file:expect · app · data.json:payload=value 1 · ok →"), "{text}");
    assert!(text.contains("rule file:expect: fail"), "{text}");
    assert!(!text.contains("rule base-ok: fail"), "{text}");
    assert!(text.contains("Findings: 1"), "{text}");
    let crashes: Vec<PathBuf> = fs::read_dir(workspace.0.join("artifacts/crashes")).unwrap().map(|entry| entry.unwrap().path()).collect();
    assert_eq!(crashes.len(), 1, "{crashes:?}");
    let record = read_json(&crashes[0]);
    assert!(record.to_string().contains("\"security\"") || record.to_string().contains("Security"), "{record}");
    stderr(call("replay", &experiment, Some(&crashes[0])), 1);
}

#[test]
fn expect_refuses_wants_every_changed_file_refused() {
    let workspace = Workspace::new();
    let experiment = file_expect_experiment(&workspace, STRICT_CONFIG_APP, "{\"mode\": \"dev\", \"workers\": 4}", "config.json", json!([
        {"use": "json", "file": "config.json", "fields": ["mode"], "values": ["devx", "prod2"], "expect": "refuses"},
        {"use": "json", "file": "config.json", "fields": ["workers"], "values": [0, "4"]}
    ]));
    let mut document = read_json(&experiment);
    document["experiment"]["steps"][0]["oracles"] = json!([{"id": "base-ok", "use": "assert", "select": "process.exit_code", "expect": {"equals": 0}}]);
    fs::write(&experiment, document.to_string()).unwrap();
    stderr(call("validate", &experiment, None), 0);
    let text = stderr(call("run", &experiment, None), 1);

    for expected in [
        "file:refuses · app · config.json:mode=value 1 · exited 0",
        "file:handled · app · config.json:workers=value 1 · exited 101 (panic or signal)",
    ] {
        assert!(text.contains(expected), "{expected}\n{text}");
    }
    assert!(!text.contains("mode=value 2 ·") && !text.contains("workers=value 2 ·"), "{text}");
    assert!(text.contains("rule base-ok: fail; expected 0, observed 1"), "{text}");
    assert!(text.contains("expected a refusal of the file"), "{text}");
}

#[test]
fn file_expectations_are_checked() {
    let workspace = Workspace::new();
    fs::write(workspace.0.join("c.json"), "{\"a\": 1}").unwrap();
    let json_with = |expect: Value| json!({"use": "json", "file": "c.json", "fields": ["a"], "expect": expect});
    let cases = [
        (json!([json_with(json!("maybe"))]), "expect: 'maybe' is unknown"),
        (json!([json_with(json!({"select": "process.stdout_json.ok"}))]), "requires exactly one of equals"),
        (json!([json_with(json!({"select": "response.status", "equals": 1}))]), "incompatible with protocol 'cli'"),
        (json!([json_with(json!({"select": "process.exit_code", "equals": 1, "kind": "loud"}))]), "expect kind 'loud' is unknown"),
        (json!([{"use": "json", "file": "c.json", "fields": ["a"], "mode": "values"}]), "json mode: values needs a non-empty values list"),
        (json!([{"use": "envar", "variables": ["V"], "mode": "absent", "expect": "refuses"}]), "expect is an option of use: json, http and body in http steps, and of use: json and body in cli steps"),
    ];
    for (mutators, expected) in cases {
        let experiment = workspace.write("experiment.yaml", &json!({
            "version": 1,
            "experiment": {
                "name": "file-expect-checks", "max_cases": 5, "protocols": {},
                "steps": [{
                    "id": "s", "protocol": "cli", "command": ["/bin/true"], "env": {"V": "x"},
                    "workdir": {"copy": ["c.json"]},
                    "cases": {"mutators": mutators}
                }]
            }
        }));
        let output = stderr(call("validate", &experiment, None), 2);
        assert!(output.contains(expected), "{expected}: {output}");
    }

    let same = json!({"select": "process.exit_code", "equals": 1});
    let experiment = workspace.write("experiment.yaml", &json!({
        "version": 1,
        "experiment": {
            "name": "file-expect-checks", "max_cases": 5, "protocols": {},
            "steps": [{
                "id": "s", "protocol": "cli", "command": ["/bin/true"],
                "workdir": {"copy": ["c.json"]},
                "cases": {"mutators": [json_with(same.clone()), json_with(same)]}
            }]
        }
    }));
    stderr(call("validate", &experiment, None), 0);
}

fn round_trip_paths() -> Value {
    json!({
        "/encrypt/{kid}": {"post": {
            "operationId": "encrypt",
            "parameters": [{"name": "kid", "in": "path", "required": true, "schema": {"type": "string"}}],
            "requestBody": {"content": {"application/json": {"schema": {"type": "object"}}}},
            "responses": {"200": {"description": "OK"}}
        }},
        "/decrypt": operation("post", "decrypt", json!({"200": {"description": "OK"}}))
    })
}

fn round_trip_steps(sent: Value, expect: Value) -> Value {
    json!([
        {"id":"encrypt", "protocol":"http", "operation_id":"encrypt",
         "body_example":{"plaintext":"hola"}, "bind":{"path.kid":"k 1"},
         "outputs":{
            "sent": sent,
            "kid": {"from":"request.path.kid", "when_status":200},
            "envelope": {"from":"response.body.envelope", "when_status":200},
            "nonce": {"from":"response.body.nonce", "when_status":200}
         },
         "cases":{"mutators":[{"use":"json", "fields":["plaintext"], "values":["alpha", "broken"]}]}},
        {"id":"decrypt", "protocol":"http", "operation_id":"decrypt",
         "bind":{"body.envelope":"${steps.encrypt.outputs.envelope}", "body.kid":"${steps.encrypt.outputs.kid}"},
         "oracles":[{"id":"round-trip", "use":"assert",
            "when":{"select":"response.status", "equals":200},
            "select":"response.body.plaintext", "expect": expect}]}
    ])
}

#[test]
fn oracles_compare_with_values_a_previous_step_sent_or_received() {
    let workspace = Workspace::new();
    let service = Service::start(|request| match request.path.as_str() {
        "/encrypt/k%201" => Some(Reply::json(200, json!({
            "envelope": format!("enc:{}", request.body["plaintext"].as_str().unwrap()),
            "nonce": "fixed-nonce"
        }))),
        "/decrypt" => {
            assert_eq!(request.body["kid"], "k 1");
            let plaintext = request.body["envelope"].as_str().unwrap().trim_start_matches("enc:").to_owned();
            let plaintext = if plaintext == "broken" { "BROKEN".to_owned() } else { plaintext };
            Some(Reply::json(200, json!({"plaintext": plaintext})))
        }
        other => panic!("unexpected path {other}"),
    });
    let sent = json!({"from":"request.body.plaintext", "when_status":200});
    let expect = json!({"equals":"${steps.encrypt.outputs.sent}"});
    let experiment = workspace.prepare(&service, 10, round_trip_steps(sent.clone(), expect.clone()), round_trip_paths());
    stderr(call("validate", &experiment, None), 0);
    let text = stderr(call("run", &experiment, None), 1);
    let run = read_json(&record_path(&text, "Run record: "));
    let verdicts: Vec<&Value> = run["cases"].as_array().unwrap().iter()
        .map(|case| &case["step_results"][1]["oracle_verdicts"][0])
        .filter(|check| check["oracle_id"] == "round-trip" && check["verdict"] == "fail")
        .collect();
    assert_eq!(verdicts.len(), 1, "{run}");
    assert_eq!(verdicts[0]["expected"], "\"broken\"");
    assert_eq!(verdicts[0]["observed"], "\"BROKEN\"");
    let path = record_path(&text, "case record: ");
    assert!(stderr(call("replay", &experiment, Some(&path)), 1).contains("round-trip"));

    let mut secret = sent.clone();
    secret["secret"] = json!(true);
    let experiment = workspace.prepare(&service, 10, round_trip_steps(secret, expect.clone()), round_trip_paths());
    let text = stderr(call("run", &experiment, None), 1);
    let case = read_json(&record_path(&text, "case record: "));
    let check = &case["step_results"][1]["oracle_verdicts"][0];
    assert_eq!((check["expected"].as_str(), check["observed"].as_str()), (Some("[hidden]"), Some("[hidden]")), "{case}");

    let never = json!({"from":"request.body.plaintext", "when_status":201});
    let experiment = workspace.prepare(&service, 1, round_trip_steps(never, expect), round_trip_paths());
    let text = stderr(call("run", &experiment, None), 2);
    let run = read_json(&record_path(&text, "Run record: "));
    let check = &run["baseline_case"]["step_results"][1]["oracle_verdicts"][0];
    assert_eq!(check["verdict"], "inconclusive", "{run}");
    assert_eq!(check["expected"], "${steps.encrypt.outputs.sent} (unavailable)");

    let mut steps = round_trip_steps(sent, json!({"equals":200}));
    steps[1]["oracles"] = json!([{"id":"fresh-nonce", "use":"assert",
        "select":"steps.encrypt.response.body.nonce", "expect":{"not_equals":"fixed-nonce"}},
        {"id":"nonce-differs", "use":"assert", "select":"response.status",
         "expect":{"not_equals":"${steps.encrypt.outputs.nonce}"}}]);
    steps[0]["cases"] = json!({"mutators":[]});
    let experiment = workspace.prepare(&service, 1, steps, round_trip_paths());
    let text = stderr(call("run", &experiment, None), 1);
    let run = read_json(&record_path(&text, "Run record: "));
    let checks = &run["baseline_case"]["step_results"][1]["oracle_verdicts"];
    assert_eq!(checks[0]["verdict"], "fail", "{run}");
    assert_eq!(checks[0]["expected"], "not \"fixed-nonce\"");
    assert_eq!(checks[1]["verdict"], "pass", "{run}");
}

#[test]
fn request_outputs_and_expected_references_are_validated_before_execution() {
    let workspace = Workspace::new();
    let document = static_validation_fixture(&workspace);
    let rejections = [
        (json!({"token":{"from":"request.header.X-Key"}}), 0, "request headers cannot be outputs"),
        (json!({"token":{"from":"request.query.a"}}), 0, "unknown request selector"),
        (json!({"token":{"from":"request.body.token"}}), 1, "needs an http step"),
    ];
    for (outputs, step, fragment) in rejections {
        let mut invalid = document.clone();
        invalid["experiment"]["steps"][step]["outputs"] = outputs;
        assert_static_rejection(&workspace, &invalid, &[fragment]);
    }
    let oracle = |expect: Value| json!([{"id":"same", "use":"assert", "select":"process.stdout", "expect": expect}]);
    for (expect, fragment) in [
        (json!({"equals":"${steps.preview.outputs.missing}"}), "missing"),
        (json!({"equals":"${steps.later.outputs.token}"}), "later"),
        (json!({"equals":"x-${steps.preview.outputs.token}"}), "not one whole"),
        (json!({"one_of":["a", "${env.HOME}"]}), "cannot be an expected value"),
        (json!({"equals":"a", "not_equals":"b"}), "not_equals"),
    ] {
        let mut invalid = document.clone();
        invalid["experiment"]["steps"][1]["oracles"] = oracle(expect);
        assert_static_rejection(&workspace, &invalid, &["step 'worker'", fragment]);
    }
    let mut invalid = document.clone();
    invalid["experiment"]["steps"][0]["oracles"] = json!([{"id":"same", "use":"assert",
        "select":"response.status", "expect":{"equals":"${steps.worker.outputs.token}"}}]);
    assert_static_rejection(&workspace, &invalid, &["step 'preview'", "worker"]);
    let mut invalid = document.clone();
    invalid["experiment"]["steps"][0]["cases"] = json!({"mutators":[{"use":"json", "fields":["token"], "values":["y"],
        "expect":{"select":"response.status", "equals":"${steps.worker.outputs.token}"}}]});
    assert_static_rejection(&workspace, &invalid, &["step 'preview'", "forward reference to later step 'worker'"]);

    let mut valid = document.clone();
    valid["experiment"]["steps"][0]["outputs"]["sent"] = json!({"from":"request.body.token"});
    valid["experiment"]["steps"][1]["oracles"] = oracle(json!({"not_equals":"${steps.preview.outputs.sent}"}));
    let path = workspace.write("experiment.json", &valid);
    stderr(call("validate", &path, None), 0);
}

#[test]
fn a_base_case_with_an_unexpected_upstream_status_is_incomplete() {
    for status in [400, 503] {
        let workspace = Workspace::new();
        let service = Service::start(move |request| {
            assert_eq!(request.path, "/items/producer");
            Some(Reply::empty(status))
        });
        let path = workspace.prepare(&service, 1, json!([
            {"id":"producer","protocol":"http","operation_id":"getItem","bind":{"path.id":"producer"},
             "outputs":{"value":{"from":"response.body.value","when_status":200}}},
            {"id":"consumer","protocol":"http","operation_id":"getItem",
             "bind":{"path.id":"consumer","header.X-Value":"${steps.producer.outputs.value}"},
             "oracles":[{"id":"ok","use":"assert","select":"response.status","expect":{"equals":200}}]}
        ]), items_operation());
        let output = stderr(call("run", &path, None), 2);
        let run = read_json(&record_path(&output, "Run record: "));
        assert_eq!(run["status"], "incomplete");
        assert_eq!(run["stop_reason"], "BaselineIncomplete");
        assert_eq!(run["counters"]["requests_sent"], 1);
        assert_eq!(run["baseline_case"]["step_results"][1]["oracle_verdicts"][0]["verdict"], "inconclusive");
    }
}

#[test]
fn an_empty_experiment_is_rejected_before_reserving_a_run() {
    let workspace = Workspace::new();
    let path = workspace.write("empty.json", &json!({"version":1,"experiment":{
        "name":"empty","max_cases":1,"protocols":{},"steps":[]
    }}));
    for subcommand in ["validate", "run"] {
        let output = stderr(call(subcommand, &path, None), 2);
        assert!(output.contains("experiment.steps must contain at least one step"), "{output}");
    }
    assert!(!workspace.0.join(".nadir").exists());
    let raw = serde_yaml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let error = nadir::experiment::resolve_experiment(raw, &Default::default(), &workspace.0)
        .unwrap_err();
    assert!(error.to_string().contains("experiment.steps must contain at least one step"));
}

#[test]
fn concurrent_response_limits_prevent_a_pass_at_every_copy_position() {
    let workspace = Workspace::new();
    let service = Service::start(|request| {
        let reply = if request.path == "/items/large" {
            Reply { body: vec![b'x'; 270 * 1024], ..Reply::empty(200) }
        } else {
            Reply::empty(200)
        };
        Some(reply)
    });
    for oracles in [
        json!([]),
        json!([{"id":"ok","use":"assert","select":"response.status","expect":{"equals":200}}]),
    ] {
        for index in 0..3 {
            let mut variants = vec![json!({}); 3];
            variants[index] = json!({"path.id":"large"});
            let path = workspace.prepare(&service, 1, json!([{
                "id":"check","protocol":"http","operation_id":"getItem","bind":{"path.id":"small"},
                "concurrent":{"variants":variants},"oracles":oracles
            }]), items_operation());
            let output = stderr(call("run", &path, None), 2);
            let run = read_json(&record_path(&output, "Run record: "));
            assert_eq!(run["status"], "incomplete");
            assert_eq!(run["counters"]["requests_sent"], 3);
            assert_eq!(
                run["baseline_case"]["step_results"][0]["copies"][index]["outcome"],
                "response_limit",
            );
        }
    }
}

#[test]
fn a_target_exit_after_a_complete_response_is_a_saved_finding() {
    let workspace = Workspace::new();
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let script = r#"
from http.server import BaseHTTPRequestHandler, HTTPServer
import os, sys
class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass
    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Length", "1")
        self.end_headers()
        self.wfile.write(b"x")
        self.wfile.flush()
        if self.path == "/items/complete":
            os._exit(7)
HTTPServer(("127.0.0.1", int(sys.argv[1])), Handler).serve_forever()
"#;
    let path = workspace.prepare(&RawOrigin(&format!("http://127.0.0.1:{port}")), 1, json!([
        {"id":"request","protocol":"http","operation_id":"getItem","bind":{"path.id":"complete"}},
        {"id":"wait","protocol":"cli","command":["/bin/sleep","0.15"]}
    ]), items_operation());
    let mut config = read_json(&path);
    config["experiment"]["target"] = json!({
        "command":["python3","-I","-c",script,"${target.port}"],
        "ready":{"path":"/health"}
    });
    let path = workspace.write("experiment.yaml", &config);
    let output = stderr(call("run", &path, None), 1);
    let run = read_json(&record_path(&output, "Run record: "));
    assert_eq!(run["status"], "failed");
    assert_eq!(run["stop_reason"], "ProcessExit");
    assert_eq!(run["findings"].as_array().unwrap().len(), 1);
    assert_eq!(run["findings"][0]["kind"], "process_exit");
    assert_eq!(run["findings"][0]["exit_code"], 7);
    assert_eq!(run["baseline_case"]["process_exit"]["step_id"], "request");
    assert_eq!(run["baseline_case"]["step_results"][0]["outcome"], "completed");
}

#[test]
fn a_step_skipped_because_a_previous_step_refused_the_input_keeps_the_run_complete() {
    let workspace = Workspace::new();
    let service = Service::start(|request| match request.path.as_str() {
        "/encrypt/k%201" if request.body["plaintext"] == "refused" => Some(Reply::json(400, json!({"error": "bad plaintext"}))),
        "/encrypt/k%201" => Some(Reply::json(200, json!({
            "envelope": format!("enc:{}", request.body["plaintext"].as_str().unwrap()),
            "nonce": "n"
        }))),
        "/decrypt" => Some(Reply::json(200, json!({
            "plaintext": request.body["envelope"].as_str().unwrap().trim_start_matches("enc:")
        }))),
        other => panic!("unexpected path {other}"),
    });
    let mut steps = round_trip_steps(
        json!({"from":"request.body.plaintext", "when_status":200}),
        json!({"equals":"${steps.encrypt.outputs.sent}"}),
    );
    steps[0]["cases"]["mutators"][0]["values"] = json!(["alpha", "refused"]);
    steps[0]["oracles"] = json!([{
        "id":"allowed-status", "use":"assert", "select":"response.status", "expect":{"one_of":[200,400]}
    }]);
    let paths = round_trip_paths();
    let mut document_paths = paths.clone();
    document_paths["/encrypt/{kid}"]["post"]["responses"]["400"] = json!({"description": "Bad request"});
    let experiment = workspace.prepare(&service, 10, steps, document_paths);
    let text = stderr(call("run", &experiment, None), 0);
    assert!(!text.contains("step decrypt: skipped"), "{text}");
    let run = read_json(&record_path(&text, "Run record: "));
    let refused: Vec<&Value> = run["cases"].as_array().unwrap().iter()
        .map(|case| &case["step_results"][1])
        .filter(|step| step["outcome"] == "skipped (a previous step refused the input)")
        .collect();
    assert_eq!(refused.len(), 1, "{run}");
    assert!(refused[0]["oracle_verdicts"].as_array().unwrap().iter().all(|check| check["verdict"] == "skipped"));
    let completed = run["cases"].as_array().unwrap().iter()
        .filter(|case| case["step_results"][1]["oracle_verdicts"][0]["verdict"] == "pass")
        .count();
    assert_eq!(completed, run["cases"].as_array().unwrap().len() - 1, "{run}");
    assert_eq!(run["status"], "passed");
}

const STATEFUL_TARGET: &str = r#"
import os
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer

log, refuse_marker = sys.argv[2], sys.argv[3]
if refuse_marker != "-":
    if os.path.exists(refuse_marker):
        sys.exit(1)
    open(refuse_marker, "w").close()
with open(log, "a") as seen:
    seen.write(os.getcwd() + "\n")

class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Length", "0")
        self.end_headers()
    def do_POST(self):
        self.rfile.read(int(self.headers.get("Content-Length", 0)))
        if self.headers.get("X-Note") == "crash":
            os._exit(3)
        with open("counter.txt") as counter:
            count = int(counter.read()) + 1
        with open("counter.txt", "w") as counter:
            counter.write(str(count))
        body = ('{"count": %d}' % count).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *_):
        pass

HTTPServer(("127.0.0.1", int(sys.argv[1])), Handler).serve_forever()
"#;

fn stateful_experiment(workspace: &Workspace, target: Value, notes: Value) -> PathBuf {
    let port = target_port();
    fs::write(workspace.0.join("server.py"), STATEFUL_TARGET).unwrap();
    fs::write(workspace.0.join("counter.txt"), "0").unwrap();
    workspace.write("openapi.json", &json!({"openapi":"3.1.0","paths":{
        "/bump": operation("post", "bump", json!({"200":{"description":"OK"}}))
    }}));
    let mut target = target;
    target["ready"] = json!({"path":"/ready"});
    workspace.write("experiment.json", &json!({"version":1,"experiment":{
        "name":"stateful","max_cases":10,
        "protocols":{"http":{"base_url":format!("http://127.0.0.1:{port}"),"openapi":"openapi.json"}},
        "target": target,
        "steps":[{"id":"bump","protocol":"http","operation_id":"bump",
            "cases":{"mutators":[{"use":"http","fields":["header.X-Note"],"values": notes}]},
            "oracles":[{"id":"first-write","use":"assert","select":"response.body.count","expect":{"equals":1}}]}]
    }}))
}

fn stateful_target(workspace: &Workspace, refuse_marker: &str, extra: Value) -> Value {
    let log = workspace.0.join("cwd.log");
    let mut target = json!({"command":["python3","-I","server.py","${target.port}",log, refuse_marker]});
    for (key, value) in extra.as_object().unwrap() {
        target[key] = value.clone();
    }
    target
}

#[test]
fn a_target_workdir_isolates_state_per_run_or_per_case_and_is_removed() {
    let workspace = Workspace::new();
    let copy = json!({"copy":["server.py","counter.txt"]});
    let seen_dirs = || fs::read_to_string(workspace.0.join("cwd.log")).unwrap_or_default().lines().map(PathBuf::from).collect::<Vec<_>>();

    let experiment = stateful_experiment(&workspace, stateful_target(&workspace, "-", json!({"workdir": copy})), json!(["a", "b"]));
    let text = stderr(call("run", &experiment, None), 1);
    assert!(text.contains("(state: fresh_each_run)"), "{text}");
    let run = read_json(&record_path(&text, "Run record: "));
    assert_eq!(run["target_state_policy"], "fresh_each_run");
    assert_eq!(fs::read_to_string(workspace.0.join("counter.txt")).unwrap(), "0");
    let dirs = seen_dirs();
    assert_eq!(dirs.len(), 1, "{dirs:?}");
    assert!(dirs[0] != workspace.0 && !dirs[0].exists(), "{dirs:?}");
    let failed = record_path(&text, "case record: ");
    stderr(call("replay", &experiment, Some(&failed)), 0);
    assert!(seen_dirs().iter().all(|dir| !dir.exists()));

    fs::remove_file(workspace.0.join("cwd.log")).unwrap();
    let experiment = stateful_experiment(
        &workspace,
        stateful_target(&workspace, "-", json!({"workdir": copy, "restart": "each_case"})),
        json!(["a", "crash", "b"]),
    );
    let text = stderr(call("run", &experiment, None), 1);
    assert!(text.contains("(state: fresh_each_case)"), "{text}");
    assert!(!text.contains("Stop reason: ProcessExit"), "{text}");
    let run = read_json(&record_path(&text, "Run record: "));
    assert_eq!(run["target_state_policy"], "fresh_each_case");
    let executed = run["counters"]["cases_executed"].as_u64().unwrap() as usize;
    assert_eq!(run["findings"].as_array().unwrap().len(), 1, "{run}");
    assert_eq!(run["findings"][0]["kind"], "process_exit");
    let cases = run["cases"].as_array().unwrap();
    assert_eq!(cases.len() + 1, executed);
    let crash = cases.iter().position(|case| case["process_exit"].is_object()).unwrap();
    assert!(crash + 1 < cases.len(), "the crash was the last case");
    let passed = cases.iter().filter(|case| case["step_results"][0]["oracle_verdicts"][0]["verdict"] == "pass").count();
    assert_eq!(passed, cases.len() - 1, "{run}");
    let dirs = seen_dirs();
    assert_eq!(dirs.len(), executed, "{dirs:?}");
    assert!(dirs.iter().all(|dir| !dir.exists()), "{dirs:?}");
    assert_eq!(fs::read_to_string(workspace.0.join("counter.txt")).unwrap(), "0");

    let experiment = stateful_experiment(&workspace, stateful_target(&workspace, "-", json!({})), json!(["a"]));
    let text = stderr(call("run", &experiment, None), 1);
    assert!(!text.contains("(state:"), "{text}");
    assert_eq!(read_json(&record_path(&text, "Run record: "))["target_state_policy"], "best_effort");
    let executed = read_json(&record_path(&text, "Run record: "))["counters"]["cases_executed"].to_string();
    assert_eq!(fs::read_to_string(workspace.0.join("counter.txt")).unwrap(), executed);
}

#[test]
fn replay_checks_target_state_before_launch_and_allows_a_program_update() {
    let workspace = Workspace::new();
    let target = stateful_target(&workspace, "-", json!({
        "workdir":{"copy":["server.py","counter.txt"],"program_files":["server.py"]},
        "restart":"each_case"
    }));
    let path = stateful_experiment(&workspace, target, json!([]));
    let mut experiment = read_json(&path);
    experiment["experiment"]["max_cases"] = json!(1);
    fs::write(&path, experiment.to_string()).unwrap();

    let output = stderr(call("run", &path, None), 0);
    let run = record_path(&output, "Run record: ");
    let case = run.with_file_name("cases").join("0000.json");
    let record = read_json(&case);
    assert_eq!(record["artifact_version"], 11);
    let state = &record["regression_plan"]["target_state"];
    assert_eq!(state["case_version"], 2);
    assert_eq!(state["fingerprints"].as_object().unwrap().len(), 1);
    assert_eq!(state["fingerprints"]["counter.txt"].as_str().unwrap().len(), 64);
    let starts = || fs::read_to_string(workspace.0.join("cwd.log")).unwrap().lines().count();
    assert_eq!(starts(), 1);

    fs::write(workspace.0.join("counter.txt"), "8").unwrap();
    let output = stderr(call("replay", &path, Some(&case)), 2);
    assert!(output.contains("target state fingerprint for 'counter.txt'"), "{output}");
    fs::remove_file(workspace.0.join("counter.txt")).unwrap();
    let output = stderr(call("replay", &path, Some(&case)), 2);
    assert!(output.contains("counter.txt"), "{output}");
    assert_eq!(starts(), 1);
    fs::write(workspace.0.join("counter.txt"), "0").unwrap();

    let mut legacy = record.clone();
    legacy["regression_plan"].as_object_mut().unwrap().remove("target_state");
    let missing = workspace.write("missing.json", &legacy);
    let output = stderr(call("replay", &path, Some(&missing)), 2);
    assert!(output.contains("version 11 requires target_state"), "{output}");
    assert_eq!(starts(), 1);

    fs::write(workspace.0.join("server.py"), format!("{STATEFUL_TARGET}\n")).unwrap();
    stderr(call("replay", &path, Some(&case)), 0);
    assert_eq!(starts(), 2);

    legacy["artifact_version"] = json!(2);
    let legacy = workspace.write("legacy.json", &legacy);
    let output = stderr(call("replay", &path, Some(&legacy)), 0);
    assert!(output.contains("Original target state is unverified (legacy record)"), "{output}");
    assert_eq!(starts(), 3);
}

#[test]
fn repeated_random_target_exits_count_once_per_execution_and_keep_one_sample() {
    let workspace = Workspace::new();
    let target = stateful_target(&workspace, "-", json!({
        "workdir":{"copy":["server.py","counter.txt"]},
        "restart":"each_case"
    }));
    let path = stateful_experiment(&workspace, target, json!(["fixture"]));
    let fixture = STATEFUL_TARGET.replace(
        "self.headers.get(\"X-Note\") == \"crash\"",
        "self.headers.get(\"X-Note\") is not None",
    );
    fs::write(workspace.0.join("server.py"), fixture).unwrap();
    let mut experiment = read_json(&path);
    experiment["experiment"]["max_cases"] = json!(1);
    experiment["experiment"]["exploration"] =
        json!({"strategy":"fuzz","seed":3,"duration_s":15,"max_execs":6});
    experiment["experiment"]["steps"][0]["cases"]["mutators"][0]["mode"] = json!("alpha");
    experiment["experiment"]["steps"][0]["cases"]["mutators"][0]["length"] = json!({"reference":6});
    fs::write(&path, experiment.to_string()).unwrap();

    let output = stderr(call("run", &path, None), 1);
    let run_file = record_path(&output, "Run record: ");
    let run = read_json(&run_file);
    assert_eq!(run["stop_reason"], "MaxExecsReached");
    assert_eq!(run["fuzz"]["executed"], 6);
    assert_eq!(run["fuzz"]["kept"], 1);
    assert_eq!(run["findings"].as_array().unwrap().len(), 1, "{run}");
    assert_eq!(run["findings"][0]["kind"], "process_exit");
    assert_eq!(run["findings"][0]["occurrence_count"], 6);
    assert_eq!(run["cases"].as_array().unwrap().len(), 1);

    let crashes = workspace.0.join("artifacts/crashes");
    let mut published: Vec<_> = fs::read_dir(&crashes).unwrap().map(|entry| entry.unwrap().path()).collect();
    published.sort_unstable();
    assert_eq!(published.len(), 2, "{published:?}");
    assert_eq!(published[0].extension().unwrap(), "json");
    assert_eq!(published[1].extension().unwrap(), "yaml");
    let sample = run_file.with_file_name("cases").join("0001.json");
    assert_eq!(read_json(&published[0])["case_id"], read_json(&sample)["case_id"]);
    stderr(call("replay", &path, Some(&sample)), 1);
}

#[test]
fn a_target_that_does_not_restart_stops_the_run_and_keeps_earlier_cases() {
    let workspace = Workspace::new();
    let marker = workspace.0.join("started-once");
    let target = stateful_target(&workspace, marker.to_str().unwrap(),
        json!({"workdir":{"copy":["server.py","counter.txt"]}, "restart":"each_case"}));
    let mut target = target;
    target["ready"] = json!({"path":"/ready", "timeout_ms": 1500});
    let experiment = stateful_experiment(&workspace, target, json!(["a", "b"]));
    let text = stderr(call("run", &experiment, None), 2);
    assert!(text.contains("Stop reason: TargetRestartFailed"), "{text}");
    assert!(text.contains("target: "), "{text}");
    let run = read_json(&record_path(&text, "Run record: "));
    assert_eq!(run["stop_reason"], "TargetRestartFailed");
    assert_eq!(run["baseline_case"]["step_results"][0]["oracle_verdicts"][0]["verdict"], "pass");
}

#[test]
fn cli_workdir_copies_cannot_use_the_names_nadir_writes_itself() {
    let workspace = Workspace::new();
    let document = static_validation_fixture(&workspace);
    for name in ["nadir-file", "nadir-unreadable", "./nadir-file"] {
        let mut invalid = document.clone();
        invalid["experiment"]["steps"][1]["workdir"] = json!({"copy": [{"from": "openapi.json", "to": name}]});
        assert_static_rejection(&workspace, &invalid, &["step 'worker'", "is reserved"]);
    }
    let mut valid = document.clone();
    valid["experiment"]["steps"][1]["workdir"] = json!({"copy": [{"from": "openapi.json", "to": "nadir-file.json"}]});
    let path = workspace.write("experiment.json", &valid);
    stderr(call("validate", &path, None), 0);
}

#[test]
fn target_workdir_and_restart_are_validated_before_execution() {
    let workspace = Workspace::new();
    let copy = json!({"copy":["server.py"]});
    for (extra, fragment) in [
        (json!({"restart":"sometimes"}), "'sometimes' is unknown"),
        (json!({"restart":"each_case"}), "each_case needs target.workdir"),
        (json!({"workdir": copy, "cwd": "."}), "cannot be combined with target.cwd"),
        (json!({"workdir":{"copy":["absent.db"]}}), "'absent.db' is not a file next to the experiment"),
        (json!({"workdir":{"copy":[{"from":"server.py","to":"../escape.py"}]}}), "must be a relative path without '..'"),
        (json!({"workdir":{"copy":["server.py"],"program_files":["not-copied.py"]}}), "must be a destination of workdir.copy"),
        (json!({"workdir":{"copy":["server.py"],"program_files":["server.py","./server.py"]}}), "is listed twice"),
    ] {
        let experiment = stateful_experiment(&workspace, stateful_target(&workspace, "-", extra), json!(["a"]));
        for command in ["validate", "run"] {
            let output = stderr(call(command, &experiment, None), 2);
            assert!(output.contains(fragment), "{fragment}: {output}");
        }
        assert!(!workspace.0.join("cwd.log").exists());
    }
}

#[test]
fn length_matches_and_contains_check_formats_texts_and_mutator_cases() {
    let workspace = Workspace::new();
    let service = Service::start(|request| match request.path.as_str() {
        "/fpe" => {
            let plaintext = request.body["plaintext"].as_str().unwrap_or_default().to_owned();
            let extra = if plaintext == "1234567" { "9" } else { "" };
            Some(Reply::json(200, json!({"ciphertext": format!("{}{extra}", "7".repeat(plaintext.chars().count()))})))
        }
        "/metrics" => {
            let mut reply = Reply::empty(200);
            reply.body = b"nadir_requests_total 3\n".to_vec();
            reply.headers = vec![("Content-Type", "text/plain; version=0.0.4".into())];
            Some(reply)
        }
        "/label" => {
            let code = if request.body["title"] == "weird" { "oops" } else { "E1" };
            Some(Reply::json(200, json!({"code": code})))
        }
        other => panic!("unexpected path {other}"),
    });
    let paths = json!({
        "/fpe": operation("post", "fpe", json!({"200":{"description":"OK"}})),
        "/metrics": {"get": {"operationId": "metrics", "responses": {"200": {"description": "OK"}}}},
        "/label": operation("post", "label", json!({"200":{"description":"OK"}}))
    });
    let steps = json!([
        {"id":"encrypt", "protocol":"http", "operation_id":"fpe", "body_example":{"plaintext":"4111111111111111"},
         "outputs":{"sent":{"from":"request.body.plaintext", "when_status":200}},
         "cases":{"mutators":[{"use":"json", "fields":["plaintext"], "values":["1234567", "55555"]}]},
         "oracles":[{"id":"same-length", "use":"assert", "select":"response.body.ciphertext",
            "expect":{"length_equals":"${steps.encrypt.outputs.sent}"}}]},
        {"id":"metrics", "protocol":"http", "operation_id":"metrics",
         "oracles":[
            {"id":"counts-requests", "use":"assert", "select":"response.text", "expect":{"contains":"requests_total"}},
            {"id":"exposition-line", "use":"assert", "select":"response.text", "expect":{"matches":"(?m)^nadir_requests_total [0-9]+$"}},
            {"id":"missing-metric", "use":"assert", "select":"response.text", "expect":{"contains":"absent_metric"}}]},
        {"id":"label", "protocol":"http", "operation_id":"label", "body_example":{"title":"plain"},
         "cases":{"mutators":[{"use":"json", "fields":["title"], "values":["weird"],
            "expect":{"select":"response.body.code", "matches":"^E[0-9]+$"}}]}}
    ]);
    let experiment = workspace.prepare(&service, 30, steps, paths);
    stderr(call("validate", &experiment, None), 0);
    let text = stderr(call("run", &experiment, None), 1);
    let run = read_json(&record_path(&text, "Run record: "));
    let failures: Vec<(String, String, String)> = std::iter::once(&run["baseline_case"])
        .chain(run["cases"].as_array().unwrap())
        .flat_map(|case| case["step_results"].as_array().unwrap().iter())
        .flat_map(|step| step["oracle_verdicts"].as_array().unwrap().iter())
        .filter(|check| check["verdict"] == "fail")
        .map(|check| (
            check["oracle_id"].as_str().unwrap().to_owned(),
            check["expected"].as_str().unwrap_or_default().to_owned(),
            check["observed"].as_str().unwrap_or_default().to_owned(),
        ))
        .collect();
    let same_length: Vec<_> = failures.iter().filter(|(id, _, _)| id == "same-length").collect();
    assert_eq!(same_length.len(), 1, "{failures:?}");
    assert_eq!(same_length[0].1, "length of ${steps.encrypt.outputs.sent} (7)");
    assert_eq!(same_length[0].2, "\"77777779\"");
    assert!(failures.iter().all(|(id, _, _)| id != "counts-requests" && id != "exposition-line"), "{failures:?}");
    assert!(failures.iter().any(|(id, expected, _)| id == "missing-metric" && expected == "contains \"absent_metric\""), "{failures:?}");
    let expect_rule: Vec<_> = failures.iter().filter(|(id, _, _)| id == "http:expect").collect();
    assert_eq!(expect_rule.len(), 1, "{failures:?}");
    assert_eq!(expect_rule[0].1, "matches /^E[0-9]+$/");
    assert_eq!(expect_rule[0].2, "\"oops\"");
}

fn batch_paths() -> Value {
    let items = |field: &str| json!({"type": "array", "minItems": 1, "items": {"type": "object",
        "required": ["ref", field], "properties": {"ref": {"type": "string"}, (field): {"type": "string"}}}});
    let operation = |name: &str, field: &str| json!({"post": {
        "operationId": name,
        "requestBody": {"content": {"application/json": {"schema": {"type": "object", "required": ["items"],
            "properties": {"profile": {"type": "string"}, "items": items(field)}}}}},
        "responses": {"200": {"description": "OK"}}
    }});
    json!({"/enc": operation("enc", "plaintext"), "/dec": operation("dec", "ciphertext")})
}

#[test]
fn star_paths_judge_every_element_and_mutate_one_or_all_elements() {
    let workspace = Workspace::new();
    let (forwarded, received) = std::sync::mpsc::channel();
    let reverse = |text: &str| text.chars().rev().collect::<String>();
    let service = Service::start(move |request| match request.path.as_str() {
        "/enc" => {
            forwarded.send(request.body.clone()).unwrap();
            let items: Vec<Value> = request.body["items"].as_array().unwrap().iter().map(|item| {
                let plaintext = item["plaintext"].as_str().unwrap_or_default();
                let extra = if plaintext == "broken" { "X" } else { "" };
                json!({"ref": item["ref"], "ciphertext": format!("{}{extra}", reverse(plaintext))})
            }).collect();
            Some(Reply::json(200, json!({"items": items})))
        }
        "/dec" => {
            let items: Vec<Value> = request.body["items"].as_array().unwrap().iter()
                .map(|item| json!({"ref": item["ref"], "plaintext": reverse(item["ciphertext"].as_str().unwrap_or_default())}))
                .collect();
            Some(Reply::json(200, json!({"items": items})))
        }
        other => panic!("unexpected path {other}"),
    });
    let original = ["alpha", "bravo", "charlie"];
    let steps = json!([
        {"id":"enc", "protocol":"http", "operation_id":"enc",
         "body_example":{"profile":"p", "items": original.iter().enumerate().map(|(index, text)| json!({"ref": format!("r{index}"), "plaintext": text})).collect::<Vec<_>>()},
         "outputs":{
            "sent": {"from":"request.body.items[*].plaintext", "when_status":200},
            "refs": {"from":"request.body.items[*].ref", "when_status":200},
            "items": {"from":"response.body.items", "when_status":200}},
         "cases":{"mutators":[
            {"use":"json", "fields":["items.*.plaintext"], "values":["zz"]},
            {"use":"json", "fields":["items.1.plaintext"], "values":["broken"]},
            {"use":"json", "fields":["items.*.plaintext"], "mode":"alpha", "flips":{"min":1, "max":1, "each":1}}]},
         "oracles":[
            {"id":"same-length", "use":"assert", "select":"response.body.items[*].ciphertext",
             "expect":{"each":{"length_equals":"${steps.enc.outputs.sent}"}}},
            {"id":"same-order", "use":"assert", "select":"response.body.items[*].ref",
             "expect":{"equals":"${steps.enc.outputs.refs}"}}]},
        {"id":"dec", "protocol":"http", "operation_id":"dec",
         "bind":{"body.items":"${steps.enc.outputs.items}"},
         "oracles":[{"id":"round-trip", "use":"assert", "select":"response.body.items[*].plaintext",
            "expect":{"equals":"${steps.enc.outputs.sent}"}}]}
    ]);
    let experiment = workspace.prepare(&service, 30, steps, batch_paths());
    stderr(call("validate", &experiment, None), 0);
    let text = stderr(call("run", &experiment, None), 1);
    let run = read_json(&record_path(&text, "Run record: "));
    let failing: Vec<&Value> = run["cases"].as_array().unwrap().iter()
        .filter(|case| case["step_results"][0]["oracle_verdicts"].as_array().unwrap().iter()
            .any(|check| check["oracle_id"] == "same-length" && check["verdict"] == "fail"))
        .collect();
    assert_eq!(failing.len(), 1, "{run}");
    let check = failing[0]["step_results"][0]["oracle_verdicts"].as_array().unwrap().iter()
        .find(|check| check["oracle_id"] == "same-length").unwrap();
    assert_eq!(check["expected"], "each: length of ${steps.enc.outputs.sent}");
    assert_eq!(check["observed"], "element 1: \"nekorbX\"");
    assert!(run["cases"].as_array().unwrap().iter().all(|case| case["step_results"][0]["oracle_verdicts"].as_array().unwrap().iter()
        .all(|check| check["oracle_id"] != "same-order" || check["verdict"] == "pass")), "{run}");

    let bodies: Vec<Vec<String>> = received.try_iter()
        .map(|body| body["items"].as_array().unwrap().iter().map(|item| item["plaintext"].as_str().unwrap_or_default().to_owned()).collect())
        .collect();
    assert!(bodies.contains(&vec!["zz".to_owned(), "zz".to_owned(), "zz".to_owned()]), "{bodies:?}");
    assert!(bodies.contains(&vec!["alpha".to_owned(), "broken".to_owned(), "charlie".to_owned()]), "{bodies:?}");
    let flipped = bodies.iter().find(|body| {
        body.iter().zip(original).all(|(sent, base)| {
            sent.chars().count() == base.chars().count() && sent.chars().zip(base.chars()).filter(|(a, b)| a != b).count() == 1
        })
    });
    assert!(flipped.is_some(), "flips did not change exactly one character of each element: {bodies:?}");

    let case = workspace.0.join(".nadir/runs").read_dir().unwrap().next().unwrap().unwrap().path().join("cases");
    let failing_number = failing[0]["case_number"].as_u64().unwrap();
    let record = case.join(format!("{failing_number:04}.json"));
    let replay = stderr(call("replay", &experiment, Some(&record)), 1);
    assert!(replay.contains("same-length"), "{replay}");
}

#[test]
fn list_fields_are_validated_against_the_schema_and_the_example() {
    let workspace = Workspace::new();
    let fixture = RawOrigin("http://127.0.0.1:9");
    for (field, example, fragment) in [
        ("profile.*.x", json!({"profile":"p", "items":[{"ref":"a","plaintext":"x"}]}), "'profile' is not a list in the request schema"),
        ("items.3.plaintext", json!({"profile":"p", "items":[{"ref":"a","plaintext":"x"}]}), "has 1 elements in 'items'"),
        ("items.*.plaintext", json!({"profile":"p", "items":[]}), "so '*' would change nothing"),
    ] {
        let experiment = workspace.prepare(&fixture, 3, json!([{"id":"enc", "protocol":"http", "operation_id":"enc",
            "body_example": example, "cases":{"mutators":[{"use":"json", "fields":[field], "values":["v"]}]}}]), batch_paths());
        let output = stderr(call("validate", &experiment, None), 2);
        assert!(output.contains(fragment), "{field}: {output}");
    }
}

struct ThreadedService {
    origin: String,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl HasOrigin for ThreadedService {
    fn origin(&self) -> &str {
        &self.origin
    }
}

impl ThreadedService {
    fn start(respond: impl Fn(Request) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let signal = stop.clone();
        let respond = Arc::new(respond);
        let worker = thread::spawn(move || {
            let mut connections = Vec::new();
            while !signal.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let respond = respond.clone();
                        connections.push(thread::spawn(move || {
                            stream.set_nonblocking(false).unwrap();
                            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                            let request = read_request(&mut stream);
                            let _ = respond(request).send(stream);
                        }));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(1)),
                    Err(error) => panic!("threaded fixture could not accept a request: {error}"),
                }
            }
            for connection in connections {
                connection.join().unwrap();
            }
        });
        Self { origin, stop, worker: Some(worker) }
    }
}

impl Drop for ThreadedService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let result = self.worker.take().unwrap().join();
        if !thread::panicking() {
            result.unwrap();
        }
    }
}

fn race_paths() -> Value {
    json!({
        "/once": operation("post", "once", json!({"200":{"description":"OK"}, "404":{"description":"Used"}})),
        "/lifecycle": operation("post", "lifecycle", json!({"200":{"description":"OK"}, "400":{"description":"No"}})),
        "/reload": operation("post", "reload", json!({"200":{"description":"OK"}}))
    })
}

#[test]
fn concurrent_copies_arrive_together_and_count_finds_a_double_spend() {
    for racy in [true, false] {
        let workspace = Workspace::new();
        let used = Arc::new(std::sync::Mutex::new(false));
        let arrivals = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (state, seen) = (used.clone(), arrivals.clone());
        let service = ThreadedService::start(move |_request| {
            seen.lock().unwrap().push(std::time::Instant::now());
            let first = if racy {
                let was_used = *state.lock().unwrap();
                thread::sleep(Duration::from_millis(60));
                *state.lock().unwrap() = true;
                !was_used
            } else {
                let mut guard = state.lock().unwrap();
                let first = !*guard;
                *guard = true;
                first
            };
            match first {
                true => Reply::json(200, json!({"plaintext": "secret"})),
                false => Reply::json(404, json!({"error": "used"})),
            }
        });
        let experiment = workspace.prepare(&service, 1, json!([{
            "id":"race", "protocol":"http", "operation_id":"once", "body_example":{"token":"t"}, "print": true,
            "concurrent": {"copies": 8},
            "outputs": {"winners": {"from":"responses[*].body.plaintext", "when_status": 200}},
            "oracles": [
                {"id":"single-use", "use":"assert", "kind":"security", "select":"responses[*].status",
                 "expect":{"count":{"matching":{"equals":200}, "at_most":1}}},
                {"id":"right-plaintext", "use":"assert", "when":{"select":"response.status", "equals":200},
                 "select":"response.body.plaintext", "expect":{"equals":"secret"}}]
        }]), race_paths());
        stderr(call("validate", &experiment, None), 0);
        let text = stderr(call("run", &experiment, None), if racy { 1 } else { 0 });
        assert!(text.contains("concurrent: 8 copies"), "{text}");
        let arrived = arrivals.lock().unwrap().clone();
        assert_eq!(arrived.len(), 8);
        let window = arrived.iter().max().unwrap().duration_since(*arrived.iter().min().unwrap());
        assert!(window < Duration::from_millis(50), "copies did not arrive together: {window:?}");
        let run = read_json(&record_path(&text, "Run record: "));
        let step = &run["baseline_case"]["step_results"][0];
        assert_eq!(step["copies"].as_array().unwrap().len(), 8, "{step}");
        let ok = step["copies"].as_array().unwrap().iter().filter(|copy| copy["status"] == 200).count();
        let check = step["oracle_verdicts"].as_array().unwrap().iter().find(|check| check["oracle_id"] == "single-use").unwrap();
        if racy {
            assert!(ok > 1, "{step}");
            assert_eq!(check["verdict"], "fail");
            assert_eq!(check["expected"], "count of 200: at most 1");
            assert_eq!(check["observed"], ok.to_string());
            let path = record_path(&text, "case record: ");
            *used.lock().unwrap() = false;
            let replay = stderr(call("replay", &experiment, Some(&path)), 1);
            assert!(replay.contains("a race may not reproduce on replay"), "{replay}");
        } else {
            assert_eq!(ok, 1, "{step}");
            assert_eq!(check["verdict"], "pass");
        }
    }
}

#[test]
fn concurrent_variants_and_groups_send_different_requests_at_once() {
    let workspace = Workspace::new();
    let arrivals = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = arrivals.clone();
    let service = ThreadedService::start(move |request| {
        seen.lock().unwrap().push((std::time::Instant::now(), request.path.clone(), request.body["status"].clone()));
        thread::sleep(Duration::from_millis(30));
        match (request.path.as_str(), request.body["status"].as_str()) {
            ("/lifecycle", Some("destroyed")) => Reply::json(400, json!({"error":"no"})),
            _ => Reply::json(200, json!({"ok": true})),
        }
    });
    let experiment = workspace.prepare(&service, 1, json!([
        {"id":"lifecycle", "protocol":"http", "operation_id":"lifecycle", "body_example":{"status":"active", "reason":"x"},
         "concurrent": {"variants": [{"body.status":"disabled"}, {"body.status":"destroyed"}, {"body.status":"retired"}], "group":"together"},
         "oracles":[{"id":"accepted", "use":"assert", "select":"response.status", "expect":{"equals":200}}]},
        {"id":"reload", "protocol":"http", "operation_id":"reload", "body_example":{"all":true},
         "concurrent": {"group":"together"}}
    ]), race_paths());
    let text = stderr(call("run", &experiment, None), 1);
    let arrived = arrivals.lock().unwrap().clone();
    assert_eq!(arrived.len(), 4, "{arrived:?}");
    let window = arrived.iter().map(|(at, ..)| *at).max().unwrap().duration_since(arrived.iter().map(|(at, ..)| *at).min().unwrap());
    assert!(window < Duration::from_millis(25), "the group did not arrive together: {window:?}");
    let mut statuses: Vec<String> = arrived.iter().filter(|(_, path, _)| path == "/lifecycle").map(|(_, _, status)| status.as_str().unwrap().to_owned()).collect();
    statuses.sort();
    assert_eq!(statuses, ["destroyed", "disabled", "retired"]);
    let run = read_json(&record_path(&text, "Run record: "));
    let check = &run["baseline_case"]["step_results"][0]["oracle_verdicts"][0];
    assert_eq!(check["verdict"], "fail", "{run}");
    assert!(check["observed"].as_str().unwrap().starts_with("element 1: "), "{check}");
    assert_eq!(run["baseline_case"]["step_results"][1]["outcome"], "completed");
}

#[test]
fn diagnostics_hide_responses_derived_from_concurrent_copy_inputs() {
    let workspace = Workspace::new();
    let fixture_secret = "synthetic-source-marker";
    let derived_label = "synthetic-copy-label";
    let downstream_label = "synthetic-downstream-label";
    let service = Service::start(move |request| match request.path.as_str() {
        "/source" => Some(Reply::json(200, json!({"label":fixture_secret}))),
        "/parallel" => {
            let label = if request.body["input"] == fixture_secret { derived_label } else { "public-label" };
            Some(Reply::json(200, json!({"label":label})))
        }
        "/consumer" => {
            assert_eq!(request.body["labels"], json!(["public-label",derived_label]));
            Some(Reply::json(200, json!({"label":downstream_label})))
        }
        path => panic!("unexpected fixture path {path}"),
    });
    let paths = json!({
        "/source":operation("get","source",json!({"200":{"description":"OK"}})),
        "/parallel":operation("post","parallel",json!({"200":{"description":"OK"}})),
        "/consumer":operation("post","consumer",json!({"200":{"description":"OK"}}))
    });
    let path = workspace.prepare(&service, 1, json!([
        {"id":"source","protocol":"http","operation_id":"source",
         "outputs":{"label":{"from":"response.body.label","secret":true}}},
        {"id":"parallel","protocol":"http","operation_id":"parallel",
         "bind":{"body.input":"public"},
         "concurrent":{"variants":[{},{"body.input":"${steps.source.outputs.label}"}]},
         "outputs":{"labels":{"from":"responses[*].body.label"}},
         "oracles":[
             {"id":"labels","use":"assert","select":"responses[*].body.label","expect":{"equals":[]}},
             {"id":"statuses","use":"assert","select":"responses[*].status","expect":{"equals":[201,201]}}
         ]},
        {"id":"consumer","protocol":"http","operation_id":"consumer",
         "bind":{"body.labels":"${steps.parallel.outputs.labels}"},
         "oracles":[{"id":"label","use":"assert","select":"response.body.label","expect":{"equals":"other"}}]}
    ]), paths);

    let run = stderr(call("run", &path, None), 1);
    let saved = record_path(&run, "case record: ");
    let evidence = fs::read_to_string(&saved).unwrap();
    let replay = stderr(call("replay", &path, Some(&saved)), 1);
    for surface in [&run, &evidence, &replay] {
        assert!(surface.contains("[hidden]"));
        for marker in [fixture_secret, derived_label, downstream_label] {
            assert!(!surface.contains(marker), "private fixture data appeared in diagnostics");
        }
    }
    let evidence = read_json(&saved);
    let checks = evidence["step_results"][1]["oracle_verdicts"].as_array().unwrap();
    assert_eq!(checks[0]["observed"], "[hidden]");
    assert_eq!(checks[1]["observed"], "[structured value omitted]");
    let copies = evidence["step_results"][1]["copies"].as_array().unwrap();
    assert!(copies.iter().all(|copy| copy["status"] == 200));
}

#[test]
fn concurrent_groups_count_all_copies_before_running() {
    let workspace = Workspace::new();
    let fixture = RawOrigin("http://127.0.0.1:9");
    let steps = |copies| json!([
        {"id":"first","protocol":"http","operation_id":"getItem","bind":{"path.id":"first"},
         "concurrent":{"group":"batch","copies":copies}},
        {"id":"middle","protocol":"http","operation_id":"getItem","bind":{"path.id":"middle"},
         "concurrent":{"group":"batch","variants":[{},{}]}},
        {"id":"last","protocol":"http","operation_id":"getItem","bind":{"path.id":"last"},
         "concurrent":{"group":"batch"}}
    ]);
    let at_limit = workspace.prepare(&fixture, 1, steps(29), items_operation());
    stderr(call("validate", &at_limit, None), 0);

    let over_limit = workspace.prepare(&fixture, 1, steps(30), items_operation());
    for command in ["validate", "run"] {
        let output = stderr(call(command, &over_limit, None), 2);
        assert!(output.contains("concurrent group 'batch' has 33 copies, maximum is 32"), "{output}");
    }
    assert!(!workspace.0.join(".nadir").exists());
}

#[test]
fn concurrent_steps_are_validated_before_execution() {
    let workspace = Workspace::new();
    let fixture = RawOrigin("http://127.0.0.1:9");
    let step = |extra: Value| {
        let mut step = json!({"id":"race", "protocol":"http", "operation_id":"once", "body_example":{"token":"t"}});
        for (key, value) in extra.as_object().unwrap() {
            step[key] = value.clone();
        }
        step
    };
    let cases = [
        (json!([step(json!({"concurrent":{"copies":1}}))]), "between 2 and 32"),
        (json!([step(json!({"concurrent":{"copies":33}}))]), "between 2 and 32"),
        (json!([step(json!({"concurrent":{"copies":2, "variants":[{}]}}))]), "copies or variants, not both"),
        (json!([step(json!({"concurrent":{}}))]), "needs copies, variants or group"),
        (json!([step(json!({"concurrent":{"copies":2}, "debug":true}))]), "cannot use debug"),
        (json!([step(json!({"concurrent":{"copies":2}, "outputs":{"x":{"from":"response.body.x"}}}))]), "ambiguous with several copies"),
        (json!([step(json!({"oracles":[{"id":"c","use":"assert","select":"responses[*].status","expect":{"exists":true}}]}))]), "needs step 'race' to be concurrent"),
        (json!([{"id":"cli", "protocol":"cli", "command":["/bin/true"], "concurrent":{"copies":2}}]), "needs protocol: http"),
        (json!([
            step(json!({"id":"a", "concurrent":{"group":"g"}, "outputs":{"x":{"from":"response.body.x"}}})),
            step(json!({"id":"b", "concurrent":{"group":"g"}, "bind":{"body.token":"${steps.a.outputs.x}"}}))
        ]), "same concurrent group"),
        (json!([
            step(json!({"id":"a", "concurrent":{"group":"g"}})),
            step(json!({"id":"b"})),
            step(json!({"id":"c", "concurrent":{"group":"g"}}))
        ]), "consecutive steps"),
        (json!([step(json!({"concurrent":{"copies":2}, "oracles":[{"id":"c","use":"assert","select":"responses[*].status",
            "expect":{"count":{"matching":{"equals":200}, "at_most":1, "at_least":1}}}]}))]), "exactly one of equals, at_most or at_least"),
        (json!([step(json!({"concurrent":{"copies":2}, "oracles":[{"id":"c","use":"assert","select":"responses[*].status",
            "expect":{"count":{"matching":{"each":{"exists":true}}, "equals":1}}}]}))]), "not each or count"),
    ];
    for (steps, fragment) in cases {
        let experiment = workspace.prepare(&fixture, 1, steps.clone(), race_paths());
        let output = stderr(call("validate", &experiment, None), 2);
        assert!(output.contains(fragment), "{fragment}: {output}");
    }
}

fn sixteen_digit_experiment(workspace: &Workspace, service: &impl HasOrigin, oracle_status: u16) -> PathBuf {
    let experiment = workspace.prepare(service, 1, json!([{
        "id":"fpe", "protocol":"http", "operation_id":"fpe", "body_example":{"plaintext":"4111111111111111"},
        "cases":{"mutators":[{"use":"json", "fields":["plaintext"], "mode":"num", "length":{"reference":16, "max":40}}]},
        "oracles":[{"id":"refused", "use":"assert", "select":"response.status", "expect":{"equals": oracle_status}}]
    }]), json!({"/fpe": operation("post", "fpe", json!({"200":{"description":"OK"}, "400":{"description":"No"}}))}));
    let mut document = read_json(&experiment);
    document["experiment"]["exploration"] = json!({"strategy":"fuzz", "duration_s":60, "max_execs":300, "seed":7});
    fs::write(&experiment, document.to_string()).unwrap();
    experiment
}

#[test]
fn derived_cases_reach_inputs_the_generators_never_draw_and_replay_from_saved_values() {
    let workspace = Workspace::new();
    let (forwarded, received) = std::sync::mpsc::channel();
    let service = Service::start(move |request| {
        let plaintext = request.body["plaintext"].as_str().unwrap_or_default().to_owned();
        forwarded.send(plaintext.clone()).unwrap();
        if plaintext.len() == 16 && plaintext.chars().all(|character| character.is_ascii_digit()) {
            Some(Reply::json(200, json!({"ciphertext": "x"})))
        } else {
            Some(Reply::json(400, json!({"error": format!("plaintext must be 16 digits, got {}", plaintext.len())})))
        }
    });
    let experiment = sixteen_digit_experiment(&workspace, &service, 400);
    let text = stderr(call("run", &experiment, None), 1);
    let run = read_json(&record_path(&text, "Run record: "));
    let fuzz = &run["fuzz"];
    let accepted = fuzz["responses"]["fpe"]["200"].as_u64().unwrap_or(0);
    let refused = fuzz["responses"]["fpe"]["400"].as_u64().unwrap_or(0);
    assert!(accepted > 0, "{fuzz}");
    assert_eq!(accepted + refused, fuzz["executed"].as_u64().unwrap(), "{fuzz}");
    assert!(fuzz["derived"].as_u64().unwrap() > 0 && fuzz["signatures"].as_u64().unwrap() >= 2, "{fuzz}");
    assert!(text.contains(&format!("Random responses · fpe: 400 ×{refused}, 200 ×{accepted}")), "{text}");
    assert!(text.contains(&format!("Signatures: {}", fuzz["signatures"])), "{text}");

    let derived = run["cases"].as_array().unwrap().iter()
        .find(|case| case["regression_plan"]["fuzz"]["generator"] == 3)
        .unwrap_or_else(|| panic!("no derived case was kept: {run}"));
    let saved = derived["regression_plan"]["fuzz"]["case"]["replacements"][0][1]["value"].as_str().unwrap().to_owned();
    assert_eq!(saved.len(), 16, "{derived}");
    let record = record_path(&text, "Run record: ").parent().unwrap()
        .join(format!("cases/{:04}.json", derived["case_number"].as_u64().unwrap()));
    received.try_iter().for_each(drop);
    let replay = stderr(call("replay", &experiment, Some(&record)), 1);
    assert!(replay.contains("refused"), "{replay}");
    assert_eq!(received.try_iter().collect::<Vec<_>>(), [saved]);
}

#[test]
fn a_campaign_that_is_almost_always_refused_says_so_unless_the_refusals_were_declared() {
    for (status, oracle_status, exit, warned) in [(400, 200, 1, true), (400, 400, 0, false), (200, 200, 0, false)] {
        let workspace = Workspace::new();
        let service = Service::start(move |_| Some(Reply::json(status, json!({"error": "no"}))));
        let experiment = sixteen_digit_experiment(&workspace, &service, oracle_status);
        let text = stderr(call("run", &experiment, None), exit);
        assert_eq!(text.contains("warning: step 'fpe' accepted 0% of random cases"), warned, "{status}/{oracle_status}: {text}");
    }
}

fn file_step_experiment(workspace: &Workspace, swap: Value, restart: &str) -> PathBuf {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    fs::write(workspace.0.join("server.py"), r#"
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer

class Config(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        body = b"" if self.path == "/health" else open("config.json", "rb").read()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(body)

HTTPServer(("127.0.0.1", int(sys.argv[1])), Config).serve_forever()
"#).unwrap();
    fs::write(workspace.0.join("old.json"), r#"{"mode": "old"}"#).unwrap();
    fs::write(workspace.0.join("new.json"), r#"{"mode": "new"}"#).unwrap();
    workspace.write("openapi.json", &json!({"openapi": "3.1.0", "paths": {"/config": {"get": {
        "operationId": "getConfig", "responses": {"200": {"description": "OK"}}
    }}}}));
    let read = |id: &str, mode: &str| json!({"id": id, "protocol": "http", "operation_id": "getConfig",
        "oracles": [{"id": mode, "use": "assert", "select": "response.body.mode", "expect": {"equals": mode}}]});
    workspace.write("experiment.json", &json!({"version": 1, "experiment": {
        "name": "file-step", "max_cases": 10,
        "target": {
            "command": ["python3", "-I", "server.py", "${target.port}"],
            "ready": {"path": "/health"},
            "workdir": {"copy": ["server.py", {"from": "old.json", "to": "config.json"}]},
            "restart": restart
        },
        "protocols": {"http": {"base_url": format!("http://{address}"), "openapi": "openapi.json"}},
        "steps": [read("before", "old"), swap, read("after", "new")]
    }}))
}

#[test]
fn a_file_step_rewrites_a_target_file_during_the_case_and_its_mutators_reach_later_steps() {
    let workspace = Workspace::new();
    let swap = json!({"id": "swap", "protocol": "file", "write": [{"from": "new.json", "to": "config.json"}],
        "cases": {"mutators": [{"use": "json", "file": "config.json", "fields": ["mode"], "mode": "values", "values": ["tampered"]}]}});
    let experiment = file_step_experiment(&workspace, swap, "each_case");
    let text = stderr(call("run", &experiment, None), 1);
    assert!(text.contains("step after, rule new: fail; expected \"new\", observed \"tampered\""), "{text}");
    assert!(text.contains("config.json:mode = \"tampered\"   (was: \"new\")"), "{text}");
    assert!(!text.contains("rule old: fail"), "every case starts from the copied file: {text}");
    let crash = fs::read_dir(workspace.0.join("artifacts/crashes")).unwrap().next().unwrap().unwrap().path();
    let replayed = stderr(call("replay", &experiment, Some(&crash)), 1);
    assert!(replayed.contains("observed \"tampered\""), "{replayed}");
}

#[test]
fn a_file_step_is_validated_before_anything_runs() {
    let workspace = Workspace::new();
    let write = json!([{"from": "new.json", "to": "config.json"}]);
    let swap = |extra: Value| {
        let mut step = json!({"id": "swap", "protocol": "file", "write": write});
        for (key, value) in extra.as_object().unwrap() {
            step[key] = value.clone();
        }
        step
    };
    for (step, restart, expected) in [
        (swap(json!({})), "each_run", "it needs target.workdir and restart: each_case"),
        (swap(json!({"bind": {"body.x": 1}})), "each_case", "'bind' does not apply to a file step"),
        (swap(json!({"oracles": [{"id": "x", "use": "assert", "select": "response.status", "expect": {"equals": 200}}]})), "each_case", "'oracles' does not apply to a file step"),
        (swap(json!({"write": []})), "each_case", "a file step requires write"),
        (swap(json!({"write": [{"from": "new.json", "to": "../escape.json"}]})), "each_case", "write: '../escape.json' must be a relative path"),
        (swap(json!({"cases": {"mutators": [{"use": "json", "file": "other.json", "fields": ["mode"], "mode": "values", "values": ["x"]}]}})), "each_case", "'other.json' must be a destination of write"),
        (swap(json!({"cases": {"mutators": [{"use": "http", "fields": ["header.X"], "values": ["x"]}]}})), "each_case", "use: http"),
    ] {
        let experiment = file_step_experiment(&workspace, step, restart);
        let output = stderr(call("validate", &experiment, None), 2);
        assert!(output.contains(expected), "{expected}: {output}");
    }
}

#[test]
fn random_edits_of_a_file_step_are_not_judged_as_an_http_body() {
    let workspace = Workspace::new();
    let swap = json!({"id": "swap", "protocol": "file", "write": [{"from": "new.json", "to": "config.json"}],
        "cases": {"mutators": [{"use": "body", "file": "config.json", "mode": "alphanum", "edits": {"max": 2}}]}});
    let experiment = file_step_experiment(&workspace, swap, "each_case");
    let mut document = read_json(&experiment);
    document["experiment"]["steps"][2]["oracles"] = json!([]);
    document["experiment"]["exploration"] = json!({"strategy": "fuzz", "duration_s": 10, "max_execs": 6, "seed": 5});
    fs::write(&experiment, document.to_string()).unwrap();
    let text = stderr(call("run", &experiment, None), 0);
    assert!(!text.contains("did not complete"), "{text}");
    assert!(text.contains("swap: wrote 1 file ×6"), "{text}");
}
