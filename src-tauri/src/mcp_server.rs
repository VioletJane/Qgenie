//! Qgenie 反向暴露的 Streamable HTTP MCP 服务端（挂载在 WebUI `/mcp` 端点）。
//!
//! 面向无法跑本地终端脚本或跨机器访问的外部客户端（如 Claude Desktop、远程 IDE、Antigravity MCP），
//! 复用 `dispatch_web_rpc` 与运行中的 Qgenie 热通道，零新增 crate（纯 JSON-RPC 2.0 + std）。

use serde_json::{json, Value};
use crate::bridge::AppHandle;

pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";

/// 供 `tools/list` 返回的 Qgenie Android 工具清单（精简、高信息密度，覆盖日常操控与调试）。
pub fn mcp_tool_definitions() -> Value {
    let mut tools = json!([
        {
            "name": "android_capabilities",
            "description": "Discover Qgenie external Android capabilities, permissions, and session rules.",
            "inputSchema": {"type":"object","properties":{"session":{"type":"string"}}}
        },
        {
            "name": "android_devices",
            "description": "List all online Android emulators, USB/Wi-Fi physical phones, and remote ADB devices connected to Qgenie.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "include_avds": { "type": "boolean", "description": "Also include configured offline AVDs / remotes." }
                }
            }
        },
        {
            "name": "android_activity",
            "description": "Get the current foreground package and Activity name on the Android device.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string", "description": "Target device serial (optional; defaults to first online device)." }
                }
            }
        },
        {
            "name": "android_screen",
            "description": "Read the current UI accessibility tree (~25ms via Qgenie hot channel, auto falls back to uiautomator on fresh phones).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "max": { "type": "integer", "description": "Maximum number of nodes (default 200)." },
                    "fresh": { "type": "boolean", "description": "Force live fetch (default true)." }
                }
            }
        },
        {
            "name": "android_find",
            "description": "Find a unique visible control by text, content description, or resource id and return its center.",
            "inputSchema": {"type":"object","properties":{"serial":{"type":"string"},"text":{"type":"string"}},"required":["text"]}
        },
        {
            "name": "android_wait",
            "description": "Wait up to ten seconds for visible text on the bound Android device.",
            "inputSchema": {"type":"object","properties":{"serial":{"type":"string"},"text":{"type":"string"}},"required":["text"]}
        },
        {
            "name": "android_tap",
            "description": "Tap an element by visible text/desc/id (`text`) or by exact screen coordinates (`x`, `y`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "text": { "type": "string", "description": "Visible text, content-desc, or resource-id to find and tap." },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" }
                }
            }
        },
        {
            "name": "android_swipe",
            "description": "Swipe or scroll from (x1, y1) to (x2, y2).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "x1": { "type": "integer" },
                    "y1": { "type": "integer" },
                    "x2": { "type": "integer" },
                    "y2": { "type": "integer" },
                    "ms": { "type": "integer", "description": "Duration in milliseconds (default 300)." }
                },
                "required": ["x1", "y1", "x2", "y2"]
            }
        },
        {
            "name": "android_type",
            "description": "Type text into the focused Android input field (supports ASCII and Chinese/Unicode).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "text": { "type": "string" }
                },
                "required": ["text"]
            }
        },
        {
            "name": "android_key",
            "description": "Send an Android key event (e.g. back, home, recents, enter, power, KEYCODE_BACK).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "key": { "type": "string" }
                },
                "required": ["key"]
            }
        },
        {
            "name": "android_open",
            "description": "Launch an Android app by package name or open a DeepLink URI.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "target": { "type": "string", "description": "Package name (com.example.app) or URI (https://... / myapp://...)." }
                },
                "required": ["target"]
            }
        },
        {
            "name": "android_screenshot",
            "description": "Capture a PNG screenshot from the Android device and save it to disk, returning the absolute file path.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "path": { "type": "string", "description": "Optional output PNG path." }
                }
            }
        },
        {
            "name": "android_install_apk",
            "description": "Install a local .apk file onto the Android device (`adb install -r -t -d`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "path": { "type": "string", "description": "Local path to the .apk file." }
                },
                "required": ["path"]
            }
        },
        {
            "name": "android_logs",
            "description": "Read recent Android Logcat lines filtered by package name, minimum level (V/D/I/W/E/F), or keyword.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "pkg": { "type": "string" },
                    "level": { "type": "string" },
                    "pattern": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }
        },
        {
            "name": "android_crash",
            "description": "Read recent Java exceptions, native crashes, and ANR summaries from the device crash buffer.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" }
                }
            }
        },
        {
            "name": "android_shell",
            "description": "Run a guarded non-destructive Android shell command on the device.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "serial": { "type": "string" },
                    "cmd": { "type": "string" }
                },
                "required": ["cmd"]
            }
        }
    ]);
    for tool in tools.as_array_mut().unwrap() {
        if tool["inputSchema"]["properties"]["serial"].is_object() {
            tool["inputSchema"]["properties"]["session"] = json!({"type":"string","description":"Stable conversation ID for device binding"});
            tool["inputSchema"]["properties"]["serial"]["description"] = json!("Serial or instance name. Omit only for a bound or single device.");
        }
    }
    tools
}

