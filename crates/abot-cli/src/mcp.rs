//! Newline-delimited JSON-RPC over stdio. Only fixed read projections cross the boundary.
use abot_core::status::{self, TOOLS};
use serde_json::{Value, json};
use std::io::{self, BufRead, Read, Write};
use std::path::Path;

fn schema(name: &str) -> Value {
    let field = match name {
        "abot_list" => None,
        "abot_logs" => Some("run_id"),
        _ => Some("id"),
    };
    let mut input = json!({"type":"object","properties":{},"additionalProperties":false});
    if let Some(key) = field {
        input["properties"][key] = json!({"type":"string"});
        if name != "abot_runs" {
            input["required"] = json!([key]);
        }
    }
    json!({"name":name,"inputSchema":input,"annotations":{"readOnlyHint":true}})
}

fn call(root: &Path, params: &Value) -> Option<Value> {
    let name = params.get("name")?.as_str()?;
    let empty = json!({});
    let args = params.get("arguments").unwrap_or(&empty).as_object()?;
    let result = match name {
        "abot_list" if args.is_empty() => status::list(root),
        "abot_show" if args.len() == 1 => status::show(root, args.get("id")?.as_str()?),
        "abot_runs" if args.is_empty() => status::runs(root, None, None),
        "abot_runs" if args.len() == 1 => status::runs(root, Some(args.get("id")?.as_str()?), None),
        "abot_logs" if args.len() == 1 => {
            status::runs(root, None, Some(args.get("run_id")?.as_str()?))
        }
        _ => return None,
    };
    Some(match result {
        Ok(data) => {
            json!({"content":[{"type":"text","text":data.to_string()}],"structuredContent":data})
        }
        Err(_) => {
            json!({"isError":true,"content":[{"type":"text","text":"Status unavailable. Check the identifier and state paths."}]})
        }
    })
}

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn dispatch(root: &Path, message: Value) -> Option<Value> {
    let invalid = || Some(error(&Value::Null, -32600, "Invalid request"));
    let Some(object) = message.as_object() else {
        return invalid();
    };
    if object.get("jsonrpc") != Some(&json!("2.0"))
        || !object.get("method").is_some_and(Value::is_string)
        || object
            .get("params")
            .is_some_and(|p| !(p.is_object() || p.is_array()))
    {
        return invalid();
    }
    // A well-formed message without an id is a notification: never reply.
    let id = object.get("id")?;
    if !(id.is_string() || id.is_number()) {
        return invalid();
    }
    let params = &message["params"];
    let result = match message["method"].as_str() {
        Some("initialize") => {
            let version = params["protocolVersion"]
                .as_str()
                .filter(|v| matches!(*v, "2024-11-05" | "2025-03-26" | "2025-06-18"))
                .unwrap_or("2025-11-25");
            json!({"protocolVersion":version,"capabilities":{"tools":{}},
                "serverInfo":{"name":"abot","version":env!("CARGO_PKG_VERSION")}})
        }
        Some("ping") => json!({}),
        Some("tools/list") => json!({"tools":TOOLS.map(schema)}),
        Some("tools/call") => match call(root, params) {
            Some(data) => data,
            None => {
                return Some(error(
                    id,
                    -32602,
                    "Check the tool name and arguments against tools/list",
                ));
            }
        },
        _ => {
            return Some(error(
                id,
                -32601,
                "Method not found. Use tools/list or tools/call.",
            ));
        }
    };
    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
}

pub fn serve(root: &Path) -> io::Result<()> {
    const LIMIT: u64 = 64 * 1024;
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = stdin
            .by_ref()
            .take(LIMIT + 1)
            .read_until(b'\n', &mut line)?;
        if n == 0 {
            return Ok(());
        }
        let response = if n as u64 > LIMIT {
            if !line.ends_with(b"\n") {
                stdin.skip_until(b'\n')?;
            }
            Some(error(&Value::Null, -32600, "Request exceeds 64 KiB"))
        } else {
            match serde_json::from_slice(&line) {
                Ok(value) => dispatch(root, value),
                Err(_) => Some(error(&Value::Null, -32700, "Send one JSON object per line")),
            }
        };
        if let Some(value) = response {
            writeln!(stdout, "{value}")?;
            stdout.flush()?;
        }
    }
}
