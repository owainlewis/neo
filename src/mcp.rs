use std::collections::BTreeMap;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::providers::SseParser;
use crate::session::{Config, McpServerConfig};
use crate::{NeoError, Result};

const MCP_PROTOCOL: &str = "2025-06-18";

pub async fn list_tools(cfg: &Config, server_name: &str) -> Result<String> {
    list_tools_from(&cfg.mcp_servers, server_name).await
}

pub async fn list_tools_from(
    servers: &BTreeMap<String, McpServerConfig>,
    server_name: &str,
) -> Result<String> {
    let spec = servers
        .get(server_name)
        .ok_or_else(|| NeoError::Message(format!("unknown MCP server `{server_name}`")))?;
    let resp = rpc_call(spec, "tools/list", json!({})).await?;
    Ok(serde_json::to_string_pretty(&resp)?)
}

pub async fn call_tool(
    cfg: &Config,
    server_name: &str,
    tool: &str,
    arguments: Value,
) -> Result<String> {
    call_tool_from(&cfg.mcp_servers, server_name, tool, arguments).await
}

pub async fn call_tool_from(
    servers: &BTreeMap<String, McpServerConfig>,
    server_name: &str,
    tool: &str,
    arguments: Value,
) -> Result<String> {
    let spec = servers
        .get(server_name)
        .ok_or_else(|| NeoError::Message(format!("unknown MCP server `{server_name}`")))?;
    let resp = rpc_call(
        spec,
        "tools/call",
        json!({ "name": tool, "arguments": arguments }),
    )
    .await?;
    Ok(serde_json::to_string_pretty(&resp)?)
}

async fn rpc_call(spec: &McpServerConfig, method: &str, params: Value) -> Result<Value> {
    if let Some(url) = &spec.url {
        http_rpc(url, spec, method, params).await
    } else if let Some(cmd) = &spec.command {
        stdio_rpc(cmd, spec, method, params).await
    } else {
        Err(NeoError::Message(
            "MCP server config must specify either `command` or `url`".into(),
        ))
    }
}

async fn stdio_rpc(
    command: &str,
    spec: &McpServerConfig,
    method: &str,
    params: Value,
) -> Result<Value> {
    let mut cmd = Command::new(command);
    cmd.args(&spec.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (k, v) in &spec.env {
        cmd.env(k, expand_env(v));
    }

    let mut child = cmd.spawn()?;
    let res = stdio_exchange(&mut child, method, params).await;
    let _ = child.kill().await;
    let _ = child.wait().await;
    res
}

async fn stdio_exchange(
    child: &mut tokio::process::Child,
    method: &str,
    params: Value,
) -> Result<Value> {
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| NeoError::Message("failed to open MCP stdin".into()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| NeoError::Message("failed to open MCP stdout".into()))?;
    let mut lines = BufReader::new(stdout).lines();

    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": MCP_PROTOCOL,
            "capabilities": {},
            "clientInfo": { "name": "neo", "version": crate::VERSION }
        }
    });
    send_line(&mut stdin, &init).await?;
    let _ = read_response(&mut lines, 1).await?;

    let notif = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    send_line(&mut stdin, &notif).await?;

    let req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": method,
        "params": params
    });
    send_line(&mut stdin, &req).await?;
    read_response(&mut lines, 2).await
}

async fn send_line(stdin: &mut tokio::process::ChildStdin, val: &Value) -> Result<()> {
    let mut line = serde_json::to_string(val)?;
    line.push('\n');
    stdin.write_all(line.as_bytes()).await?;
    stdin.flush().await?;
    Ok(())
}

async fn read_response(
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    id: u64,
) -> Result<Value> {
    let fut = async {
        while let Some(line) = lines.next_line().await? {
            if line.trim().is_empty() {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if val.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(err) = val.get("error") {
                    return Err(NeoError::Message(format!("MCP error: {err}")));
                }
                return Ok(val.get("result").cloned().unwrap_or(Value::Null));
            }
        }
        Err(NeoError::Message(
            "MCP server closed stdout before answering".into(),
        ))
    };
    tokio::time::timeout(Duration::from_secs(60), fut)
        .await
        .map_err(|_| NeoError::Message("MCP server timed out".into()))?
}

async fn http_rpc(url: &str, spec: &McpServerConfig, method: &str, params: Value) -> Result<Value> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()?;

    let init_payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": MCP_PROTOCOL,
            "capabilities": {},
            "clientInfo": { "name": "neo", "version": crate::VERSION }
        }
    });
    let (_, session_id) = http_post(&client, url, spec, None, &init_payload, Some(1)).await?;

    let notif = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    let _ = http_post(&client, url, spec, session_id.as_deref(), &notif, None).await;

    let call_payload = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": method,
        "params": params
    });
    let (val, _) = http_post(
        &client,
        url,
        spec,
        session_id.as_deref(),
        &call_payload,
        Some(2),
    )
    .await?;
    Ok(val)
}

async fn http_post(
    client: &reqwest::Client,
    url: &str,
    spec: &McpServerConfig,
    session_id: Option<&str>,
    payload: &Value,
    expect_id: Option<u64>,
) -> Result<(Value, Option<String>)> {
    let mut req = client
        .post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .json(payload);
    if let Some(sid) = session_id {
        req = req.header("Mcp-Session-Id", sid);
    }
    for (k, v) in &spec.headers {
        req = req.header(k, expand_env(v));
    }
    let resp = req.send().await?;
    let status = resp.status();
    let new_sid = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let body = resp.text().await?;
    if !status.is_success() {
        return Err(NeoError::Message(format!(
            "MCP HTTP {}: {body}",
            status.as_u16()
        )));
    }
    let Some(id) = expect_id else {
        return Ok((Value::Null, new_sid));
    };
    let parsed: Value = if let Ok(v) = serde_json::from_str::<Value>(&body) {
        v
    } else {
        let mut sse = SseParser::new();
        let mut events = sse.push(body.as_bytes());
        events.extend(sse.finish());
        events
            .into_iter()
            .filter_map(|(_, d)| serde_json::from_str::<Value>(d.trim()).ok())
            .find(|v| v.get("id").and_then(Value::as_u64) == Some(id))
            .ok_or_else(|| NeoError::Message(format!("unreadable MCP SSE response: {body}")))?
    };
    if let Some(err) = parsed.get("error") {
        return Err(NeoError::Message(format!("MCP error: {err}")));
    }
    Ok((
        parsed.get("result").cloned().unwrap_or(Value::Null),
        new_sid,
    ))
}

pub fn expand_env(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find("${") {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 2..];
        if let Some(end) = after.find('}') {
            let name = &after[..end];
            if let Ok(val) = std::env::var(name) {
                out.push_str(&val);
            }
            rest = &after[end + 1..];
        } else {
            out.push_str("${");
            rest = after;
        }
    }
    out.push_str(rest);
    out
}
