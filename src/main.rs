use serde_json::{json, Value};
use std::{
    collections::HashSet,
    io::{self, BufRead, Write},
};
mod disk;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;
#[cfg(target_os = "windows")]
mod win;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use unix::Collector;
#[cfg(target_os = "windows")]
use win::Collector;
#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
compile_error!("ahao-system-monitor supports Windows, Linux and macOS only.");

const PROTOCOL_VERSION: u64 = 2;

// Capabilities describe implemented metrics, not a guarantee that each target
// is readable. Per-sample issues and null values report unavailable metrics.
#[cfg(any(target_os = "windows", target_os = "linux"))]
const CAPABILITIES: &[&str] = &[
    "host",
    "processes",
    "threads",
    "uss",
    "directories",
    "volumes",
    "async_disk",
];
#[cfg(target_os = "macos")]
// Unprivileged public APIs expose only the collector's own thread details.
const CAPABILITIES: &[&str] = &[
    "host",
    "processes",
    "threads_self",
    "directories",
    "volumes",
    "async_disk",
];
const MAX_LINE: usize = 65536;
const MAX_RESPONSE: usize = 8 * 1024 * 1024;
#[derive(Debug, Default, Clone)]
struct Group {
    name: String,
    pids: Vec<u32>,
    include_descendants: bool,
}
#[derive(Debug, Default, Clone)]
struct Directory {
    name: String,
    path: String,
}
#[derive(Debug, Default)]
struct Config {
    groups: Vec<Group>,
    directories: Vec<Directory>,
}
impl Config {
    fn parse(v: &Value) -> Result<Self, &'static str> {
        fn list<'a>(obj: &'a Value, k: &str) -> Result<&'a [Value], &'static str> {
            match obj.get(k) {
                None => Ok(&[]),
                Some(Value::Array(a)) => Ok(a),
                _ => Err("groups and directories must be arrays"),
            }
        }
        fn fields(v: &Value, allowed: &[&str]) -> Result<(), &'static str> {
            if v.as_object()
                .is_none_or(|o| o.keys().any(|k| !allowed.contains(&k.as_str())))
            {
                Err("invalid object or unknown configuration field")
            } else {
                Ok(())
            }
        }
        fn string(v: &Value, k: &str) -> Result<String, &'static str> {
            v.get(k)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or("expected string field")
        }
        let gs = list(v, "groups")?;
        let ds = list(v, "directories")?;
        if gs.len() > 32 || ds.len() > 16 {
            return Err("maximum 32 groups and 16 directories");
        }
        let mut c = Self::default();
        let mut roots = 0;
        for x in gs {
            fields(x, &["name", "pids", "include_descendants"])?;
            let name = string(x, "name")?;
            let p = x
                .get("pids")
                .and_then(Value::as_array)
                .ok_or("expected pids array")?;
            roots += p.len();
            if roots > 128 {
                return Err("maximum 128 root entries");
            }
            let pids = p
                .iter()
                .map(|n| {
                    n.as_u64()
                        .and_then(|n| u32::try_from(n).ok())
                        .ok_or("expected unsigned 32-bit PID")
                })
                .collect::<Result<Vec<_>, _>>()?;
            let include_descendants = match x.get("include_descendants") {
                None => false,
                Some(Value::Bool(b)) => *b,
                _ => return Err("include_descendants must be boolean"),
            };
            c.groups.push(Group {
                name,
                pids,
                include_descendants,
            });
        }
        for d in ds {
            fields(d, &["name", "path"])?;
            c.directories.push(Directory {
                name: string(d, "name")?,
                path: string(d, "path")?,
            })
        }
        c.validate()?;
        Ok(c)
    }
    fn validate(&self) -> Result<(), &'static str> {
        let good_name =
            |n: &str| !n.trim().is_empty() && n.len() <= 128 && !n.chars().any(char::is_control);
        if self.groups.len() > 32 || self.directories.len() > 16 {
            return Err("maximum 32 groups and 16 directories");
        }
        let mut names = HashSet::new();
        let mut roots = 0;
        for g in &self.groups {
            if !good_name(&g.name)
                || !names.insert(&g.name)
                || g.pids.is_empty()
                || g.pids.contains(&0)
                || g.pids.iter().collect::<HashSet<_>>().len() != g.pids.len()
            {
                return Err("invalid/duplicate group name or invalid root PIDs");
            }
            roots += g.pids.len();
        }
        if roots > 128 {
            return Err("maximum 128 root entries");
        }
        names.clear();
        for d in &self.directories {
            if !good_name(&d.name) || !names.insert(&d.name) {
                return Err(
                    "invalid directory name or path; supply an absolute local project directory",
                );
            }
            disk::validate_path(&d.path)?;
        }
        Ok(())
    }
}
struct App {
    cfg: Config,
    state: Collector,
    disk: disk::DiskWorker,
}
impl App {
    fn new() -> Self {
        Self {
            cfg: Config::default(),
            state: Collector::new(),
            disk: disk::DiskWorker::new(),
        }
    }
    fn request(&mut self, r: Value) -> (Value, bool) {
        let id = r
            .get("id")
            .and_then(Value::as_str)
            .filter(|x| !x.is_empty() && x.len() <= 128);
        let err = |code: &str, msg: &str| {
            (
                json!({"v":PROTOCOL_VERSION,"id":id,"ok":false,"error":{"code":code,"message":msg}}),
                false,
            )
        };
        if id.is_none() {
            return err(
                "invalid_request",
                "id must be a non-empty string of up to 128 bytes",
            );
        }
        if r.get("v").and_then(Value::as_u64) != Some(PROTOCOL_VERSION) {
            return err("unsupported_version", "expected protocol v=2");
        }
        let op = r.get("op").and_then(Value::as_str).unwrap_or("");
        let allowed: &[&str] = match op {
            "hello" | "shutdown" => &[],
            "configure" => &["groups", "directories"],
            "sample" => &["include_disk", "include_threads"],
            "scan_disk" => &["names"],
            _ => return err("unknown_op", "unknown operation"),
        };
        if r.as_object()
            .unwrap()
            .keys()
            .any(|k| !["id", "v", "op"].contains(&k.as_str()) && !allowed.contains(&k.as_str()))
        {
            return err("invalid_request", "unknown request field");
        }
        let data = match op {
            "hello" => {
                json!({"name":"ahao-system-monitor","version":env!("CARGO_PKG_VERSION"),"protocol_version":PROTOCOL_VERSION,"platform":std::env::consts::OS,"capabilities":CAPABILITIES})
            }
            "configure" => {
                let mut v = r.clone();
                for k in ["id", "v", "op"] {
                    v.as_object_mut().unwrap().remove(k);
                }
                let c = match Config::parse(&v) {
                    Ok(c) => c,
                    Err(e) => return err("invalid_config", e),
                };
                self.state.configure(&c);
                let targets: Vec<disk::DirTarget> = c
                    .directories
                    .iter()
                    .map(|d| disk::DirTarget {
                        name: d.name.clone(),
                        path: d.path.clone(),
                    })
                    .collect();
                self.disk.configure(&targets);
                self.cfg = c;
                json!({"groups":self.cfg.groups.len(),"directories":self.cfg.directories.len()})
            }
            "sample" => {
                for k in allowed {
                    if r.get(k).is_some_and(|x| !x.is_boolean()) {
                        return err("invalid_request", "sample flags must be boolean");
                    }
                }
                let mut v = self
                    .state
                    .sample(&self.cfg, r["include_threads"].as_bool().unwrap_or(false));
                let dirs = if r["include_disk"].as_bool() == Some(true) {
                    self.disk.snapshot()
                } else {
                    Vec::<Value>::new()
                };
                v["directories"] = json!(dirs);
                v
            }
            "scan_disk" => {
                let names = match r.get("names") {
                    None => None,
                    Some(Value::Array(arr)) => {
                        if arr.len() > 16 {
                            return err("invalid_request", "maximum 16 directory names");
                        }
                        let mut out = Vec::with_capacity(arr.len());
                        for item in arr {
                            let Some(s) = item.as_str() else {
                                return err("invalid_request", "names must be an array of strings");
                            };
                            if s.trim().is_empty() || s.len() > 128 || s.chars().any(char::is_control)
                            {
                                return err("invalid_request", "invalid directory name");
                            }
                            out.push(s.to_owned());
                        }
                        Some(out)
                    }
                    Some(_) => return err("invalid_request", "names must be an array of strings"),
                };
                let (queued, directories) = self.disk.scan(names.as_deref());
                json!({"queued": queued, "directories": directories})
            }
            "shutdown" => {
                self.disk.shutdown();
                json!({"shutdown":true})
            }
            _ => unreachable!(),
        };
        (
            json!({"v":PROTOCOL_VERSION,"id":id,"ok":true,"data":data}),
            op == "shutdown",
        )
    }
}
// Always drain a malformed/oversized line, so the next request is still framed correctly.
// Keep one spare byte for the optional CR in a CRLF delimiter. A final complete
// JSON request at EOF is also accepted, with no delimiter to subtract.
fn line<R: BufRead>(r: &mut R, b: &mut Vec<u8>) -> io::Result<Option<bool>> {
    b.clear();
    let mut long = false;
    let mut seen = false;
    loop {
        let s = r.fill_buf()?;
        if s.is_empty() {
            return Ok(seen.then_some(!long && b.len() <= MAX_LINE));
        }
        let end = s.iter().position(|x| *x == b'\n');
        let n = end.unwrap_or(s.len());
        seen = true;
        if !long {
            if n > MAX_LINE + 1 - b.len() {
                long = true;
                b.clear()
            } else {
                b.extend_from_slice(&s[..n])
            }
        }
        r.consume(n + usize::from(end.is_some()));
        if end.is_some() {
            if !long && b.last() == Some(&b'\r') {
                b.pop();
            }
            return Ok(Some(!long && b.len() <= MAX_LINE));
        }
    }
}