/// 生成标准 `mcpServers` 客户端配置片段（可直接粘贴进 Claude Desktop / Cursor / Antigravity）。
pub fn sample_client_config(mcp_url: &str, token: &str) -> Value {
    let mut entry = json!({
        "url": mcp_url,
    });
    if !token.trim().is_empty() {
        entry["headers"] = json!({
            "Authorization": format!("Bearer {}", token.trim())
        });
    }
    json!({
        "mcpServers": {
            "qgenie-android": entry
        }
    })
}

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn rpc_err(id: Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

/// 解析非工具调用的纯协议消息（便于脱离 Tauri 运行时做单元测试）。
pub(crate) fn handle_protocol_method(method: &str, id: Value) -> Option<Value> {
    match method {
        "initialize" => Some(rpc_ok(
            id,
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "qgenie-android",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
        )),
        "ping" => Some(rpc_ok(id, json!({}))),
        "tools/list" => Some(rpc_ok(id, json!({ "tools": mcp_tool_definitions() }))),
        _ => None,
    }
}

fn call_mcp_tool(app: &AppHandle, peer: &str, name: &str, args: &Value) -> Result<Value, String> {
    let mut params = args.clone();
    let cmd = match name {
        "android_capabilities" => "external_capabilities",
        "android_devices" => "list_devices",
        "android_activity" => "debug_activity",
        "android_screen" => "ui_tree",
        "android_find" => "ui_find",
        "android_wait" => "ctl_wait",
        "android_tap" => "ctl_tap",
        "android_swipe" => "ctl_swipe",
        "android_type" => "ctl_type",
        "android_key" => {
            let key = args["key"].as_str().ok_or("缺少 key")?;
            params["arg"] = json!(crate::ctl::normalize_keycode(key));
            params["action"] = json!("key");
            "device_action"
        }
        "android_open" => "ctl_open",
        "android_screenshot" => "ctl_shot",
        "android_install_apk" => "ctl_install",
        "android_logs" => "debug_logs",
        "android_crash" => "debug_crash",
        "android_shell" => "ctl_shell",
        _ => return Err(format!("未知 MCP 工具：{name}")),
    };
    let mut result = crate::external::dispatch(app,"MCP",peer,cmd,params)?;
    if cmd=="list_devices" && args["include_avds"]==true {
        let avds=crate::external::dispatch(app,"MCP",peer,"list_avds",json!({}))?;
        result=json!({"devices": result, "avds": avds});
    }
    if name == "android_screenshot" {
        if let Some(path) = result.get("path").and_then(|v| v.as_str()) {
            if let Ok(bytes) = std::fs::read(path) {
                use base64::Engine as _;
                if bytes.len() <= 8 * 1024 * 1024 {
                    return Ok(json!({"data":result,"mimeType":"image/png","base64":base64::engine::general_purpose::STANDARD.encode(bytes)}));
                }
            }
        }
    }
    Ok(result)
}

/// 处理单条 Streamable HTTP `POST /mcp` 请求体。
/// 返回 `Some((status, json))` 或 `None`（通知类消息，HTTP 返回 `202 Accepted` 空响应体）。
pub fn handle_http_post(app: &AppHandle, peer: &str, body: &[u8]) -> Option<(&'static str, Value)> {
    let req: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => {
            return Some((
                "400 Bad Request",
                rpc_err(Value::Null, -32700, &format!("JSON 解析失败: {e}")),
            ));
        }
    };

    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let id = req.get("id").cloned();

    // JSON-RPC Notification（无 id）：按 MCP Streamable HTTP 规范返回 202 Accepted
    let Some(id_val) = id else {
        return None;
    };

    if let Some(resp) = handle_protocol_method(method, id_val.clone()) {
        return Some(("200 OK", resp));
    }

    if method == "tools/call" {
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
        let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let tool_args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
        let res = match call_mcp_tool(app, peer, tool_name, &tool_args) {
            Ok(value) => {
                let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
                let mut content = vec![json!({ "type": "text", "text": text })];
                if value.get("mimeType").and_then(|v| v.as_str()) == Some("image/png") {
                    content.push(json!({"type":"image","data":value["base64"],"mimeType":"image/png"}));
                }
                json!({
                "structuredContent": value,
                "content": content,
                "isError": false
                })
            },
            Err(err) => json!({
                "content": [{ "type": "text", "text": err }],
                "isError": true
            }),
        };
        return Some(("200 OK", rpc_ok(id_val, res)));
    }

    Some(("200 OK", rpc_err(id_val, -32601, &format!("Method not found: {method}"))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp协议握手与工具清单符合规范() {
        let init = handle_protocol_method("initialize", json!(1)).expect("initialize 应有响应");
        assert_eq!(init["jsonrpc"], "2.0");
        assert_eq!(init["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
        assert_eq!(init["result"]["serverInfo"]["name"], "qgenie-android");

        let listed = handle_protocol_method("tools/list", json!(2)).expect("tools/list 应有响应");
        let tools = listed["result"]["tools"].as_array().unwrap();
        assert!(tools.len() >= 12);
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        for req in ["android_devices", "android_capabilities", "android_screen", "android_find", "android_wait", "android_tap", "android_logs", "android_crash", "android_shell"] {
            assert!(names.contains(&req), "缺少 MCP 工具 {req}");
        }

        let cfg = sample_client_config("http://127.0.0.1:8765/mcp", "secret123");
        assert_eq!(cfg["mcpServers"]["qgenie-android"]["url"], "http://127.0.0.1:8765/mcp");
        assert_eq!(
            cfg["mcpServers"]["qgenie-android"]["headers"]["Authorization"],
            "Bearer secret123"
        );
    }
}
