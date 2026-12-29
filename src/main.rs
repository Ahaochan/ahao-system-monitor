use serde_json::{json, Value};
use std::{
    collections::HashSet,
    io::{self, BufRead, Write},
};
mod disk;
#[cfg(windows)]
mod win;
#[cfg(not(windows))]
compile_error!("This version of ahao-system-monitor requires Windows 10+.");
const MAX_LINE: usize = 65536;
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
            if !good_name(&d.name) || !names.insert(&d.name) || !disk::valid_path(&d.path) {
                return Err(
                    "invalid directory name or path; supply an absolute local project directory",
                );
            }
        }
        Ok(())
    }
}
struct App {
    cfg: Config,
    state: win::Collector,
}
impl App {
    fn new() -> Self {
        Self {
            cfg: Config::default(),
            state: win::Collector::new(),
        }
    }
    fn request(&mut self, r: Value) -> (Value, bool) {
        let id = r
            .get("id")
            .and_then(Value::as_str)
            .filter(|x| !x.is_empty() && x.len() <= 128);
        let err = |code: &str, msg: &str| {
            (
                json!({"v":1,"id":id,"ok":false,"error":{"code":code,"message":msg}}),
                false,
            )
        };
        if id.is_none() {
            return err(
                "invalid_request",
                "id must be a non-empty string of up to 128 bytes",
            );
        }
        if r.get("v").and_then(Value::as_u64) != Some(1) {
            return err("unsupported_version", "expected protocol v=1");
        }
        let op = r.get("op").and_then(Value::as_str).unwrap_or("");
        let allowed: &[&str] = match op {
            "hello" | "shutdown" => &[],
            "configure" => &["groups", "directories"],
            "sample" => &["include_disk", "include_threads"],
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
                json!({"name":"ahao-system-monitor","version":env!("CARGO_PKG_VERSION"),"protocol_version":1,"platform":std::env::consts::OS,"capabilities":["host","processes","threads","uss","directories","volumes"]})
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
                    self.cfg
                        .directories
                        .iter()
                        .map(|d| disk::collect(&d.name, &d.path))
                        .collect()
                } else {
                    Vec::<Value>::new()
                };
                v["directories"] = json!(dirs);
                v
            }
            "shutdown" => json!({"shutdown":true}),
            _ => unreachable!(),
        };
        (
            json!({"v":1,"id":id,"ok":true,"data":data}),
            op == "shutdown",
        )
    }
}
// Always drain a malformed/oversized line, so the next request is still framed correctly.
fn line<R: BufRead>(r: &mut R, b: &mut Vec<u8>) -> io::Result<Option<bool>> {
    b.clear();
    let mut long = false;
    let mut seen = false;
    loop {
        let s = r.fill_buf()?;
        if s.is_empty() {
            return Ok(seen.then_some(!long));
        }
        let end = s.iter().position(|x| *x == b'\n');
        let n = end.unwrap_or(s.len());
        seen = true;
        if !long {
            if b.len() + n > MAX_LINE {
                long = true;
                b.clear()
            } else {
                b.extend_from_slice(&s[..n])
            }
        }
        r.consume(n + usize::from(end.is_some()));
        if end.is_some() {
            return Ok(Some(!long));
        }
    }
}
fn serve(mut r: impl BufRead, mut w: impl Write) -> io::Result<()> {
    let mut app = App::new();
    let mut buf = vec![];
    while let Some(valid) = line(&mut r, &mut buf)? {
        let (v, stop) = if !valid {
            (
                json!({"v":1,"id":null,"ok":false,"error":{"code":"line_too_long","message":"maximum request size: 65536 bytes"}}),
                false,
            )
        } else if let Ok(v) = serde_json::from_slice(&buf) {
            app.request(v)
        } else {
            (
                json!({"v":1,"id":null,"ok":false,"error":{"code":"invalid_json","message":"expected UTF-8 JSON"}}),
                false,
            )
        };
        serde_json::to_writer(&mut w, &v)?;
        w.write_all(b"\n")?;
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
    fn oversized_then_good() {
        let mut wire = vec![b'x'; MAX_LINE + 2];
        wire.extend_from_slice(b"\n{\"v\":1,\"id\":\"s\",\"op\":\"shutdown\"}\n");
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
    #[test]
    fn invalid_does_not_replace() {
        let mut app = App::new();
        let ok=app.request(json!({"v":1,"id":"x","op":"configure","groups":[{"name":"self","pids":[std::process::id()]}]}));
        assert_eq!(ok.0["ok"], true);
        let bad =
            app.request(json!({"v":1,"id":"x","op":"configure","groups":[{"name":"","pids":[]}]}));
        assert_eq!(bad.0["ok"], false);
        assert_eq!(app.cfg.groups.len(), 1)
    }
    #[test]
    fn bad_flag() {
        assert_eq!(
            App::new()
                .request(json!({"v":1,"id":"e","op":"sample","include_threads":"yes"}))
                .0["error"]["code"],
            "invalid_request"
        )
    }
}