// Never write part of an oversized JSON message to stdout. This writer stops
// encoding at the byte budget rather than allocating an unbounded wire buffer.
struct CappedBytes {
    bytes: Vec<u8>,
    limit: usize,
    overflowed: bool,
}
impl Write for CappedBytes {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        if b.len() > self.limit - self.bytes.len() {
            self.overflowed = true;
            return Err(io::Error::other("response byte budget exceeded"));
        }
        self.bytes.extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
fn bounded_json(v: &Value, limit: usize) -> serde_json::Result<Option<Vec<u8>>> {
    let mut w = CappedBytes {
        bytes: vec![],
        limit,
        overflowed: false,
    };
    match serde_json::to_writer(&mut w, v) {
        Ok(()) => Ok(Some(w.bytes)),
        Err(_) if w.overflowed => Ok(None),
        Err(e) => Err(e),
    }
}
fn add_issue(issues: &mut Vec<Value>, issue: &str) -> bool {
    if issues.iter().any(|v| v.as_str() == Some(issue)) {
        return false;
    }
    issues.push(json!(issue));
    true
}

// Prefer preserving every process and all host/directory metrics over optional
// thread detail. Budget for worst-case omission markers first, then put back
// complete thread objects in original order using their actual encoded sizes.
// This is a linear pass, not repeated serialization of a growing response.
fn trim_thread_rows(v: &mut Value, limit: usize) -> serde_json::Result<bool> {
    let Some(data) = v.get_mut("data") else {
        return Ok(false);
    };
    let Some(rows) = data.get_mut("processes").and_then(Value::as_array_mut) else {
        return Ok(false);
    };
    let mut saved = Vec::with_capacity(rows.len());
    for p in rows {
        let Some(threads) = p.get_mut("threads").and_then(Value::as_array_mut) else {
            return Ok(false);
        };
        let threads = std::mem::take(threads);
        let Some(issues) = p.get_mut("issues").and_then(Value::as_array_mut) else {
            return Ok(false);
        };
        let added = !threads.is_empty() && add_issue(issues, "threads:response_budget");
        saved.push((threads, added));
    }
    if saved.iter().all(|(threads, _)| threads.is_empty()) {
        return Ok(false);
    }
    let Some(issues) = data.get_mut("issues").and_then(Value::as_array_mut) else {
        return Ok(false);
    };
    add_issue(issues, "thread_scope_partial");
    add_issue(issues, "threads:response_budget");
    let Some(base) = bounded_json(v, limit)? else {
        return Ok(false);
    };
    let mut remaining = limit - base.len();
    drop(base);
    let rows = v["data"]["processes"].as_array_mut().unwrap();
    for (p, (threads, added)) in rows.iter_mut().zip(saved) {
        let original_count = threads.len();
        let kept = p["threads"].as_array_mut().unwrap();
        for thread in threads {
            let cost = serde_json::to_vec(&thread)?.len() + usize::from(!kept.is_empty());
            if cost > remaining {
                break;
            }
            remaining -= cost;
            kept.push(thread);
        }
        if kept.len() == original_count && added {
            // This process retained all its records. Removing our provisional
            // marker can only reduce the final length; no need to spend it again.
            p["issues"].as_array_mut().unwrap().pop();
        }
    }
    Ok(true)
}

fn response_frame(mut v: Value, limit: usize) -> io::Result<Vec<u8>> {
    // SDKs cap the complete wire frame including the LF terminator.
    let budget = limit
        .checked_sub(1)
        .ok_or_else(|| io::Error::other("empty frame budget"))?;
    let encoded = if let Some(bytes) = bounded_json(&v, budget)? {
        Some(bytes)
    } else if trim_thread_rows(&mut v, budget)? {
        bounded_json(&v, budget)?
    } else {
        None
    };
    let mut bytes = match encoded {
        Some(bytes) => bytes,
        None => {
            // Defensive fallback should the non-thread payload ever exceed the
            // limit: preserve correlation, never emit a partial JSON document.
            let err = json!({"v":PROTOCOL_VERSION,"id":v.get("id"),"ok":false,"error":{"code":"response_too_large","message":"response exceeds protocol byte budget"}});
            bounded_json(&err, budget)?
                .ok_or_else(|| io::Error::other("error frame exceeds byte budget"))?
        }
    };
    bytes.push(b'\n');
    Ok(bytes)
}

fn serve(mut r: impl BufRead, mut w: impl Write) -> io::Result<()> {
    let mut app = App::new();
    let mut buf = vec![];
    while let Some(valid) = line(&mut r, &mut buf)? {
        let (v, stop) = if !valid {
            (
                json!({"v":PROTOCOL_VERSION,"id":null,"ok":false,"error":{"code":"line_too_long","message":"maximum request size: 65536 bytes"}}),
                false,
            )
        } else if let Ok(v) = serde_json::from_slice(&buf) {
            app.request(v)
        } else {
            (
                json!({"v":PROTOCOL_VERSION,"id":null,"ok":false,"error":{"code":"invalid_json","message":"expected UTF-8 JSON"}}),
                false,
            )
        };
        w.write_all(&response_frame(v, MAX_RESPONSE)?)?;
        w.flush()?;
        if stop {
            break;
        }
    }
    Ok(())
}
fn main() {
    if let Err(e) = serve(io::stdin().lock(), io::stdout().lock()) {
        if e.kind() != io::ErrorKind::BrokenPipe {
            eprintln!("monitor: {e}");
            std::process::exit(1)
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hello_uses_platform_capabilities_and_protocol_v2() {
        let (reply, _) = App::new().request(json!({"v":2,"id":"h","op":"hello"}));
        assert_eq!(reply["v"], 2);
        assert_eq!(reply["id"], "h");
        assert_eq!(reply["ok"], true);
        let d = &reply["data"];
        assert_eq!(d["name"], "ahao-system-monitor");
        assert_eq!(d["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(d["protocol_version"], 2);
        assert_eq!(d["platform"], std::env::consts::OS);
        let capabilities = d["capabilities"].as_array().unwrap();
        for cap in ["host", "processes", "directories", "volumes", "async_disk"] {
            assert!(capabilities.contains(&json!(cap)));
        }
        assert_eq!(
            capabilities.contains(&json!("uss")),
            !cfg!(target_os = "macos")
        );
        assert_eq!(
            capabilities.contains(&json!("threads")),
            !cfg!(target_os = "macos")
        );
        assert_eq!(
            capabilities.contains(&json!("threads_self")),
            cfg!(target_os = "macos")
        );
        let (v1, _) = App::new().request(json!({"v":1,"id":"old","op":"hello"}));
        assert_eq!(v1["ok"], false);
        assert_eq!(v1["error"]["code"], "unsupported_version");
    }
    #[test]
    fn oversized_then_good() {
        let mut wire = vec![b'x'; MAX_LINE + 2];
        wire.extend_from_slice(b"\n{\"v\":2,\"id\":\"s\",\"op\":\"shutdown\"}\n");
        let mut out = vec![];
        serve(&wire[..], &mut out).unwrap();
        let v: Vec<Value> = std::str::from_utf8(&out)
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert_eq!(v[0]["error"]["code"], "line_too_long");
        assert_eq!(v[1]["ok"], true);
    }
    fn padded_hello(size: usize) -> Vec<u8> {
        let mut body = "{\"v\":2,\"id\":\"样\",\"op\":\"hello\"}"
            .as_bytes()
            .to_vec();
        body.resize(size, b' ');
        body
    }
    #[test]
    fn request_boundary_excludes_lf_or_crlf_accepts_eof() {
        for delimiter in [b"\n".as_slice(), b"\r\n", b""] {
            let mut wire = padded_hello(MAX_LINE);
            wire.extend_from_slice(delimiter);
            let mut out = vec![];
            // A tiny reader splits CRLF across chunks.
            serve(io::BufReader::with_capacity(1, wire.as_slice()), &mut out).unwrap();
            let reply: Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(reply["id"], "样");
            assert_eq!(reply["ok"], true);
        }
    }
    #[test]
    fn request_boundary_rejects_extra_content_byte() {
        for delimiter in [b"\n".as_slice(), b"\r\n", b""] {
            let mut wire = padded_hello(MAX_LINE + 1);
            wire.extend_from_slice(delimiter);
            if !delimiter.is_empty() {
                wire.extend_from_slice(b"{\"v\":2,\"id\":\"s\",\"op\":\"shutdown\"}\n");
            }
            let mut out = vec![];
            serve(io::BufReader::with_capacity(1, wire.as_slice()), &mut out).unwrap();
            let rows: Vec<Value> = std::str::from_utf8(&out)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(rows[0]["error"]["code"], "line_too_long");
            if !delimiter.is_empty() {
                assert_eq!(rows[1]["ok"], true);
            } else {
                assert_eq!(rows.len(), 1);
            }
        }
        let mut wire = padded_hello(MAX_LINE);
        wire.push(b'\r'); // EOF without LF: CR is content, not a delimiter.
        let mut out = vec![];
        serve(wire.as_slice(), &mut out).unwrap();
        let reply: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(reply["error"]["code"], "line_too_long");
    }
    #[test]
    fn response_exact_limit_counts_final_lf() {
        let v = json!({"v":2,"id":"z","ok":true,"data":{"name":"汉\u{1}"}});
        let size = serde_json::to_vec(&v).unwrap().len() + 1;
        let frame = response_frame(v.clone(), size).unwrap();
        assert_eq!(frame.len(), size);
        assert_eq!(frame.last(), Some(&b'\n'));
        assert_eq!(serde_json::from_slice::<Value>(&frame).unwrap(), v);
    }
    #[test]
    fn large_response_preserves_non_thread_fields_and_marks_only_omitted_rows() {
        // Synthetic rows, not thousands of live threads. Multi-byte names and
        // escaped control/quote characters exercise actual JSON wire sizing.
        let name = "汉\u{1}\"\\".repeat(256);
        let long_threads = (1..=3500)
            .map(|tid| json!({"tid":tid,"name":name,"issues":[],"cpu_time_ms":1}))
            .collect::<Vec<Value>>();
        let v = json!({"v":2,"id":"sample","ok":true,"data":{
            "timestamp_ms":123,"logical_cores":16,
            "host":{"memory_total_bytes":2048,"issues":[]},
            "directories":[{"name":"logs","status":"partial","scanning":false,"scanned_at_ms":123,"bytes":1234,"files":10,"issues":["entry_limit"],"partial":true}],
            "issues":["original_sample_issue"],
            "processes":[
                {"pid":1,"rss_bytes":101,"threads":[{"tid":5,"name":"normal","issues":[]}],"issues":["original_process_issue"]},
                {"pid":2,"rss_bytes":102,"threads":long_threads,"issues":[]},
                {"pid":3,"rss_bytes":103,"threads":[],"issues":["threads:work_limit"]}
            ]
        }});
        assert!(bounded_json(&v, MAX_RESPONSE - 1).unwrap().is_none());
        let expected_data = &v["data"];
        let expected_rows = expected_data["processes"].as_array().unwrap();
        let frame = response_frame(v.clone(), MAX_RESPONSE).unwrap();
        assert!(frame.len() <= MAX_RESPONSE);
        assert_eq!(frame.last(), Some(&b'\n'));
        assert_eq!(frame.iter().filter(|&&x| x == b'\n').count(), 1);
        let reply: Value = serde_json::from_slice(&frame).unwrap();
        assert_eq!(reply["id"], "sample");
        assert_eq!(reply["ok"], true);
        let data = &reply["data"];
        assert_eq!(data["host"], expected_data["host"]);
        assert_eq!(data["directories"], expected_data["directories"]);
        assert_eq!(data["timestamp_ms"], expected_data["timestamp_ms"]);
        assert_eq!(data["logical_cores"], expected_data["logical_cores"]);
        assert_eq!(
            data["issues"],
            json!([
                "original_sample_issue",
                "thread_scope_partial",
                "threads:response_budget"
            ])
        );
        let rows = data["processes"].as_array().unwrap();
        assert_eq!(rows.len(), expected_rows.len());
        assert_eq!(rows[0], expected_rows[0]);
        assert_eq!(rows[2], expected_rows[2]);
        assert_eq!(rows[1]["pid"], expected_rows[1]["pid"]);
        assert_eq!(rows[1]["rss_bytes"], expected_rows[1]["rss_bytes"]);
        assert_eq!(rows[1]["issues"], json!(["threads:response_budget"]));
        let kept = rows[1]["threads"].as_array().unwrap();
        let all = expected_rows[1]["threads"].as_array().unwrap();
        assert!(!kept.is_empty() && kept.len() < all.len());
        assert_eq!(kept, &all[..kept.len()]);
    }
    #[test]
    fn non_thread_payload_overflow_returns_correlated_error() {
        let v = json!({"v":2,"id":"sample","ok":true,"data":{"host":{"name":"x".repeat(1024)}}});
        let frame = response_frame(v, 256).unwrap();
        assert!(frame.len() <= 256);
        let reply: Value = serde_json::from_slice(&frame).unwrap();
        assert_eq!(reply["id"], "sample");
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["error"]["code"], "response_too_large");
    }
    #[test]
    fn invalid_does_not_replace() {
        let mut app = App::new();
        let ok = app.request(
            json!({"v":2,"id":"x","op":"configure","groups":[{"name":"self","pids":[std::process::id()]}]}),
        );
        assert_eq!(ok.0["ok"], true);
        let bad =
            app.request(json!({"v":2,"id":"x","op":"configure","groups":[{"name":"","pids":[]}]}));
        assert_eq!(bad.0["ok"], false);
        assert_eq!(app.cfg.groups.len(), 1)
    }
    #[test]
    fn bad_flag_and_scan_disk_validation() {
        let mut app = App::new();
        assert_eq!(
            app.request(json!({"v":2,"id":"e","op":"sample","include_threads":"yes"}))
                .0["error"]["code"],
            "invalid_request"
        );
        assert_eq!(
            app.request(json!({"v":2,"id":"e2","op":"scan_disk","names":"bad"}))
                .0["error"]["code"],
            "invalid_request"
        );
        assert_eq!(
            app.request(json!({"v":2,"id":"e3","op":"scan_disk","names":[""]}))
                .0["error"]["code"],
            "invalid_request"
        );
        let ok = app.request(json!({"v":2,"id":"s1","op":"scan_disk"}));
        assert_eq!(ok.0["ok"], true);
        assert_eq!(ok.0["data"]["queued"], 0);
        assert_eq!(ok.0["data"]["directories"], json!([]));
    }
}
